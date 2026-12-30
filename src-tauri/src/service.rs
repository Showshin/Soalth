use crate::{
    adb_bridge,
    api_server::AppState,
    avd_manager::{self, HardwareOptions},
    device::{error, Device, Res},
    emulator::{self, command, SpawnOptions},
    fingerprint, library as lib, paths, sdk,
    set_proxy::ProxyConfig,
};
use serde_json::{json, Value as V};
use std::{
    fs,
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tauri::Emitter;

fn text<'a>(v: &'a V, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn part(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}
pub fn package(s: &str) -> bool {
    let parts: Vec<_> = s.split(';').collect();
    matches!(
        parts.as_slice(),
        ["platform-tools"] | ["emulator"] | ["cmdline-tools", "latest"]
    ) || matches!(parts.as_slice(), ["system-images", api, tag, abi] if crate::downloader::parse_api_segment(api).is_some() && part(tag) && part(abi))
}
impl AppState {
    pub fn emit_progress(
        &self,
        id: &str,
        op: &str,
        stage: &str,
        percent: Option<u8>,
        detail: &str,
    ) {
        if let Ok(guard) = self.app_handle.lock() {
            if let Some(app) = guard.as_ref() {
                let _ = app.emit(
                    "operation-progress",
                    json!({
                        "id": id,
                        "op": op,
                        "stage": stage,
                        "percent": percent,
                        "detail": detail,
                    }),
                );
            }
        }
    }

    pub fn emit_devices_changed(&self) {
        if let Ok(guard) = self.app_handle.lock() {
            if let Some(app) = guard.as_ref() {
                let _ = app.emit("devices-changed", json!(true));
            }
        }
    }

    pub fn sdk(&self) -> Res<PathBuf> {
        self.config
            .lock()
            .map_err(error)?
            .sdk_path
            .as_ref()
            .map(PathBuf::from)
            .ok_or("Configure Android SDK first".into())
    }
    pub fn device(&self, id: &str) -> Res<Device> {
        self.device_store.get(id).ok_or("Device not found".into())
    }

    /// Forgiving lookup for MCP/API callers that may pass display name (e.g. `"SoAlth"`),
    /// AVD name (`"soalth_soalth"`), or mixed-case ID instead of canonical `id` (`"soalth"`).
    pub fn resolve_device_id(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.device_store.get(trimmed).is_some() {
            return Some(trimmed.to_string());
        }
        let sanitized = avd_manager::sanitize_id(trimmed);
        if !sanitized.is_empty() && self.device_store.get(&sanitized).is_some() {
            return Some(sanitized);
        }
        let list = self.device_store.list().ok()?;
        list.into_iter()
            .find(|d| {
                d.id.eq_ignore_ascii_case(trimmed)
                    || d.display_name.eq_ignore_ascii_case(trimmed)
                    || d.avd_name.eq_ignore_ascii_case(trimmed)
            })
            .map(|d| d.id)
    }

    fn clear_identity_state(&self, id: &str) {
        if let Ok(mut st) = self.identity_state.lock() {
            st.retain(|k, _| !k.starts_with(&format!("{id}:")));
        }
    }
    pub fn execute(&self, op: &str, id: &str, v: V) -> Res<V> {
        if self.emulator_store.is_shutting_down() {
            return Err("Soalth is shutting down".into());
        }
        let ticket = lib::CANCEL.load(Ordering::Relaxed);
        // Per-device locking: different devices can start/stop/create concurrently without stalling each other.
        let lock_key = if id.is_empty() {
            format!("__op_{op}")
        } else {
            id.to_string()
        };
        let lock = self.emulator_store.lock_for(&lock_key)?;
        let _guard = lock.lock().map_err(error)?;
        lib::check(ticket)?;
        lib::PROGRESS.store(0, Ordering::Relaxed);
        lib::PROGRESS_TOTAL.store(0, Ordering::Relaxed);
        let result = self.perform(op, id, v, ticket);
        if result.is_ok() && op == "stop" {
            if let Ok(d) = self.device(id) {
                if self
                    .device_store
                    .preferences(id, None)
                    .is_ok_and(|p| p["automatic"].as_bool() == Some(true))
                {
                    self.emit_progress(id, "stop", "Auto-backing up device…", Some(85), "");
                    if let Err(e) = lib::auto_backup(&self.device_store, &d, ticket) {
                        self.device_store.event(&format!("Backup {id}: {e}"));
                        self.emit_progress(id, op, "Done", Some(100), "");
                        self.emit_devices_changed();
                        return Err(format!("Stopped. Automatic backup failed: {e}"));
                    }
                }
            }
        }
        self.emit_progress(id, op, "Done", Some(100), "");
        self.emit_devices_changed();
        self.device_store.event(&format!(
            "{op} {id} • {}",
            result.as_ref().err().map(String::as_str).unwrap_or("OK")
        ));
        result
    }
    fn perform(&self, op: &str, id: &str, v: V, ticket: u64) -> Res<V> {
        let s = &self.device_store;
        let name = text(&v, "name");
        let path = PathBuf::from(text(&v, "path"));
        let cfg = self.config.lock().map_err(error)?.clone();
        if op == "import" {
            if !path.is_absolute() {
                return Err("Choose an absolute path".into());
            }
            self.emit_progress("", "import", "Importing device…", Some(15), name);
            return Ok(json!(lib::import(s, name, &path, None, ticket)?));
        }
        if op == "recover" {
            if !crate::device::valid(id) || s.list()?.iter().any(|d| d.id == id) {
                return Err("Invalid recovery target".into());
            }
            let dir = s.devices_dir.join(id);
            lib::idle(&dir)?;
            let avd_name = format!("soalth_{id}");
            let pointer = lib::pointer(&avd_name)?;
            let content = fs::read_to_string(dir.join("config.ini")).map_err(error)?;
            let api_level = lib::api_from_ini(&content)?;
            lib::cleanup_dangling_pointer(&pointer, &s.devices_dir);
            if pointer.exists() {
                lib::verify(&pointer, &dir)?
            } else {
                avd_manager::register_avd_at_path(&avd_name, &dir)?
            }
            let d = Device {
                id: id.into(),
                display_name: id.into(),
                avd_name,
                profile: None,
                fingerprint_profile: None,
                api_level,
                status: "stopped".into(),
                port: 0,
                root_enabled: false,
                adb_enabled: true,
                writable_system: false,
                identity: Default::default(),
                created_at: chrono::Utc::now().to_rfc3339(),
            };
            s.insert(&d)?;
            return Ok(json!(d));
        }
        if op == "create" {
            self.emit_progress("", "create", "Validating configuration…", Some(15), name);
            let id = lib::available(s, name)?;
            let profile_query = v["fingerprint_profile"]
                .as_str()
                .or_else(|| v["profile"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let fp = if let Some(q) = profile_query {
                Some(fingerprint::resolve_profile(
                    &fingerprint::list_profiles(&paths::profiles_dir()),
                    q,
                )?)
            } else {
                None
            };
            let identity = fingerprint::build_identity(fp.as_ref(), &v, name)?;
            let sdk = self.sdk()?;
            sdk::check_sdk_tools(&sdk)?;
            let abi = v["abi"].as_str().unwrap_or(&cfg.default_abi);
            let tag = v["tag"].as_str().unwrap_or(&cfg.default_tag);
            if !part(abi) || !part(tag) {
                return Err("Invalid ABI or tag".into());
            }
            if !v["api_level"].is_null()
                && !v["api_level"]
                    .as_u64()
                    .is_some_and(|n| (1..=255).contains(&n))
            {
                return Err("Invalid API level".into());
            }
            let api_id_opt = v["api_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let level = api_id_opt
                .and_then(|raw| {
                    crate::downloader::parse_api_segment(&format!("android-{raw}"))
                        .map(|(major, _)| major)
                })
                .or_else(|| v["api_level"].as_u64()?.try_into().ok())
                .or_else(|| fp.as_ref().and_then(fingerprint::api_level))
                .unwrap_or(cfg.default_api_level);
            if !avd_manager::system_image_available(&sdk, level, api_id_opt, tag, abi) {
                let pkg_api = api_id_opt
                    .map(String::from)
                    .unwrap_or_else(|| level.to_string());
                return Err(format!(
                    "System image not installed: system-images;android-{pkg_api};{tag};{abi}. Call list_system_images then install_system_image(package=\"system-images;android-{pkg_api};{tag};{abi}\") first."
                ));
            }
            let hw_opts = HardwareOptions {
                ram_mb: v["ram_mb"].as_u64().and_then(|n| u32::try_from(n).ok()),
                cpu_cores: v["cpu_cores"].as_u64().and_then(|n| u8::try_from(n).ok()),
                disk_gb: v["disk_gb"].as_u64().and_then(|n| u16::try_from(n).ok()),
                gpu_mode: v["gpu_mode"].as_str().map(String::from),
            };
            let api_label = api_id_opt
                .map(|s| s.to_string())
                .unwrap_or_else(|| level.to_string());
            let hw_device_name = fp.as_ref().map(|p| avd_manager::sanitize_id(&p.name));
            let hw_manufacturer = fp.as_ref().map(|p| p.manufacturer.clone());
            self.emit_progress(
                &id,
                "create",
                "Creating AVD & optimizing hardware…",
                Some(45),
                &format!("API {api_label} · {abi}"),
            );
            let mut d = avd_manager::create_avd(
                &sdk,
                &id,
                name,
                level,
                api_id_opt,
                abi,
                tag,
                fp.as_ref().map(|p| p.name.clone()),
                fp.as_ref().map(|p| p.resolution_w),
                fp.as_ref().map(|p| p.resolution_h),
                fp.as_ref().map(|p| p.dpi),
                v["hardware_keyboard"].as_bool().unwrap_or(true),
                &hw_opts,
                hw_device_name.as_deref(),
                hw_manufacturer.as_deref(),
                &s.devices_dir,
            )?;
            d.identity = identity;
            self.emit_progress(&id, "create", "Registering device…", Some(90), name);
            s.insert(&d)?;
            return Ok(json!(d));
        }
        let mut d = self.device(id)?;
        let dir = s.devices_dir.join(id);
        if matches!(op, "clone" | "delete" | "export" | "resources" | "optimize") && d.port != 0 {
            return Err("Stop device first".into());
        }
        match op {
            "clone" => {
                self.emit_progress(id, "clone", "Cloning device files…", Some(20), name);
                return Ok(json!(lib::import(s, name, &dir, Some(d), ticket)?));
            }
            "export" => {
                if !path.is_absolute() {
                    return Err("Choose a backup directory".into());
                }
                self.emit_progress(id, "export", "Compressing backup archive…", Some(20), "");
                return Ok(json!(lib::export(s, &d, &path, ticket)?));
            }
            "edit" => {
                if !name.trim().is_empty() {
                    d.display_name = name.trim().into();
                    s.update(&d)?
                }
                return s.preferences(id, Some(v));
            }
            "resources" => {
                lib::idle(&dir)?;
                resources(&dir, v)?;
                return Ok(json!("Saved"));
            }
            "optimize" => {
                lib::idle(&dir)?;
                let summary = avd_manager::optimize_config_ini(&dir, d.api_level)?;
                return Ok(json!(summary));
            }
            "delete" => {
                self.emit_progress(id, "delete", "Checking device locks…", Some(25), "");
                lib::idle(&dir)?;
                let pointer = lib::pointer(&d.avd_name)?;
                if pointer.try_exists().map_err(error)? {
                    lib::verify(&pointer, &dir)?;
                }
                self.emit_progress(id, "delete", "Deleting device files…", Some(55), "");
                let trash = s.devices_dir.join(".trash");
                fs::create_dir_all(&trash).map_err(error)?;
                if trash.is_symlink() {
                    return Err("Invalid trash folder".into());
                }
                let dst = trash.join(format!("{id}-{}", chrono::Utc::now().timestamp_millis()));
                lib::rename_retry(&dir, &dst)?;
                let cleanup = (|| -> Res<()> {
                    self.proxy_store.save(id, None)?;
                    if pointer.exists() {
                        fs::remove_file(&pointer).map_err(error)?
                    }
                    s.remove(id)
                })();
                if let Err(e) = cleanup {
                    let _ = lib::rename_retry(&dst, &dir);
                    if !lib::pointer(&d.avd_name)?.exists() {
                        let _ = avd_manager::register_avd_at_path(&d.avd_name, &dir);
                    }
                    return Err(e);
                }
                self.emit_progress(id, "delete", "Freeing disk space…", Some(85), "");
                lib::remove_dir_retry(&dst)?;
                let _ = fs::remove_dir(&trash);
                return Ok(json!({"deleted":id,"permanent":true}));
            }
            _ => {}
        }
        let sdk = self.sdk()?;
        match op {
            "start" => {
                let cold_boot = v["cold_boot"].as_bool().unwrap_or(false);
                let headless = v["headless"].as_bool().unwrap_or(cfg.default_headless);
                let restart = v["restart"].as_bool().unwrap_or(false);
                let writable_system =
                    v["writable_system"].as_bool().unwrap_or(false) || d.identity.has_build_props();
                self.clear_identity_state(id);
                if d.port != 0 {
                    let child_alive = self
                        .emulator_store
                        .processes
                        .lock()
                        .ok()
                        .and_then(|mut m| {
                            m.get_mut(&d.id)
                                .map(|t| t.child.try_wait().ok().flatten().is_none())
                        })
                        .unwrap_or(false);
                    let stuck_or_restart = restart
                        || matches!(d.status.as_str(), "offline" | "unresponsive" | "failed");
                    let stale_port = !child_alive
                        && emulator::free(d.port)
                        && matches!(
                            d.status.as_str(),
                            "starting" | "booting" | "stopping" | "running"
                        );
                    if stuck_or_restart {
                        self.emit_progress(
                            id,
                            "start",
                            "Cleaning up previous session…",
                            Some(10),
                            &format!("Port {}", d.port),
                        );
                        self.emulator_store.stop(&sdk, &d, &dir, true)?;
                        d.reset();
                        s.update(&d)?;
                        self.emit_devices_changed();
                    } else if stale_port {
                        lib::clean_stale_locks(&dir);
                        d.reset();
                        s.update(&d)?;
                        self.emit_devices_changed();
                    } else {
                        if !headless {
                            if let Ok(guard) = self.app_handle.lock() {
                                if let Some(app) = guard.as_ref() {
                                    let app_c = app.clone();
                                    let id_c = d.id.clone();
                                    let name_c = d.display_name.clone();
                                    let port_c = d.port;
                                    let _ = app.run_on_main_thread(move || {
                                        let _ = crate::studio::open_display_window_for(
                                            &app_c, &id_c, &name_c, port_c,
                                        );
                                    });
                                }
                            }
                        }
                        let msg = match d.status.as_str() {
                            "running" => "Device is already running",
                            "starting" | "booting" => "Device is already starting",
                            _ => "Already active",
                        };
                        return Err(msg.into());
                    }
                }
                if !sdk::get_emulator_path(&sdk).is_file() {
                    return Err(
                        "Android Emulator binary not found in SDK. Install emulator in Workspace."
                            .into(),
                    );
                }
                self.emit_progress(id, "start", "Checking locks & config…", Some(20), "");
                lib::idle(&dir)?;
                lib::verify(&lib::pointer(&d.avd_name)?, &dir)?;
                self.emit_progress(id, "start", "Allocating emulator port…", Some(45), "");
                d.port = emulator::choose(&s.list()?)?;
                d.status = "starting".into();
                s.update(&d)?;
                self.emit_devices_changed();
                self.emulator_store.wake_monitor();

                // Pre-warm ADB daemon in parallel with QEMU launch so the first boot check
                // doesn't pay a 2–3s cold ADB daemon startup delay on Windows.
                #[cfg(not(test))]
                {
                    let sdk_warm = sdk.clone();
                    std::thread::spawn(move || {
                        if !crate::display_stream::is_adb_server_listening() {
                            let _ = emulator::adb(&sdk_warm, &["start-server"], 8);
                        }
                    });
                }

                self.emit_progress(
                    id,
                    "start",
                    if cold_boot {
                        "Launching cold boot…"
                    } else {
                        "Launching emulator…"
                    },
                    Some(75),
                    &format!("Port {}", d.port),
                );
                // Launch with `-qt-hide-window` + `-gpu host` + `-grpc` when interactive (!headless)
                // so Android renders on the Host GPU at 60 FPS while hiding Google's stock Qt window.
                // Automatically falls back to `-no-window` if an older emulator or GPU driver rejects it.
                let primary_opts = SpawnOptions {
                    headless,
                    hide_qt_window: !headless,
                    cold_boot,
                    writable_system,
                };
                if let Err(e) = self.emulator_store.spawn(&sdk, &d, &dir, primary_opts) {
                    d.reset();
                    d.status = "failed".into();
                    s.update(&d)?;
                    return Err(e);
                }
                if let Some(reason) = self
                    .emulator_store
                    .check_immediate_crash(&d.id, d.port, &dir)
                {
                    let mut final_reason = Some(reason);
                    if primary_opts.hide_qt_window {
                        lib::clean_stale_locks(&dir);
                        let fallback_opts = SpawnOptions {
                            headless: true,
                            hide_qt_window: false,
                            cold_boot,
                            writable_system,
                        };
                        if self
                            .emulator_store
                            .spawn(&sdk, &d, &dir, fallback_opts)
                            .is_ok()
                        {
                            final_reason = self
                                .emulator_store
                                .check_immediate_crash(&d.id, d.port, &dir);
                        }
                    }
                    if let Some(err_reason) = final_reason {
                        lib::clean_stale_locks(&dir);
                        d.reset();
                        d.status = "failed".into();
                        s.update(&d)?;
                        self.emit_devices_changed();
                        return Err(format!("Emulator failed to start: {err_reason}"));
                    }
                }
                self.emulator_store.wake_monitor();
                if !headless {
                    if let Ok(guard) = self.app_handle.lock() {
                        if let Some(app) = guard.as_ref() {
                            let app_c = app.clone();
                            let id_c = d.id.clone();
                            let name_c = d.display_name.clone();
                            let port_c = d.port;
                            let _ = app.run_on_main_thread(move || {
                                let _ = crate::studio::open_display_window_for(
                                    &app_c, &id_c, &name_c, port_c,
                                );
                            });
                        }
                    }
                }
                Ok(json!({"port":d.port,"status":d.status}))
            }
            "stop" => {
                let force = v["force"].as_bool().unwrap_or(false);
                if d.port > 0 {
                    if !force
                        && self
                            .rec_store
                            .children
                            .lock()
                            .map_err(error)?
                            .contains_key(id)
                    {
                        return Err("Finish recording first".into());
                    }
                    let was_running = d.status == "running";
                    let qb_fp = self.emulator_store.tracked_quickboot_fp(id);
                    d.status = "stopping".into();
                    s.update(&d)?;
                    self.emit_devices_changed();
                    // Detach scrcpy-server & close Display Window FIRST so MediaCodec/SurfaceFlinger
                    // release GPU surfaces cleanly before QEMU tears down (avoids Windows headless crash).
                    crate::display_stream::close_device_session(id);
                    if let Ok(guard) = self.app_handle.lock() {
                        if let Some(app) = guard.as_ref() {
                            crate::studio::close_display_window_for(app, id);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(120));

                    // Seed a verified Quick Boot snapshot ONCE on normal graceful stop so future
                    // starts boot in 2–5s while subsequent stops remain ~1s (`-no-snapshot-save`).
                    #[cfg(not(test))]
                    if !force && was_running {
                        if let Some(ref fp) = qb_fp {
                            if !emulator::has_valid_quickboot_snapshot(&dir, fp) {
                                self.emit_progress(
                                    id,
                                    "stop",
                                    "Saving Quick Boot snapshot…",
                                    Some(25),
                                    "Speeds up future starts",
                                );
                                let _ = emulator::save_quickboot_snapshot(&sdk, &d, &dir, fp);
                            }
                        }
                    }
                    #[cfg(test)]
                    let _ = (was_running, qb_fp);

                    self.emit_progress(
                        id,
                        "stop",
                        if force {
                            "Force stopping emulator…"
                        } else {
                            "Stopping emulator cleanly…"
                        },
                        Some(45),
                        &format!("Port {}", d.port),
                    );
                    if let Err(e) = self.emulator_store.stop(&sdk, &d, &dir, force) {
                        d.status = "unresponsive".into();
                        s.update(&d)?;
                        return Err(e);
                    }
                } else {
                    crate::display_stream::close_device_session(id);
                    if let Ok(guard) = self.app_handle.lock() {
                        if let Some(app) = guard.as_ref() {
                            crate::studio::close_display_window_for(app, id);
                        }
                    }
                    lib::clean_stale_locks(&dir);
                }
                self.emit_progress(id, "stop", "Releasing locks & state…", Some(90), "");
                d.reset();
                s.update(&d)?;
                self.clear_identity_state(id);
                self.emulator_store.wake_monitor();
                emulator::trim_self_working_set();
                Ok(json!({"status":"stopped"}))
            }
            "proxy" => {
                if d.status != "running" {
                    return Err("Device must be running".into());
                }
                let pc: ProxyConfig = serde_json::from_value(v).map_err(error)?;
                apply_proxy(&sdk, &d, &pc)?;
                self.proxy_store.save(id, pc.enabled.then_some(pc))?;
                Ok(json!({"status":"ok"}))
            }
            "snapshot" => {
                if d.status != "running" {
                    return Err("Device must be running".into());
                }
                let action = text(&v, "action");
                let mut args = vec!["emu", "avd", "snapshot", action];
                if action != "list" {
                    if !matches!(action, "load" | "save" | "delete") || !part(name) {
                        return Err("Invalid snapshot".into());
                    }
                    args.push(name)
                }
                Ok(json!(command(&sdk, d.port, &args)?))
            }
            _ => Err("Unknown operation".into()),
        }
    }
    /// Cleanly stop all running emulators, active screen recordings, API server, display streams,
    /// and display windows WITHOUT marking Soalth as shutting down (used by Delete All Data so
    /// the user can keep creating/starting new devices right away without restarting Soalth).
    pub fn stop_all_active(&self, app: Option<&tauri::AppHandle>, reason: &str) {
        lib::CANCEL.fetch_add(1, Ordering::Relaxed);
        crate::display_stream::close_all_sessions();
        let _ = crate::api_server::stop_api_server();
        if let Some(app) = app {
            crate::studio::close_all_display_windows(app);
        }

        // Terminate any active screen recordings so no stray `adb shell screenrecord` child remains.
        if let Ok(mut recs) = self.rec_store.children.lock() {
            for (_, mut child) in recs.drain() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        let sdk = self.sdk().ok();
        let tracked_ids: std::collections::HashSet<String> = self
            .emulator_store
            .processes
            .lock()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let active_devices: Vec<Device> = self
            .device_store
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.port != 0 || tracked_ids.contains(&d.id))
            .collect();

        // Stop all active emulators in parallel (4s graceful flush, then force tree/orphan kill).
        std::thread::scope(|scope| {
            for mut d in active_devices {
                let sdk_ref = sdk.as_deref();
                scope.spawn(move || {
                    let lock = self.emulator_store.lock_for(&d.id).ok();
                    let _guard = lock.as_ref().and_then(|l| l.lock().ok());
                    let dir = self.device_store.devices_dir.join(&d.id);
                    let _ = self
                        .emulator_store
                        .stop_with_timeout(sdk_ref, &d, &dir, false, 4);
                    lib::clean_stale_locks(&dir);
                    d.reset();
                    let _ = self.device_store.update(&d);
                    self.device_store
                        .event(&format!("{} • stopped ({reason})", d.id));
                });
            }
        });

        // Final sweep for any tracked child handle not present in the device list.
        if let Ok(mut children) = self.emulator_store.processes.lock() {
            for (_, mut tracked) in children.drain() {
                let _ = tracked.child.kill();
                let _ = tracked.child.wait();
            }
        }
    }

    /// Cleanly stop all running emulators, active screen recordings, API server, and display windows
    /// before Soalth exits. Safe to call multiple times (idempotent via `begin_shutdown`).
    pub fn shutdown_all(&self, app: Option<&tauri::AppHandle>) {
        if self.emulator_store.begin_shutdown() {
            return;
        }
        self.stop_all_active(app, "app exit");
    }

    /// Reconcile unmanaged AVD folders in `devices_dir` and dangling `soalth_*.ini` pointers
    /// (for example after an external uninstaller wipes `library.sqlite` or deletes device files
    /// without cleaning `~/.android/avd/`).
    /// - Valid orphaned AVD folder (`config.ini` + valid API) -> auto-recovered into `devices.db`
    ///   so it is immediately visible in the UI instead of hidden behind `0/0`.
    /// - Incomplete/corrupt leftover folder (no `config.ini`, unlocked) -> removed automatically.
    /// - Dangling `~/.android/avd/soalth_*.ini` pointer -> removed automatically.
    pub fn reconcile_orphans_on_startup(&self) -> bool {
        let Ok(existing) = self.device_store.list() else {
            return false;
        };
        let mut managed: std::collections::HashSet<String> =
            existing.into_iter().map(|d| d.id).collect();
        let mut changed = false;

        // 1. Scan `devices_dir` for unmanaged directories.
        if let Ok(entries) = fs::read_dir(&self.device_store.devices_dir) {
            let mut dirs: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || managed.contains(&name) {
                        return None;
                    }
                    let path = e.path();
                    let meta = fs::symlink_metadata(&path).ok()?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return None;
                    }
                    if !crate::device::valid(&name) {
                        return None;
                    }
                    Some((name, path))
                })
                .collect();
            dirs.sort_by(|a, b| a.0.cmp(&b.0));

            for (id, dir) in dirs {
                if dir.join("config.ini").is_file() {
                    if lib::idle(&dir).is_err() {
                        continue;
                    }
                    let Ok(content) = fs::read_to_string(dir.join("config.ini")) else {
                        continue;
                    };
                    let Ok(api_level) = lib::api_from_ini(&content) else {
                        continue;
                    };
                    let avd_name = format!("soalth_{id}");
                    let Ok(pointer) = lib::pointer(&avd_name) else {
                        continue;
                    };
                    lib::cleanup_dangling_pointer(&pointer, &self.device_store.devices_dir);
                    if pointer.exists() {
                        if lib::verify(&pointer, &dir).is_err() {
                            // Pointer belongs to another live library; do not hijack it.
                            continue;
                        }
                    } else if avd_manager::register_avd_at_path(&avd_name, &dir).is_err() {
                        continue;
                    }
                    let d = Device {
                        id: id.clone(),
                        display_name: id.clone(),
                        avd_name,
                        profile: None,
                        fingerprint_profile: None,
                        api_level,
                        status: "stopped".into(),
                        port: 0,
                        root_enabled: false,
                        adb_enabled: true,
                        writable_system: false,
                        identity: Default::default(),
                        created_at: chrono::Utc::now().to_rfc3339(),
                    };
                    if self.device_store.insert(&d).is_ok() {
                        managed.insert(id.clone());
                        self.device_store
                            .event(&format!("{id} • recovered orphaned device on startup"));
                        changed = true;
                    }
                } else if lib::cleanup_broken_orphan_dir(&dir) {
                    self.device_store.event(&format!(
                        "{id} • removed incomplete leftover folder on startup"
                    ));
                }
            }
        }

        // 2. Scan `~/.android/avd/` for dangling `soalth_*.ini` pointers not owned by any managed device.
        if let Ok(avd_root) = lib::root() {
            if let Ok(entries) = fs::read_dir(avd_root) {
                for entry in entries.flatten() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    let Some(id) = fname
                        .strip_prefix("soalth_")
                        .and_then(|s| s.strip_suffix(".ini"))
                    else {
                        continue;
                    };
                    if managed.contains(id) {
                        continue;
                    }
                    if lib::cleanup_dangling_pointer(&entry.path(), &self.device_store.devices_dir)
                    {
                        self.device_store
                            .event(&format!("{id} • removed dangling AVD pointer on startup"));
                    }
                }
            }
        }

        changed
    }

    /// Discover running emulators on ADB and unmanaged external AVDs in `~/.android/avd/`
    /// that are NOT registered in Soalth's managed `library.sqlite` (for example AVDs created or
    /// started directly by an external agent, Android Studio, or `avdmanager`).
    pub fn discover_external_avds(&self) -> Vec<V> {
        let managed = self.device_store.list().unwrap_or_default();
        let managed_avds: std::collections::HashSet<String> =
            managed.iter().map(|d| d.avd_name.clone()).collect();
        let managed_ports: std::collections::HashSet<u16> = managed
            .iter()
            .filter(|d| d.port != 0)
            .map(|d| d.port)
            .collect();

        // Map of avd_name -> (path, api_level, port, status)
        let mut found: std::collections::BTreeMap<String, (Option<PathBuf>, u8, u16, String)> =
            std::collections::BTreeMap::new();

        // 1. Scan `~/.android/avd/*.ini` for valid external AVDs not managed by Soalth.
        if let Ok(avd_root) = lib::root() {
            if let Ok(entries) = fs::read_dir(avd_root) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_symlink() || !p.is_file() {
                        continue;
                    }
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    let Some(avd_name) = fname.strip_suffix(".ini") else {
                        continue;
                    };
                    if avd_name.is_empty() || managed_avds.contains(avd_name) {
                        continue;
                    }
                    let Some(target) = lib::pointer_target(&p) else {
                        continue;
                    };
                    if !target.join("config.ini").is_file() {
                        continue;
                    }
                    let api_level = fs::read_to_string(target.join("config.ini"))
                        .ok()
                        .and_then(|c| lib::api_from_ini(&c).ok())
                        .unwrap_or(0);
                    found.insert(
                        avd_name.to_string(),
                        (Some(target), api_level, 0, "stopped".into()),
                    );
                }
            }
        }

        // 2. Scan live `adb devices` so any running emulator launched outside Soalth is immediately visible.
        if let Ok(sdk) = self.sdk() {
            if sdk::get_adb_path(&sdk).is_file() {
                let raw_devices: Option<String> = {
                    #[cfg(not(test))]
                    {
                        crate::display_stream::adb_host_devices_fast()
                            .ok()
                            .or_else(|| {
                                emulator::adb(&sdk, &["devices"], 4)
                                    .ok()
                                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                            })
                    }
                    #[cfg(test)]
                    {
                        emulator::adb(&sdk, &["devices"], 4)
                            .ok()
                            .map(|b| String::from_utf8_lossy(&b).into_owned())
                    }
                };
                if let Some(devices_out) = raw_devices {
                    for line in devices_out.lines() {
                        let mut parts = line.split_whitespace();
                        let Some(port) = parts
                            .next()
                            .and_then(|serial| serial.strip_prefix("emulator-"))
                            .and_then(|n| n.parse::<u16>().ok())
                        else {
                            continue;
                        };
                        // Skip ports already owned by a managed Soalth emulator without spawning adb.
                        if managed_ports.contains(&port) {
                            continue;
                        }
                        let adb_state = parts.next().unwrap_or("");
                        let detected_name = emulator::detect_avd_name(&sdk, port, adb_state);
                        if detected_name
                            .as_ref()
                            .is_some_and(|n| managed_avds.contains(n))
                        {
                            continue;
                        }
                        let status = match adb_state {
                            "device" => "running",
                            "offline" => "booting",
                            _ => "offline",
                        }
                        .to_string();
                        let key = detected_name.unwrap_or_else(|| format!("emulator-{port}"));
                        if let Some(entry) = found.get_mut(&key) {
                            entry.2 = port;
                            entry.3 = status;
                        } else {
                            let target = lib::pointer(&key)
                                .ok()
                                .and_then(|ptr| lib::pointer_target(&ptr))
                                .filter(|dir| dir.join("config.ini").is_file());
                            let api_level = target
                                .as_ref()
                                .and_then(|dir| fs::read_to_string(dir.join("config.ini")).ok())
                                .and_then(|c| lib::api_from_ini(&c).ok())
                                .unwrap_or(0);
                            found.insert(key, (target, api_level, port, status));
                        }
                    }
                }
            }
        }

        let mut list: Vec<V> = found
            .into_iter()
            .map(|(avd_name, (path, api_level, port, status))| {
                let display = avd_name
                    .strip_prefix("soalth_")
                    .unwrap_or(&avd_name)
                    .to_string();
                json!({
                    "name": display,
                    "avd_name": avd_name,
                    "path": path.map(|p| p.to_string_lossy().into_owned()),
                    "api_level": api_level,
                    "port": port,
                    "status": status,
                })
            })
            .collect();
        // Sort running external emulators first, then alphabetically.
        list.sort_by(|a, b| {
            let ap = a["port"].as_u64().unwrap_or(0) > 0;
            let bp = b["port"].as_u64().unwrap_or(0) > 0;
            bp.cmp(&ap).then_with(|| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["name"].as_str().unwrap_or(""))
            })
        });
        list
    }

    /// Gracefully stop a running external (unmanaged) emulator by its ADB port.
    pub fn stop_external_emulator(&self, port: u16) -> Res<()> {
        if port < 5554 {
            return Err("Invalid emulator port".into());
        }
        let sdk = self.sdk()?;
        let _ = command(&sdk, port, &["emu", "kill"]);
        self.device_store
            .event(&format!("emulator-{port} • stopped external emulator"));
        Ok(())
    }

    /// Reconcile orphaned folders/pointers and any leftover `port != 0` devices after an
    /// unexpected crash, hard kill, or partial external uninstall.
    /// - Valid orphaned AVD folder -> auto-recovered into `devices.db` and shown in the UI.
    /// - Dangling `soalth_*.ini` / empty leftover folder -> cleaned up automatically.
    /// - Dead port -> cleans stale locks and resets immediately to `stopped`.
    /// - Healthy running emulator -> re-adopts immediately as `running`.
    /// - Hung/unresponsive orphan -> force-stops, cleans locks, and resets to `stopped`.
    pub fn reconcile_on_startup(&self) {
        let mut changed = self.reconcile_orphans_on_startup();
        let Ok(list) = self.device_store.list() else {
            if changed {
                self.emit_devices_changed();
            }
            return;
        };
        let sdk = self.sdk().ok();
        for dev in list {
            if dev.port == 0 {
                continue;
            }
            let Ok(lock) = self.emulator_store.lock_for(&dev.id) else {
                continue;
            };
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            let Ok(mut d) = self.device(&dev.id) else {
                continue;
            };
            if d.port == 0 {
                continue;
            }
            let dir = self.device_store.devices_dir.join(&d.id);
            if emulator::free(d.port) {
                lib::clean_stale_locks(&dir);
                d.reset();
                let _ = self.device_store.update(&d);
                self.device_store
                    .event(&format!("{} • cleared stale session on startup", d.id));
                changed = true;
            } else {
                let healthy = sdk.as_deref().is_some_and(|sdk_path| {
                    emulator::owned(sdk_path, &d)
                        && command(
                            sdk_path,
                            d.port,
                            &["shell", "getprop", "sys.boot_completed"],
                        )
                        .is_ok_and(|x| x == "1")
                });
                if healthy {
                    d.status = "running".into();
                    let _ = self.device_store.update(&d);
                    changed = true;
                } else {
                    let _ =
                        self.emulator_store
                            .stop_with_timeout(sdk.as_deref(), &d, &dir, true, 0);
                    lib::clean_stale_locks(&dir);
                    d.reset();
                    let _ = self.device_store.update(&d);
                    self.device_store
                        .event(&format!("{} • cleaned orphaned emulator on startup", d.id));
                    changed = true;
                }
            }
        }
        if changed {
            self.emit_devices_changed();
        }
    }

    pub fn monitor(self: Arc<Self>) {
        std::thread::spawn(move || {
            self.reconcile_on_startup();
            let mut misses = std::collections::HashMap::<String, u32>::new();
            let mut port_avd_cache = std::collections::HashMap::<u16, (String, String)>::new();
            let mut last_reconcile = std::time::Instant::now();
            while !self.emulator_store.is_shutting_down() {
                let run_reconcile = last_reconcile.elapsed() >= Duration::from_secs(30);
                if run_reconcile {
                    last_reconcile = std::time::Instant::now();
                }
                let next_wait = match self.refresh_with_cache(
                    &mut misses,
                    Some(&mut port_avd_cache),
                    run_reconcile,
                ) {
                    Ok(dur) => dur,
                    Err(e) => {
                        eprintln!("{e}");
                        Duration::from_secs(2)
                    }
                };
                if self.emulator_store.is_shutting_down() {
                    break;
                }
                self.emulator_store.wait_monitor(next_wait);
            }
        });
    }
    #[cfg(test)]
    pub(crate) fn refresh(&self, misses: &mut std::collections::HashMap<String, u32>) -> Res<u64> {
        Ok(self
            .refresh_with_cache(misses, None, true)?
            .as_secs()
            .max(1))
    }
    fn refresh_with_cache(
        &self,
        misses: &mut std::collections::HashMap<String, u32>,
        mut port_avd_cache: Option<&mut std::collections::HashMap<u16, (String, String)>>,
        reconcile_orphans: bool,
    ) -> Res<Duration> {
        if reconcile_orphans && self.reconcile_orphans_on_startup() {
            self.emit_devices_changed();
        }
        let Ok(sdk) = self.sdk() else {
            return Ok(Duration::from_secs(5));
        };
        let s = &self.device_store;
        let list = s.list()?;
        if list.is_empty() {
            return Ok(Duration::from_secs(5));
        }

        let any_active_port = list.iter().any(|d| d.port != 0);
        let devices_out: String = {
            #[cfg(not(test))]
            {
                match crate::display_stream::adb_host_devices_fast() {
                    Ok(out) if !out.trim().is_empty() || !any_active_port => out,
                    _ => {
                        let bytes = emulator::adb(&sdk, &["devices"], 10)?;
                        String::from_utf8_lossy(&bytes).into_owned()
                    }
                }
            }
            #[cfg(test)]
            {
                let _ = any_active_port;
                let bytes = emulator::adb(&sdk, &["devices"], 10)?;
                String::from_utf8_lossy(&bytes).into_owned()
            }
        };

        // Pre-seed known `(port -> avd_name)` for our own tracked live child processes so we
        // avoid spawning slow `adb emu avd name` subprocesses on every 400 ms boot tick.
        let mut tracked_port_avds = std::collections::HashMap::<u16, String>::new();
        if let Ok(mut children) = self.emulator_store.processes.lock() {
            for dev in &list {
                if let Some(tracked) = children.get_mut(&dev.id) {
                    if tracked.port != 0 && tracked.child.try_wait().ok().flatten().is_none() {
                        tracked_port_avds.insert(tracked.port, dev.avd_name.clone());
                    }
                }
            }
        }

        let mut names = std::collections::HashMap::new();
        let mut port_owners = std::collections::HashMap::new();
        let mut adb_states = std::collections::HashMap::new();
        let mut seen_ports = std::collections::HashSet::new();
        for line in devices_out.lines() {
            let mut parts = line.split_whitespace();
            let Some(p) = parts
                .next()
                .and_then(|serial| serial.strip_prefix("emulator-"))
                .and_then(|n| n.parse::<u16>().ok())
            else {
                continue;
            };
            let state = parts.next().unwrap_or("");
            seen_ports.insert(p);
            adb_states.insert(p, state.to_string());
            let cached_name = tracked_port_avds.get(&p).cloned().or_else(|| {
                port_avd_cache
                    .as_deref()
                    .and_then(|c| c.get(&p))
                    .filter(|(cached_st, _)| cached_st == state)
                    .map(|(_, avd)| avd.clone())
            });
            let avd_name = cached_name.or_else(|| {
                let detected = emulator::detect_avd_name(&sdk, p, state)?;
                if let Some(cache) = port_avd_cache.as_deref_mut() {
                    cache.insert(p, (state.to_string(), detected.clone()));
                }
                Some(detected)
            });
            if let Some(avd_name) = avd_name {
                port_owners.insert(p, avd_name.clone());
                names.insert(avd_name, p);
            }
        }
        if let Some(cache) = port_avd_cache {
            cache.retain(|p, _| seen_ports.contains(p));
        }
        let mut changed = false;
        let mut any_transitioning = false;
        for dev in list {
            let Ok(lock) = self.emulator_store.lock_for(&dev.id) else {
                continue;
            };
            let Ok(_guard) = lock.try_lock() else {
                any_transitioning = true;
                continue;
            };
            let Ok(mut d) = self.device(&dev.id) else {
                continue;
            };
            let old = d.status.clone();
            let port = d.port;
            let mut children = self.emulator_store.processes.lock().map_err(error)?;
            let mut failed = false;
            if let Some(tracked) = children.get_mut(&d.id) {
                if let Some(status) = tracked.child.try_wait().map_err(error)? {
                    children.remove(&d.id);
                    failed = !status.success();
                }
            }
            let active = children.contains_key(&d.id);
            drop(children);
            let missed = misses.entry(d.id.clone()).or_default();

            // Primary match: verified AVD name via tracked child, cache, `emu avd name`, or `getprop`.
            // Fallback match: our own tracked active process is online (`device`) on its assigned port
            // and no other AVD claims that port (protects against Windows console auth token mismatches).
            let matched_port = names.get(&d.avd_name).copied().or_else(|| {
                if port != 0
                    && active
                    && adb_states.get(&port).is_some_and(|st| st == "device")
                    && !port_owners.contains_key(&port)
                {
                    Some(port)
                } else {
                    None
                }
            });

            if let Some(p) = matched_port {
                d.port = p;
                let adb_ready = adb_states.get(&p).is_some_and(|st| st == "device");
                let boot_completed = if adb_ready {
                    #[cfg(not(test))]
                    {
                        match crate::display_stream::adb_getprop_fast(p, "sys.boot_completed") {
                            Ok(ref x) if x == "1" => true,
                            // If already running or fast TCP failed, verify with adb CLI before counting a miss.
                            Err(_) => command(&sdk, p, &["shell", "getprop", "sys.boot_completed"])
                                .is_ok_and(|x| x == "1"),
                            Ok(_) if old == "running" => {
                                command(&sdk, p, &["shell", "getprop", "sys.boot_completed"])
                                    .is_ok_and(|x| x == "1")
                            }
                            Ok(_) => false,
                        }
                    }
                    #[cfg(test)]
                    {
                        command(&sdk, p, &["shell", "getprop", "sys.boot_completed"])
                            .is_ok_and(|x| x == "1")
                    }
                } else {
                    false
                };
                if boot_completed {
                    *missed = 0;
                    d.status = "running".into();
                } else {
                    *missed += 1;
                    if adb_states.get(&p).is_some_and(|st| st == "offline")
                        && (*missed == 15 || *missed == 35 || *missed == 70)
                    {
                        let _ = emulator::adb(&sdk, &["reconnect", "offline"], 3);
                    }
                    // Allow up to ~4 minutes (600 x 400 ms ticks) for first cold boot before flagging unresponsive.
                    if *missed > 600 {
                        d.status = "unresponsive".into();
                    } else if old == "running" {
                        // Never flap a live running device to `offline` while ADB still reports `device`
                        // unless 10 consecutive probes fail; if ADB reports `offline`, allow 3 ticks.
                        let limit = if adb_ready { 10 } else { 3 };
                        if *missed >= limit {
                            d.status = "offline".into();
                        }
                    } else {
                        d.status = "booting".into();
                    }
                }
            } else if port != 0 {
                *missed += 1;
                let port_free = emulator::free(port);
                if !active
                    && port_free
                    && (failed || old == "offline" || old == "running" || *missed >= 3)
                {
                    let avd_dir = s.devices_dir.join(&d.id);
                    if emulator::log_has_snapshot_load_failure(&avd_dir) {
                        emulator::invalidate_quickboot_snapshot(&avd_dir);
                    }
                    crate::display_stream::close_device_session(&d.id);
                    d.reset();
                    if failed {
                        d.status = "failed".into();
                        if let Some(err_detail) = emulator::extract_emulator_error(&avd_dir) {
                            s.event(&format!("{} • failed: {}", d.id, err_detail));
                        }
                    } else {
                        lib::clean_stale_locks(&avd_dir);
                    }
                    *missed = 0;
                    emulator::trim_self_working_set();
                } else if *missed > 600 {
                    d.status = "unresponsive".into();
                } else if old == "starting" || old == "booting" {
                    // Never drop an actively booting emulator to `offline` while its process or port is alive.
                    if adb_states.get(&port).is_some_and(|st| st == "offline")
                        && (*missed == 15 || *missed == 35 || *missed == 70)
                    {
                        let _ = emulator::adb(&sdk, &["reconnect", "offline"], 3);
                    }
                    if adb_states.contains_key(&port) || old == "booting" {
                        d.status = "booting".into();
                    }
                } else if old == "running" && *missed < 3 {
                    // Absorb brief 1–2 tick ADB hiccups without flapping to offline.
                } else {
                    let avd_dir = s.devices_dir.join(&d.id);
                    if emulator::log_has_snapshot_load_failure(&avd_dir) {
                        emulator::invalidate_quickboot_snapshot(&avd_dir);
                    }
                    d.status = "offline".into();
                }
            }
            if matches!(d.status.as_str(), "starting" | "booting" | "stopping") {
                any_transitioning = true;
            }
            if d.status != old || port != d.port {
                changed = true;
                s.update(&d)?;
                s.event(&format!("{} • {}", d.id, d.status));
                if d.status == "running" {
                    // Post-boot memory trim (inspired by Tinydroid's Keeper & Windows working-set
                    // trimmer): drops one-time boot caches inside Android and releases cold QEMU
                    // boot pages back to Windows Standby RAM once boot settles (~5s).
                    #[cfg(not(test))]
                    {
                        let emu_store_trim = self.emulator_store.clone();
                        let trim_id = d.id.clone();
                        let trim_port = d.port;
                        let store_chk = self.device_store.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_secs(5));
                            if store_chk
                                .get(&trim_id)
                                .is_some_and(|cur| cur.status == "running" && cur.port == trim_port)
                            {
                                crate::display_stream::trim_guest_memory_fast(trim_port);
                                emu_store_trim.trim_working_sets(Some(&trim_id));
                            }
                        });
                    }

                    // Run post-boot proxy & identity setup asynchronously so it doesn't stall
                    // status updates for other running/booting devices.
                    let sdk_bg = sdk.clone();
                    let dev_bg = d.clone();
                    let proxy_bg = self.proxy_store.get(&d.id);
                    let store_bg = self.device_store.clone();
                    let identity_bg = self.identity_state.clone();
                    let has_identity =
                        !dev_bg.identity.is_empty() || dev_bg.fingerprint_profile.is_some();
                    if proxy_bg.is_some() || has_identity {
                        std::thread::spawn(move || {
                            if let Some(pc) = proxy_bg {
                                if let Err(e) = apply_proxy(&sdk_bg, &dev_bg, &pc) {
                                    store_bg.event(&e);
                                }
                            }
                            if has_identity {
                                // A fresh running transition (e.g. guest reboot) should re-apply
                                // volatile runtime identity (MAC/GPS/mock provider) even if a
                                // previous boot session already completed provisioning.
                                if let Ok(mut st) = identity_bg.lock() {
                                    let key = format!("{}:{}", dev_bg.id, dev_bg.port);
                                    if st.get(&key).is_some_and(|s| {
                                        s.starts_with("done:") || s.starts_with("error:")
                                    }) {
                                        st.remove(&key);
                                    }
                                }
                                let _ = run_identity_provision(
                                    &store_bg,
                                    &identity_bg,
                                    &sdk_bg,
                                    &dev_bg,
                                );
                            }
                        });
                    }
                }
            }
        }
        if changed {
            self.emit_devices_changed();
        }
        let any_running = s
            .list()
            .is_ok_and(|all| all.iter().any(|d| d.port != 0 || d.status == "running"));
        if !any_transitioning && !any_running && reconcile_orphans {
            emulator::trim_self_working_set();
        }
        Ok(if any_transitioning {
            Duration::from_millis(400)
        } else if any_running {
            Duration::from_secs(4)
        } else {
            Duration::from_secs(8)
        })
    }
}
/// Provision the persisted identity once per boot session. Safe to call from both the monitor
/// background thread and MCP `wait_until_ready` (the map entry prevents duplicate work).
pub fn run_identity_provision(
    device_store: &Arc<crate::device::DeviceStore>,
    identity_state: &Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    sdk: &std::path::Path,
    dev: &Device,
) -> String {
    let key = format!("{}:{}", dev.id, dev.port);
    {
        let Ok(mut st) = identity_state.lock() else {
            return "error: identity state lock poisoned".into();
        };
        if let Some(existing) = st.get(&key) {
            if existing.starts_with("done:") || existing.starts_with("error:") {
                return existing.clone();
            }
            return "running".into();
        }
        st.insert(key.clone(), "running".into());
    }
    let serial = format!("emulator-{}", dev.port);
    let store_c = device_store.clone();
    let id_c = dev.id.clone();
    let port_c = dev.port;
    let active = move || {
        store_c
            .get(&id_c)
            .is_some_and(|d| d.port == port_c && d.status != "stopped")
    };
    let result = if !dev.identity.is_empty() {
        fingerprint::provision_identity(sdk, &serial, &dev.identity, &active)
    } else if let Some(n) = &dev.fingerprint_profile {
        // Legacy devices created before first-class identity: preserve previous behavior.
        fingerprint::list_profiles(&paths::profiles_dir())
            .iter()
            .find(|p| &p.name == n)
            .ok_or_else(|| format!("Profile not found: {n}"))
            .and_then(|fp| fingerprint::apply_to_device(sdk, &serial, fp))
    } else {
        Ok("No identity configured".into())
    };
    let entry = match result {
        Ok(summary) => {
            device_store.event(&format!("{} • identity provisioned: {}", dev.id, summary));
            format!("done: {summary}")
        }
        Err(e) => {
            device_store.event(&format!("{} • identity provisioning failed: {}", dev.id, e));
            format!("error: {e}")
        }
    };
    if let Ok(mut st) = identity_state.lock() {
        st.insert(key, entry.clone());
    }
    entry
}

