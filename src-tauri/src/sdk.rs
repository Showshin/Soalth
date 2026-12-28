use serde::Serialize;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tauri::Emitter;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

/// Creates a Command with CREATE_NO_WINDOW on Windows so child processes
/// (adb, emulator, sdkmanager, …) don't flash a console window on every call.
#[cfg(target_os = "windows")]
pub fn new_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(0x08000000); // CREATE_NO_WINDOW
    c
}

#[cfg(not(target_os = "windows"))]
pub fn new_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program)
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemImage {
    pub api_level: u8,
    pub api_id: String,
    pub abi: String,
    pub tag: String,
    pub description: String,
    pub installed: bool,
}

/// Platform-aware binary name helpers.
/// On Windows, Android SDK tools use .exe or .bat extensions.
#[cfg(target_os = "windows")]
fn adb_bin() -> &'static str {
    "adb.exe"
}
#[cfg(not(target_os = "windows"))]
fn adb_bin() -> &'static str {
    "adb"
}

#[cfg(target_os = "windows")]
fn emulator_bin() -> &'static str {
    "emulator.exe"
}
#[cfg(not(target_os = "windows"))]
fn emulator_bin() -> &'static str {
    "emulator"
}

#[cfg(target_os = "windows")]
fn avdmanager_bin() -> &'static str {
    "avdmanager.bat"
}
#[cfg(not(target_os = "windows"))]
fn avdmanager_bin() -> &'static str {
    "avdmanager"
}

/// Wraps SDK tool invocations correctly per platform.
/// On Windows, .bat files need `cmd /c` prefix when paths may contain spaces.
#[cfg(target_os = "windows")]
pub fn sdk_command(path: &std::path::Path) -> Command {
    if path.to_string_lossy().ends_with(".bat") {
        let mut c = new_command("cmd");
        c.arg("/c").arg(path);
        c
    } else {
        new_command(path)
    }
}

#[cfg(not(target_os = "windows"))]
pub fn sdk_command(path: &std::path::Path) -> Command {
    new_command(path)
}

#[cfg(target_os = "windows")]
fn sdkmanager_bin() -> &'static str {
    "sdkmanager.bat"
}
#[cfg(not(target_os = "windows"))]
fn sdkmanager_bin() -> &'static str {
    "sdkmanager"
}

/// Standard OS-specific default Android SDK installation directory.
pub fn default_sdk_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    #[cfg(target_os = "macos")]
    return Some(home.join("Library/Android/sdk"));
    #[cfg(target_os = "linux")]
    return Some(home.join("Android/Sdk"));
    #[cfg(target_os = "windows")]
    return Some(home.join("AppData/Local/Android/Sdk"));
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    return Some(home.join("Android/Sdk"));
}

pub fn detect_sdk() -> Option<PathBuf> {
    for var in &["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(path) = std::env::var(var) {
            let p = PathBuf::from(path);
            if p.is_absolute()
                && (get_adb_path(&p).is_file()
                    || check_sdk_tools(&p).is_ok()
                    || can_repair_tools(&p))
            {
                return Some(p);
            }
        }
    }
    if let Some(path) = default_sdk_dir() {
        if get_adb_path(&path).is_file()
            || check_sdk_tools(&path).is_ok()
            || can_repair_tools(&path)
        {
            return Some(path);
        }
    }
    None
}

pub fn get_avdmanager_path(sdk: &std::path::Path) -> PathBuf {
    let new_path = sdk.join("cmdline-tools/latest/bin").join(avdmanager_bin());
    if new_path.exists() {
        return new_path;
    }
    sdk.join("tools/bin").join(avdmanager_bin())
}

pub fn get_emulator_path(sdk: &std::path::Path) -> PathBuf {
    sdk.join("emulator").join(emulator_bin())
}

pub fn get_adb_path(sdk: &std::path::Path) -> PathBuf {
    sdk.join("platform-tools").join(adb_bin())
}

pub fn get_sdkmanager_path(sdk: &std::path::Path) -> PathBuf {
    let new_path = sdk.join("cmdline-tools/latest/bin").join(sdkmanager_bin());
    if new_path.exists() {
        return new_path;
    }
    sdk.join("tools/bin").join(sdkmanager_bin())
}

