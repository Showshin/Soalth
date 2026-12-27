use crate::{api_server::AppState, device::Res, emulator, library as lib, paths, sdk};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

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

/// Build an inventory of all Soalth data items that can be deleted, with real sizes and safety flags.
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

    let platform = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };

    Ok(json!({
        "platform": platform,
        "runningDevices": running_devices,
        "androidStudioDetected": studio_detected,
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
            }
        }
    }))
}

/// Delete user-selected Soalth data items (virtual devices, settings/cache, system images, SDK).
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

    let mut removed: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let sdk_root = s.sdk().ok().filter(|p| is_safe_sdk_dir(p));
    let app_handle = s.app_handle.lock().ok().and_then(|g| g.clone());

    // 1. Stop running emulators, recordings, API server, display streams, and ADB daemon
    // without latching `shutting_down`, so the user can keep using Soalth immediately.
    if stop_emulators || remove_devices || remove_system_images || remove_android_sdk {
        s.stop_all_active(app_handle.as_ref(), "data cleanup");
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
                    if let Ok(mut cfg) = s.config.lock() {
                        cfg.sdk_path = None;
                        if !remove_app_data {
                            let _ = crate::config::save(&paths::config_file(), &cfg);
                        }
                    }
                    removed.push(format!("Removed Android SDK ({})", sdk.display()));
                }
                Err(e) => warnings.push(format!(
                    "Could not fully remove Android SDK ({}): {e}",
                    sdk.display()
                )),
            }
        }
    }

    // 5. Remove Soalth app data, settings, cache, captures, and profiles while keeping app runnable.
    if remove_app_data {
        let data_dir = paths::data_dir();
        let config_dir = paths::config_dir();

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
        let _ = fs::remove_dir(&config_dir);

        if let Ok(mut cfg) = s.config.lock() {
            let preserved_sdk = if remove_android_sdk {
                None
            } else {
                cfg.sdk_path.clone()
            };
            let preserved_token = cfg.api_token.clone();
            *cfg = crate::config::Config {
                sdk_path: preserved_sdk,
                api_token: preserved_token,
                ..Default::default()
            };
        }

        removed.push("Removed Soalth data, settings, and cache".into());
    }

    Ok(json!({
        "removed": removed,
        "warnings": warnings,
    }))
}
