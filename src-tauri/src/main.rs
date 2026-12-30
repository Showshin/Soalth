#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "512"]

mod adb_bridge;
mod api_server;
mod avd_manager;
mod bypass;
mod config;
mod device;
mod display_stream;
mod downloader;
mod emulator;
mod extras;
mod fingerprint;
mod mcp;
mod paths;
mod sdk;
mod set_proxy;
mod uninstaller;

use config::Config;
use device::{Device, DeviceStore};
use emulator::EmulatorStore;
use extras::RecordingStore;
use fingerprint::FingerprintProfile;
use sdk::SystemImage;
use serde::Serialize;
use set_proxy::{ProxyConfig, ProxyStore};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

// ── File Explorer ──

#[derive(Debug, Clone, Serialize)]
struct FileEntry {
    name: String,
    is_dir: bool,
    size: u64,
    permissions: String,
}

mod library;
mod service;
mod studio;
use device::{error, Res};
use serde_json::{json, Value};
type State<'a> = tauri::State<'a, Arc<api_server::AppState>>;
async fn perform(state: State<'_>, op: String, id: String, v: Value) -> Res<Value> {
    let s = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || s.execute(&op, &id, v))
        .await
        .map_err(error)?
}
#[tauri::command]
async fn operation(state: State<'_>, op: String, id: String, v: Value) -> Res<Value> {
    perform(state, op, id, v).await
}

// ── SDK ──
#[tauri::command]
async fn list_available_images_cmd(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    force_refresh: Option<bool>,
) -> Result<Vec<SystemImage>, String> {
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    sdk::check_sdk_tools(&sdk_path)?;
    if force_refresh == Some(true) {
        sdk::invalidate_image_cache();
    }
    tauri::async_runtime::spawn_blocking(move || sdk::list_available_images(&sdk_path))
        .await
        .map_err(error)?
}

#[tauri::command]
async fn install_system_image_cmd(
    app: tauri::AppHandle,
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    package: String,
) -> Result<(), String> {
    if !service::package(&package) {
        return Err("Invalid package".into());
    }
    let is_core_tool = matches!(
        package.as_str(),
        "cmdline-tools;latest" | "platform-tools" | "emulator"
    );
    let sdk_path = {
        let mut cfg = config.lock().map_err(error)?;
        if let Some(ref p) = cfg.sdk_path {
            if !p.trim().is_empty() {
                PathBuf::from(p)
            } else if is_core_tool {
                let def = sdk::default_sdk_dir()
                    .ok_or("Could not determine default Android SDK location")?;
                cfg.sdk_path = Some(def.to_string_lossy().to_string());
                config::save(&paths::config_file(), &cfg)?;
                def
            } else {
                return Err("SDK not configured".into());
            }
        } else if is_core_tool {
            let def =
                sdk::default_sdk_dir().ok_or("Could not determine default Android SDK location")?;
            cfg.sdk_path = Some(def.to_string_lossy().to_string());
            config::save(&paths::config_file(), &cfg)?;
            def
        } else {
            return Err("SDK not configured".into());
        }
    };
    if !is_core_tool {
        sdk::check_sdk_tools(&sdk_path)?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        sdk::install_system_image(&app, &sdk_path, &package)
    })
    .await
    .map_err(error)?
}

// ── Device CRUD ──
#[tauri::command]
async fn list_devices(store: tauri::State<'_, Arc<DeviceStore>>) -> Res<Vec<Device>> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.list())
        .await
        .map_err(error)?
}
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn create_device(
    state: State<'_>,
    name: String,
    api_level: u8,
    api_id: Option<String>,
    abi: String,
    tag: String,
    fingerprint_profile: Option<String>,
    hardware_keyboard: Option<bool>,
    ram_mb: Option<u32>,
    cpu_cores: Option<u8>,
    disk_gb: Option<u16>,
    gpu_mode: Option<String>,
) -> Res<Value> {
    perform(
        state,
        "create".into(),
        String::new(),
        json!({
            "name": name,
            "api_level": api_level,
            "api_id": api_id,
            "abi": abi,
            "tag": tag,
            "fingerprint_profile": fingerprint_profile,
            "hardware_keyboard": hardware_keyboard,
            "ram_mb": ram_mb,
            "cpu_cores": cpu_cores,
            "disk_gb": disk_gb,
            "gpu_mode": gpu_mode
        }),
    )
    .await
}

// ── ADB ──
#[tauri::command]
async fn adb_shell(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    cmd: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .unwrap()
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || adb_bridge::shell(&sdk_path, &serial, &cmd))
        .await
        .map_err(error)?
}

