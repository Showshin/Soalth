use crate::{
    api_server::{self, AppState},
    config,
    device::{error, Res},
    emulator::{adb, command},
    library as lib, sdk, State,
};
use base64::Engine;
use serde_json::{json, Value as V};
use std::{fs, sync::atomic::Ordering};
use tauri::{menu::MenuBuilder, tray::TrayIconBuilder, Manager};
use tauri_plugin_updater::UpdaterExt;
pub fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(state) = app.try_state::<std::sync::Arc<AppState>>() {
        if let Ok(mut guard) = state.app_handle.lock() {
            *guard = Some(app.handle().clone());
        }
    }
    let menu = MenuBuilder::new(app)
        .text("open", "Open Soalth")
        .text("quit", "Quit")
        .build()?;
    let mut builder = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("Soalth")
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.unminimize();
                    let _ = w.set_focus();
                }
            }
            "quit" => request_app_quit(app),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone())
    }
    if let Err(e) = builder.build(app) {
        eprintln!("Tray unavailable: {e}");
    }
    if let Some(w) = app.get_webview_window("main") {
        let handle = app.handle().clone();
        w.on_window_event(move |e| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                api.prevent_close();
                request_app_quit(&handle);
            }
        });
    }
    Ok(())
}

/// Immediately hides the main window & closes all detached display windows, then stops
/// every active emulator in a background thread before exiting Soalth cleanly.
pub fn request_app_quit(app: &tauri::AppHandle) {
    close_all_display_windows(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        if let Some(state) = handle.try_state::<std::sync::Arc<AppState>>() {
            state.shutdown_all(Some(&handle));
        }
        handle.exit(0);
    });
}

fn display_window_label(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("display-{safe}")
}

fn encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Compute guaranteed on-screen physical `(x, y, width, height)` for a detached Display Popup
/// inside a monitor's usable work area (`wa_*` in physical pixels, `scale` = monitor DPI factor).
/// Never overflows the top/bottom of high-DPI Windows laptops (e.g., 1080p @ 125%/150% or 768p).
pub fn compute_popup_bounds(
    wa_x: i32,
    wa_y: i32,
    wa_w: u32,
    wa_h: u32,
    scale: f64,
    main_right_edge: Option<i32>,
    stagger_idx: usize,
) -> (i32, i32, u32, u32) {
    let s = if scale.is_finite() && scale > 0.25 {
        scale
    } else {
        1.0
    };
    let margin = (16.0 * s).round().max(8.0) as u32;
    let avail_w = wa_w.saturating_sub(margin * 2).max(260);
    let avail_h = wa_h.saturating_sub(margin * 2).max(380);

    let ideal_h = (720.0 * s).round() as u32;
    let phys_h = ideal_h.min(avail_h);
    let logical_h = (phys_h as f64) / s;

    // Keep phone aspect ratio (~9:19.5) plus 36px titlebar and 42px side rail.
    let ideal_logical_w = if logical_h < 700.0 {
        ((logical_h - 56.0) * 0.46 + 64.0).clamp(300.0, 390.0)
    } else {
        390.0
    };
    let phys_w = ((ideal_logical_w * s).round() as u32).min(avail_w);

    let step = ((stagger_idx % 5) as f64 * 24.0 * s).round() as i32;
    let min_x = wa_x.saturating_add(margin as i32);
    let max_x = wa_x
        .saturating_add(wa_w as i32)
        .saturating_sub(phys_w as i32)
        .saturating_sub(margin as i32)
        .max(min_x);
    let min_y = wa_y.saturating_add(margin as i32);
    let max_y = wa_y
        .saturating_add(wa_h as i32)
        .saturating_sub(phys_h as i32)
        .saturating_sub(margin as i32)
        .max(min_y);

    // Prefer docking neatly to the right of the main window if room; otherwise center in work area.
    let centered_x = wa_x.saturating_add(((wa_w.saturating_sub(phys_w)) / 2) as i32);
    let preferred_x = match main_right_edge {
        Some(right) => {
            let gap = (12.0 * s).round() as i32;
            let docked = right.saturating_add(gap);
            if docked <= max_x && docked >= min_x {
                docked
            } else {
                centered_x
            }
        }
        None => centered_x,
    };
    let centered_y = wa_y.saturating_add(((wa_h.saturating_sub(phys_h)) / 2) as i32);

    let x = preferred_x.saturating_add(step).clamp(min_x, max_x);
    let y = centered_y.saturating_add(step).clamp(min_y, max_y);
    (x, y, phys_w, phys_h)
}