fn apply_proxy(sdk: &std::path::Path, d: &Device, p: &ProxyConfig) -> Res<()> {
    if p.enabled && (!part(&p.host) || p.port == 0) {
        return Err("Invalid proxy".into());
    }
    let value = if p.enabled {
        format!("{}:{}", p.host, p.port)
    } else {
        ":0".into()
    };
    adb_bridge::shell(
        sdk,
        &format!("emulator-{}", d.port),
        &format!("settings put global http_proxy {value}"),
    )?;
    Ok(())
}
fn resources(dir: &std::path::Path, v: V) -> Res<()> {
    let mut updates: Vec<(&str, String)> = Vec::new();
    for (key, min, max) in [
        ("hw.cpu.ncore", 1, 32),
        ("hw.ramSize", 512, 65536),
        ("hw.lcd.width", 240, 7680),
        ("hw.lcd.height", 240, 7680),
        ("hw.lcd.density", 72, 1000),
        ("hw.lcd.vsync", 15, 240),
        ("disk.dataPartition.size", 1, 512),
        ("vm.heapSize", 128, 2048),
        ("hw.gpu.mode", 0, 0),
    ] {
        if v[key].is_null() {
            continue;
        }
        if max == 0 {
            let mode = text(&v, key);
            if !matches!(
                mode,
                "auto" | "host" | "software" | "swiftshader" | "swiftshader_indirect" | "off"
            ) {
                return Err("Invalid GPU mode".into());
            }
            updates.push((
                "hw.gpu.enabled",
                if mode == "off" { "no" } else { "yes" }.into(),
            ));
            updates.push((key, mode.into()));
        } else {
            let n = v[key]
                .as_u64()
                .filter(|n| (min..=max).contains(n))
                .ok_or(format!("Invalid {key}"))?;
            let val = if key == "disk.dataPartition.size" {
                format!("{n}G")
            } else if key == "hw.ramSize" {
                format!("{n}M")
            } else {
                n.to_string()
            };
            updates.push((key, val));
        }
    }
    if let Some(enabled) = v["hw.gpu.enabled"].as_str() {
        if matches!(enabled, "yes" | "no") {
            updates.push(("hw.gpu.enabled", enabled.into()));
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    avd_manager::update_config_ini(dir, &updates)
}
