use crate::device::Device;
use crate::sdk;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};

/// Windows reserved filenames that cannot be used as directory names.
const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

static DEVICE_DEF_CACHE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
pub struct HardwareOptions {
    pub ram_mb: Option<u32>,
    pub cpu_cores: Option<u8>,
    pub disk_gb: Option<u16>,
    pub gpu_mode: Option<String>,
}

/// Sanitize a user-provided name into a safe device ID.
/// Keeps only alphanumeric and `-`. Everything else becomes `_`.
/// Rejects Windows reserved filenames (CON, NUL, COM1, etc.) by prefixing `dev_`.
pub fn sanitize_id(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Collapse consecutive underscores and trim leading/trailing ones
    let mut result = String::new();
    let mut prev_under = false;
    for c in s.chars() {
        if c == '_' {
            if !prev_under {
                result.push(c);
            }
            prev_under = true;
        } else {
            result.push(c);
            prev_under = false;
        }
    }
    let trimmed = result.trim_matches('_').to_string();

    // Prefix Windows reserved names to avoid filesystem errors on Windows
    if WINDOWS_RESERVED.contains(&trimmed.as_str()) {
        format!("dev_{}", trimmed)
    } else {
        trimmed
    }
}

/// Write the `~/.android/avd/<avd_name>.ini` pointer file that avdmanager expects
/// so the emulator can find the AVD by name. Required after a directory-level clone.
pub fn register_avd_at_path(avd_name: &str, avd_dir: &Path) -> Result<(), String> {
    let path = crate::library::pointer(avd_name)?;
    fs::create_dir_all(path.parent().unwrap()).map_err(crate::device::error)?;
    let target_line = fs::read_to_string(avd_dir.join("config.ini"))
        .ok()
        .and_then(|c| {
            crate::library::api_id_from_ini(&c)
                .or_else(|| crate::library::api_from_ini(&c).ok().map(|a| a.to_string()))
        })
        .map(|api| format!("target=android-{api}\n"))
        .unwrap_or_default();
    let content = format!(
        "avd.ini.encoding=UTF-8\npath={}\n{target_line}",
        avd_dir.display()
    );
    fs::File::create_new(path)
        .and_then(|mut f| f.write_all(content.as_bytes()))
        .map_err(crate::device::error)
}

/// Hardcoded fallback device IDs to try when creating an AVD.
/// We override resolution/DPI/RAM/GPU via config.ini afterward, so any modern device works.
const FALLBACK_DEVICE_IDS: &[&str] = &[
    "pixel_6_pro",
    "pixel_6",
    "pixel_5",
    "pixel_4",
    "pixel",
    "Nexus_5X",
    "Nexus_5",
];

/// Pick a usable device ID from avdmanager, cached per SDK path so creating devices
/// does not pay JVM startup cost twice.
fn pick_device_id(sdk_path: &Path) -> String {
    let cache = DEVICE_DEF_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(sdk_path) {
            return cached.clone();
        }
    }
    let picked = if let Ok(defs) = list_device_definitions(sdk_path) {
        FALLBACK_DEVICE_IDS
            .iter()
            .find(|&&candidate| defs.iter().any(|d| d == candidate))
            .map(|&s| s.to_string())
            .or_else(|| defs.into_iter().next())
            .unwrap_or_else(|| "pixel_6_pro".to_string())
    } else {
        "pixel_6_pro".to_string()
    };
    if let Ok(mut guard) = cache.lock() {
        guard.insert(sdk_path.to_path_buf(), picked.clone());
    }
    picked
}

/// Recommended lean hardware defaults inspired by low-footprint runtimes:
/// keeps host RAM ~1.8–2.6 GB instead of ~5 GB while staying smooth on Android 11–18.
pub fn recommended_ram_mb(api_level: u8, _width: Option<u16>) -> u32 {
    if api_level >= 36 {
        2560
    } else if api_level >= 33 {
        2048
    } else {
        1536
    }
}

/// 2 vCPUs keeps Android thread pools lean (fewer idle worker threads & less RAM) while staying snappy.
pub fn recommended_cpu_cores() -> u8 {
    2
}