fn active_work_area(app: &tauri::AppHandle) -> Option<(i32, i32, u32, u32, f64, Option<i32>)> {
    let main_win = app.get_webview_window("main");
    let main_usable = main_win.as_ref().is_some_and(|w| {
        let minimized = w.is_minimized().unwrap_or(false);
        let visible = w.is_visible().unwrap_or(true);
        let pos_ok = w
            .outer_position()
            .ok()
            .is_some_and(|p| p.x > -10_000 && p.y > -10_000);
        !minimized && visible && pos_ok
    });
    let monitor = if main_usable {
        main_win
            .as_ref()
            .and_then(|w| w.current_monitor().ok().flatten())
            .or_else(|| app.primary_monitor().ok().flatten())?
    } else {
        app.primary_monitor().ok().flatten()?
    };
    let wa = monitor.work_area();
    let scale = monitor.scale_factor();
    let main_right = if main_usable {
        main_win.as_ref().and_then(|w| {
            let pos = w.outer_position().ok()?;
            let sz = w.outer_size().ok()?;
            if pos.x <= -10_000 || pos.y <= -10_000 || sz.width == 0 {
                return None;
            }
            Some(pos.x.saturating_add(sz.width as i32))
        })
    } else {
        None
    };
    Some((
        wa.position.x,
        wa.position.y,
        wa.size.width,
        wa.size.height,
        scale,
        main_right,
    ))
}

fn clamp_popup_window_to_screen(
    app: &tauri::AppHandle,
    win: &tauri::WebviewWindow,
    stagger_idx: usize,
    force_reposition: bool,
) {
    let fallback = active_work_area(app);
    let monitor_wa = win
        .current_monitor()
        .ok()
        .flatten()
        .map(|m| {
            let wa = m.work_area();
            (
                wa.position.x,
                wa.position.y,
                wa.size.width,
                wa.size.height,
                m.scale_factor(),
                fallback.and_then(|f| f.5),
            )
        })
        .or(fallback);
    let Some((wa_x, wa_y, wa_w, wa_h, scale, main_right)) = monitor_wa else {
        let _ = win.center();
        return;
    };
    let out_of_bounds = win
        .outer_position()
        .ok()
        .zip(win.outer_size().ok())
        .is_none_or(|(p, sz)| {
            p.y < wa_y
                || p.x < wa_x.saturating_sub((sz.width / 2) as i32)
                || p.x > wa_x.saturating_add(wa_w as i32).saturating_sub(80)
                || p.y > wa_y.saturating_add(wa_h as i32).saturating_sub(80)
                || sz.height > wa_h
                || sz.width > wa_w
        });
    if force_reposition || out_of_bounds {
        let (x, y, w, h) =
            compute_popup_bounds(wa_x, wa_y, wa_w, wa_h, scale, main_right, stagger_idx);
        let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(w, h)));
        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            x, y,
        )));
    }
}

