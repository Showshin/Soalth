use crate::{api_server::AppState, device::Res, emulator, library as lib, paths, sdk};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// Strict validation of a Windows Installer GUID (`{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`).
#[cfg(any(windows, test))]
pub(crate) fn is_valid_msi_guid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 38 || b[0] != b'{' || b[37] != b'}' {
        return false;
    }
    for (i, &ch) in b[1..37].iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Guard against ever deleting a non-SDK directory (e.g., home folder or filesystem root).
pub(crate) fn is_safe_sdk_dir(dir: &Path) -> bool {
    if !dir.is_dir() || dir.is_symlink() || dir.parent().is_none() {
        return false;
    }
    if let Some(home) = dirs::home_dir() {
        if dir == home {
            return false;
        }
    }
    const MARKERS: [&str; 6] = [
        "platform-tools",
        "emulator",
        "system-images",
        "cmdline-tools",
        "platforms",
        "build-tools",
    ];
    MARKERS.iter().any(|m| dir.join(m).exists())
}

/// Best-effort recursive byte size that skips symlinks and never fails on permission errors.
fn dir_size_best_effort(path: &Path) -> u64 {
    if path.is_symlink() || !path.exists() {
        return 0;
    }
    if path.is_file() {
        return fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_symlink() {
            continue;
        }
        if p.is_dir() {
            total = total.saturating_add(dir_size_best_effort(&p));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn dir_has_prefix(parent: &Path, prefix: &str) -> bool {
    fs::read_dir(parent)
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(prefix))
        })
        .unwrap_or(false)
}