pub fn can_repair_tools(sdk: &std::path::Path) -> bool {
    let tools = sdk.join("cmdline-tools");
    !sdk.as_os_str().is_empty()
        && !tools.is_symlink()
        && !tools.join("latest").exists()
        && !tools.join("latest").is_symlink()
        && tools.join("lib").is_dir()
        && tools.join("bin").join(sdkmanager_bin()).is_file()
        && tools.join("bin").join(avdmanager_bin()).is_file()
        && !(get_sdkmanager_path(sdk).is_file() && get_avdmanager_path(sdk).is_file())
}

/// Returns error if cmdline-tools are not installed
pub fn check_sdk_tools(sdk: &std::path::Path) -> Result<(), String> {
    let sm = get_sdkmanager_path(sdk);
    let avd = get_avdmanager_path(sdk);
    if !sm.is_file() || !avd.is_file() {
        let tools = sdk.join("cmdline-tools");
        if can_repair_tools(sdk) {
            return Err(format!(
                "Unpacked SDK tools found in {}. Use Repair SDK layout in New device or Workspace to copy them into latest.",
                tools.display()
            ));
        }
        return Err(format!(
            "Android SDK Command-line Tools missing. In Workspace, install the extracted folder containing bin and lib into {}. Expected sdkmanager and avdmanager in {}.",
            sdk.display(), tools.join("latest/bin").display()
        ));
    }
    Ok(())
}

struct ImageCacheEntry {
    sdk_path: PathBuf,
    fetched_at: std::time::Instant,
    images: Vec<SystemImage>,
}

static IMAGE_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<ImageCacheEntry>>> =
    std::sync::OnceLock::new();

pub fn invalidate_image_cache() {
    if let Some(cache) = IMAGE_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

/// Fast local filesystem scan of already-installed system images (<2ms, no JVM).
pub fn list_installed_images(sdk_path: &std::path::Path) -> Vec<SystemImage> {
    let mut images = Vec::new();
    let root = sdk_path.join("system-images");
    let Ok(api_dirs) = std::fs::read_dir(&root) else {
        return images;
    };
    for api_entry in api_dirs.flatten() {
        let api_name = api_entry.file_name().to_string_lossy().to_string();
        let Some((api_level, api_id)) = crate::downloader::parse_api_segment(&api_name) else {
            continue;
        };
        let Ok(tag_dirs) = std::fs::read_dir(api_entry.path()) else {
            continue;
        };
        for tag_entry in tag_dirs.flatten() {
            let tag = tag_entry.file_name().to_string_lossy().to_string();
            let Ok(abi_dirs) = std::fs::read_dir(tag_entry.path()) else {
                continue;
            };
            for abi_entry in abi_dirs.flatten() {
                if !abi_entry.path().join("source.properties").is_file() {
                    continue;
                }
                let abi = abi_entry.file_name().to_string_lossy().to_string();
                images.push(SystemImage {
                    api_level,
                    api_id: api_id.clone(),
                    abi,
                    tag: tag.clone(),
                    description: format!("Installed Android API {api_id} ({tag})"),
                    installed: true,
                });
            }
        }
    }
    images.sort_by(|a, b| {
        crate::downloader::api_id_sort_key(&b.api_id)
            .cmp(&crate::downloader::api_id_sort_key(&a.api_id))
            .then_with(|| a.abi.cmp(&b.abi))
            .then_with(|| a.tag.cmp(&b.tag))
    });
    images
}

/// Fetches available system images via fast pure-Rust parallel XML repo lookup (~0.3s, no JVM),
/// cached for 10 minutes, with automatic fallback to `sdkmanager --list`.
pub fn list_available_images(sdk_path: &std::path::Path) -> Result<Vec<SystemImage>, String> {
    let cache = IMAGE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.sdk_path == sdk_path && entry.fetched_at.elapsed().as_secs() < 600 {
                // Refresh only the fast local `installed` flags so newly installed images reflect instantly.
                let refreshed: Vec<SystemImage> = entry
                    .images
                    .iter()
                    .cloned()
                    .map(|mut img| {
                        img.installed = sdk_path
                            .join("system-images")
                            .join(format!("android-{}", img.api_id))
                            .join(&img.tag)
                            .join(&img.abi)
                            .join("source.properties")
                            .is_file();
                        img
                    })
                    .collect();
                return Ok(refreshed);
            }
        }
    }

    // Fast path: fetch official Google sys-img XML feeds directly in Rust (~0.3s, 0 JVM overhead).
    if let Ok(fast_images) = crate::downloader::fetch_available_images_fast(sdk_path) {
        if !fast_images.is_empty() {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some(ImageCacheEntry {
                    sdk_path: sdk_path.to_path_buf(),
                    fetched_at: std::time::Instant::now(),
                    images: fast_images.clone(),
                });
            }
            return Ok(fast_images);
        }
    }

    let sdkmanager = get_sdkmanager_path(sdk_path);
    let mut sm_cmd = sdk_command(&sdkmanager);
    crate::emulator::apply_sdk_env(&mut sm_cmd, sdk_path);
    let output = sm_cmd
        .args(["--list"])
        .output()
        .map_err(|e| format!("sdkmanager error: {}", e))?;

    if !output.status.success() {
        let local = list_installed_images(sdk_path);
        if !local.is_empty() {
            return Ok(local);
        }
        return Err(String::from_utf8_lossy(&output.stderr).into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut images = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        // Lines look like:
        //   system-images;android-37.2;google_apis;x86_64    | 2 | Google APIs Intel x86_64 Atom System Image
        if !trimmed.starts_with("system-images;android-") {
            continue;
        }
        // Split on the first '|' to separate package path from description
        let parts: Vec<&str> = trimmed.splitn(2, '|').collect();
        if parts.is_empty() {
            continue;
        }
        let package_path = parts[0].trim();
        let description = if parts.len() > 1 {
            parts[1].trim().to_string()
        } else {
            String::new()
        };

        // Parse: system-images;android-{api_id};{tag};{abi}
        let segments: Vec<&str> = package_path.split(';').collect();
        if segments.len() < 4 {
            continue;
        }
        let Some((api_level, api_id)) = crate::downloader::parse_api_segment(segments[1]) else {
            continue;
        };
        let tag = segments[2].to_string();
        let abi = segments[3].to_string();

        let installed = sdk_path
            .join("system-images")
            .join(segments[1])
            .join(&tag)
            .join(&abi)
            .join("source.properties")
            .is_file();
        images.push(SystemImage {
            installed,
            api_level,
            api_id,
            abi,
            tag,
            description,
        });
    }

    // Sort by API version descending, then ABI, then tag
    images.sort_by(|a, b| {
        crate::downloader::api_id_sort_key(&b.api_id)
            .cmp(&crate::downloader::api_id_sort_key(&a.api_id))
            .then_with(|| a.abi.cmp(&b.abi))
            .then_with(|| a.tag.cmp(&b.tag))
    });
    images.dedup_by(|a, b| a.api_id == b.api_id && a.abi == b.abi && a.tag == b.tag);

    if let Ok(mut guard) = cache.lock() {
        *guard = Some(ImageCacheEntry {
            sdk_path: sdk_path.to_path_buf(),
            fetched_at: std::time::Instant::now(),
            images: images.clone(),
        });
    }

    Ok(images)
}