#[tauri::command]
async fn install_apk(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    apk_path: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .unwrap()
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || {
        adb_bridge::install_apk(&sdk_path, &serial, &apk_path)
    })
    .await
    .map_err(error)?
}

// ── Proxy ──
#[tauri::command]
async fn set_device_proxy(
    state: State<'_>,
    id: String,
    host: String,
    port: u16,
    enabled: bool,
) -> Res<Value> {
    perform(
        state,
        "proxy".into(),
        id,
        json!({"host":host,"port":port,"enabled":enabled}),
    )
    .await
}
#[tauri::command]
async fn enable_proxy(
    proxy_store: tauri::State<'_, Arc<ProxyStore>>,
    id: String,
) -> Result<Option<ProxyConfig>, String> {
    let proxy_store = proxy_store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || Ok(proxy_store.get(&id)))
        .await
        .map_err(error)?
}

// ── Profiles ──
#[tauri::command]
async fn list_profiles() -> Result<Vec<FingerprintProfile>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let dir = paths::profiles_dir();
        let list = fingerprint::list_profiles(&dir);
        if list.is_empty() {
            paths::ensure_default_profiles();
            return fingerprint::list_profiles(&dir);
        }
        list
    })
    .await
    .map_err(error)
}

#[tauri::command]
async fn create_profile(profile: FingerprintProfile) -> Result<FingerprintProfile, String> {
    tauri::async_runtime::spawn_blocking(move || {
        fingerprint::save_profile(&paths::profiles_dir(), &profile)?;
        Ok(profile)
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn delete_profile(name: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        fingerprint::delete_profile(&paths::profiles_dir(), &name)
    })
    .await
    .map_err(error)?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn set_device_identity(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    device_id: String,
    imei: Option<String>,
    imei2: Option<String>,
    meid: Option<String>,
    phone_number: Option<String>,
    sim_operator: Option<String>,
    sim_operator_name: Option<String>,
    sim_country: Option<String>,
    sim_serial: Option<String>,
) -> Result<(), String> {
    let dev = store.get(&device_id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    let store_c = store.inner().clone();
    let device_id_c = device_id.clone();

    tauri::async_runtime::spawn_blocking(move || {
        // Restart adbd as root (google_apis only); Magisk `su` is the fallback for
        // Play Store images where `adb root` is refused.
        let _ = adb_bridge::adb_root(&sdk_path, &serial);
        let use_magisk = adb_bridge::has_magisk(&sdk_path, &serial);
        let set_prop = |key: &str, value: &str| -> Result<(), String> {
            if use_magisk {
                adb_bridge::magisk_resetprop(&sdk_path, &serial, key, value)
            } else {
                adb_bridge::setprop(&sdk_path, &serial, key, value)
            }
        };

        if let Some(v) = &imei {
            set_prop("persist.radio.imei", v)?;
        }
        if let Some(v) = &imei2 {
            set_prop("persist.radio.imei2", v)?;
        }
        if let Some(v) = &meid {
            set_prop("persist.radio.meid", v)?;
        }
        if let Some(v) = &phone_number {
            set_prop("gsm.sim.phone_number", v)?;
        }
        if let Some(v) = &sim_operator {
            set_prop("gsm.sim.operator.numeric", v)?;
            set_prop("gsm.operator.numeric", v)?;
        }
        if let Some(v) = &sim_operator_name {
            set_prop("gsm.sim.operator.alpha", v)?;
            set_prop("gsm.operator.alpha", v)?;
        }
        if let Some(v) = &sim_country {
            set_prop("gsm.sim.operator.iso-country", v)?;
            set_prop("gsm.operator.iso-country", v)?;
        }
        if let Some(v) = &sim_serial {
            set_prop("gsm.sim.serial", v)?;
        }

        // Persist edited identity fields so they are re-applied on future boots.
        if let Some(mut d) = store_c.get(&device_id_c) {
            if imei.is_some() {
                d.identity.imei = imei;
            }
            if imei2.is_some() {
                d.identity.imei2 = imei2;
            }
            if meid.is_some() {
                d.identity.meid = meid;
            }
            if phone_number.is_some() {
                d.identity.phone_number = phone_number;
            }
            if sim_operator.is_some() {
                d.identity.sim_operator_numeric = sim_operator;
            }
            if sim_operator_name.is_some() {
                d.identity.sim_operator_alpha = sim_operator_name.clone();
                d.identity.carrier_name = sim_operator_name;
            }
            if sim_country.is_some() {
                d.identity.iso_country = sim_country;
            }
            if sim_serial.is_some() {
                d.identity.iccid = sim_serial;
            }
            let _ = store_c.update(&d);
        }

        Ok(())
    })
    .await
    .map_err(error)?
}

// ── Extras: Recording, Clipboard, GPS, Logcat ──
#[tauri::command]
async fn start_screen_record(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    rec_store: tauri::State<'_, Arc<RecordingStore>>,
    id: String,
) -> Result<(), String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let rec_store = rec_store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        extras::start_recording(&sdk_path, &serial, &id, &rec_store)
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn stop_screen_record(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    rec_store: tauri::State<'_, Arc<RecordingStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let local_dir = paths::media()?;
    let rec_store = rec_store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        extras::stop_recording(&sdk_path, &serial, &id, &rec_store, &local_dir)
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn clipboard_sync(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    direction: String,
    text: Option<String>,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || {
        extras::sync_clipboard(&sdk_path, &serial, &direction, text.as_deref())
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn gps_set(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    lat: f64,
    lon: f64,
) -> Result<(), String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || extras::set_gps(&sdk_path, &serial, lat, lon))
        .await
        .map_err(error)?
}

// ── API Server ──
#[tauri::command]
async fn start_api_server(
    api_state: tauri::State<'_, Arc<api_server::AppState>>,
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    port: u16,
) -> Result<String, String> {
    let api_state = api_state.inner().clone();
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        api_server::start_api_server(api_state, port)?;
        let token = config.lock().map_err(error)?.api_token.clone();
        Ok(format!(
            "API server started on port {port}.\nAuth header required: x-api-token: {token}"
        ))
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn stop_api_server() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(api_server::stop_api_server)
        .await
        .map_err(error)??;
    Ok("API server stopped".to_string())
}

// ── File Explorer ──

#[tauri::command]
async fn list_files(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    path: String,
) -> Result<Vec<FileEntry>, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || {
        let quoted_path = path.replace('\'', "'\\''");
        let output = adb_bridge::shell(&sdk_path, &serial, &format!("ls -la '{}'", quoted_path))?;
        let mut entries = Vec::new();
        for line in output.lines() {
            if line.starts_with("total ") {
                continue;
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 7 {
                continue;
            }
            let perms = parts[0].to_string();
            let is_dir = perms.starts_with('d');
            let size: u64 = parts[4].parse().unwrap_or(0);
            let name_start = if parts[5].contains('-') { 7 } else { 8 };
            if parts.len() <= name_start {
                continue;
            }
            let name_raw = parts[name_start..].join(" ");
            let name = match name_raw.find(" -> ") {
                Some(idx) => name_raw[..idx].to_string(),
                None => name_raw,
            };
            entries.push(FileEntry {
                name,
                is_dir,
                size,
                permissions: perms,
            });
        }
        Ok(entries)
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn pull_file(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    remote_path: String,
    local_path: String,
) -> Result<(), String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || {
        adb_bridge::pull(&sdk_path, &serial, &remote_path, &local_path)
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn push_file(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    local_path: String,
    remote_path: String,
) -> Result<(), String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    tauri::async_runtime::spawn_blocking(move || {
        adb_bridge::push(&sdk_path, &serial, &local_path, &remote_path)
    })
    .await
    .map_err(error)?
}

// ── Host File Explorer ──

#[tauri::command]
async fn list_host_files(path: String) -> Result<Vec<FileEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir_path = std::path::Path::new(&path);
        if !dir_path.exists() {
            return Err(format!("Path does not exist: {}", path));
        }
        if !dir_path.is_dir() {
            return Err(format!("Not a directory: {}", path));
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir_path).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let permissions = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = meta.permissions().mode() & 0o777;
                    format!(
                        "{}{}{}{}{}{}{}{}{}{}",
                        if meta.is_dir() { 'd' } else { '-' },
                        if mode & 0o400 != 0 { 'r' } else { '-' },
                        if mode & 0o200 != 0 { 'w' } else { '-' },
                        if mode & 0o100 != 0 { 'x' } else { '-' },
                        if mode & 0o040 != 0 { 'r' } else { '-' },
                        if mode & 0o020 != 0 { 'w' } else { '-' },
                        if mode & 0o010 != 0 { 'x' } else { '-' },
                        if mode & 0o004 != 0 { 'r' } else { '-' },
                        if mode & 0o002 != 0 { 'w' } else { '-' },
                        if mode & 0o001 != 0 { 'x' } else { '-' },
                    )
                }
                #[cfg(not(unix))]
                {
                    if meta.is_dir() {
                        "drwxr-xr-x".to_string()
                    } else {
                        "-rw-r--r--".to_string()
                    }
                }
            };
            entries.push(FileEntry {
                name: entry.file_name().to_string_lossy().to_string(),
                is_dir: meta.is_dir(),
                size: meta.len(),
                permissions,
            });
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        Ok(entries)
    })
    .await
    .map_err(error)?
}

// ── Device Extras: Android ID, WiFi MAC, Timezone, Locale ──

#[tauri::command]
async fn set_device_extras(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    android_id: Option<String>,
    wifi_mac: Option<String>,
    timezone: Option<String>,
    locale: Option<String>,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    let store_c = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut applied = vec![];

        let use_magisk = adb_bridge::has_magisk(&sdk_path, &serial);
        let run = |cmd: &str| -> Result<String, String> {
            if use_magisk {
                adb_bridge::su_shell(&sdk_path, &serial, cmd)
            } else {
                adb_bridge::shell(&sdk_path, &serial, cmd)
            }
        };

        if let Some(ref aid) = android_id {
            run(&format!("settings put secure android_id {}", aid))?;
            applied.push(format!("Android ID → {}", aid));
        }

        if let Some(ref mac) = wifi_mac {
            let mac_cmd = format!(
                "ip link set wlan0 address {mac} 2>/dev/null || ip link set eth0 address {mac}",
                mac = mac
            );
            run(&mac_cmd)?;
            applied.push(format!("WiFi MAC → {}", mac));
        }

        if let Some(ref tz) = timezone {
            run(&format!("settings put global time_zone '{}'", tz))?;
            if use_magisk {
                let _ =
                    adb_bridge::magisk_resetprop(&sdk_path, &serial, "persist.sys.timezone", tz);
            } else {
                let _ = adb_bridge::setprop(&sdk_path, &serial, "persist.sys.timezone", tz);
            }
            applied.push(format!("Timezone → {}", tz));
        }

        if let Some(ref loc) = locale {
            let _ = run(&format!("settings put system system_locales '{}'", loc));
            let _ = run(&format!("settings put system locale '{}'", loc));
            let _ = run("am broadcast -a android.intent.action.LOCALE_CHANGED");
            applied.push(format!("Locale → {}", loc));
        }

        if applied.is_empty() {
            return Err("No values provided".into());
        }
        if let Some(mut d) = store_c.get(&id) {
            if let Some(v) = android_id {
                d.identity.android_id = Some(v);
            }
            if let Some(v) = wifi_mac {
                d.identity.wifi_mac = Some(v);
            }
            if let Some(v) = timezone {
                d.identity.timezone = Some(v);
            }
            if let Some(v) = locale {
                d.identity.locale = Some(v);
            }
            let _ = store_c.update(&d);
        }
        Ok(applied.join("\n"))
    })
    .await
    .map_err(error)?
}

