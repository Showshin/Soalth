use crate::{
    avd_manager,
    device::{atomic, error, valid, Device, DeviceStore, Res},
};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use fs2::FileExt;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
pub static CANCEL: AtomicU64 = AtomicU64::new(0);
pub static PROGRESS: AtomicU64 = AtomicU64::new(0);
pub static PROGRESS_TOTAL: AtomicU64 = AtomicU64::new(0);
pub fn check(ticket: u64) -> Res<()> {
    if ticket != CANCEL.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    Ok(())
}
pub fn root() -> Res<PathBuf> {
    Ok(if let Some(p) = std::env::var_os("ANDROID_AVD_HOME") {
        PathBuf::from(p)
    } else if let Some(p) = std::env::var_os("ANDROID_USER_HOME") {
        PathBuf::from(p).join("avd")
    } else {
        dirs::home_dir().ok_or("Missing home")?.join(".android/avd")
    })
}
pub fn pointer(name: &str) -> Res<PathBuf> {
    Ok(root()?.join(format!("{name}.ini")))
}
/// Read the `path=` target from an Android AVD `.ini` pointer file.
pub fn pointer_target(pointer_path: &Path) -> Option<PathBuf> {
    let data = fs::read_to_string(pointer_path).ok()?;
    data.lines()
        .find_map(|line| line.strip_prefix("path="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Remove a stale/dangling `soalth_*.ini` pointer file if it is malformed, points to a
/// non-existent directory, or points inside `devices_dir` to a broken folder without `config.ini`.
/// Never deletes pointers to live valid AVDs (including ones owned by another library).
pub fn cleanup_dangling_pointer(pointer_path: &Path, devices_dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(pointer_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let should_remove = match pointer_target(pointer_path) {
        None => true,
        Some(target) => {
            if !target.exists() {
                true
            } else {
                let in_our_library = target.starts_with(devices_dir)
                    || fs::canonicalize(&target)
                        .ok()
                        .zip(fs::canonicalize(devices_dir).ok())
                        .is_some_and(|(t, d)| t.starts_with(d));
                in_our_library && !target.join("config.ini").is_file()
            }
        }
    };
    if should_remove {
        fs::remove_file(pointer_path).is_ok()
    } else {
        false
    }
}

/// Remove an unmanaged, incomplete/corrupt device directory (missing `config.ini`) if it is
/// empty or contains only leftover AVD/emulator artifacts and is not actively locked.
/// Never removes valid AVDs (`config.ini`) or unrelated directories containing non-AVD files.
pub fn cleanup_broken_orphan_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() || dir.join("config.ini").is_file() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".lock") {
            if check_or_clean_lock(&entry.path()).is_err() {
                return false;
            }
            continue;
        }
        let is_avd_artifact = name.ends_with(".tmp")
            || name.ends_with(".ini")
            || name.ends_with(".img")
            || name.ends_with(".qcow2")
            || name.ends_with(".log")
            || name.ends_with(".pid")
            || name == "snapshots"
            || name == "data";
        if !is_avd_artifact {
            return false;
        }
    }
    remove_dir_retry(dir).is_ok()
}

pub fn available(s: &DeviceStore, name: &str) -> Res<String> {
    let id = avd_manager::sanitize_id(name.trim());
    if !valid(&id) {
        return Err("Invalid name".into());
    }
    if s.list()?.iter().any(|d| d.id == id) {
        return Err(format!("Already exists: {id}"));
    }

    let dir = s.devices_dir.join(&id);
    if dir.try_exists().map_err(error)? {
        // Auto-clean empty/corrupt leftover folders (no config.ini) left after external uninstallers.
        cleanup_broken_orphan_dir(&dir);
        if dir.try_exists().map_err(error)? {
            return Err(format!(
                "Already exists: {id} (folder found on disk — restart Soalth or manage it in Storage)"
            ));
        }
    }

    let ptr = pointer(&format!("soalth_{id}"))?;
    if ptr.try_exists().map_err(error)? {
        // Auto-clean dangling `~/.android/avd/soalth_<id>.ini` pointers whose AVD folder was deleted.
        cleanup_dangling_pointer(&ptr, &s.devices_dir);
        if ptr.try_exists().map_err(error)? {
            return Err(format!("Already exists: {id}"));
        }
    }

    Ok(id)
}

/// Check if an OS process with the given PID is still running.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // `/proc/<pid>` is fast and avoids spawning any subprocess on Linux.
        let proc_dir = Path::new("/proc").join(pid.to_string());
        if Path::new("/proc").is_dir() {
            if !proc_dir.exists() {
                return false;
            }
            if let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) {
                if let Some((_, rest)) = stat.rsplit_once(')') {
                    if rest.trim_start().starts_with('Z') {
                        return false;
                    }
                }
            }
            return true;
        }
        crate::sdk::new_command("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        let out = crate::sdk::new_command("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let s = String::from_utf8_lossy(&o.stdout);
                s.contains(&format!("\"{pid}\""))
            }
            _ => false,
        }
    }
}