/// Installs a system image package using the native 8-thread Rust downloader first,
/// with automatic fallback to `sdkmanager --install` for non-standard packages.
/// Streams real-time progress via Tauri `download-progress` events.
pub fn install_system_image(
    app: &tauri::AppHandle,
    sdk_path: &std::path::Path,
    package: &str,
) -> Result<(), String> {
    if matches!(
        package,
        "cmdline-tools;latest" | "platform-tools" | "emulator"
    ) {
        match crate::downloader::install_sdk_tool_fast(app, sdk_path, package) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                if check_sdk_tools(sdk_path).is_err() {
                    return Err(format!(
                        "Could not find {package} in the Google Android SDK repository"
                    ));
                }
                let _ = app.emit(
                    "download-progress",
                    serde_json::json!({
                        "package": package,
                        "phase": "fallback",
                        "line": "Using sdkmanager fallback for this package…"
                    }),
                );
            }
            Err(e) => {
                let lower = e.to_lowercase();
                if lower.contains("cancel")
                    || lower.contains("insufficient disk space")
                    || check_sdk_tools(sdk_path).is_err()
                {
                    return Err(e);
                }
                let _ = app.emit(
                    "download-progress",
                    serde_json::json!({
                        "package": package,
                        "phase": "fallback",
                        "line": format!("Fast download error ({e}), falling back to sdkmanager…")
                    }),
                );
            }
        }
    } else if package.starts_with("system-images;") {
        match crate::downloader::install_system_image_fast(app, sdk_path, package) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                let _ = app.emit(
                    "download-progress",
                    serde_json::json!({
                        "package": package,
                        "phase": "fallback",
                        "line": "Using sdkmanager fallback for this package…"
                    }),
                );
            }
            Err(e) => {
                let lower = e.to_lowercase();
                if lower.contains("cancel") || lower.contains("insufficient disk space") {
                    return Err(e);
                }
                let _ = app.emit(
                    "download-progress",
                    serde_json::json!({
                        "package": package,
                        "phase": "fallback",
                        "line": format!("Fast download error ({e}), falling back to sdkmanager…")
                    }),
                );
            }
        }
    }

    let sdkmanager = get_sdkmanager_path(sdk_path);

    let ticket = crate::library::CANCEL.load(std::sync::atomic::Ordering::Relaxed);
    let mut sm_cmd = sdk_command(&sdkmanager);
    crate::emulator::apply_sdk_env(&mut sm_cmd, sdk_path);
    let mut child = sm_cmd
        .args(["--install", package])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("sdkmanager install spawn error: {}", e))?;

    // Installation is confirmed by the user before starting this command.
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(b"y\ny\ny\ny\ny\ny\ny\ny\ny\ny\n");
    }

    let mut stdout = child
        .stdout
        .take()
        .ok_or("Failed to capture sdkmanager stdout")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Failed to capture sdkmanager stderr")?;

    let app_handle = app.clone();
    let pkg = package.to_string();

    // Stream stdout splitting on BOTH `\r` and `\n` so sdkmanager's in-place progress bar
    // (`[====   ] 42% Downloading...`) updates live in the UI instead of buffering until completion.
    let stdout_handle = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 512];
        let mut line = Vec::with_capacity(256);
        let mut last_sent = String::new();
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => {
                    if !line.is_empty() {
                        let text = String::from_utf8_lossy(&line).trim().to_string();
                        if !text.is_empty() && text != last_sent {
                            let _ = app_handle.emit(
                                "download-progress",
                                serde_json::json!({ "package": pkg, "line": text }),
                            );
                        }
                    }
                    break;
                }
                Ok(n) => {
                    for &b in &buf[..n] {
                        if b == b'\r' || b == b'\n' {
                            if !line.is_empty() {
                                let text = String::from_utf8_lossy(&line).trim().to_string();
                                line.clear();
                                if !text.is_empty() && text != last_sent {
                                    last_sent = text.clone();
                                    let _ = app_handle.emit(
                                        "download-progress",
                                        serde_json::json!({ "package": pkg, "line": text }),
                                    );
                                }
                            }
                        } else {
                            line.push(b);
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Collect stderr for error reporting
    let stderr_handle = std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        let mut buf = String::new();
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    buf.push_str(&text);
                    buf.push('\n');
                }
                Err(_) => break,
            }
        }
        buf
    });

    use wait_timeout::ChildExt;
    let start = std::time::Instant::now();
    while child
        .wait_timeout(std::time::Duration::from_millis(250))
        .map_err(crate::device::error)?
        .is_none()
    {
        if crate::library::check(ticket).is_err() || start.elapsed().as_secs() > 3600 {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Download cancelled or timed out".into());
        }
    }
    stdout_handle
        .join()
        .map_err(|_| "stdout thread panicked".to_string())?;

    let status = child
        .wait()
        .map_err(|e| format!("sdkmanager wait error: {}", e))?;
    let stderr_text = stderr_handle
        .join()
        .map_err(|_| "stderr thread panicked".to_string())?;

    invalidate_image_cache();

    if !status.success() {
        if stderr_text.to_lowercase().contains("already installed") {
            return Ok(());
        }
        return Err(stderr_text);
    }
    Ok(())
}

/// Headless sdkmanager fallback for MCP `install_system_image` when no Tauri window is attached.
pub fn install_system_image_cli(sdk_path: &std::path::Path, package: &str) -> Result<(), String> {
    let sdkmanager = get_sdkmanager_path(sdk_path);
    let mut cmd = sdk_command(&sdkmanager);
    crate::emulator::apply_sdk_env(&mut cmd, sdk_path);
    let mut child = cmd
        .args(["--install", package])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("sdkmanager install spawn error: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(b"y\ny\ny\ny\ny\ny\ny\ny\ny\ny\n");
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    invalidate_image_cache();
    if output.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if err.to_lowercase().contains("already installed") {
            Ok(())
        } else {
            Err(format!("sdkmanager failed: {err}"))
        }
    }
}