/// Read `SystemImage.TagDisplay` from a system image's `source.properties` if present.
fn read_tag_display(source_props: &Path, tag: &str) -> String {
    if let Ok(content) = fs::read_to_string(source_props) {
        for line in content.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "SystemImage.TagDisplay" && !v.trim().is_empty() {
                    return v.trim().to_string();
                }
            }
        }
    }
    match tag {
        "google_apis" => "Google APIs".into(),
        "google_apis_ps16k" => "Google APIs (16 KB Page Size)".into(),
        "google_apis_playstore" => "Google Play".into(),
        "google_apis_playstore_ps16k" => "Google Play (16 KB Page Size)".into(),
        "default" => "Default Android System Image".into(),
        "google_atd" => "Google APIs ATD".into(),
        "aosp_atd" => "AOSP ATD".into(),
        other => other.into(),
    }
}

/// Resolve the exact SDK `android-<api_id>` folder name for a requested `(api_level, api_id)`.
/// If `api_id` is omitted, prefers `android-{api_level}` if installed, otherwise picks the highest
/// installed minor version matching `api_level` (e.g. `37.2` or `37.0` when `api_level == 37`).
fn resolve_installed_api_id(
    sdk_path: &Path,
    api_level: u8,
    api_id: Option<&str>,
    tag: &str,
    abi: &str,
) -> String {
    if let Some(explicit) = api_id.map(str::trim).filter(|s| !s.is_empty()) {
        return explicit.to_string();
    }
    let exact = api_level.to_string();
    if sdk_path
        .join("system-images")
        .join(format!("android-{exact}"))
        .join(tag)
        .join(abi)
        .join("source.properties")
        .is_file()
    {
        return exact;
    }
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(sdk_path.join("system-images")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some((major, id)) = crate::downloader::parse_api_segment(&name) {
                if major == api_level
                    && entry
                        .path()
                        .join(tag)
                        .join(abi)
                        .join("source.properties")
                        .is_file()
                {
                    candidates.push(id);
                }
            }
        }
    }
    candidates.sort_by(|a, b| {
        crate::downloader::api_id_sort_key(b).cmp(&crate::downloader::api_id_sort_key(a))
    });
    candidates.into_iter().next().unwrap_or(exact)
}

/// True when a matching system image is installed locally (fast pure-Rust filesystem check).
pub fn system_image_available(
    sdk_path: &Path,
    api_level: u8,
    api_id: Option<&str>,
    tag: &str,
    abi: &str,
) -> bool {
    let resolved = resolve_installed_api_id(sdk_path, api_level, api_id, tag, abi);
    sdk_path
        .join("system-images")
        .join(format!("android-{resolved}"))
        .join(tag)
        .join(abi)
        .join("source.properties")
        .is_file()
}