pub fn open_display_window_for(
    app: &tauri::AppHandle,
    id: &str,
    display_name: &str,
    port: u16,
) -> Res<()> {
    let label = display_window_label(id);
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.unminimize();
        clamp_popup_window_to_screen(app, &existing, 0, false);
        let _ = existing.show();
        clamp_popup_window_to_screen(app, &existing, 0, false);
        let _ = existing.set_focus();
        return Ok(());
    }

    let open_displays = app
        .webview_windows()
        .keys()
        .filter(|k| k.starts_with("display-"))
        .count();

    let bounds = active_work_area(app).map(|(wa_x, wa_y, wa_w, wa_h, scale, main_right)| {
        (
            scale,
            compute_popup_bounds(wa_x, wa_y, wa_w, wa_h, scale, main_right, open_displays),
        )
    });

    let (init_w, init_h) = match bounds {
        Some((scale, (_, _, pw, ph))) => ((pw as f64) / scale, (ph as f64) / scale),
        None => (390.0, 720.0),
    };

    let url = format!(
        "index.html?window=display&id={}&name={}&port={}",
        encode_query_component(id),
        encode_query_component(display_name),
        port
    );
    let mut builder =
        tauri::WebviewWindowBuilder::new(app, &label, tauri::WebviewUrl::App(url.into()))
            .title(format!("Soalth — {display_name}"))
            .inner_size(init_w, init_h)
            .min_inner_size(280.0, 420.0)
            .resizable(true)
            .decorations(false)
            .shadow(true)
            .background_color(tauri::window::Color(16, 17, 20, 255))
            .visible(false);
    if bounds.is_none() {
        builder = builder.center();
    }
    let win = builder.build().map_err(error)?;

    // Apply exact physical size & position both BEFORE and AFTER show() so Windows
    // multi-DPI reveal / WM_DPICHANGED never shifts the frameless titlebar above the monitor top.
    clamp_popup_window_to_screen(app, &win, open_displays, true);
    let _ = win.show();
    clamp_popup_window_to_screen(app, &win, open_displays, false);
    let _ = win.set_focus();

    // Guard for 1.5s after spawn against delayed Windows DPI / DWM placement shifts
    // while preventing re-entrant Moved/Resized storms from set_size/set_position.
    let created_at = std::time::Instant::now();
    let app_guard = app.clone();
    let win_guard = win.clone();
    let clamping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    win.on_window_event(move |ev| {
        if created_at.elapsed() > std::time::Duration::from_millis(1500) {
            return;
        }
        if matches!(
            ev,
            tauri::WindowEvent::Moved(_)
                | tauri::WindowEvent::Resized(_)
                | tauri::WindowEvent::ScaleFactorChanged { .. }
        ) {
            if clamping.swap(true, Ordering::SeqCst) {
                return;
            }
            clamp_popup_window_to_screen(&app_guard, &win_guard, open_displays, false);
            clamping.store(false, Ordering::SeqCst);
        }
    });
    Ok(())
}

pub fn close_display_window_for(app: &tauri::AppHandle, id: &str) {
    let label = display_window_label(id);
    if let Some(win) = app.get_webview_window(&label) {
        let _ = win.close();
    }
}

pub fn close_all_display_windows(app: &tauri::AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("display-") {
            let _ = win.close();
        }
    }
}

#[tauri::command]
pub async fn open_display_window(app: tauri::AppHandle, state: State<'_>, id: String) -> Res<()> {
    let d = state.device(&id)?;
    open_display_window_for(&app, &d.id, &d.display_name, d.port)
}