/// Verify whether a `.lock` file or lock directory is actively held by a live process.
/// On Windows, Android Emulator intentionally leaves 0-byte `multiinstance.lock` files
/// on disk after clean shutdown after releasing the OS file lock. We test the actual OS
/// lock (or PID file inside lock directories) and remove stale unlocked lock artifacts.
fn check_or_clean_lock(path: &Path) -> Res<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(error(e)),
    };
    if meta.is_dir() {
        let pid_file = path.join("pid");
        if let Ok(raw) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid_alive(pid) {
                    return Err(
                        "AVD is currently locked by a running emulator process. Stop it before continuing."
                            .into(),
                    );
                }
            }
        }
        // Check any nested lock files inside the lock directory before removing.
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    if let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&p) {
                        if file.try_lock_exclusive().is_err() {
                            return Err(
                                "AVD is currently locked by a running emulator process. Stop it before continuing."
                                    .into(),
                            );
                        }
                        let _ = file.unlock();
                    } else {
                        return Err(
                            "AVD is currently locked by a running emulator process. Stop it before continuing."
                                .into(),
                        );
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(path);
        return Ok(());
    }

    // Regular `.lock` file (e.g., Windows `multiinstance.lock` or `hardware-qemu.ini.lock`).
    let file = match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            // Sharing violation / access denied while held exclusively by Windows qemu/emulator.
            return Err(
                "AVD is currently locked by a running emulator process. Stop it before continuing."
                    .into(),
            );
        }
    };
    if file.try_lock_exclusive().is_err() {
        return Err(
            "AVD is currently locked by a running emulator process. Stop it before continuing."
                .into(),
        );
    }
    let _ = file.unlock();
    drop(file);
    // Confirmed unlocked (stale lock left behind on Windows after clean exit) — clean it up.
    let _ = fs::remove_file(path);
    Ok(())
}

/// Best-effort cleanup of stale unlocked `.lock` files after an emulator stops.
pub fn clean_stale_locks(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".lock") {
                let _ = check_or_clean_lock(&entry.path());
            }
        }
    }
}