/// Detect whether Android Studio appears to be installed on this machine so we can warn
/// the user before removing a shared Android SDK folder.
pub(crate) fn android_studio_detected() -> bool {
    #[cfg(windows)]
    {
        if let Some(local) = dirs::data_local_dir() {
            if dir_has_prefix(&local.join("Google"), "AndroidStudio") {
                return true;
            }
        }
        if let Some(roaming) = dirs::config_dir() {
            if dir_has_prefix(&roaming.join("Google"), "AndroidStudio") {
                return true;
            }
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            if PathBuf::from(pf)
                .join("Android")
                .join("Android Studio")
                .is_dir()
            {
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        if Path::new("/Applications/Android Studio.app").is_dir() {
            return true;
        }
        if let Some(sup) = dirs::data_dir() {
            if dir_has_prefix(&sup.join("Google"), "AndroidStudio") {
                return true;
            }
        }
        false
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if Path::new("/opt/android-studio").is_dir() {
            return true;
        }
        if let Some(cfg) = dirs::config_dir() {
            if dir_has_prefix(&cfg.join("Google"), "AndroidStudio") {
                return true;
            }
        }
        if let Some(data) = dirs::data_dir() {
            if dir_has_prefix(&data.join("Google"), "AndroidStudio") {
                return true;
            }
        }
        false
    }
}

/// Official read-only Windows Installer lookup for the installed Soalth MSI `ProductCode` (`{GUID}`).
/// 1. Queries `msi.dll::MsiEnumRelatedProductsW` directly by Soalth's fixed `UpgradeCode` (works across
///    per-user HKCU, per-machine HKLM, 64-bit, and 32-bit scopes reliably).
/// 2. Falls back to read-only `advapi32` enumeration of both 64-bit and 32-bit Uninstall keys.
///
/// Zero PowerShell/scripts, zero AV heuristics.
#[cfg(windows)]
pub(crate) fn find_windows_msi_product_code() -> Option<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const UPGRADE_CODES: [&str; 2] = [
        "{E8F4A912-3C7B-4D1E-9A56-7B2C1D8E4F01}",
        "{C264BAC7-6F8A-4D25-8E22-6D13B8C4E5F2}",
    ];
    const ERROR_SUCCESS_U32: u32 = 0;

    #[link(name = "msi")]
    extern "system" {
        fn MsiEnumRelatedProductsW(
            upgrade_code: *const u16,
            reserved: u32,
            product_index: u32,
            product_buf: *mut u16,
        ) -> u32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    // Primary: authoritative Windows Installer database query by UpgradeCode.
    for upg in UPGRADE_CODES {
        let wupg = to_wide(upg);
        let mut prod_buf = [0u16; 64];
        let rc = unsafe { MsiEnumRelatedProductsW(wupg.as_ptr(), 0, 0, prod_buf.as_mut_ptr()) };
        if rc == ERROR_SUCCESS_U32 {
            let end = prod_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(prod_buf.len());
            let code = OsString::from_wide(&prod_buf[..end])
                .to_string_lossy()
                .into_owned();
            if is_valid_msi_guid(&code) {
                return Some(code);
            }
        }
    }

    // Fallback: read-only scan of HKCU & HKLM Uninstall keys (both 64-bit & 32-bit views).
    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = -2147483647i32 as isize;
    const HKEY_LOCAL_MACHINE: Hkey = -2147483646i32 as isize;
    const KEY_READ_64: u32 = 0x20119; // KEY_READ | KEY_WOW64_64KEY
    const KEY_READ_32: u32 = 0x20219; // KEY_READ | KEY_WOW64_32KEY
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegEnumKeyExW(
            hkey: Hkey,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write: *mut u8,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            val_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    fn read_reg_sz(hkey: Hkey, value_name: &str) -> Option<String> {
        let wname = to_wide(value_name);
        let mut val_type = 0u32;
        let mut buf = [0u16; 260];
        let mut byte_len = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                std::ptr::null_mut(),
                &mut val_type,
                buf.as_mut_ptr() as *mut u8,
                &mut byte_len,
            )
        };
        if rc != ERROR_SUCCESS || val_type != REG_SZ || byte_len < 2 {
            return None;
        }
        let u16_len = (byte_len as usize) / 2;
        let slice = &buf[..u16_len];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(
            OsString::from_wide(&slice[..end])
                .to_string_lossy()
                .into_owned(),
        )
    }

    let uninstall_path = to_wide("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for view in [KEY_READ_64, KEY_READ_32] {
            let mut parent: Hkey = 0;
            let rc = unsafe { RegOpenKeyExW(root, uninstall_path.as_ptr(), 0, view, &mut parent) };
            if rc != ERROR_SUCCESS {
                continue;
            }
            let mut index = 0u32;
            let mut found = None;
            loop {
                let mut name_buf = [0u16; 256];
                let mut name_len = name_buf.len() as u32;
                let er = unsafe {
                    RegEnumKeyExW(
                        parent,
                        index,
                        name_buf.as_mut_ptr(),
                        &mut name_len,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if er != ERROR_SUCCESS {
                    break;
                }
                index += 1;
                let sub_name = OsString::from_wide(&name_buf[..name_len as usize])
                    .to_string_lossy()
                    .into_owned();
                if !is_valid_msi_guid(&sub_name) {
                    continue;
                }
                let wsub = to_wide(&sub_name);
                let mut sub_key: Hkey = 0;
                if unsafe { RegOpenKeyExW(parent, wsub.as_ptr(), 0, view, &mut sub_key) }
                    == ERROR_SUCCESS
                {
                    let disp = read_reg_sz(sub_key, "DisplayName").unwrap_or_default();
                    let pub_name = read_reg_sz(sub_key, "Publisher").unwrap_or_default();
                    unsafe { RegCloseKey(sub_key) };
                    if disp.eq_ignore_ascii_case("Soalth")
                        && (pub_name.is_empty() || pub_name.eq_ignore_ascii_case("Soalth"))
                    {
                        found = Some(sub_name);
                        break;
                    }
                }
            }
            unsafe { RegCloseKey(parent) };
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

#[cfg(not(windows))]
pub(crate) fn find_windows_msi_product_code() -> Option<String> {
    None
}

fn soalth_avd_pointers() -> Vec<PathBuf> {
    let Ok(avd_root) = lib::root() else {
        return vec![];
    };
    let Ok(entries) = fs::read_dir(avd_root) else {
        return vec![];
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("soalth_") && (name.ends_with(".ini") || name.ends_with(".avd"))
        })
        .collect()
}

fn count_system_images(sys_images_dir: &Path) -> usize {
    if !sys_images_dir.is_dir() {
        return 0;
    }
    lib::files(sys_images_dir, true)
        .map(|files| {
            files
                .iter()
                .filter(|p| p.ends_with("source.properties"))
                .count()
        })
        .unwrap_or(0)
}

/// Build an inventory of everything Soalth can clean up, with real sizes and smart defaults.
pub(crate) fn plan(s: &AppState) -> Res<Value> {
    let store = &s.device_store;
    let devices_list = store.list().unwrap_or_default();
    let running_devices = devices_list
        .iter()
        .filter(|d| {
            d.port != 0
                || matches!(
                    d.status.as_str(),
                    "running" | "starting" | "booting" | "stopping"
                )
        })
        .count();

    let avd_pointers = soalth_avd_pointers();
    let devices_bytes = dir_size_best_effort(&store.devices_dir);

    let data_dir = paths::data_dir();
    let config_dir = paths::config_dir();
    let mut app_data_paths = vec![data_dir.to_string_lossy().to_string()];
    let mut app_data_bytes = dir_size_best_effort(&data_dir.join("cache"))
        .saturating_add(dir_size_best_effort(&data_dir.join("captures")));
    if config_dir != data_dir {
        app_data_paths.push(config_dir.to_string_lossy().to_string());
        app_data_bytes = app_data_bytes.saturating_add(dir_size_best_effort(&config_dir));
    } else {
        app_data_bytes = app_data_bytes
            .saturating_add(dir_size_best_effort(&config_dir.join("config.json")))
            .saturating_add(dir_size_best_effort(&config_dir.join("proxies.json")))
            .saturating_add(dir_size_best_effort(&config_dir.join("profiles")));
    }

    let sdk_root = s.sdk().ok().filter(|p| is_safe_sdk_dir(p));
    let sys_images_dir = sdk_root.as_ref().map(|r| r.join("system-images"));
    let sys_images_exists = sys_images_dir.as_ref().is_some_and(|p| p.is_dir());
    let sys_images_bytes = sys_images_dir
        .as_ref()
        .map(|p| dir_size_best_effort(p))
        .unwrap_or(0);
    let sys_images_count = sys_images_dir
        .as_ref()
        .map(|p| count_system_images(p))
        .unwrap_or(0);

    let sdk_bytes = sdk_root
        .as_ref()
        .map(|p| dir_size_best_effort(p))
        .unwrap_or(0);

    let studio_detected = android_studio_detected();
    let msi_product_code = find_windows_msi_product_code();

    let platform = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };

    let (app_available, app_method, app_detail) = if cfg!(windows) {
        if msi_product_code.is_some() {
            (
                true,
                "msiexec",
                "Windows Installer removes soalth.exe, Start Menu shortcut, and Apps & Features registry",
            )
        } else {
            (
                false,
                "manual",
                "Portable or dev build — delete soalth.exe manually after cleanup",
            )
        }
    } else if cfg!(target_os = "macos") {
        (
            true,
            "macos_app",
            "Quit Soalth and reveal Soalth.app in Finder to move it to Trash",
        )
    } else {
        (
            true,
            "linux_pkg",
            "Quit Soalth (then remove the .deb package or AppImage file)",
        )
    };

    Ok(json!({
        "platform": platform,
        "runningDevices": running_devices,
        "androidStudioDetected": studio_detected,
        "msiProductCode": msi_product_code,
        "items": {
            "devices": {
                "exists": !devices_list.is_empty() || !avd_pointers.is_empty() || devices_bytes > 0,
                "path": store.devices_dir,
                "bytes": devices_bytes,
                "count": devices_list.len(),
                "avdPointers": avd_pointers.len(),
            },
            "appData": {
                "exists": data_dir.exists() || config_dir.exists(),
                "paths": app_data_paths,
                "bytes": app_data_bytes,
            },
            "systemImages": {
                "exists": sys_images_exists,
                "path": sys_images_dir.unwrap_or_default(),
                "bytes": sys_images_bytes,
                "count": sys_images_count,
            },
            "androidSdk": {
                "exists": sdk_root.is_some(),
                "path": sdk_root.unwrap_or_default(),
                "bytes": sdk_bytes,
                "sharedWarning": studio_detected,
            },
            "appUninstall": {
                "available": app_available,
                "method": app_method,
                "detail": app_detail,
            }
        }
    }))
}

/// Execute Clean Uninstall according to user-selected checkboxes.
pub(crate) fn execute(s: &AppState, opts: &Value) -> Res<Value> {
    let _guard = s
        .emulator_store
        .operations
        .lock()
        .map_err(|e| e.to_string())?;

    let stop_emulators = opts["stopEmulators"].as_bool().unwrap_or(true);
    let remove_devices = opts["removeDevices"].as_bool().unwrap_or(false);
    let remove_app_data = opts["removeAppData"].as_bool().unwrap_or(false);
    let remove_system_images = opts["removeSystemImages"].as_bool().unwrap_or(false);
    let remove_android_sdk = opts["removeAndroidSdk"].as_bool().unwrap_or(false);
    let uninstall_app = opts["uninstallApp"].as_bool().unwrap_or(false);

    let mut removed: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let sdk_root = s.sdk().ok().filter(|p| is_safe_sdk_dir(p));
    let app_handle = s.app_handle.lock().ok().and_then(|g| g.clone());

    // 1. Stop running emulators, recordings, API server, display streams, and ADB daemon.
    if stop_emulators
        || remove_devices
        || remove_system_images
        || remove_android_sdk
        || uninstall_app
    {
        s.shutdown_all(app_handle.as_ref());
        if let Some(ref sdk) = sdk_root {
            if sdk::get_adb_path(sdk).is_file() {
                let _ = emulator::adb(sdk, &["kill-server"], 4);
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        removed.push("Stopped running emulators and ADB daemon".into());
    }

    // 2. Remove Soalth virtual devices (AVDs) and soalth_*.ini pointers (never touches other AVDs).
    if remove_devices {
        for ptr in soalth_avd_pointers() {
            let res = if ptr.is_dir() {
                lib::remove_dir_retry(&ptr)
            } else {
                fs::remove_file(&ptr).map_err(|e| e.to_string())
            };
            if let Err(e) = res {
                warnings.push(format!("Could not remove {}: {e}", ptr.display()));
            }
        }

        let dev_ids: Vec<String> = s
            .device_store
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|d| d.id)
            .collect();
        for id in &dev_ids {
            let _ = s.proxy_store.save(id, None);
            let _ = s.device_store.remove(id);
        }

        if let Ok(entries) = fs::read_dir(&s.device_store.devices_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_symlink() {
                    continue;
                }
                if let Some(ref sdk) = sdk_root {
                    if p == *sdk || sdk.starts_with(&p) {
                        continue;
                    }
                }
                if p.is_dir() {
                    if let Err(e) = lib::remove_dir_retry(&p) {
                        warnings.push(format!("Could not remove {}: {e}", p.display()));
                    }
                }
            }
        }
        removed.push("Removed Soalth virtual devices (AVDs)".into());
    }

    // 3. Remove cached system images (if keeping Android SDK).
    if remove_system_images && !remove_android_sdk {
        if let Some(ref sdk) = sdk_root {
            let sys_dir = sdk.join("system-images");
            if sys_dir.is_dir() && !sys_dir.is_symlink() {
                match lib::remove_dir_retry(&sys_dir) {
                    Ok(()) => {
                        sdk::invalidate_image_cache();
                        removed.push("Removed cached Android system images".into());
                    }
                    Err(e) => warnings.push(format!("Could not remove {}: {e}", sys_dir.display())),
                }
            }
        }
    }

    // 4. Remove entire Android SDK (verified safe SDK directory only).
    if remove_android_sdk {
        if let Some(ref sdk) = sdk_root {
            match lib::remove_dir_retry(sdk) {
                Ok(()) => {
                    sdk::invalidate_image_cache();
                    removed.push(format!("Removed Android SDK ({})", sdk.display()));
                }
                Err(e) => warnings.push(format!(
                    "Could not fully remove Android SDK ({}): {e}",
                    sdk.display()
                )),
            }
        }
    }

    // 5. Remove Soalth app data, settings, cache, captures, and profiles.
    if remove_app_data {
        let data_dir = paths::data_dir();
        let config_dir = paths::config_dir();

        if uninstall_app {
            s.device_store.release_handles_for_uninstall();
        }

        for sub in ["cache", "captures", "profiles"] {
            let p = data_dir.join(sub);
            if p.is_dir() && !p.is_symlink() {
                if let Err(e) = lib::remove_dir_retry(&p) {
                    warnings.push(format!("Could not remove {}: {e}", p.display()));
                }
            }
        }
        for file in ["config.json", "proxies.json"] {
            let p = config_dir.join(file);
            if p.is_file() {
                let _ = fs::remove_file(&p);
            }
        }
        let cfg_profiles = config_dir.join("profiles");
        if cfg_profiles.is_dir() && !cfg_profiles.is_symlink() {
            let _ = lib::remove_dir_retry(&cfg_profiles);
        }

        if uninstall_app {
            if config_dir.is_dir() && !config_dir.is_symlink() {
                let _ = lib::remove_dir_retry(&config_dir);
            }
            if data_dir.is_dir() && !data_dir.is_symlink() {
                if let Err(e) = lib::remove_dir_retry(&data_dir) {
                    warnings.push(format!("Could not remove {}: {e}", data_dir.display()));
                }
            }
        } else {
            // Keep app runnable if user only cleaned data without uninstalling.
            let _ = fs::remove_dir(&config_dir);
        }
        removed.push("Removed Soalth data, settings, and cache".into());
    }

    // 6. Hand off app + Registry removal to the official OS uninstaller (Windows msiexec).
    #[allow(unused_mut)]
    let mut launched_uninstaller = false;
    let mut next_step = String::new();

    if uninstall_app {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

            if let Some(code) = find_windows_msi_product_code() {
                let msiexec = std::env::var_os("SystemRoot")
                    .map(|r| PathBuf::from(r).join("System32").join("msiexec.exe"))
                    .filter(|p| p.is_file())
                    .unwrap_or_else(|| PathBuf::from("msiexec.exe"));
                match std::process::Command::new(&msiexec)
                    .args(["/x", &code, "/qb"])
                    .current_dir(std::env::temp_dir())
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                    .spawn()
                {
                    Ok(_) => {
                        launched_uninstaller = true;
                        next_step =
                            "Windows Installer is removing Soalth, its Start Menu shortcut, and registry entries."
                                .into();
                    }
                    Err(e) => {
                        warnings.push(format!("Could not launch Windows Installer: {e}"));
                    }
                }
            } else {
                next_step =
                    "Cleanup finished. Uninstall Soalth from Windows Settings → Installed apps, or delete soalth.exe."
                        .into();
            }
        }
        #[cfg(target_os = "macos")]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(app_bundle) = exe
                    .ancestors()
                    .find(|p| p.extension().is_some_and(|e| e == "app"))
                {
                    let _ = std::process::Command::new("open")
                        .args(["-R", &app_bundle.to_string_lossy()])
                        .spawn();
                }
            }
            next_step =
                "Cleanup finished. Drag Soalth.app to Trash to finish removing the app.".into();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            next_step =
                "Cleanup finished. Remove the installed package (sudo apt remove soalth) or delete the AppImage."
                    .into();
        }

        // Exit Soalth promptly after returning IPC response so Windows Installer holds zero file locks
        // on soalth.exe when RemoveFiles executes (~1s after msiexec /qb starts).
        if let Some(app) = app_handle {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(180));
                app.exit(0);
                std::thread::sleep(Duration::from_millis(250));
                std::process::exit(0);
            });
        }
    }

    Ok(json!({
        "removed": removed,
        "warnings": warnings,
        "launchedUninstaller": launched_uninstaller,
        "nextStep": next_step,
        "exiting": uninstall_app,
    }))
}