#[tauri::command]
pub async fn upgrade(app: tauri::AppHandle, install: bool) -> Res<String> {
    let key = option_env!("SOALTH_UPDATE_KEY").ok_or("Update signing key missing from build")?;
    let updater = app
        .updater_builder()
        .pubkey(key)
        .endpoints(vec![
            "https://github.com/Showshin/Soalth/releases/latest/download/latest.json"
                .parse()
                .map_err(error)?,
        ])
        .map_err(error)?
        .build()
        .map_err(error)?;
    if let Some(update) = updater.check().await.map_err(error)? {
        if install {
            update
                .download_and_install(|_, _| {}, || {})
                .await
                .map_err(error)?;
            app.restart()
        }
        Ok(update.version)
    } else {
        Ok(String::new())
    }
}
#[tauri::command]
pub async fn studio(state: State<'_>, op: String, id: String, v: V) -> Res<V> {
    let state = state.inner().clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let out = run(&state, &op, &id, v);
        if let Err(ref e) = out {
            let lower = e.to_ascii_lowercase();
            if lower.contains("not found") || lower.contains("offline") {
                state.emulator_store.wake_monitor();
            }
        }
        out
    })
    .await
    .map_err(error)?;
    res
}
fn run(s: &std::sync::Arc<AppState>, op: &str, id: &str, v: V) -> Res<V> {
    let store = &s.device_store;
    match op {
        "install_sdk" => {
            let _guard = s.emulator_store.operations.lock().map_err(error)?;
            let requested = v["path"]
                .as_str()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from);
            let sdk_root = {
                let mut cfg = s.config.lock().map_err(error)?;
                let target = if let Some(req) = requested {
                    req
                } else if let Some(ref existing) = cfg.sdk_path {
                    if !existing.trim().is_empty() {
                        std::path::PathBuf::from(existing)
                    } else {
                        sdk::default_sdk_dir()
                            .ok_or("Could not determine default Android SDK location")?
                    }
                } else {
                    sdk::default_sdk_dir()
                        .ok_or("Could not determine default Android SDK location")?
                };
                fs::create_dir_all(&target).map_err(error)?;
                let target_str = target.to_string_lossy().to_string();
                if cfg.sdk_path.as_deref() != Some(target_str.as_str()) {
                    cfg.sdk_path = Some(target_str);
                    config::save(&crate::paths::config_file(), &cfg)?;
                }
                target
            };
            let app = s
                .app_handle
                .lock()
                .map_err(error)?
                .clone()
                .ok_or("Application handle unavailable")?;
            let installed = crate::downloader::install_full_sdk_fast(&app, &sdk_root)?;
            sdk::invalidate_image_cache();
            return Ok(json!({
                "sdkPath": sdk_root.to_string_lossy().to_string(),
                "installed": installed,
            }));
        }
        "repair_tools" => {
            let root = s.sdk()?;
            if !sdk::can_repair_tools(&root) {
                return Err("SDK layout changed or cannot be repaired".into());
            }
            install_tools(&root.join("cmdline-tools"), &root)?;
            sdk::check_sdk_tools(&root)?;
            sdk::invalidate_image_cache();
            return Ok(json!("SDK tools ready"));
        }
        "bootstrap" => {
            let source =
                fs::canonicalize(v["source"].as_str().ok_or("Source required")?).map_err(error)?;
            let dest =
                fs::canonicalize(v["dest"].as_str().ok_or("SDK root required")?).map_err(error)?;
            install_tools(&source, &dest)?;
            sdk::invalidate_image_cache();
            return Ok(json!("SDK ready"));
        }
        "cancel" => {
            lib::CANCEL.fetch_add(1, Ordering::Relaxed);
            return Ok(json!("Cancelled"));
        }
        "progress" => return Ok(json!(lib::PROGRESS.load(Ordering::Relaxed))),
        "progress_detail" => {
            let bytes = lib::PROGRESS.load(Ordering::Relaxed);
            let total = lib::PROGRESS_TOTAL.load(Ordering::Relaxed);
            let percent = bytes
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(0)
                .min(100);
            return Ok(json!({ "bytes": bytes, "total": total, "percent": percent }));
        }
        "history" => return Ok(json!(store.history()?)),
        "preferences" => {
            let mut all = json!({});
            for d in store.list()? {
                all[&d.id] = store.preferences(&d.id, None)?
            }
            return Ok(all);
        }
        "info" => {
            let sdk_opt = s.sdk().ok();
            let sdk = sdk_opt.clone().unwrap_or_default();
            let default_sdk = sdk::default_sdk_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let sdk_path_str = sdk_opt
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let exe_path = std::env::current_exe()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| "soalth.exe".into());
            return Ok(
                json!({"abi":config::native_abi(),"api":api_server::running(),"adb":sdk::get_adb_path(&sdk).is_file(),"repairTools":sdk::can_repair_tools(&sdk),"sdk":sdk::check_sdk_tools(&sdk).is_ok(),"sdkPath":sdk_path_str,"defaultSdkPath":default_sdk,"emulator":sdk::get_emulator_path(&sdk).is_file(),"free":fs2::available_space(&store.devices_dir).map_err(error)?,"library":store.devices_dir,"signed":option_env!("SOALTH_UPDATE_KEY").is_some_and(|k|!k.trim().is_empty()),"recommendedCpu":crate::avd_manager::recommended_cpu_cores(),"mcpTools":crate::mcp::tool_definitions().len(),"mcpResources":crate::mcp::resource_definitions().len(),"exePath":exe_path}),
            );
        }
        "gallery" => {
            let mut data = vec![];
            for f in lib::files(&crate::paths::media()?, true)? {
                if let Some(name) = f.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with(&format!("{id}_"))
                        || name.starts_with(&format!("shw_recording_{id}_"))
                    {
                        data.push(
                            json!({"path":f,"file":name,"size":f.metadata().map_err(error)?.len()}),
                        )
                    }
                }
            }
            return Ok(json!(data));
        }
        "preview" => {
            let name = v.as_str().ok_or("Missing capture")?;
            if !name.ends_with(".png")
                || std::path::Path::new(name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    != Some(name)
            {
                return Err("Invalid capture".into());
            }
            return Ok(json!(base64::engine::general_purpose::STANDARD.encode(
                fs::read(crate::paths::media()?.join(name)).map_err(error)?
            )));
        }
        "backups" => {
            let dir = store.devices_dir.join(".backups");
            if !dir.is_dir() {
                return Ok(json!([]));
            }
            return Ok(json!(lib::files(&dir, true)?
                .into_iter()
                .filter(|p| p.to_string_lossy().ends_with(".tar.gz"))
                .collect::<Vec<_>>()));
        }
        "storage" => {
            let mut items = vec![];
            for dir in [
                store.devices_dir.clone(),
                store.devices_dir.join(".trash"),
                lib::root()?,
            ] {
                if !dir.is_dir() {
                    continue;
                }
                for item in fs::read_dir(&dir).map_err(error)? {
                    let p = item.map_err(error)?.path();
                    if p.is_symlink() || !p.join("config.ini").is_file() {
                        continue;
                    }
                    let name = p.file_name().unwrap().to_string_lossy();
                    items.push(json!({"name":name,"path":p,"size":lib::size(&p)?,"trash":dir.ends_with(".trash"),"local":dir==store.devices_dir,"managed":dir==store.devices_dir&&store.get(&name).is_some()}));
                }
            }
            return Ok(json!(items));
        }
        "purge" => {
            let _guard = s.emulator_store.operations.lock().map_err(error)?;
            let root = store.devices_dir.join(".trash");
            if !root.exists() {
                return Ok(json!("Trash is already empty"));
            }
            if root.is_symlink() {
                return Err("Invalid trash".into());
            }
            for item in fs::read_dir(&root).map_err(error)? {
                let path = item.map_err(error)?.path();
                if path.is_symlink() {
                    continue;
                }
                if path.is_dir() {
                    if path.join("config.ini").is_file() {
                        lib::idle(&path)?;
                    }
                    lib::remove_dir_retry(&path)?;
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
            let _ = fs::remove_dir(&root);
            return Ok(json!("Trash emptied"));
        }
        "images" => {
            let mut data = vec![];
            let root = s.sdk()?.join("system-images");
            if root.exists() {
                for file in lib::files(&root, true)? {
                    if file.ends_with("source.properties") {
                        let path = file.parent().unwrap();
                        let pkg = format!(
                            "system-images;{}",
                            path.strip_prefix(&root)
                                .map_err(error)?
                                .to_string_lossy()
                                .replace(['/', '\\'], ";")
                        );
                        if crate::service::package(&pkg) {
                            data.push(json!({"package":pkg,"size":lib::size(path)?}))
                        }
                    }
                }
            }
            return Ok(json!(data));
        }
        "uninstall" => {
            let _guard = s.emulator_store.operations.lock().map_err(error)?;
            let pkg = v.as_str().ok_or("Missing package")?;
            return uninstall_system_image(s, pkg).map(|_| json!("Uninstalled"));
        }
        "uninstall_plan" => {
            return crate::uninstaller::plan(s);
        }
        "clean_uninstall" => {
            return crate::uninstaller::execute(s, &v);
        }
        "external_emulators" => {
            return Ok(json!(s.discover_external_avds()));
        }
        "stop_external" => {
            let port = v["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .ok_or("Missing emulator port")?;
            s.stop_external_emulator(port)?;
            return Ok(json!({ "stopped": port }));
        }
        _ => {}
    }
    let d = s.device(id)?;
    if op == "resources" {
        let mut data = json!({});
        for line in fs::read_to_string(store.devices_dir.join(id).join("config.ini"))
            .map_err(error)?
            .lines()
        {
            if let Some((k, val)) = line.split_once('=') {
                data[k.trim()] = json!(val.trim())
            }
        }
        return Ok(data);
    }
    if op == "emu_log" {
        let avd_dir = store.devices_dir.join(id);
        let summary = crate::emulator::extract_emulator_error(&avd_dir);
        let tail = crate::emulator::read_emulator_log_tail(&avd_dir, 40);
        return Ok(json!({ "summary": summary, "tail": tail }));
    }
    if d.status != "running" {
        return Err("Device must be running".into());
    }
    let sdk = s.sdk()?;
    let serial = format!("emulator-{}", d.port);
    match op {
        "stream_info" => {
            let (url, token) = crate::display_stream::ensure_stream_server(s.clone())?;
            Ok(json!({ "url": url, "token": token }))
        }
        "frame" => {
            let png = adb(&sdk, &["-s", &serial, "exec-out", "screencap", "-p"], 8)?;
            if !png.starts_with(b"\x89PNG") {
                return Err("Frame unavailable".into());
            }
            Ok(json!(base64::engine::general_purpose::STANDARD.encode(png)))
        }
        "stats" => {
            if let Ok((cpu, ram, total)) = crate::display_stream::read_fast_stats(&d.id, d.port) {
                return Ok(json!({ "cpu": cpu, "ram": ram, "total": total }));
            }
            // Fallback via adb CLI using /proc/stat + /proc/meminfo (never `dumpsys cpuinfo`,
            // which stalls Android's system_server and can trigger "System UI isn't responding").
            let raw = command(
                &sdk,
                d.port,
                &["shell", "head -n 1 /proc/stat; echo ---; cat /proc/meminfo"],
            )?;
            let (cpu, ram, total) = crate::display_stream::parse_proc_stats(&d.id, &raw)?;
            Ok(json!({ "cpu": cpu, "ram": ram, "total": total }))
        }
        "log" => Ok(json!(command(
            &sdk,
            d.port,
            &["logcat", "-d", "-t", "200"]
        )?)),
        "apps" => Ok(json!(command(
            &sdk,
            d.port,
            &["shell", "pm list packages -3"]
        )?)),
        "input" => {
            let cmd = v.as_str().ok_or("Invalid input")?;
            crate::display_stream::validate_input_command(cmd)?;
            crate::display_stream::send_fast_input(&sdk, &d.id, d.port, cmd)?;
            Ok(json!("OK"))
        }
        "input_text" => {
            let raw = v.as_str().ok_or("Missing text")?;
            crate::display_stream::send_fast_text(&sdk, &d.id, d.port, raw)?;
            Ok(json!("OK"))
        }
        "open_url" => {
            let raw = v.as_str().ok_or("Missing URL")?;
            let url = crate::mcp::validate_open_url(raw)?;
            Ok(json!(crate::adb_bridge::shell(
                &sdk,
                &serial,
                &format!("am start -a android.intent.action.VIEW -d '{url}'"),
            )?))
        }
        _ => Err("Unknown tool".into()),
    }
}

fn install_tools(source: &std::path::Path, dest: &std::path::Path) -> Res<()> {
    let tools = dest.join("cmdline-tools");
    let suffix = if cfg!(windows) { ".bat" } else { "" };
    for name in ["sdkmanager", "avdmanager"] {
        if !source.join("bin").join(format!("{name}{suffix}")).is_file() {
            return Err(
                "Choose the extracted command-line tools folder containing bin and lib".into(),
            );
        }
    }
    if !source.join("lib").is_dir()
        || (tools != source && tools.starts_with(source))
        || tools.join("latest").exists()
    {
        return Err("Invalid or existing SDK destination".into());
    }
    // Enumerate the archive before staging inside it when source == tools.
    let mut files = Vec::new();
    for folder in ["bin", "lib"] {
        let path = source.join(folder);
        if path.is_symlink() {
            return Err("Expected a regular tools folder".into());
        }
        files.extend(lib::files(&path, true)?);
    }
    for name in ["NOTICE.txt", "source.properties"] {
        let path = source.join(name);
        if path.is_file() && !path.is_symlink() {
            files.push(path);
        }
    }
    fs::create_dir_all(&tools).map_err(error)?;
    let temp = tempfile::tempdir_in(&tools).map_err(error)?;
    for file in files {
        let target = temp.path().join(file.strip_prefix(source).map_err(error)?);
        fs::create_dir_all(target.parent().unwrap()).map_err(error)?;
        fs::copy(&file, target).map_err(error)?;
    }
    for name in ["sdkmanager", "avdmanager"] {
        if !temp
            .path()
            .join("bin")
            .join(format!("{name}{suffix}"))
            .is_file()
        {
            return Err("Incomplete command-line tools archive".into());
        }
    }
    fs::rename(temp.path(), tools.join("latest")).map_err(error)?;

    Ok(())
}

fn config_uses_image(config_path: &std::path::Path, fragment: &str) -> bool {
    let Ok(text) = fs::read_to_string(config_path) else {
        return false;
    };
    let slash_frag = format!("{fragment}/");
    text.lines().any(|line| {
        let Some((k, v)) = line.split_once('=') else {
            return false;
        };
        if !k.trim().to_ascii_lowercase().starts_with("image.sysdir.") {
            return false;
        }
        let norm = v.trim().replace('\\', "/");
        norm.trim_end_matches('/') == fragment || norm.contains(&slash_frag)
    })
}

pub(crate) fn uninstall_system_image(s: &AppState, pkg: &str) -> Res<()> {
    if !pkg.starts_with("system-images;") || !crate::service::package(pkg) {
        return Err("Invalid package".into());
    }
    let parts: Vec<&str> = pkg.split(';').collect();
    if parts.len() != 4
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('/') || p.contains('\\'))
    {
        return Err("Invalid system image package".into());
    }
    let fragment = format!("system-images/{}/{}/{}", parts[1], parts[2], parts[3]);
    let store = &s.device_store;

    // 1. Auto-purge deleted devices sitting in `.trash` so legacy trash never blocks uninstall.
    let trash_dir = store.devices_dir.join(".trash");
    if trash_dir.is_dir() && !trash_dir.is_symlink() {
        if let Ok(entries) = fs::read_dir(&trash_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_symlink() || !p.is_dir() {
                    continue;
                }
                if config_uses_image(&p.join("config.ini"), &fragment) {
                    let _ = lib::idle(&p);
                    lib::remove_dir_retry(&p)?;
                }
            }
        }
        let _ = fs::remove_dir(&trash_dir);
    }

    // 2. Check active Soalth devices and report the exact blocking device name.
    if store.devices_dir.is_dir() {
        for entry in fs::read_dir(&store.devices_dir).map_err(error)? {
            let p = entry.map_err(error)?.path();
            let dir_name = p.file_name().unwrap_or_default().to_string_lossy();
            if p.is_symlink() || !p.is_dir() || dir_name.starts_with('.') {
                continue;
            }
            if config_uses_image(&p.join("config.ini"), &fragment) {
                let label = store
                    .get(&dir_name)
                    .map(|d| d.display_name)
                    .unwrap_or_else(|| dir_name.into_owned());
                return Err(format!(
                    "Image is in use by device \"{label}\". Delete that device first."
                ));
            }
        }
    }

    // 3. Check external AVDs under ~/.android/avd (e.g. Android Studio AVDs).
    if let Ok(avd_root) = lib::root() {
        if avd_root.is_dir() {
            for entry in fs::read_dir(&avd_root).map_err(error)? {
                let p = entry.map_err(error)?.path();
                if p.is_symlink() || !p.is_dir() {
                    continue;
                }
                if config_uses_image(&p.join("config.ini"), &fragment) {
                    let name = p
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .trim_end_matches(".avd")
                        .to_string();
                    return Err(format!(
                        "Image is in use by external AVD \"{name}\". Delete it first."
                    ));
                }
            }
        }
    }

    // 4. Remove the verified SDK system-image folder directly (instant, zero Java/sdkmanager dependency).
    let sdk_root = s.sdk()?;
    let sys_root = sdk_root.join("system-images");
    let target = sys_root.join(parts[1]).join(parts[2]).join(parts[3]);
    if target.is_symlink() {
        return Err("Refusing to remove symlinked system image directory".into());
    }
    if target.exists() {
        let canon_root = sys_root.canonicalize().map_err(error)?;
        let canon_target = target.canonicalize().map_err(error)?;
        if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
            return Err("System image path escapes SDK directory".into());
        }
        lib::remove_dir_retry(&target).map_err(|e| {
            format!("Cannot uninstall {pkg} (close any running emulator using it): {e}")
        })?;
        // Clean up empty parent tag/API folders.
        let _ = fs::remove_dir(sys_root.join(parts[1]).join(parts[2]));
        let _ = fs::remove_dir(sys_root.join(parts[1]));
    }
    sdk::invalidate_image_cache();
    Ok(())
}