/// Fast pure-Rust AVD creation (<20ms, zero JVM startup) when the system image is already
/// installed locally. Produces a complete Android Emulator `config.ini` and `~/.android/avd/*.ini`.
#[allow(clippy::too_many_arguments)]
fn create_avd_native(
    sdk_path: &Path,
    avd_name: &str,
    avd_path: &Path,
    api_id: &str,
    abi: &str,
    tag: &str,
    width: u16,
    height: u16,
    dpi: u16,
    ram_mb: u32,
    cpu_cores: u8,
    disk_gb: u16,
    gpu_mode: &str,
    gpu_enabled: &str,
    hardware_keyboard: bool,
    hw_device_name: Option<&str>,
    hw_device_manufacturer: Option<&str>,
) -> Result<(), String> {
    let sys_img_rel = format!("system-images/android-{api_id}/{tag}/{abi}/");
    let sys_img_dir = sdk_path
        .join("system-images")
        .join(format!("android-{api_id}"))
        .join(tag)
        .join(abi);
    let source_props = sys_img_dir.join("source.properties");
    if !source_props.is_file() {
        return Err("System image not found locally".into());
    }
    if avd_path.exists() {
        return Err(format!("AVD folder already exists: {}", avd_path.display()));
    }

    let pointer_path = crate::library::pointer(avd_name)?;
    if pointer_path.exists() {
        return Err(format!(
            "AVD pointer already exists: {}",
            pointer_path.display()
        ));
    }

    let cpu_arch = match abi {
        "arm64-v8a" => "arm64",
        "armeabi-v7a" => "arm",
        "x86" => "x86",
        _ => "x86_64",
    };
    let tag_display = read_tag_display(&source_props, tag);
    let play_store = if tag == "google_apis_playstore" || tag == "google_apis_playstore_ps16k" {
        "true"
    } else {
        "false"
    };
    let kb = if hardware_keyboard { "yes" } else { "no" };
    let vm_heap = if ram_mb <= 2560 { 256 } else { 384 };
    let hw_device_name = hw_device_name.unwrap_or("pixel_6_pro");
    let hw_device_manufacturer = hw_device_manufacturer.unwrap_or("Google");

    fs::create_dir_all(avd_path).map_err(crate::device::error)?;

    // Copy legacy userdata.img only if bundled by older system images (API <= 29).
    let src_userdata = sys_img_dir.join("userdata.img");
    if src_userdata.is_file() {
        if let Err(e) = fs::copy(&src_userdata, avd_path.join("userdata.img")) {
            let _ = fs::remove_dir_all(avd_path);
            return Err(crate::device::error(e));
        }
    }

    let config_ini = format!(
        "AvdId={avd_name}\n\
         PlayStore.enabled={play_store}\n\
         abi.type={abi}\n\
         avd.ini.displayname={avd_name}\n\
         avd.ini.encoding=UTF-8\n\
         disk.cachePartition.size=64MB\n\
         disk.dataPartition.size={disk_gb}G\n\
         fastboot.chosenSnapshotFile=\n\
         fastboot.forceChosenSnapshotBoot=no\n\
         fastboot.forceColdBoot=no\n\
         fastboot.forceFastBoot=yes\n\
         hw.accelerometer=yes\n\
         hw.arc=false\n\
         hw.audioInput=no\n\
         hw.battery=yes\n\
         hw.camera.back=none\n\
         hw.camera.front=none\n\
         hw.cpu.arch={cpu_arch}\n\
         hw.cpu.ncore={cpu_cores}\n\
         hw.dPad=no\n\
         hw.device.manufacturer={hw_device_manufacturer}\n\
         hw.device.name={hw_device_name}\n\
         hw.gps=yes\n\
         hw.gpu.enabled={gpu_enabled}\n\
         hw.gpu.mode={gpu_mode}\n\
         hw.initialOrientation=Portrait\n\
         hw.keyboard={kb}\n\
         hw.lcd.density={dpi}\n\
         hw.lcd.height={height}\n\
         hw.lcd.width={width}\n\
         hw.mainKeys=no\n\
         hw.ramSize={ram_mb}M\n\
         hw.sdCard=no\n\
         hw.sensors.orientation=no\n\
         hw.sensors.proximity=no\n\
         hw.trackBall=no\n\
         image.sysdir.1={sys_img_rel}\n\
         runtime.network.latency=none\n\
         runtime.network.speed=full\n\
         showDeviceFrame=no\n\
         skin.dynamic=yes\n\
         tag.display={tag_display}\n\
         tag.id={tag}\n\
         vm.heapSize={vm_heap}\n"
    );

    if let Err(e) = fs::write(avd_path.join("config.ini"), config_ini) {
        let _ = fs::remove_dir_all(avd_path);
        return Err(crate::device::error(e));
    }

    fs::create_dir_all(pointer_path.parent().unwrap()).map_err(crate::device::error)?;
    let pointer_content = format!(
        "avd.ini.encoding=UTF-8\npath={}\ntarget=android-{api_id}\n",
        avd_path.display()
    );
    if let Err(e) = fs::File::create_new(&pointer_path)
        .and_then(|mut f| f.write_all(pointer_content.as_bytes()))
    {
        let _ = fs::remove_dir_all(avd_path);
        return Err(crate::device::error(e));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn create_avd(
    sdk_path: &Path,
    device_id: &str,
    display_name: &str,
    api_level: u8,
    api_id: Option<&str>,
    abi: &str,
    tag: &str,
    fingerprint_profile: Option<String>,
    profile_resolution_w: Option<u16>,
    profile_resolution_h: Option<u16>,
    profile_dpi: Option<u16>,
    hardware_keyboard: bool,
    hw_opts: &HardwareOptions,
    hw_device_name: Option<&str>,
    hw_device_manufacturer: Option<&str>,
    devices_dir: &Path,
) -> Result<Device, String> {
    let avd_name = format!("soalth_{}", device_id);
    let avd_path = devices_dir.join(device_id);
    let resolved_api_id = resolve_installed_api_id(sdk_path, api_level, api_id, tag, abi);

    // Apply optimal hardware configuration so Android 13–18 QHD+ AVDs never boot
    // with 1536M RAM or GPU disabled, while keeping CPU/RAM capped safely for host health.
    let ram_mb = hw_opts
        .ram_mb
        .unwrap_or_else(|| recommended_ram_mb(api_level, profile_resolution_w))
        .clamp(1024, 65536);
    let cpu_cores = hw_opts
        .cpu_cores
        .unwrap_or_else(recommended_cpu_cores)
        .clamp(1, 32);
    let disk_gb = hw_opts.disk_gb.unwrap_or(6).clamp(1, 512);
    let gpu_mode = hw_opts
        .gpu_mode
        .as_deref()
        .filter(|m| {
            matches!(
                *m,
                "auto" | "host" | "software" | "swiftshader" | "swiftshader_indirect" | "off"
            )
        })
        .unwrap_or("auto");
    let gpu_enabled = if gpu_mode == "off" { "no" } else { "yes" };

    let lcd_w = profile_resolution_w.unwrap_or(1080);
    let lcd_h = profile_resolution_h.unwrap_or(2400);
    let lcd_dpi = profile_dpi.unwrap_or(420);

    // Fast path: create AVD directly in Rust (<20ms, zero JVM overhead) when the image is installed.
    if create_avd_native(
        sdk_path,
        &avd_name,
        &avd_path,
        &resolved_api_id,
        abi,
        tag,
        lcd_w,
        lcd_h,
        lcd_dpi,
        ram_mb,
        cpu_cores,
        disk_gb,
        gpu_mode,
        gpu_enabled,
        hardware_keyboard,
        hw_device_name,
        hw_device_manufacturer,
    )
    .is_ok()
    {
        return Ok(Device {
            id: device_id.to_string(),
            display_name: display_name.to_string(),
            avd_name,
            profile: Some(hw_device_name.unwrap_or("pixel_6_pro").to_string()),
            fingerprint_profile,
            api_level,
            status: "stopped".to_string(),
            port: 0,
            root_enabled: false,
            adb_enabled: true,
            writable_system: false,
            identity: Default::default(),
            created_at: chrono::Utc::now().to_rfc3339(),
        });
    }

    let avdmanager = sdk::get_avdmanager_path(sdk_path);
    let package = format!("system-images;android-{};{};{}", resolved_api_id, tag, abi);
    let device_def = pick_device_id(sdk_path);

    let avd_path_str = avd_path
        .to_str()
        .ok_or("AVD path contains invalid UTF-8")?
        .to_string();

    let mut cmd = sdk::sdk_command(&avdmanager);
    crate::emulator::apply_sdk_env(&mut cmd, sdk_path);
    let mut child = cmd
        .args([
            "create",
            "avd",
            "--name",
            &avd_name,
            "--package",
            &package,
            "--device",
            &device_def,
            "--path",
            &avd_path_str,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("avdmanager error: {}", e))?;

    // Answer "no" automatically if avdmanager prompts for a custom hardware profile.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"no\n");
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("avdmanager error: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        return Err(detail);
    }

    let mut updates: Vec<(&str, String)> = vec![
        ("hw.ramSize", format!("{ram_mb}M")),
        ("hw.cpu.ncore", cpu_cores.to_string()),
        ("hw.gpu.enabled", gpu_enabled.to_string()),
        ("hw.gpu.mode", gpu_mode.to_string()),
        ("vm.heapSize", "512".to_string()),
        ("disk.dataPartition.size", format!("{disk_gb}G")),
        ("fastboot.forceColdBoot", "no".to_string()),
        ("fastboot.forceFastBoot", "yes".to_string()),
        (
            "hw.keyboard",
            if hardware_keyboard { "yes" } else { "no" }.to_string(),
        ),
    ];

    if let (Some(w), Some(h), Some(d)) = (profile_resolution_w, profile_resolution_h, profile_dpi) {
        updates.push(("hw.lcd.width", w.to_string()));
        updates.push(("hw.lcd.height", h.to_string()));
        updates.push(("hw.lcd.density", d.to_string()));
    }

    update_config_ini(&avd_path, &updates)?;

    Ok(Device {
        id: device_id.to_string(),
        display_name: display_name.to_string(),
        avd_name,
        profile: Some(hw_device_name.unwrap_or(&device_def).to_string()),
        fingerprint_profile,
        api_level,
        status: "stopped".to_string(),
        port: 0,
        root_enabled: false,
        adb_enabled: true,
        writable_system: false,
        identity: Default::default(),
        created_at: chrono::Utc::now().to_rfc3339(),
    })
}

/// Atomically update or append keys in an AVD's `config.ini` while preserving existing entries.
pub fn update_config_ini(avd_path: &Path, updates: &[(&str, String)]) -> Result<(), String> {
    let config_path = avd_path.join("config.ini");
    let content = fs::read_to_string(&config_path)
        .map_err(|e| format!("Failed to read config.ini: {}", e))?;

    let mut lines: Vec<String> = content.lines().map(String::from).collect();
    for (key, value) in updates {
        let mut replaced = false;
        for line in &mut lines {
            if line.split_once('=').is_some_and(|(k, _)| k.trim() == *key) {
                *line = format!("{key}={value}");
                replaced = true;
            }
        }
        if !replaced {
            lines.push(format!("{key}={value}"));
        }
    }

    let eol = if cfg!(target_os = "windows") {
        "\r\n"
    } else {
        "\n"
    };
    let mut joined = lines.join(eol);
    joined.push_str(eol);
    crate::device::atomic(&config_path, joined.as_bytes())
}

/// Apply recommended performance settings to an existing AVD's `config.ini`.
pub fn optimize_config_ini(avd_path: &Path, api_level: u8) -> Result<String, String> {
    let config_path = avd_path.join("config.ini");
    let content = fs::read_to_string(&config_path)
        .map_err(|e| format!("Failed to read config.ini: {}", e))?;
    let mut width = None;
    let mut cur_ram = 0u32;
    let mut cur_cpu = 0u8;
    for line in content.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k == "hw.lcd.width" {
                width = v.parse::<u16>().ok();
            } else if k == "hw.ramSize" {
                let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
                cur_ram = digits.parse::<u32>().unwrap_or(0);
            } else if k == "hw.cpu.ncore" {
                cur_cpu = v.parse::<u8>().unwrap_or(0);
            }
        }
    }
    let lean_ram = recommended_ram_mb(api_level, width);
    let target_ram = if cur_ram == 0 || cur_ram < lean_ram || cur_ram > 3072 {
        lean_ram
    } else {
        cur_ram
    };
    let target_cpu = if cur_cpu == 0 || cur_cpu > 4 {
        recommended_cpu_cores()
    } else {
        cur_cpu.min(recommended_cpu_cores())
    };
    let vm_heap = if target_ram <= 2560 { "256" } else { "384" };
    update_config_ini(
        avd_path,
        &[
            ("hw.ramSize", format!("{target_ram}M")),
            ("hw.cpu.ncore", target_cpu.to_string()),
            ("hw.gpu.enabled", "yes".to_string()),
            ("hw.gpu.mode", "auto".to_string()),
            ("hw.camera.back", "none".to_string()),
            ("hw.camera.front", "none".to_string()),
            ("hw.audioInput", "no".to_string()),
            ("hw.sdCard", "no".to_string()),
            ("hw.sensors.orientation", "no".to_string()),
            ("hw.sensors.proximity", "no".to_string()),
            ("disk.cachePartition.size", "64MB".to_string()),
            ("vm.heapSize", vm_heap.to_string()),
            ("fastboot.forceColdBoot", "no".to_string()),
            ("fastboot.forceFastBoot", "yes".to_string()),
        ],
    )?;

    // Reclaim bloated QuickBoot RAM dump (`snapshots/default_boot`, often 3–4 GB) while preserving manual snapshots.
    let mut reclaimed_bytes = 0u64;
    let default_snap = avd_path.join("snapshots").join("default_boot");
    if default_snap.is_dir() && !default_snap.is_symlink() {
        reclaimed_bytes =
            reclaimed_bytes.saturating_add(crate::library::size(&default_snap).unwrap_or(0));
        let _ = crate::library::remove_dir_retry(&default_snap);
    }
    let sdcard_img = avd_path.join("sdcard.img");
    if sdcard_img.is_file() {
        reclaimed_bytes =
            reclaimed_bytes.saturating_add(fs::metadata(&sdcard_img).map(|m| m.len()).unwrap_or(0));
        let _ = fs::remove_file(&sdcard_img);
    }
    let reclaimed_note = if reclaimed_bytes >= 1024 * 1024 {
        format!(
            ", freed {:.1} MB disk",
            reclaimed_bytes as f64 / (1024.0 * 1024.0)
        )
    } else {
        String::new()
    };

    Ok(format!(
        "Optimized: {target_ram} MB RAM, {target_cpu} CPU cores, GPU auto, VirtualScene/audio off{reclaimed_note}"
    ))
}

pub fn list_device_definitions(sdk_path: &Path) -> Result<Vec<String>, String> {
    let avdmanager = sdk::get_avdmanager_path(sdk_path);
    let mut cmd = sdk::sdk_command(&avdmanager);
    crate::emulator::apply_sdk_env(&mut cmd, sdk_path);
    let output = cmd
        .args(["list", "device", "-c"])
        .output()
        .map_err(|e| format!("avdmanager error: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}