// ── Root ──

#[tauri::command]
async fn toggle_root(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running to toggle root".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    let store = store.inner().clone();
    let root_enabled = dev.root_enabled;

    tauri::async_runtime::spawn_blocking(move || {
        if root_enabled {
            let adb = sdk::get_adb_path(&sdk_path);
            let out = sdk::new_command(&adb)
                .args(["-s", &serial, "unroot"])
                .output()
                .map_err(|e| format!("ADB error: {}", e))?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            if out.status.success()
                || stdout.contains("not running as root")
                || stdout.contains("restarting")
            {
                store.flag(&id, "root", false)?;
                Ok("Root disabled".to_string())
            } else {
                Err(format!("adb unroot failed: {}", stdout.trim()))
            }
        } else {
            let adb = sdk::get_adb_path(&sdk_path);
            let output = sdk::new_command(&adb)
                .args(["-s", &serial, "root"])
                .output()
                .map_err(|e| format!("ADB error: {}", e))?;

            let out = String::from_utf8_lossy(&output.stdout);
            let err = String::from_utf8_lossy(&output.stderr);
            let combined = format!("{}{}", out, err).to_lowercase();

            if combined.contains("already running as root") || output.status.success() {
                store.flag(&id, "root", true)?;
                Ok("Root enabled (adb root — ADB daemon runs as root)".to_string())
            } else if combined.contains("cannot run as root")
                || combined.contains("production build")
                || combined.contains("not allowed")
            {
                Err("adb root is not supported on this system image.\n\n\
                    ✓ Use a 'google_apis' (non-Play Store) system image for adb root.\n\
                    ✓ For Play Store images, use 'Magisk Root' instead."
                    .to_string())
            } else {
                Err(format!(
                    "adb root failed.\n\nOutput: {}\n\nTip: Use a 'google_apis' (non-Play Store) system image.",
                    combined.trim()
                ))
            }
        }
    })
    .await
    .map_err(error)?
}