#[test]
fn install_flat_tools_inside_sdk_without_overwriting_originals() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cmdline-tools");
    for folder in ["bin", "lib"] {
        fs::create_dir_all(source.join(folder)).unwrap();
    }
    let suffix = if cfg!(windows) { ".bat" } else { "" };
    for name in ["sdkmanager", "avdmanager"] {
        fs::write(source.join(format!("bin/{name}{suffix}")), "fixture").unwrap();
    }
    fs::write(source.join("lib/test.jar"), "original").unwrap();
    fs::write(source.join("source.properties"), "metadata").unwrap();
    fs::write(source.join("unrelated"), "skip").unwrap();
    assert!(sdk::can_repair_tools(root.path()));
    assert!(sdk::check_sdk_tools(root.path())
        .unwrap_err()
        .contains("Workspace"));
    install_tools(&source, root.path()).unwrap();
    sdk::check_sdk_tools(root.path()).unwrap();
    assert!(!sdk::can_repair_tools(root.path()));
    assert!(source.join("latest/source.properties").is_file());
    assert!(!source.join("latest/unrelated").exists());
    fs::write(source.join("lib/test.jar"), "changed").unwrap();
    assert!(install_tools(&source, root.path()).is_err());
    assert_eq!(
        fs::read_to_string(source.join("latest/lib/test.jar")).unwrap(),
        "original"
    );
}