/// Rename with short retries to handle transient Windows antivirus / Explorer file handles.
pub fn rename_retry(src: &Path, dst: &Path) -> Res<()> {
    let mut last_err = None;
    for attempt in 0..6 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(120 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(error(last_err.unwrap()))
}

/// Remove a directory tree with short retries to handle transient Windows antivirus / Explorer handles.
pub fn remove_dir_retry(path: &Path) -> Res<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut last_err = None;
    for attempt in 0..6 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(150 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(error(last_err.unwrap()))
}

pub fn idle(dir: &Path) -> Res<()> {
    if dir.is_symlink() || !dir.join("config.ini").is_file() {
        return Err("Missing or unsafe device folder".into());
    }
    for e in fs::read_dir(dir).map_err(error)? {
        let e = e.map_err(error)?;
        if e.file_name().to_string_lossy().ends_with(".lock") {
            check_or_clean_lock(&e.path())?;
        }
    }
    Ok(())
}
pub fn files(dir: &Path, include_snapshots: bool) -> Res<Vec<PathBuf>> {
    let mut paths = vec![];
    for e in fs::read_dir(dir).map_err(error)? {
        let e = e.map_err(error)?;
        let t = e.file_type().map_err(error)?;
        let name = e.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(".lock") || name_str == crate::emulator::EMULATOR_LOG_FILE {
            continue;
        }
        if !include_snapshots && name == "snapshots" {
            continue;
        }
        if t.is_dir() {
            paths.extend(files(&e.path(), include_snapshots)?)
        } else if t.is_file() {
            paths.push(e.path())
        }
    }
    Ok(paths)
}
pub fn size(dir: &Path) -> Res<u64> {
    files(dir, true)?
        .iter()
        .try_fold(0u64, |n, p| Ok(n + fs::metadata(p).map_err(error)?.len()))
}
pub fn copy(dir: &Path, dst: &Path, ticket: u64) -> Res<()> {
    idle(dir)?;
    if dst
        .canonicalize()
        .map_err(error)?
        .starts_with(dir.canonicalize().map_err(error)?)
    {
        return Err("Nested directory".into());
    }
    let list = files(dir, false)?;
    let total: u64 = list.iter().try_fold(0u64, |n, p| {
        Ok::<u64, String>(n + fs::metadata(p).map_err(error)?.len())
    })?;
    if fs2::available_space(dst).map_err(error)? < total {
        return Err("Insufficient disk space".into());
    }
    PROGRESS.store(0, Ordering::Relaxed);
    PROGRESS_TOTAL.store(total, Ordering::Relaxed);
    let mut buf = vec![0u8; 1024 * 1024];
    for path in list {
        check(ticket)?;
        let to = dst.join(path.strip_prefix(dir).map_err(error)?);
        fs::create_dir_all(to.parent().unwrap()).map_err(error)?;
        let mut src = fs::File::open(&path).map_err(error)?;
        let mut out = fs::File::create(&to).map_err(error)?;
        loop {
            use std::io::{Read, Write};
            check(ticket)?;
            let n = src.read(&mut buf).map_err(error)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(error)?;
            PROGRESS.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
    check(ticket)?;
    idle(dir)
}
pub fn export(s: &DeviceStore, d: &Device, dest: &Path, ticket: u64) -> Res<PathBuf> {
    let dir = s.devices_dir.join(&d.id);
    idle(&dir)?;
    fs::create_dir_all(dest).map_err(error)?;
    if dest
        .canonicalize()
        .map_err(error)?
        .starts_with(dir.canonicalize().map_err(error)?)
    {
        return Err("Choose another destination".into());
    }
    let output = dest.join(format!(
        "{}-{}.tar.gz",
        d.id,
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    let list = files(&dir, true)?;
    let total: u64 = list.iter().try_fold(0u64, |n, p| {
        Ok::<u64, String>(n + fs::metadata(p).map_err(error)?.len())
    })?;
    PROGRESS.store(0, Ordering::Relaxed);
    PROGRESS_TOTAL.store(total, Ordering::Relaxed);
    let mut temp = tempfile::NamedTempFile::new_in(dest).map_err(error)?;
    let mut archive = tar::Builder::new(GzEncoder::new(temp.as_file_mut(), Compression::fast()));
    let manifest = serde_json::to_vec(&(d, s.preferences(&d.id, None)?)).map_err(error)?;
    let mut h = tar::Header::new_gnu();
    h.set_mode(0o600);
    h.set_size(manifest.len() as u64);
    h.set_cksum();
    archive
        .append_data(&mut h, "manifest.json", &manifest[..])
        .map_err(error)?;
    for file in list {
        check(ticket)?;
        archive
            .append_path_with_name(
                &file,
                Path::new("avd").join(file.strip_prefix(&dir).map_err(error)?),
            )
            .map_err(error)?;
        PROGRESS.fetch_add(file.metadata().map_err(error)?.len(), Ordering::Relaxed);
    }
    archive
        .into_inner()
        .map_err(error)?
        .finish()
        .map_err(error)?;
    idle(&dir)?;
    check(ticket)?;
    temp.as_file().sync_all().map_err(error)?;
    temp.persist_noclobber(&output).map_err(error)?;
    Ok(output)
}
fn unpack(source: &Path, dst: &Path, ticket: u64) -> Res<(Device, serde_json::Value)> {
    let source_size = fs::metadata(source).map_err(error)?.len();
    PROGRESS.store(0, Ordering::Relaxed);
    PROGRESS_TOTAL.store(source_size.saturating_mul(2), Ordering::Relaxed);
    let mut tar = tar::Archive::new(GzDecoder::new(fs::File::open(source).map_err(error)?));
    let mut manifest = None;
    let mut free = fs2::available_space(dst)
        .map_err(error)?
        .saturating_sub(64 << 20);
    for entry in tar.entries().map_err(error)? {
        check(ticket)?;
        let mut e = entry.map_err(error)?;
        if !e.header().entry_type().is_file() {
            return Err("Invalid archive entry".into());
        }
        if e.path().map_err(error)?.as_ref() == Path::new("manifest.json") && e.size() < 65536 {
            manifest = Some(serde_json::from_reader(e).map_err(error)?);
            continue;
        }
        let path = e.path().map_err(error)?;
        let rel = path.strip_prefix("avd").map_err(error)?;
        if !rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
            || rel.to_string_lossy().contains([':', '\\'])
        {
            return Err("Unsafe filename".into());
        }
        let path = dst.join(rel);
        free = free.checked_sub(e.size()).ok_or("Insufficient space")?;
        fs::create_dir_all(path.parent().unwrap()).map_err(error)?;
        let mut file = fs::File::create_new(path).map_err(error)?;
        let n = std::io::copy(&mut e, &mut file).map_err(error)?;
        if n != e.size() {
            return Err("Incomplete file".into());
        }
        PROGRESS.fetch_add(n, Ordering::Relaxed);
    }
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink()).map_err(error)?;
    manifest.ok_or("Missing backup manifest".into())
}
pub fn import(
    s: &DeviceStore,
    name: &str,
    source: &Path,
    original: Option<Device>,
    ticket: u64,
) -> Res<Device> {
    let id = available(s, name)?;
    let stage = tempfile::tempdir_in(&s.devices_dir).map_err(error)?;
    let (mut d, prefs) = if source.is_file() {
        unpack(source, stage.path(), ticket)?
    } else {
        copy(source, stage.path(), ticket)?;
        if let Some(d) = original {
            let p = s.preferences(&d.id, None)?;
            (d, p)
        } else {
            let content = fs::read_to_string(stage.path().join("config.ini")).map_err(error)?;
            let level = api_from_ini(&content)?;
            (
                Device {
                    id: String::new(),
                    display_name: String::new(),
                    avd_name: String::new(),
                    profile: None,
                    fingerprint_profile: None,
                    api_level: level,
                    status: String::new(),
                    port: 0,
                    root_enabled: false,
                    adb_enabled: true,
                    writable_system: false,
                    identity: Default::default(),
                    created_at: String::new(),
                },
                serde_json::json!({}),
            )
        }
    };
    idle(stage.path())?;
    check(ticket)?;
    d.id = id.clone();
    d.avd_name = format!("soalth_{id}");
    d.display_name = name.trim().into();
    d.created_at = chrono::Utc::now().to_rfc3339();
    d.reset();
    let dest = s.devices_dir.join(&id);
    let ini = stage.path().join("config.ini");
    let mut text = String::new();
    for line in fs::read_to_string(&ini).map_err(error)?.lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        if matches!(
            key,
            "AvdId"
                | "avd.ini.displayname"
                | "sdcard.path"
                | "disk.dataPartition.path"
                | "disk.cachePartition.path"
        ) {
            continue;
        }
        text.push_str(line);
        text.push('\n');
    }
    text.push_str(&format!(
        "AvdId={}\navd.ini.displayname={}\n",
        d.avd_name, id
    ));
    atomic(&ini, text.as_bytes())?;
    rename_retry(stage.path(), &dest)?;
    if let Err(e) = avd_manager::register_avd_at_path(&d.avd_name, &dest) {
        let _ = rename_retry(&dest, stage.path());
        return Err(e);
    }
    if let Err(e) = s.insert_with_settings(&d, &prefs) {
        let _ = fs::remove_file(pointer(&d.avd_name)?);
        let _ = rename_retry(&dest, stage.path());
        return Err(e);
    }
    Ok(d)
}
impl Device {
    pub fn reset(&mut self) {
        self.status = "stopped".into();
        self.port = 0;
        self.root_enabled = false;
        self.writable_system = false
    }
}

pub fn api_id_from_ini(content: &str) -> Option<String> {
    let tail = content.split("android-").nth(1)?;
    let raw = tail
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-' | '_'))
        .next()?;
    crate::downloader::parse_api_segment(&format!("android-{raw}")).map(|(_, id)| id)
}

pub fn api_from_ini(content: &str) -> Res<u8> {
    content
        .split("android-")
        .nth(1)
        .and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok())
        .ok_or("Unknown API".into())
}
pub fn verify(pointer: &Path, dir: &Path) -> Res<()> {
    let data = fs::read_to_string(pointer).map_err(error)?;
    let path = data
        .lines()
        .find_map(|s| s.strip_prefix("path="))
        .ok_or("Invalid AVD registration")?;
    if fs::canonicalize(path).map_err(error)? != dir.canonicalize().map_err(error)? {
        return Err("Registration belongs to another library".into());
    }
    Ok(())
}
pub fn auto_backup(s: &DeviceStore, d: &Device, ticket: u64) -> Res<()> {
    let dir = s.devices_dir.join(".backups").join(&d.id);
    let path = export(s, d, &dir, ticket)?;
    s.event(&format!("Backup {}", path.display()));
    let mut archives: Vec<_> = fs::read_dir(dir)
        .map_err(error)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().is_some_and(|f| {
                f.to_string_lossy().starts_with(&format!("{}-", d.id))
                    && f.to_string_lossy().ends_with(".tar.gz")
            })
        })
        .collect();
    archives.sort();
    for old in archives.into_iter().rev().skip(3) {
        fs::remove_file(old).map_err(error)?
    }
    Ok(())
}