// ── System Disk Mode ──

#[tauri::command]
async fn toggle_writable_system(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running to change system disk mode".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    let store = store.inner().clone();
    let writable_system = dev.writable_system;
    let port = dev.port;

    tauri::async_runtime::spawn_blocking(move || {
        let adb = sdk::get_adb_path(&sdk_path);
        if writable_system {
            emulator::command(
                &sdk_path,
                port,
                &["shell", "mount", "-o", "remount,ro", "/system"],
            )?;
            store.flag(&id, "writable_system", false)?;
            Ok("System disk set to read-only".to_string())
        } else {
            let root_out = sdk::new_command(&adb)
                .args(["-s", &serial, "root"])
                .output()
                .map_err(|e| format!("adb root error: {}", e))?;

            let root_stdout = String::from_utf8_lossy(&root_out.stdout);
            if !root_out.status.success()
                && !root_stdout.contains("already running as root")
                && !root_stdout.contains("restarting adbd as root")
            {
                return Err(
                    "Root required for writable system. Use a google_apis (non-Play Store) system image and enable root first.".to_string()
                );
            }

            std::thread::sleep(std::time::Duration::from_millis(800));

            let remount_out = sdk::new_command(&adb)
                .args(["-s", &serial, "remount"])
                .output()
                .map_err(|e| format!("adb remount error: {}", e))?;

            if !remount_out.status.success() {
                let stderr = String::from_utf8_lossy(&remount_out.stderr);
                return Err(format!("adb remount failed: {}", stderr));
            }
            store.flag(&id, "writable_system", true)?;
            store.flag(&id, "root", true)?;
            Ok("System disk set to writable (changes are runtime only — reboot resets)".to_string())
        }
    })
    .await
    .map_err(error)?
}