#[cfg(test)]
fn unpack_test_tools(sdk_dir: &std::path::Path, source: &std::path::Path) {
    let archive = sdk_dir.join("cmdline-tools/latest");
    for file in lib::files(&archive, true).unwrap() {
        let dest = source.join(file.strip_prefix(&archive).unwrap());
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(file, dest).unwrap();
    }
}

#[cfg(test)]
#[test]
#[ignore = "Requires Android SDK command-line tools and Java"]
fn check_real_unpacked_sdk() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cmdline-tools");
    let sdk_dir = sdk::detect_sdk().unwrap();
    unpack_test_tools(&sdk_dir, &source);
    install_tools(&source, root.path()).unwrap();
    for (tool, args) in [
        (sdk::get_sdkmanager_path(root.path()), vec!["--version"]),
        (
            sdk::get_avdmanager_path(root.path()),
            vec!["list", "device"],
        ),
    ] {
        let output = sdk::sdk_command(&tool)
            .env("ANDROID_HOME", root.path())
            .env("ANDROID_SDK_ROOT", root.path())
            .env("ANDROID_USER_HOME", root.path().join(".android"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stdout.is_empty());
    }
}

#[cfg(all(test, unix))]
#[test]
#[ignore = "Requires local API 31 ARM64 image, emulator, SDK tools and Java"]
fn create_avd_after_sdk_layout_repair() {
    let sdk_dir = sdk::detect_sdk().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("cmdline-tools");
    unpack_test_tools(&sdk_dir, &source);
    let image = "system-images/android-31/google_apis/arm64-v8a";
    for folder in [image, "emulator"] {
        fs::create_dir_all(root.join(folder)).unwrap();
        for file in ["package.xml", "source.properties"] {
            fs::copy(
                sdk_dir.join(folder).join(file),
                root.join(folder).join(file),
            )
            .unwrap();
        }
    }
    for file in ["userdata.img", "build.prop"] {
        fs::copy(sdk_dir.join(image).join(file), root.join(image).join(file)).unwrap();
    }
    std::os::unix::fs::symlink(
        sdk_dir.join(image).join("system.img"),
        root.join(image).join("system.img"),
    )
    .unwrap();
    fs::create_dir_all(root.join("emulator/lib")).unwrap();
    let props = "emulator/lib/hardware-properties.ini";
    fs::copy(sdk_dir.join(props), root.join(props)).unwrap();
    fs::create_dir_all(root.join(".android/avd")).unwrap();
    assert!(sdk::can_repair_tools(&root));
    install_tools(&source, &root).unwrap();
    let target = root.join("temporary.avd");
    let output = sdk::sdk_command(&sdk::get_avdmanager_path(&root))
        .env("ANDROID_HOME", &root)
        .env("ANDROID_SDK_ROOT", &root)
        .env("ANDROID_USER_HOME", root.join(".android"))
        .env("ANDROID_AVD_HOME", root.join(".android/avd"))
        .args([
            "create",
            "avd",
            "-n",
            "Ultra_Lab",
            "-k",
            "system-images;android-31;google_apis;arm64-v8a",
            "-d",
            "pixel",
            "--path",
        ])
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fs::read_to_string(target.join("config.ini"))
        .unwrap()
        .contains(&format!("image.sysdir.1={image}/")));
}
