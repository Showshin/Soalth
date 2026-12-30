use crate::{
    device::{error, Device, Res},
    library, sdk,
};
use std::{
    collections::HashMap,
    fs,
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};
use wait_timeout::ChildExt;

pub const EMULATOR_LOG_FILE: &str = "soalth-emulator.log";
const QUICKBOOT_FP_FILE: &str = ".soalth_quickboot_fp";
const QUICKBOOT_MIN_FREE_BYTES: u64 = 6 * 1024 * 1024 * 1024;

pub struct TrackedChild {
    pub child: Child,
    pub pid: u32,
    pub port: u16,
    pub quickboot_fp: String,
}

#[derive(Default)]
pub struct EmulatorStore {
    pub processes: Mutex<HashMap<String, TrackedChild>>,
    /// Per-device locks so operations on different devices run concurrently without blocking each other.
    device_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Global exclusive lock only for library-wide operations (purge trash, uninstall system image).
    pub operations: Mutex<()>,
    shutting_down: AtomicBool,
    /// Instant wakeup signal for the background monitor thread whenever start/stop occurs.
    monitor_wake: (Mutex<bool>, Condvar),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SpawnOptions {
    pub headless: bool,
    pub hide_qt_window: bool,
    pub cold_boot: bool,
    pub writable_system: bool,
}

impl EmulatorStore {
    pub fn lock_for(&self, id: &str) -> Res<Arc<Mutex<()>>> {
        let mut map = self.device_locks.lock().map_err(error)?;
        Ok(map
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    /// Marks the store as shutting down. Returns `true` if shutdown was already started.
    pub fn begin_shutdown(&self) -> bool {
        let prev = self.shutting_down.swap(true, Ordering::SeqCst);
        self.wake_monitor();
        prev
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Wake the background device monitor immediately (<1 ms instead of waiting out an idle sleep).
    pub fn wake_monitor(&self) {
        let (lock, cvar) = &self.monitor_wake;
        if let Ok(mut woken) = lock.lock() {
            *woken = true;
            cvar.notify_all();
        }
    }

    /// Sleep until either `timeout` elapses or `wake_monitor()` is signaled.
    pub fn wait_monitor(&self, timeout: Duration) {
        let (lock, cvar) = &self.monitor_wake;
        if let Ok(mut woken) = lock.lock() {
            if !*woken {
                let Ok((guard, _)) = cvar.wait_timeout(woken, timeout) else {
                    return;
                };
                woken = guard;
            }
            *woken = false;
        }
    }

    /// Return the Quick Boot fingerprint captured when `id` was launched, if tracked.
    pub fn tracked_quickboot_fp(&self, id: &str) -> Option<String> {
        self.processes
            .lock()
            .ok()
            .and_then(|m| m.get(id).map(|t| t.quickboot_fp.clone()))
            .filter(|fp| !fp.is_empty())
    }
}

/// Apply the configured Android SDK (and AVD home) environment variables so child tools
/// (`adb`, `emulator`, `sdkmanager`, `avdmanager`) always resolve the same SDK and AVD
/// registry across Windows (GUI/Start Menu, MSYS/HOME mismatch), macOS (Finder/Dock), and Linux.
pub fn apply_sdk_env(cmd: &mut Command, sdk: &Path) {
    if !sdk.as_os_str().is_empty() {
        cmd.env("ANDROID_HOME", sdk).env("ANDROID_SDK_ROOT", sdk);
    }
    if let Ok(avd_root) = library::root() {
        cmd.env("ANDROID_AVD_HOME", avd_root);
    }
}

pub fn adb(sdk: &Path, args: &[&str], secs: u64) -> Res<Vec<u8>> {
    adb_with_timeout(sdk, args, Duration::from_secs(secs))
}

pub fn adb_with_timeout(sdk: &Path, args: &[&str], timeout: Duration) -> Res<Vec<u8>> {
    use std::io::Read;
    let mut cmd = sdk::new_command(sdk::get_adb_path(sdk));
    apply_sdk_env(&mut cmd, sdk);
    let mut child = cmd
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
    fn drain(mut stream: impl Read + Send + 'static) -> std::thread::JoinHandle<Res<Vec<u8>>> {
        std::thread::spawn(move || {
            let mut data = vec![];
            stream.read_to_end(&mut data).map_err(error)?;
            Ok(data)
        })
    }
    let out = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let Some(status) = child.wait_timeout(timeout).map_err(error)? else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("ADB timeout after {}ms", timeout.as_millis()));
    };
    let bytes = out.join().map_err(|_| "ADB output")??;
    let err = stderr.join().map_err(|_| "ADB error")??;
    if !status.success() || bytes.starts_with(b"KO:") {
        return Err(format!(
            "ADB {status} {} {}",
            String::from_utf8_lossy(&err),
            String::from_utf8_lossy(&bytes)
        ));
    }
    Ok(bytes)
}

pub fn command(sdk: &Path, port: u16, args: &[&str]) -> Res<String> {
    if port == 0 {
        return Err("Device stopped".into());
    }
    let serial = format!("emulator-{port}");
    let mut all = vec!["-s", &serial];
    all.extend_from_slice(args);
    Ok(String::from_utf8_lossy(&adb(
        sdk,
        &all,
        if args.contains(&"snapshot") { 120 } else { 8 },
    )?)
    .trim()
    .into())
}

/// Extract the AVD name cleanly from `adb -s emulator-<port> emu avd name` output.
/// Ignores `* daemon ...` startup notices, `Android Console:` banners, `WARNING:` lines, and trailing `OK`.
pub fn parse_avd_name(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty()
            || t.eq_ignore_ascii_case("OK")
            || t.starts_with("* ")
            || t.starts_with("KO:")
            || t.starts_with("Android Console:")
            || t.starts_with("WARNING")
            || t.starts_with("INFO")
        {
            continue;
        }
        return Some(t.to_string());
    }
    None
}

/// Detect the AVD name running on `emulator-<port>`.
/// 1. Tries `adb -s emulator-<port> emu avd name` (works even while ADB state is `offline`).
/// 2. If console auth fails or times out while `adb_state == "device"`, falls back to
///    `adb shell getprop ro.boot.qemu.avd_name` / `ro.kernel.qemu.avd_name` (no console auth needed).
pub fn detect_avd_name(sdk: &Path, port: u16, adb_state: &str) -> Option<String> {
    if let Ok(raw) = command(sdk, port, &["emu", "avd", "name"]) {
        if let Some(name) = parse_avd_name(&raw) {
            return Some(name);
        }
    }
    if adb_state == "device" {
        for prop in ["ro.boot.qemu.avd_name", "ro.kernel.qemu.avd_name"] {
            if let Ok(raw) = command(sdk, port, &["shell", "getprop", prop]) {
                if let Some(name) = parse_avd_name(&raw) {
                    return Some(name);
                }
            }
        }
    }
    None
}

pub fn owned(sdk: &Path, d: &Device) -> bool {
    if d.port == 0 {
        return false;
    }
    detect_avd_name(sdk, d.port, "device").as_deref() == Some(d.avd_name.as_str())
}

fn port_in_use(port: u16) -> bool {
    if TcpListener::bind(("127.0.0.1", port)).is_err() {
        return true;
    }
    let timeout = Duration::from_millis(15);
    for addr in [
        SocketAddr::from(([127, 0, 0, 1], port)),
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
    ] {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

pub fn free(p: u16) -> bool {
    p > 0 && p < 65535 && !port_in_use(p) && !port_in_use(p + 1)
}

pub fn choose(devices: &[Device]) -> Res<u16> {
    choose_with(devices, free)
}

pub fn choose_with(devices: &[Device], available: impl Fn(u16) -> bool) -> Res<u16> {
    (5554..=5682)
        .step_by(2)
        .find(|p| !devices.iter().any(|d| d.port == *p) && available(*p))
        .ok_or("No free emulator ports".into())
}

/// Kill an OS process and its child process tree (critical on Windows where `emulator.exe`
/// spawns `qemu-system-x86_64.exe` as a child process).
fn kill_process_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let _ = sdk::new_command("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let _ = sdk::new_command("pkill")
            .args(["-9", "-P", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = sdk::new_command("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Force-kill any orphaned emulator/QEMU process verified to belong to this exact `avd_name`
/// (e.g., after `emulator.exe` wrapper exited or after a Soalth restart).
fn kill_orphaned_avd_processes(avd_name: &str, avd_dir: &Path) {
    if !avd_name.starts_with("soalth_")
        || !avd_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return;
    }
    // 1. Check lock directory PID file if present (e.g. hardware-qemu.ini.lock/pid).
    if let Ok(entries) = fs::read_dir(avd_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".lock") {
                let pid_file = entry.path().join("pid");
                if let Ok(raw) = fs::read_to_string(pid_file) {
                    if let Ok(pid) = raw.trim().parse::<u32>() {
                        kill_process_tree(pid);
                    }
                }
            }
        }
    }

    // 2. Kill only qemu-system / emulator processes whose command line references this exact `avd_name`.
    #[cfg(windows)]
    {
        let script = format!(
            "Get-CimInstance Win32_Process | Where-Object {{ ($_.Name -like 'qemu-system*' -or $_.Name -like 'emulator*') -and $_.CommandLine -match '(?i)(?:^|\\s|=){avd_name}(?:\\s|$|\\.)' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}"
        );
        let _ = sdk::new_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let self_pid = std::process::id();
        if let Ok(out) = sdk::new_command("ps").args(["-eo", "pid=,args="]).output() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                let trimmed = line.trim();
                let Some((pid_str, args)) = trimmed.split_once(char::is_whitespace) else {
                    continue;
                };
                let Ok(pid) = pid_str.trim().parse::<u32>() else {
                    continue;
                };
                if pid == 0 || pid == self_pid {
                    continue;
                }
                let lower = args.to_lowercase();
                if !(lower.contains("qemu-system") || lower.contains("emulator")) {
                    continue;
                }
                let exact_match = args.split_whitespace().any(|tok| {
                    let clean = tok.trim_matches(|c| c == '"' || c == '\'');
                    clean == avd_name
                        || clean.strip_prefix("-avd=") == Some(avd_name)
                        || clean.ends_with(&format!("/{avd_name}.ini"))
                        || clean.ends_with(&format!("/{avd_name}.avd"))
                });
                if exact_match {
                    kill_process_tree(pid);
                }
            }
        }
    }
}

/// Pick a free localhost gRPC port for an emulator instance (prefers `emu_port + 3000`,
/// matching Android Emulator's default convention `5554 -> 8554`).
pub fn choose_grpc_port(emu_port: u16) -> u16 {
    let preferred = emu_port.saturating_add(3000);
    if (8554..65535).contains(&preferred) && !port_in_use(preferred) {
        return preferred;
    }
    (8554..=8754)
        .find(|&p| !port_in_use(p))
        .unwrap_or(preferred)
}

/// Read the configured GPU mode from an AVD's `config.ini` so emulator launch explicitly
/// enables hardware GPU acceleration when configured. When `prefer_host` is true (embedded
/// `-qt-hide-window` mode), promotes `auto` to `host` so Android 15/16 uses the host GPU
/// instead of falling back to software SwiftShader/Lavapipe.
pub fn resolve_gpu_arg(avd_dir: &Path, prefer_host: bool) -> Option<String> {
    let text = fs::read_to_string(avd_dir.join("config.ini")).ok()?;
    let mut enabled = true;
    let mut mode = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "hw.gpu.enabled" => enabled = v.trim() != "no",
                "hw.gpu.mode" => {
                    let m = v.trim();
                    if matches!(
                        m,
                        "auto"
                            | "host"
                            | "software"
                            | "swiftshader"
                            | "swiftshader_indirect"
                            | "off"
                    ) {
                        mode = Some(m.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    if !enabled {
        return Some("off".into());
    }
    match mode.as_deref() {
        None | Some("auto") if prefer_host => Some("host".into()),
        Some(m) => Some(m.to_string()),
        None => Some("auto".into()),
    }
}

fn is_playstore_avd(avd_dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(avd_dir.join("config.ini")) else {
        return false;
    };
    text.lines().any(|line| {
        line.split_once('=').is_some_and(|(k, v)| {
            (k.trim() == "PlayStore.enabled" && v.trim().eq_ignore_ascii_case("true"))
                || (k.trim() == "tag.id" && v.trim() == "google_apis_playstore")
        })
    })
}

/// Read the last `max_lines` non-empty lines of an AVD's emulator launch log.
pub fn read_emulator_log_tail(avd_dir: &Path, max_lines: usize) -> String {
    let Ok(raw) = fs::read_to_string(avd_dir.join(EMULATOR_LOG_FILE)) else {
        return String::new();
    };
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Extract the most useful error/panic line from an AVD's emulator log for user-facing diagnostics.
pub fn extract_emulator_error(avd_dir: &Path) -> Option<String> {
    let tail = read_emulator_log_tail(avd_dir, 30);
    if tail.is_empty() {
        return None;
    }
    let lines: Vec<&str> = tail.lines().collect();
    for line in lines.iter().rev() {
        let upper = line.to_uppercase();
        // Skip non-fatal Quick Boot fallback notices so actual fatal errors surface first.
        if upper.contains("WARNING") && upper.contains("FAILED TO LOAD SNAPSHOT") {
            continue;
        }
        if upper.contains("PANIC:")
            || upper.contains("FATAL")
            || upper.contains("ERROR")
            || upper.contains("COULD NOT")
            || upper.contains("FAILED")
            || upper.contains("NOT FOUND")
            || upper.contains("ACCELERATION")
            || upper.contains("KVM")
            || upper.contains("WHPX")
            || upper.contains("AEHD")
            || upper.contains("HAXM")
        {
            return Some((*line).to_string());
        }
    }
    lines.last().map(|s| (*s).to_string())
}

/// Returns true if the latest emulator launch log recorded a Quick Boot snapshot load failure.
pub fn log_has_snapshot_load_failure(avd_dir: &Path) -> bool {
    let tail = read_emulator_log_tail(avd_dir, 40);
    tail.to_ascii_lowercase()
        .contains("failed to load snapshot 'default_boot'")
}

/// Compute a deterministic launch fingerprint for Quick Boot compatibility.
/// Changing RAM, CPU, resolution, system image, GPU mode, or writable-system automatically
/// invalidates stale `default_boot` snapshots so QEMU never tries to load an incompatible dump.
pub fn quickboot_fingerprint(
    avd_dir: &Path,
    gpu_arg: Option<&str>,
    writable_system: bool,
) -> String {
    let mut ram = String::new();
    let mut cpu = String::new();
    let mut w = String::new();
    let mut h = String::new();
    let mut sysdir = String::new();
    if let Ok(text) = fs::read_to_string(avd_dir.join("config.ini")) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim();
                match k.trim() {
                    "hw.ramSize" => ram = v.to_string(),
                    "hw.cpu.ncore" => cpu = v.to_string(),
                    "hw.lcd.width" => w = v.to_string(),
                    "hw.lcd.height" => h = v.to_string(),
                    "image.sysdir.1" => sysdir = v.to_string(),
                    _ => {}
                }
            }
        }
    }
    format!(
        "v1|ram={ram}|cpu={cpu}|lcd={w}x{h}|gpu={}|ws={}|img={sysdir}",
        gpu_arg.unwrap_or("auto"),
        if writable_system { 1 } else { 0 }
    )
}

/// Check whether a valid, fingerprint-matched Quick Boot `default_boot` snapshot is ready to load.
pub fn has_valid_quickboot_snapshot(avd_dir: &Path, expected_fp: &str) -> bool {
    let snap_dir = avd_dir.join("snapshots").join("default_boot");
    let pb = snap_dir.join("snapshot.pb");
    let ram = snap_dir.join("ram.bin");
    let fp_file = snap_dir.join(QUICKBOOT_FP_FILE);
    let pb_ok = fs::metadata(&pb).is_ok_and(|m| m.is_file() && m.len() > 0);
    let ram_ok = fs::metadata(&ram).is_ok_and(|m| m.is_file() && m.len() > 0);
    if !pb_ok || !ram_ok {
        return false;
    }
    fs::read_to_string(&fp_file).is_ok_and(|saved| saved.trim() == expected_fp)
}

/// Remove any stale or broken `snapshots/default_boot` directory cleanly.
pub fn invalidate_quickboot_snapshot(avd_dir: &Path) {
    let snap_dir = avd_dir.join("snapshots").join("default_boot");
    if snap_dir.is_dir() && !snap_dir.is_symlink() {
        let _ = library::remove_dir_retry(&snap_dir);
    }
}

/// Seed a clean Quick Boot `default_boot` snapshot ONCE on a normal graceful stop so all future
/// starts boot in 2–5s while subsequent stops stay ~1s (`-no-snapshot-save`).
/// If saving fails or disk space is low, cleans any partial snapshot so future boots never warn.
#[cfg_attr(test, allow(dead_code))]
pub fn save_quickboot_snapshot(sdk: &Path, d: &Device, avd_dir: &Path, fp: &str) -> bool {
    if d.port == 0 || fp.is_empty() || has_valid_quickboot_snapshot(avd_dir, fp) {
        return false;
    }
    if fs2::available_space(avd_dir).is_ok_and(|free| free < QUICKBOOT_MIN_FREE_BYTES) {
        return false;
    }
    let serial = format!("emulator-{}", d.port);
    let saved = adb_with_timeout(
        sdk,
        &[
            "-s",
            &serial,
            "emu",
            "avd",
            "snapshot",
            "save",
            "default_boot",
        ],
        Duration::from_secs(18),
    );
    let snap_dir = avd_dir.join("snapshots").join("default_boot");
    let pb_ok =
        fs::metadata(snap_dir.join("snapshot.pb")).is_ok_and(|m| m.is_file() && m.len() > 0);
    let ram_ok = fs::metadata(snap_dir.join("ram.bin")).is_ok_and(|m| m.is_file() && m.len() > 0);
    if saved.is_ok() && pb_ok && ram_ok {
        let _ = fs::write(snap_dir.join(QUICKBOOT_FP_FILE), fp);
        true
    } else {
        invalidate_quickboot_snapshot(avd_dir);
        false
    }
}

/// Ensure `emulator-user.ini` never retains a negative `window.x` / `window.y` coordinate
/// (a known Windows multi-DPI Qt Emulator bug that spawns frameless emulator windows off the top edge).
fn sanitize_qt_window_pos(avd_dir: &Path) {
    let user_ini = avd_dir.join("emulator-user.ini");
    let Ok(raw) = fs::read_to_string(&user_ini) else {
        return;
    };
    let mut dirty = false;
    let mut out = String::with_capacity(raw.len() + 32);
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if key == "window.x" || key == "window.y" {
                if let Ok(n) = v.trim().parse::<i32>() {
                    if n < 0 {
                        let safe = if key == "window.x" { 120 } else { 80 };
                        out.push_str(&format!("{key} = {safe}\n"));
                        dirty = true;
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if dirty {
        let _ = fs::write(&user_ini, out);
    }
}

impl EmulatorStore {
    pub fn spawn(&self, sdk: &Path, d: &Device, avd_dir: &Path, opts: SpawnOptions) -> Res<()> {
        let mut children = self.processes.lock().map_err(error)?;
        if let Some(tracked) = children.get_mut(&d.id) {
            if tracked.child.try_wait().map_err(error)?.is_none() {
                return Err("Already started".into());
            }
            children.remove(&d.id);
        }
        sanitize_qt_window_pos(avd_dir);
        let emu_path = sdk::get_emulator_path(sdk);
        let mut cmd = sdk::new_command(&emu_path);
        apply_sdk_env(&mut cmd, sdk);
        if let Some(emu_dir) = emu_path.parent() {
            if emu_dir.is_dir() {
                cmd.current_dir(emu_dir);
            }
        }
        // On headless Linux servers with no GUI display server, downgrade `-qt-hide-window`
        // to `-no-window` so Qt does not fail opening X11/Wayland.
        #[cfg(target_os = "linux")]
        let use_qt_hide = opts.hide_qt_window
            && !opts.headless
            && (std::env::var_os("DISPLAY").is_some()
                || std::env::var_os("WAYLAND_DISPLAY").is_some());
        #[cfg(not(target_os = "linux"))]
        let use_qt_hide = opts.hide_qt_window && !opts.headless;

        let grpc_port = choose_grpc_port(d.port);
        let use_writable = opts.writable_system && !is_playstore_avd(avd_dir);
        let gpu_arg = resolve_gpu_arg(avd_dir, use_qt_hide);
        let quickboot_fp = quickboot_fingerprint(avd_dir, gpu_arg.as_deref(), use_writable);
        let can_quickboot = !opts.cold_boot && has_valid_quickboot_snapshot(avd_dir, &quickboot_fp);
        if !can_quickboot && !opts.cold_boot {
            // Clean stale/incompatible `default_boot` snapshots so QEMU skips straight to a clean
            // boot without wasting seconds or logging `WARNING | Failed to load snapshot 'default_boot'`.
            invalidate_quickboot_snapshot(avd_dir);
        }

        cmd.args([
            "-avd",
            &d.avd_name,
            "-port",
            &d.port.to_string(),
            "-grpc",
            &grpc_port.to_string(),
            "-grpc-use-token",
            "-netdelay",
            "none",
            "-netspeed",
            "full",
            "-no-boot-anim",
            "-no-metrics",
            "-no-snapshot-save",
            "-cache-size",
            "64",
            "-prop",
            "dalvik.vm.dex2oat-threads=2",
            "-prop",
            "dalvik.vm.boot-dex2oat-threads=2",
            "-prop",
            "dalvik.vm.heapgrowthlimit=192m",
        ]);
        if use_writable {
            cmd.arg("-writable-system");
        }
        if let Some(ref gpu) = gpu_arg {
            cmd.args(["-gpu", gpu]);
        }
        if !can_quickboot {
            cmd.arg("-no-snapshot-load");
        }
        if use_qt_hide {
            // Android Studio embedded-emulator mode: keeps Host GPU acceleration active
            // (true 60 FPS via gRPC streamScreenshot) while hiding the stock Qt window.
            cmd.args([
                "-qt-hide-window",
                "-no-audio",
                "-camera-back",
                "none",
                "-camera-front",
                "none",
            ]);
        } else if opts.headless || opts.hide_qt_window {
            cmd.args([
                "-no-window",
                "-no-audio",
                "-camera-back",
                "none",
                "-camera-front",
                "none",
            ]);
        }
        cmd.stdin(Stdio::null());
        let log_path = avd_dir.join(EMULATOR_LOG_FILE);
        match fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
        {
            Ok(out_file) => {
                if let Ok(err_file) = out_file.try_clone() {
                    cmd.stdout(Stdio::from(out_file))
                        .stderr(Stdio::from(err_file));
                } else {
                    cmd.stdout(Stdio::from(out_file)).stderr(Stdio::null());
                }
            }
            Err(_) => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        #[cfg(windows)]
        suppress_windows_crash_dialogs();
        let child = cmd.spawn().map_err(error)?;
        #[cfg(windows)]
        assign_to_kill_on_close_job(&child);
        let pid = child.id();
        children.insert(
            d.id.clone(),
            TrackedChild {
                child,
                pid,
                port: d.port,
                quickboot_fp,
            },
        );
        Ok(())
    }

    /// Briefly check if a just-spawned emulator exited immediately with an error.
    /// Exits early as soon as the emulator binds its console port (`port_in_use(port)`),
    /// saving ~500–700 ms on every healthy launch while still catching instant crashes.
    pub fn check_immediate_crash(&self, id: &str, port: u16, avd_dir: &Path) -> Option<String> {
        for step in 0..4 {
            std::thread::sleep(Duration::from_millis(100));
            let exited = {
                let Ok(mut children) = self.processes.lock() else {
                    return None;
                };
                let tracked = children.get_mut(id)?;
                match tracked.child.try_wait() {
                    Ok(Some(status)) => {
                        children.remove(id);
                        Some(status)
                    }
                    _ => None,
                }
            };
            if let Some(status) = exited {
                if !status.success() && free(port) {
                    let detail = extract_emulator_error(avd_dir)
                        .unwrap_or_else(|| format!("Emulator exited immediately ({status})"));
                    return Some(detail);
                }
                return None;
            }
            // Once QEMU binds its console port, hypervisor & GPU init succeeded — no need to sleep longer.
            if step >= 1 && port_in_use(port) {
                return None;
            }
        }
        None
    }

    /// Stop an emulator reliably across Windows, macOS, and Linux (5s graceful flush window).
    pub fn stop(&self, sdk: &Path, d: &Device, avd_dir: &Path, force: bool) -> Res<()> {
        self.stop_with_timeout(Some(sdk), d, avd_dir, force, 5)
    }

    /// Stop an emulator with a configurable graceful `adb emu kill` timeout (in seconds).
    /// When `sdk` is `None`, skips ADB and performs direct process-tree + orphan cleanup.
    pub fn stop_with_timeout(
        &self,
        sdk: Option<&Path>,
        d: &Device,
        avd_dir: &Path,
        force: bool,
        graceful_secs: u64,
    ) -> Res<()> {
        let mut tracked_pid = None;
        let mut already_exited = true;

        {
            let mut children = self.processes.lock().map_err(error)?;
            if let Some(tracked) = children.get_mut(&d.id) {
                tracked_pid = Some(tracked.pid);
                if tracked.child.try_wait().map_err(error)?.is_none() {
                    already_exited = false;
                }
            }
        }

        // Case 0: Already stopped/dead (e.g., stuck in `offline` or `unresponsive` after crash).
        if (d.port == 0 || free(d.port)) && already_exited {
            if let Ok(mut children) = self.processes.lock() {
                children.remove(&d.id);
            }
            library::clean_stale_locks(avd_dir);
            return Ok(());
        }

        // Case 1: Graceful shutdown via ADB console (preserves snapshots & clean qcow2 flush).
        if !force && graceful_secs > 0 && d.port > 0 {
            if let Some(sdk) = sdk {
                let is_owned = owned(sdk, d);
                if is_owned || tracked_pid.is_some() {
                    let _ = command(sdk, d.port, &["emu", "kill"]);
                    let ticks = (graceful_secs * 5).max(1);
                    for _ in 0..ticks {
                        let child_done = {
                            let mut children = self.processes.lock().map_err(error)?;
                            match children.get_mut(&d.id) {
                                Some(tracked) => tracked.child.try_wait().map_err(error)?.is_some(),
                                None => true,
                            }
                        };
                        if child_done && free(d.port) {
                            if let Ok(mut children) = self.processes.lock() {
                                children.remove(&d.id);
                            }
                            // Brief pause so Windows releases file handles before lock cleanup.
                            std::thread::sleep(Duration::from_millis(150));
                            library::clean_stale_locks(avd_dir);
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }

        // Case 2: Forceful termination (unresponsive AVD, orphaned qemu-system on Windows, or force=true).
        if let Some(pid) = tracked_pid {
            kill_process_tree(pid);
        }
        {
            let mut children = self.processes.lock().map_err(error)?;
            if let Some(tracked) = children.get_mut(&d.id) {
                let _ = tracked.child.kill();
                let _ = tracked.child.wait_timeout(Duration::from_secs(3));
            }
        }
        // Also kill any orphaned qemu-system child belonging to this exact AVD name.
        if d.port == 0 || !free(d.port) {
            kill_orphaned_avd_processes(&d.avd_name, avd_dir);
        }

        for _ in 0..40 {
            if d.port == 0 || free(d.port) {
                if let Ok(mut children) = self.processes.lock() {
                    children.remove(&d.id);
                }
                std::thread::sleep(Duration::from_millis(150));
                library::clean_stale_locks(avd_dir);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        Err(format!(
            "Emulator port {} is still active after force stop. Close qemu-system manually and retry.",
            d.port
        ))
    }
}

/// Prevent Windows from displaying blocking modal crash / "Fail Fast Exception" popups
/// for child `qemu-system-*-headless.exe` processes during teardown (inherited by child).
#[cfg(windows)]
fn suppress_windows_crash_dialogs() {
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetErrorMode(mode: u32) -> u32;
    }

    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    });
}

/// On Windows, bind every spawned emulator process (and its `qemu-system-*` child tree) to a
/// process-wide Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Even if Soalth
/// is killed via Task Manager or crashes unexpectedly, the Windows kernel automatically terminates
/// all child emulators so invisible headless QEMU processes never stay stuck in memory.
#[cfg(windows)]
fn assign_to_kill_on_close_job(child: &Child) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
    }

    static JOB: OnceLock<usize> = OnceLock::new();
    let job_handle = *JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() {
            return 0;
        }
        let mut info = JobObjectExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
        );
        if ok == 0 {
            0
        } else {
            job as usize
        }
    });
    if job_handle != 0 {
        unsafe {
            let _ = AssignProcessToJobObject(job_handle as *mut c_void, child.as_raw_handle());
        }
    }
}

/// Ask Windows to release cold/untouched working-set pages of the current process back to
/// Standby RAM (still cached in memory with <1 us soft-fault return if needed, zero swap I/O).
#[cfg(windows)]
pub fn trim_self_working_set() {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetProcessWorkingSetSizeEx(
            h_process: *mut c_void,
            dw_minimum_working_set_size: usize,
            dw_maximum_working_set_size: usize,
            flags: u32,
        ) -> i32;
    }

    unsafe {
        let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
    }
}

#[cfg(not(windows))]
pub fn trim_self_working_set() {}

/// Trim cold post-boot working-set pages of tracked emulator (`emulator.exe` + `qemu-system-*`)
/// processes on Windows, cutting Task Manager RAM footprint by hundreds of MB–1.5 GB once booted.
#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
fn trim_process_tree_working_set(root_pids: &[u32]) {
    use std::collections::HashSet;
    use std::ffi::c_void;

    if root_pids.is_empty() {
        return;
    }

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; MAX_PATH],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn SetProcessWorkingSetSizeEx(
            h_process: *mut c_void,
            dw_minimum_working_set_size: usize,
            dw_maximum_working_set_size: usize,
            flags: u32,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let mut targets: HashSet<u32> = root_pids.iter().copied().filter(|&p| p != 0).collect();
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if !snap.is_null() && snap != (-1isize as *mut c_void) {
            let mut entry: ProcessEntry32W = std::mem::zeroed();
            entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    pairs.push((entry.th32_process_id, entry.th32_parent_process_id));
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
    }

    // Expand to child & grandchild `qemu-system-*` processes spawned by `emulator.exe`.
    for _ in 0..3 {
        let mut added = false;
        for &(pid, ppid) in &pairs {
            if targets.contains(&ppid) && targets.insert(pid) {
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    for pid in targets {
        unsafe {
            let h = OpenProcess(
                PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if !h.is_null() {
                let _ = SetProcessWorkingSetSizeEx(h, usize::MAX, usize::MAX, 0);
                let _ = CloseHandle(h);
            }
        }
    }
}

#[cfg(not(windows))]
#[cfg_attr(test, allow(dead_code))]
fn trim_process_tree_working_set(_root_pids: &[u32]) {}

impl EmulatorStore {
    /// Trim Windows working-set pages for a specific tracked emulator (or all tracked emulators if `id` is `None`).
    #[cfg_attr(test, allow(dead_code))]
    pub fn trim_working_sets(&self, id: Option<&str>) {
        let pids: Vec<u32> = self
            .processes
            .lock()
            .ok()
            .map(|m| match id {
                Some(target) => m.get(target).map(|t| vec![t.pid]).unwrap_or_default(),
                None => m.values().map(|t| t.pid).collect(),
            })
            .unwrap_or_default();
        if !pids.is_empty() {
            trim_process_tree_working_set(&pids);
        }
        trim_self_working_set();
    }
}