// ── rootAVD (Magisk) integration ──

#[tauri::command]
async fn root_with_magisk(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running to root with Magisk (rootAVD needs adb to install Magisk and reboot)".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let store = store.inner().clone();

    tauri::async_runtime::spawn_blocking(move || {
        let avd_dir = store.devices_dir.join(&dev.id);
        let config_ini = avd_dir.join("config.ini");

        let ini_content = std::fs::read_to_string(&config_ini)
            .map_err(|e| format!("Cannot read config.ini: {}", e))?;

        let image_sysdir = ini_content
            .lines()
            .find(|l| {
                let t = l.trim();
                t.starts_with("image.sysdir.1") && t[14..].trim_start().starts_with('=')
            })
            .and_then(|l| l.split_once('=').map(|x| x.1))
            .map(|v| v.trim().to_string())
            .ok_or_else(|| {
                format!(
                    "Cannot find image.sysdir.1 in config.ini.\nPath: {}\nContent preview: {}",
                    config_ini.display(),
                    ini_content.lines().take(10).collect::<Vec<_>>().join(" | ")
                )
            })?;

        let ramdisk = sdk_path.join(&image_sysdir).join("ramdisk.img");
        if !ramdisk.exists() {
            return Err(format!("ramdisk.img not found at: {}", ramdisk.display()));
        }

        let ramdisk_rel = format!("{}ramdisk.img", image_sysdir);

        #[cfg(target_os = "windows")]
        let script_name = "rootAVD.bat";
        #[cfg(not(target_os = "windows"))]
        let script_name = "rootAVD.sh";

        let res_dir = paths::resource_dir();
        let exe_dir = std::env::current_exe()
            .unwrap_or_default()
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();

        let mut candidates: Vec<PathBuf> = vec![
            PathBuf::from("../src-tauri/rootAVD").join(script_name),
            PathBuf::from("src-tauri/rootAVD").join(script_name),
            exe_dir.join("rootAVD").join(script_name),
        ];
        if let Some(ref rd) = res_dir {
            candidates.push(rd.join("rootAVD").join(script_name));
        }

        let rootavd = candidates.iter().find(|p| p.exists()).ok_or_else(|| {
            format!(
                "{} not found. Candidates checked:\n{}",
                script_name,
                candidates
                    .iter()
                    .map(|p| format!("  {}", p.display()))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })?;

        let rootavd_abs = dunce::canonicalize(rootavd).unwrap_or_else(|_| rootavd.clone());
        let rootavd_dir = rootavd_abs.parent().unwrap_or(std::path::Path::new("."));

        #[cfg(target_os = "windows")]
        let output = sdk::new_command("cmd")
            .args(["/c", rootavd_abs.to_str().unwrap_or_default()])
            .arg(&ramdisk_rel)
            .current_dir(rootavd_dir)
            .output()
            .map_err(|e| format!("rootAVD execution error: {}", e))?;

        #[cfg(not(target_os = "windows"))]
        let output = sdk::new_command("bash")
            .arg(&rootavd_abs)
            .arg(&ramdisk_rel)
            .current_dir(rootavd_dir)
            .output()
            .map_err(|e| format!("rootAVD execution error: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if output.status.success() || stdout.contains("Magisk") || stdout.contains("patched") {
            store.event("Waiting for emulator shutdown");
            Ok(format!(
                "Magisk patched into ramdisk.img ✓\n\n\
                Next steps:\n\
                1. Start this device (Cold Boot)\n\
                2. Open the Magisk app once — it may ask 'Requires Additional Setup' (reboot if so)\n\
                3. Root is active — apps can request su\n\n\
                This system image is shared. All devices using the same image are affected.\n\n\
                Image: {}",
                ramdisk.display()
            ))
        } else {
            Err(format!(
                "rootAVD failed (exit: {:?})\n\nstdout:\n{}\nstderr:\n{}",
                output.status.code(),
                stdout,
                stderr
            ))
        }
    })
    .await
    .map_err(error)?
}

// ── Root hiding (Magisk denylist) ──

#[tauri::command]
async fn hide_root(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    packages: Vec<String>,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running to configure root hiding".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    tauri::async_runtime::spawn_blocking(move || {
        adb_bridge::hide_root_core(&sdk_path, &serial, &packages)
    })
    .await
    .map_err(error)?
}

// ── Screenshot ──

#[tauri::command]
async fn take_screenshot(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running to take a screenshot".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let out = paths::media()?.join(format!("{}_{}.png", id, stamp));
    tauri::async_runtime::spawn_blocking(move || {
        adb_bridge::screenshot(&sdk_path, &serial, &out.to_string_lossy())?;
        Ok(out.to_string_lossy().to_string())
    })
    .await
    .map_err(error)?
}

// ── Install Magisk Manager APK ──

#[tauri::command]
async fn install_magisk_apk(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running to install Magisk app".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);

    tauri::async_runtime::spawn_blocking(move || {
        let res_dir = paths::resource_dir();
        let exe_dir = std::env::current_exe()
            .unwrap_or_default()
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();

        let mut zip_candidates = vec![
            PathBuf::from("../src-tauri/rootAVD/Magisk.zip"),
            PathBuf::from("src-tauri/rootAVD/Magisk.zip"),
            exe_dir.join("rootAVD/Magisk.zip"),
        ];
        if let Some(ref rd) = res_dir {
            zip_candidates.push(rd.join("rootAVD/Magisk.zip"));
        }
        let magisk_zip = zip_candidates
            .iter()
            .find(|p| p.exists())
            .ok_or("Magisk.zip not found")?;

        let tmp_apk = std::env::temp_dir().join("Magisk.apk");
        std::fs::copy(magisk_zip, &tmp_apk).map_err(|e| format!("Failed to copy Magisk: {}", e))?;

        let result = adb_bridge::install_apk(&sdk_path, &serial, &tmp_apk.to_string_lossy())?;
        let _ = std::fs::remove_file(&tmp_apk);

        Ok(format!("Magisk Manager installed ✓\n{}", result.trim()))
    })
    .await
    .map_err(error)?
}

// ── Config ──
#[tauri::command]
async fn get_config(config: tauri::State<'_, Arc<Mutex<Config>>>) -> Result<Config, String> {
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || Ok(config.lock().map_err(error)?.clone()))
        .await
        .map_err(error)?
}

#[tauri::command]
async fn set_sdk_path(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    config_path_state: tauri::State<'_, PathBuf>,
    path: String,
) -> Result<(), String> {
    let config = config.inner().clone();
    let config_path_state = config_path_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = config.lock().map_err(error)?;
        let mut cfg = guard.clone();
        cfg.sdk_path = Some(path);
        config::save(&config_path_state, &cfg)?;
        *guard = cfg;
        sdk::invalidate_image_cache();
        Ok(())
    })
    .await
    .map_err(error)?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn update_config(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    config_path: tauri::State<'_, PathBuf>,
    sdk_path: Option<String>,
    devices_dir: Option<String>,
    api_server_port: Option<u16>,
    default_headless: Option<bool>,
    auto_start_api: Option<bool>,
    default_api_level: Option<u8>,
    default_abi: Option<String>,
    default_tag: Option<String>,
) -> Result<(), String> {
    let config = config.inner().clone();
    let config_path = config_path.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = config.lock().map_err(error)?;
        let mut cfg = guard.clone();
        if let Some(v) = sdk_path {
            cfg.sdk_path = if v.trim().is_empty() {
                sdk::detect_sdk().map(|p| p.to_string_lossy().into())
            } else {
                Some(v)
            };
            sdk::invalidate_image_cache();
        }
        if let Some(v) = devices_dir {
            if v != "devices" && !PathBuf::from(&v).is_absolute() {
                return Err("Enter an absolute directory".into());
            }
            cfg.devices_dir = v;
        }
        if let Some(v) = api_server_port {
            if v == 0 {
                return Err("Choose a nonzero port".into());
            }
            cfg.api_server_port = v;
        }
        if let Some(v) = default_headless {
            cfg.default_headless = v;
        }
        if let Some(v) = auto_start_api {
            cfg.auto_start_api = v;
        }
        if let Some(v) = default_api_level {
            cfg.default_api_level = v;
        }
        if let Some(v) = default_abi {
            cfg.default_abi = v;
        }
        if let Some(v) = default_tag {
            cfg.default_tag = v;
        }
        config::save(&config_path, &cfg)?;
        *guard = cfg;
        Ok(())
    })
    .await
    .map_err(error)?
}

#[tauri::command]
async fn bypass_detection(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);
    tauri::async_runtime::spawn_blocking(move || bypass::bypass_detection(&sdk_path, &serial))
        .await
        .map_err(error)?
}

// ── Cert Installer ──

#[tauri::command]
async fn install_cert(
    config: tauri::State<'_, Arc<Mutex<Config>>>,
    store: tauri::State<'_, Arc<DeviceStore>>,
    id: String,
    cert_path: String,
) -> Result<String, String> {
    let dev = store.get(&id).ok_or("Device not found")?;
    if dev.status != "running" {
        return Err("Device must be running".into());
    }
    let sdk_path = PathBuf::from(
        config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .ok_or("SDK not configured")?,
    );
    let serial = format!("emulator-{}", dev.port);

    tauri::async_runtime::spawn_blocking(move || {
        let adb = sdk::get_adb_path(&sdk_path);
        let cert_file = std::path::Path::new(&cert_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or("Invalid cert path")?;

        let root_out = sdk::new_command(&adb)
            .args(["-s", &serial, "root"])
            .output()
            .map_err(|e| format!("adb root error: {}", e))?;
        if !root_out.status.success() {
            return Err(format!(
                "adb root failed: {}",
                String::from_utf8_lossy(&root_out.stderr)
            ));
        }

        let remount_out = sdk::new_command(&adb)
            .args(["-s", &serial, "remount"])
            .output()
            .map_err(|e| format!("adb remount error: {}", e))?;
        if !remount_out.status.success() {
            return Err(format!(
                "adb remount failed: {}. Device must be rooted.",
                String::from_utf8_lossy(&remount_out.stderr)
            ));
        }

        let push_out = sdk::new_command(&adb)
            .args([
                "-s",
                &serial,
                "push",
                &cert_path,
                &format!("/sdcard/{}", cert_file),
            ])
            .output()
            .map_err(|e| format!("adb push error: {}", e))?;
        if !push_out.status.success() {
            return Err(format!(
                "adb push failed: {}",
                String::from_utf8_lossy(&push_out.stderr)
            ));
        }

        let hash_cmd = format!(
            "openssl x509 -subject_hash_old -noout -in /sdcard/{} 2>/dev/null",
            cert_file
        );
        let hash_out = sdk::new_command(&adb)
            .args(["-s", &serial, "shell", &hash_cmd])
            .output()
            .map_err(|e| format!("hash compute error: {}", e))?;
        let hash = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();

        let dest_name = if hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            format!("{}.0", hash)
        } else {
            eprintln!("Warning: could not compute cert hash (openssl unavailable?). Using original filename.");
            cert_file.clone()
        };

        let cp_out = sdk::new_command(&adb)
            .args([
                "-s",
                &serial,
                "shell",
                "cp",
                &format!("/sdcard/{}", cert_file),
                &format!("/system/etc/security/cacerts/{}", dest_name),
            ])
            .output()
            .map_err(|e| format!("adb shell cp error: {}", e))?;
        if !cp_out.status.success() {
            return Err(format!(
                "copy cert failed: {}",
                String::from_utf8_lossy(&cp_out.stderr)
            ));
        }

        let chmod_out = sdk::new_command(&adb)
            .args([
                "-s",
                &serial,
                "shell",
                "chmod",
                "644",
                &format!("/system/etc/security/cacerts/{}", dest_name),
            ])
            .output()
            .map_err(|e| format!("adb shell chmod error: {}", e))?;
        if !chmod_out.status.success() {
            return Err(format!(
                "chmod failed: {}",
                String::from_utf8_lossy(&chmod_out.stderr)
            ));
        }

        let ro_out = sdk::new_command(&adb)
            .args([
                "-s",
                &serial,
                "shell",
                "mount",
                "-o",
                "remount,ro",
                "/system",
            ])
            .output()
            .map_err(|e| format!("adb shell mount ro error: {}", e))?;
        if !ro_out.status.success() {
            return Err(format!(
                "remount ro failed: {}",
                String::from_utf8_lossy(&ro_out.stderr)
            ));
        }

        let _ = sdk::new_command(&adb)
            .args([
                "-s",
                &serial,
                "shell",
                "rm",
                &format!("/sdcard/{}", cert_file),
            ])
            .output();

        Ok(format!(
            "Certificate installed as {} in /system/etc/security/cacerts/",
            dest_name
        ))
    })
    .await
    .map_err(error)?
}

fn main() {
    if std::env::args().any(|a| a == "--mcp-stdio") {
        if let Err(msg) = mcp::run_stdio_bridge() {
            eprintln!("{msg}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(msg) = run() {
        eprintln!("{msg}");
        tauri::Builder::default()
            .plugin(tauri_plugin_dialog::init())
            .setup(move |app| {
                use tauri_plugin_dialog::DialogExt;
                app.dialog()
                    .message(msg)
                    .title("Soalth library error")
                    .blocking_show();
                app.handle().exit(1);
                Ok(())
            })
            .run(tauri::generate_context!())
            .expect("Error dialog");
    }
}
fn run() -> Res<()> {
    paths::ensure_default_profiles();

    let config_path = paths::config_file();
    let mut cfg = config::load(&config_path)?;

    if cfg.sdk_path.is_none() {
        if let Some(detected) = sdk::detect_sdk() {
            cfg.sdk_path = Some(detected.to_string_lossy().to_string());
            config::save(&config_path, &cfg)?;
        }
    }

    let devices_dir = if cfg.devices_dir != Config::default().devices_dir {
        PathBuf::from(&cfg.devices_dir)
    } else {
        paths::devices_dir()
    };

    let store = Arc::new(DeviceStore::new(devices_dir)?);

    let emu_store = Arc::new(EmulatorStore::default());
    let rec_store = Arc::new(RecordingStore::new());
    let proxy_store = Arc::new(ProxyStore::new(paths::proxies_file())?);

    let shared_config: Arc<Mutex<Config>> = Arc::new(Mutex::new(cfg));

    let api_state = Arc::new(api_server::AppState {
        device_store: store.clone(),
        emulator_store: emu_store.clone(),
        config: shared_config.clone(),
        proxy_store: proxy_store.clone(),
        rec_store: rec_store.clone(),
        app_handle: Mutex::new(None),
        identity_state: Arc::new(Mutex::new(std::collections::HashMap::new())),
    });

    {
        let c = shared_config.lock().unwrap();
        if c.auto_start_api {
            let port = c.api_server_port;
            drop(c);
            if let Err(e) = api_server::start_api_server(api_state.clone(), port) {
                store.event(&e)
            }
        }
    }

    // Synchronously reconcile any orphaned Soalth AVDs & dangling pointers before the UI or
    // MCP server serves its very first request so the library is never stale on launch.
    let _ = api_state.reconcile_orphans_on_startup();
    let shutdown_state = api_state.clone();
    api_state.clone().monitor();
    let app = tauri::Builder::default()
        .setup(studio::setup)
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .manage(shared_config)
        .manage(config_path)
        .manage(store)
        .manage(emu_store)
        .manage(rec_store)
        .manage(api_state)
        .manage(proxy_store)
        .invoke_handler(tauri::generate_handler![
            operation,
            studio::studio,
            studio::open_display_window,
            studio::upgrade,
            list_available_images_cmd,
            install_system_image_cmd,
            list_devices,
            create_device,
            adb_shell,
            install_apk,
            set_device_proxy,
            enable_proxy,
            list_profiles,
            create_profile,
            delete_profile,
            set_device_identity,
            start_screen_record,
            stop_screen_record,
            clipboard_sync,
            gps_set,
            start_api_server,
            stop_api_server,
            get_config,
            set_sdk_path,
            update_config,
            list_files,
            pull_file,
            push_file,
            set_device_extras,
            toggle_root,
            toggle_writable_system,
            root_with_magisk,
            install_magisk_apk,
            hide_root,
            take_screenshot,
            bypass_detection,
            install_cert,
            list_host_files,
        ])
        .build(tauri::generate_context!())
        .map_err(error)?;

    app.run(move |app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            shutdown_state.shutdown_all(Some(app_handle));
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests;
