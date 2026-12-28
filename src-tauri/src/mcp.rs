use crate::{
    adb_bridge,
    api_server::{AppState, API_TOKEN},
    config,
    emulator::{adb, command},
    extras, fingerprint, paths, sdk,
};
use actix_web::{web, HttpRequest, HttpResponse};
use base64::Engine;
use rand::Rng;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

pub const PROTOCOL_VERSION_LATEST: &str = "2025-03-26";
pub const SUPPORTED_PROTOCOLS: &[&str] = &["2025-03-26", "2024-11-05"];

fn sessions() -> &'static Mutex<HashSet<String>> {
    static SESSIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn new_session_id() -> String {
    let bytes: [u8; 16] = rand::thread_rng().gen();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time token check supporting both `Authorization: Bearer <token>`
/// (standard MCP HTTP clients) and `x-api-token: <token>` (Soalth REST clients).
fn is_authorized(req: &HttpRequest) -> bool {
    let Ok(guard) = API_TOKEN.lock() else {
        return false;
    };
    let Some(expected) = guard.as_deref() else {
        return false;
    };
    if expected.is_empty() {
        return false;
    }

    let provided = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let trimmed = s.trim();
            if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                Some(trimmed[7..].trim())
            } else {
                None
            }
        })
        .or_else(|| {
            req.headers()
                .get("x-api-token")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        });

    let Some(candidate) = provided else {
        return false;
    };
    constant_time_eq(candidate.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn unauthorized_response() -> HttpResponse {
    HttpResponse::Unauthorized()
        .insert_header(("WWW-Authenticate", "Bearer realm=\"soalth-mcp\""))
        .json(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32001,
                "message": "Unauthorized: provide Authorization: Bearer <token> or x-api-token header"
            }
        }))
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_text(text: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": text.into() }],
        "isError": false,
    })
}

fn tool_json(data: &Value) -> Value {
    let pretty = serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string());
    json!({
        "content": [{ "type": "text", "text": pretty }],
        "structuredContent": data,
        "isError": false,
    })
}

fn tool_error(msg: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg.into() }],
        "isError": true,
    })
}

/// Complete catalog of 23 native Soalth MCP tools.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        // ── Lifecycle ──
        json!({
            "name": "list_devices",
            "description": "List all managed Android virtual devices (AVDs) with status, ADB port, API level, profile, and root state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "description": "Optional status filter (e.g. 'running', 'stopped')."
                    }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "get_device",
            "description": "Get full metadata and hardware config.ini resources for a specific Android virtual device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Device ID." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "create_device",
            "description": "Create a new Android virtual device (AVD) managed by Soalth with hardware GPU acceleration and smart RAM/CPU defaults.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Display name for the new device (letters, digits, underscores, spaces)." },
                    "api_level": { "type": "integer", "description": "Android major API level (e.g. 37 for Android 17, 36 for Android 16, 35 for Android 15)." },
                    "api_id": { "type": "string", "description": "Optional exact SDK API segment (e.g. '37.2', '37.0', '36.1', '38.0-beta2')." },
                    "profile": { "type": "string", "description": "Optional hardware/fingerprint profile name (e.g. 'Google Pixel 9 Pro')." },
                    "abi": { "type": "string", "description": "Optional ABI override (defaults to host native ABI)." },
                    "tag": { "type": "string", "description": "Optional system image tag (e.g. 'google_apis', 'google_apis_playstore', 'google_apis_ps16k')." },
                    "ram_mb": { "type": "integer", "description": "RAM allocation in MB (e.g. 3072 or 4096)." },
                    "cpu_cores": { "type": "integer", "description": "Virtual CPU core count (e.g. 4)." }
                },
                "required": ["name"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "start_device",
            "description": "Start a stopped Soalth-managed Android virtual device (always use this instead of running emulator.exe directly so UI, 60 FPS Display Popup, and library state stay synchronized).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Device ID to start." },
                    "headless": { "type": "boolean", "description": "Start without opening Soalth's Display Popup window (default false)." },
                    "cold_boot": { "type": "boolean", "description": "Bypass Quick Boot snapshot and perform a clean cold boot (default false)." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "stop_device",
            "description": "Stop a running or unresponsive Android virtual device and clean up stale lock files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Device ID to stop." },
                    "force": { "type": "boolean", "description": "Immediately force-kill QEMU/emulator process tree (default false)." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "clone_device",
            "description": "Clone a stopped Android virtual device to a new independent copy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Source device ID (must be stopped)." },
                    "name": { "type": "string", "description": "Name for the cloned device." }
                },
                "required": ["id", "name"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "delete_device",
            "description": "Permanently delete a stopped Android virtual device, its disk folder, and its AVD registration.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Device ID to delete (must be stopped)." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true }
        }),
        json!({
            "name": "snapshot",
            "description": "Save, load, or list Quick Boot snapshots for a running device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "action": { "type": "string", "enum": ["save", "load", "list"], "description": "Snapshot operation." },
                    "name": { "type": "string", "description": "Snapshot name (required for save/load)." }
                },
                "required": ["id", "action"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        // ── Screen & UI Automation ──
        json!({
            "name": "screenshot",
            "description": "Capture a live PNG screenshot of a running Android device and return it as a native MCP image block.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "ui_tree",
            "description": "Dump the current Android UI accessibility hierarchy (uiautomator XML) to inspect visible text, resource-ids, and exact tap bounds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "tap",
            "description": "Tap the Android screen at exact pixel coordinates (x, y).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "x": { "type": "integer", "minimum": 0, "description": "Horizontal pixel coordinate." },
                    "y": { "type": "integer", "minimum": 0, "description": "Vertical pixel coordinate." }
                },
                "required": ["id", "x", "y"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "swipe",
            "description": "Perform a touch swipe gesture from (x1, y1) to (x2, y2).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "x1": { "type": "integer", "minimum": 0 },
                    "y1": { "type": "integer", "minimum": 0 },
                    "x2": { "type": "integer", "minimum": 0 },
                    "y2": { "type": "integer", "minimum": 0 },
                    "duration_ms": { "type": "integer", "minimum": 50, "maximum": 5000, "description": "Swipe duration in milliseconds (default 300)." }
                },
                "required": ["id", "x1", "y1", "x2", "y2"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "input_text",
            "description": "Type ASCII text into the currently focused Android input field.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "text": { "type": "string", "description": "Text to type on the device." }
                },
                "required": ["id", "text"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "press_key",
            "description": "Send an Android hardware or navigation keyevent (e.g. BACK, HOME, APP_SWITCH, POWER, VOLUME_UP, VOLUME_DOWN, ENTER, DEL).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "key": { "type": "string", "description": "Key name (BACK, HOME, APP_SWITCH, POWER, ENTER, etc.) or numeric Android keycode." }
                },
                "required": ["id", "key"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "open_url",
            "description": "Open a web URL or Android Deep Link (myapp://...) on a running device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "url": { "type": "string", "description": "URL or Deep Link URI to open." }
                },
                "required": ["id", "url"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        // ── ADB & Apps ──
        json!({
            "name": "adb_shell",
            "description": "Execute an adb shell command on a running Android device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "cmd": { "type": "string", "description": "Shell command to execute inside Android." }
                },
                "required": ["id", "cmd"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "install_apk",
            "description": "Install a local .apk file onto a running Android device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "apk_path": { "type": "string", "description": "Absolute host file path to the .apk file." }
                },
                "required": ["id", "apk_path"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "list_packages",
            "description": "List installed third-party Android packages on a running device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "filter": { "type": "string", "description": "Optional case-insensitive package name substring filter." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "get_logcat",
            "description": "Read recent Android logcat entries from a running device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Number of recent logcat lines (default 150)." },
                    "filter": { "type": "string", "description": "Optional case-insensitive substring filter." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        // ── Identity, GPS & Network ──
        json!({
            "name": "list_profiles",
            "description": "List available hardware & device fingerprint profiles (Google Pixel, Samsung Galaxy, OnePlus, Xiaomi, Sony, etc.).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional search substring matching brand, model, or profile name." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "apply_profile",
            "description": "Apply a hardware/identity fingerprint profile to a running device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "profile_name": { "type": "string", "description": "Exact profile name from list_profiles." }
                },
                "required": ["id", "profile_name"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "set_gps",
            "description": "Mock GPS latitude and longitude on a running Android device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 }
                },
                "required": ["id", "lat", "lon"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "set_proxy",
            "description": "Enable or disable a per-device HTTP proxy (e.g. Burp Suite or mitmproxy at 10.0.2.2:8080).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Device ID." },
                    "enabled": { "type": "boolean", "description": "Enable or disable the proxy." },
                    "host": { "type": "string", "description": "Proxy host (default 10.0.2.2)." },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535, "description": "Proxy port (default 8080)." }
                },
                "required": ["id", "enabled"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
    ]
}

pub fn resource_definitions() -> Vec<Value> {
    vec![
        json!({
            "uri": "soalth://devices",
            "name": "Managed Android Devices",
            "description": "Live JSON inventory of all Android Virtual Devices managed by Soalth.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "soalth://profiles",
            "name": "Hardware & Fingerprint Profiles",
            "description": "Catalog of bundled and custom Android hardware identity profiles.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "soalth://workspace",
            "name": "Workspace & SDK Status",
            "description": "Host ABI, Android SDK toolchain readiness, free storage, and API/MCP server state.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "soalth://openapi",
            "name": "Soalth OpenAPI Specification",
            "description": "OpenAPI 3.0 JSON specification for Soalth's local REST API.",
            "mimeType": "application/json"
        }),
    ]
}

pub fn prompt_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "inspect-app-screen",
            "description": "Capture the current Android screen and UI accessibility tree to analyze layout, text, and clickable controls.",
            "arguments": [
                {
                    "name": "device_id",
                    "description": "ID of the running Android virtual device.",
                    "required": true
                }
            ]
        }),
        json!({
            "name": "debug-app-crash",
            "description": "Collect recent logcat errors, installed packages, and device config to diagnose an Android app crash.",
            "arguments": [
                {
                    "name": "device_id",
                    "description": "ID of the running Android virtual device.",
                    "required": true
                },
                {
                    "name": "package",
                    "description": "Optional Android application package name (e.g. com.example.app).",
                    "required": false
                }
            ]
        }),
    ]
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("Missing required string argument: {key}"))
}

fn require_u64(args: &Value, key: &str) -> Result<u64, String> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("Missing required non-negative integer argument: {key}"))
}

fn require_f64(args: &Value, key: &str) -> Result<f64, String> {
    args.get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("Missing required numeric argument: {key}"))
}

fn sdk_path_of(state: &AppState) -> Result<PathBuf, String> {
    state
        .config
        .lock()
        .map_err(|e| e.to_string())?
        .sdk_path
        .clone()
        .map(PathBuf::from)
        .ok_or_else(|| "SDK not configured".to_string())
}

fn running_device(state: &AppState, id: &str) -> Result<(u16, String), String> {
    let dev = state
        .device_store
        .get(id)
        .ok_or_else(|| format!("Device not found: {id}"))?;
    if dev.status != "running" || dev.port == 0 {
        return Err(format!(
            "Device '{id}' must be running (current status: {})",
            dev.status
        ));
    }
    Ok((dev.port, format!("emulator-{}", dev.port)))
}

/// Safely encode text for `adb shell input text`.
pub fn format_adb_input_text(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > 512 {
        return Err("Text must be between 1 and 512 characters".into());
    }
    let mut out = String::with_capacity(raw.len() * 2);
    for ch in raw.chars() {
        if ch.is_control() {
            return Err("Control characters are not allowed in input_text".into());
        }
        match ch {
            ' ' => out.push_str("%s"),
            '\\' | '"' | '\'' | '`' | '$' | '&' | '|' | ';' | '<' | '>' | '(' | ')' | '[' | ']'
            | '{' | '}' | '*' | '?' | '~' | '#' | '!' => {
                out.push('\\');
                out.push(ch);
            }
            c if c.is_ascii() => out.push(c),
            _ => {
                return Err(
                    "Only ASCII printable characters are supported by adb input text".into(),
                )
            }
        }
    }
    Ok(out)
}

/// Validate a URL or Deep Link before passing to `am start -a android.intent.action.VIEW -d`.
pub fn validate_open_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("URL must be between 1 and 2048 characters".into());
    }
    if !trimmed.contains("://") {
        return Err("URL must include a scheme (e.g. https:// or myapp://)".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '\'' | '"' | '`' | ';' | '|' | '\n' | '\r' | ' '))
    {
        return Err("URL contains disallowed characters or whitespace".into());
    }
    Ok(trimmed.to_string())
}

/// Normalize keyevent names (`BACK` -> `KEYCODE_BACK`, numeric `4` -> `4`).
pub fn normalize_keyevent(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Key cannot be empty".into());
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Ok(trimmed.to_string());
    }
    let upper = trimmed.to_ascii_uppercase();
    if !upper
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err("Invalid keyevent name".into());
    }
    if upper.starts_with("KEYCODE_") {
        Ok(upper)
    } else {
        Ok(format!("KEYCODE_{upper}"))
    }
}

fn execute_tool(state: &AppState, name: &str, args: &Value) -> Value {
    match execute_tool_inner(state, name, args) {
        Ok(v) => v,
        Err(msg) => tool_error(msg),
    }
}

fn execute_tool_inner(state: &AppState, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "list_devices" => {
            let filter = args.get("status").and_then(Value::as_str);
            let mut list = state.device_store.list()?;
            if let Some(st) = filter {
                list.retain(|d| d.status.eq_ignore_ascii_case(st));
            }
            let external = state.discover_external_avds();
            let mut payload = json!({ "devices": list, "count": list.len() });
            if !external.is_empty() {
                payload["external_emulators"] = json!(external);
            }
            Ok(tool_json(&payload))
        }
        "get_device" => {
            let id = require_str(args, "id")?;
            let dev = state
                .device_store
                .get(id)
                .ok_or_else(|| format!("Device not found: {id}"))?;
            let ini_path = state.device_store.devices_dir.join(id).join("config.ini");
            let mut resources = serde_json::Map::new();
            if let Ok(raw) = fs::read_to_string(ini_path) {
                for line in raw.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        resources.insert(k.trim().to_string(), json!(v.trim()));
                    }
                }
            }
            Ok(tool_json(&json!({
                "device": dev,
                "resources": Value::Object(resources),
            })))
        }
        "list_profiles" => {
            let q = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let mut profiles = fingerprint::list_profiles(&paths::profiles_dir());
            if !q.is_empty() {
                profiles.retain(|p| {
                    p.name.to_lowercase().contains(&q)
                        || p.brand.to_lowercase().contains(&q)
                        || p.model.to_lowercase().contains(&q)
                });
            }
            Ok(tool_json(
                &json!({ "profiles": profiles, "count": profiles.len() }),
            ))
        }
        "create_device" => {
            let _ = require_str(args, "name")?;
            let data = state.execute("create", "", args.clone())?;
            Ok(tool_json(&data))
        }
        "start_device" => {
            let id = require_str(args, "id")?;
            let headless = args
                .get("headless")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cold_boot = args
                .get("cold_boot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let data = state.execute(
                "start",
                id,
                json!({ "headless": headless, "cold_boot": cold_boot }),
            )?;
            Ok(tool_json(&data))
        }
        "stop_device" => {
            let id = require_str(args, "id")?;
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let data = state.execute("stop", id, json!({ "force": force }))?;
            Ok(tool_json(&data))
        }
        "clone_device" => {
            let id = require_str(args, "id")?;
            let target_name = require_str(args, "name")?;
            let data = state.execute("clone", id, json!({ "name": target_name }))?;
            Ok(tool_json(&data))
        }
        "delete_device" => {
            let id = require_str(args, "id")?;
            let data = state.execute("delete", id, Value::Null)?;
            Ok(tool_json(&data))
        }
        "snapshot" => {
            let id = require_str(args, "id")?;
            let action = require_str(args, "action")?;
            let snap_name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let data = state.execute(
                "snapshot",
                id,
                json!({ "action": action, "name": snap_name }),
            )?;
            Ok(tool_json(&data))
        }
        "screenshot" => {
            let id = require_str(args, "id")?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let png = adb(
                &sdk_path,
                &["-s", &serial, "exec-out", "screencap", "-p"],
                10,
            )?;
            if !png.starts_with(b"\x89PNG") {
                return Err("Screenshot frame unavailable".into());
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
            Ok(json!({
                "content": [
                    {
                        "type": "image",
                        "data": b64,
                        "mimeType": "image/png"
                    },
                    {
                        "type": "text",
                        "text": format!("Captured PNG screenshot from {id} ({} bytes)", png.len())
                    }
                ],
                "isError": false
            }))
        }
        "ui_tree" => {
            let id = require_str(args, "id")?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let out = adb_bridge::shell(
                &sdk_path,
                &serial,
                "uiautomator dump /dev/tty 2>/dev/null | sed 's/UI hierchary dumped to: \\/dev\\/tty//'",
            )?;
            let trimmed = out.trim();
            if trimmed.is_empty() {
                return Err("UI hierarchy dump returned empty output".into());
            }
            Ok(tool_text(trimmed))
        }
        "tap" => {
            let id = require_str(args, "id")?;
            let x = require_u64(args, "x")?;
            let y = require_u64(args, "y")?;
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            command(&sdk_path, port, &["shell", &format!("input tap {x} {y}")])?;
            Ok(tool_text(format!("Tapped ({x}, {y}) on {id}")))
        }
        "swipe" => {
            let id = require_str(args, "id")?;
            let x1 = require_u64(args, "x1")?;
            let y1 = require_u64(args, "y1")?;
            let x2 = require_u64(args, "x2")?;
            let y2 = require_u64(args, "y2")?;
            let dur = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(300)
                .clamp(50, 5000);
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            command(
                &sdk_path,
                port,
                &["shell", &format!("input swipe {x1} {y1} {x2} {y2} {dur}")],
            )?;
            Ok(tool_text(format!(
                "Swiped ({x1},{y1}) -> ({x2},{y2}) over {dur}ms on {id}"
            )))
        }
        "input_text" => {
            let id = require_str(args, "id")?;
            let text = require_str(args, "text")?;
            let encoded = format_adb_input_text(text)?;
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            command(
                &sdk_path,
                port,
                &["shell", &format!("input text {encoded}")],
            )?;
            Ok(tool_text(format!("Typed text into {id}")))
        }
        "press_key" => {
            let id = require_str(args, "id")?;
            let key = normalize_keyevent(require_str(args, "key")?)?;
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            command(
                &sdk_path,
                port,
                &["shell", &format!("input keyevent {key}")],
            )?;
            Ok(tool_text(format!("Sent keyevent {key} to {id}")))
        }
        "open_url" => {
            let id = require_str(args, "id")?;
            let url = validate_open_url(require_str(args, "url")?)?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let out = adb_bridge::shell(
                &sdk_path,
                &serial,
                &format!("am start -a android.intent.action.VIEW -d '{url}'"),
            )?;
            Ok(tool_text(if out.trim().is_empty() {
                format!("Opened {url} on {id}")
            } else {
                out
            }))
        }
        "adb_shell" => {
            let id = require_str(args, "id")?;
            let cmd = require_str(args, "cmd")?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let out = adb_bridge::shell(&sdk_path, &serial, cmd)?;
            Ok(tool_text(out))
        }
        "install_apk" => {
            let id = require_str(args, "id")?;
            let apk_path = require_str(args, "apk_path")?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let out = adb_bridge::install_apk(&sdk_path, &serial, apk_path)?;
            Ok(tool_text(out))
        }
        "list_packages" => {
            let id = require_str(args, "id")?;
            let filter = args
                .get("filter")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let raw = command(&sdk_path, port, &["shell", "pm list packages -3"])?;
            let packages: Vec<String> = raw
                .lines()
                .map(|l| l.trim().trim_start_matches("package:").to_string())
                .filter(|p| {
                    !p.is_empty() && (filter.is_empty() || p.to_lowercase().contains(&filter))
                })
                .collect();
            Ok(tool_json(
                &json!({ "packages": packages, "count": packages.len() }),
            ))
        }
        "get_logcat" => {
            let id = require_str(args, "id")?;
            let lines = args
                .get("lines")
                .and_then(Value::as_u64)
                .unwrap_or(150)
                .clamp(1, 2000);
            let filter = args
                .get("filter")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let count = lines.to_string();
            let raw = command(&sdk_path, port, &["logcat", "-d", "-t", &count])?;
            let text = if filter.is_empty() {
                raw
            } else {
                raw.lines()
                    .filter(|l| l.to_lowercase().contains(&filter))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(tool_text(text))
        }
        "apply_profile" => {
            let id = require_str(args, "id")?;
            let profile_name = require_str(args, "profile_name")?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let profiles = fingerprint::list_profiles(&paths::profiles_dir());
            let profile = profiles
                .into_iter()
                .find(|p| p.name == profile_name)
                .ok_or_else(|| format!("Profile not found: {profile_name}"))?;
            let summary = fingerprint::apply_to_device(&sdk_path, &serial, &profile)?;
            Ok(tool_text(summary))
        }
        "set_gps" => {
            let id = require_str(args, "id")?;
            let lat = require_f64(args, "lat")?;
            let lon = require_f64(args, "lon")?;
            if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                return Err("Coordinates out of range (lat -90..90, lon -180..180)".into());
            }
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            extras::set_gps(&sdk_path, &serial, lat, lon)?;
            Ok(tool_text(format!(
                "Set GPS location on {id} to ({lat}, {lon})"
            )))
        }
        "set_proxy" => {
            let id = require_str(args, "id")?;
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "Missing required boolean argument: enabled".to_string())?;
            let host = args
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or("10.0.2.2");
            let port = args.get("port").and_then(Value::as_u64).unwrap_or(8080);
            let data = state.execute(
                "proxy",
                id,
                json!({ "enabled": enabled, "host": host, "port": port }),
            )?;
            Ok(tool_json(&data))
        }
        _ => Err(format!("Unknown MCP tool: {name}")),
    }
}

fn read_resource(state: &AppState, uri: &str) -> Result<Value, String> {
    match uri {
        "soalth://devices" => {
            let list = state.device_store.list()?;
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&list).unwrap_or_default()
                }]
            }))
        }
        "soalth://profiles" => {
            let profiles = fingerprint::list_profiles(&paths::profiles_dir());
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&profiles).unwrap_or_default()
                }]
            }))
        }
        "soalth://workspace" => {
            let sdk_root = state.sdk().unwrap_or_default();
            let free = fs2::available_space(&state.device_store.devices_dir).unwrap_or(0);
            let port = state
                .config
                .lock()
                .map(|c| c.api_server_port)
                .unwrap_or(8080);
            let info = json!({
                "name": "Soalth",
                "version": env!("CARGO_PKG_VERSION"),
                "abi": config::native_abi(),
                "sdk_ready": sdk::check_sdk_tools(&sdk_root).is_ok(),
                "adb_ready": sdk::get_adb_path(&sdk_root).is_file(),
                "emulator_ready": sdk::get_emulator_path(&sdk_root).is_file(),
                "free_bytes": free,
                "library": state.device_store.devices_dir,
                "api_port": port,
                "mcp_endpoint": format!("http://127.0.0.1:{port}/mcp"),
            });
            Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&info).unwrap_or_default()
                }]
            }))
        }
        "soalth://openapi" => Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": include_str!("../../openapi.json")
            }]
        })),
        _ => Err(format!("Resource not found: {uri}")),
    }
}

fn render_prompt(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "inspect-app-screen" => {
            let device_id = require_str(args, "device_id")?;
            Ok(json!({
                "description": "Inspect the active Android screen and interactive hierarchy.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Inspect Android device '{device_id}':\n1. Call `screenshot` with id='{device_id}' to view the live screen.\n2. Call `ui_tree` with id='{device_id}' to extract clickable nodes, text labels, and [x,y] bounds.\n3. Summarize the current screen state and interactive elements."
                        )
                    }
                }]
            }))
        }
        "debug-app-crash" => {
            let device_id = require_str(args, "device_id")?;
            let pkg = args.get("package").and_then(Value::as_str).unwrap_or("");
            let filter_hint = if pkg.is_empty() {
                "filter='AndroidRuntime' or 'FATAL'"
            } else {
                pkg
            };
            Ok(json!({
                "description": "Collect logs and device diagnostics for an Android crash.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Diagnose crash on Android device '{device_id}':\n1. Call `get_device` (id='{device_id}') to check RAM, GPU, and API level.\n2. Call `get_logcat` (id='{device_id}', lines=250, filter='{filter_hint}') to capture the stack trace.\n3. Call `list_packages` (id='{device_id}') if package verification is needed.\n4. Explain the root cause and suggested fix."
                        )
                    }
                }]
            }))
        }
        _ => Err(format!("Prompt not found: {name}")),
    }
}

/// Process a single JSON-RPC 2.0 message. Returns `(Option<response>, Option<new_session_id>)`.
/// Notifications (messages without an `id`) return `(None, None)`.
async fn handle_rpc_message(state: Arc<AppState>, msg: Value) -> (Option<Value>, Option<String>) {
    let Some(obj) = msg.as_object() else {
        return (
            Some(jsonrpc_err(Value::Null, -32600, "Invalid Request")),
            None,
        );
    };
    let id = obj.get("id").cloned();
    let is_notification = id.is_none();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        if is_notification {
            return (None, None);
        }
        return (
            Some(jsonrpc_err(
                id.unwrap_or(Value::Null),
                -32600,
                "Missing method",
            )),
            None,
        );
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    if is_notification {
        // MCP lifecycle notifications (`notifications/initialized`, `notifications/cancelled`, etc.)
        return (None, None);
    }
    let req_id = id.unwrap();

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION_LATEST);
            let negotiated = if SUPPORTED_PROTOCOLS.contains(&requested) {
                requested
            } else {
                PROTOCOL_VERSION_LATEST
            };
            let sid = new_session_id();
            if let Ok(mut set) = sessions().lock() {
                set.insert(sid.clone());
            }
            let result = json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "soalth",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "Soalth native Android Emulator Studio MCP server. Always create, start, and stop AVDs via Soalth MCP tools (list_devices, create_device, start_device, stop_device) instead of invoking emulator.exe directly so the Soalth UI, library database, and 60 FPS Display Popup remain synchronized."
            });
            (Some(jsonrpc_ok(req_id, result)), Some(sid))
        }
        "ping" => (Some(jsonrpc_ok(req_id, json!({}))), None),
        "tools/list" => (
            Some(jsonrpc_ok(req_id, json!({ "tools": tool_definitions() }))),
            None,
        ),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str).map(String::from)
            else {
                return (
                    Some(jsonrpc_err(req_id, -32602, "Missing required param: name")),
                    None,
                );
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let known = tool_definitions()
                .iter()
                .any(|t| t["name"].as_str() == Some(tool_name.as_str()));
            if !known {
                return (
                    Some(jsonrpc_err(
                        req_id,
                        -32602,
                        format!("Unknown tool: {tool_name}"),
                    )),
                    None,
                );
            }
            let st = state.clone();
            let res = web::block(move || execute_tool(&st, &tool_name, &arguments)).await;
            let payload = match res {
                Ok(v) => jsonrpc_ok(req_id, v),
                Err(e) => jsonrpc_ok(req_id, tool_error(format!("Internal worker error: {e}"))),
            };
            (Some(payload), None)
        }
        "resources/list" => (
            Some(jsonrpc_ok(
                req_id,
                json!({ "resources": resource_definitions() }),
            )),
            None,
        ),
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str).map(String::from) else {
                return (
                    Some(jsonrpc_err(req_id, -32602, "Missing required param: uri")),
                    None,
                );
            };
            let st = state.clone();
            let res = web::block(move || read_resource(&st, &uri)).await;
            let payload = match res {
                Ok(Ok(v)) => jsonrpc_ok(req_id, v),
                Ok(Err(e)) => jsonrpc_err(req_id, -32002, e),
                Err(e) => jsonrpc_err(req_id, -32603, e.to_string()),
            };
            (Some(payload), None)
        }
        "prompts/list" => (
            Some(jsonrpc_ok(
                req_id,
                json!({ "prompts": prompt_definitions() }),
            )),
            None,
        ),
        "prompts/get" => {
            let Some(prompt_name) = params.get("name").and_then(Value::as_str) else {
                return (
                    Some(jsonrpc_err(req_id, -32602, "Missing required param: name")),
                    None,
                );
            };
            let p_args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match render_prompt(prompt_name, &p_args) {
                Ok(v) => (Some(jsonrpc_ok(req_id, v)), None),
                Err(e) => (Some(jsonrpc_err(req_id, -32602, e)), None),
            }
        }
        _ => (
            Some(jsonrpc_err(
                req_id,
                -32601,
                format!("Method not found: {method}"),
            )),
            None,
        ),
    }
}

// ── Actix-Web HTTP Handlers (Streamable HTTP MCP Transport) ──────────────────

async fn mcp_post(req: HttpRequest, state: web::Data<AppState>, body: web::Bytes) -> HttpResponse {
    if !is_authorized(&req) {
        return unauthorized_response();
    }

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return HttpResponse::BadRequest().json(jsonrpc_err(
                Value::Null,
                -32700,
                format!("Parse error: {e}"),
            ));
        }
    };

    let state_arc = state.into_inner();

    // Support both single JSON-RPC messages and JSON-RPC batch arrays.
    if let Value::Array(items) = parsed {
        if items.is_empty() {
            return HttpResponse::BadRequest().json(jsonrpc_err(
                Value::Null,
                -32600,
                "Empty batch",
            ));
        }
        let mut responses = Vec::new();
        let mut created_session: Option<String> = None;
        for item in items {
            let (resp, sid) = handle_rpc_message(state_arc.clone(), item).await;
            if let Some(s) = sid {
                created_session = Some(s);
            }
            if let Some(r) = resp {
                responses.push(r);
            }
        }
        if responses.is_empty() {
            return HttpResponse::Accepted().finish();
        }
        let mut builder = HttpResponse::Ok();
        if let Some(sid) = created_session {
            builder.insert_header(("Mcp-Session-Id", sid));
        }
        return builder.json(responses);
    }

    let (resp, created_session) = handle_rpc_message(state_arc, parsed).await;
    match resp {
        None => HttpResponse::Accepted().finish(),
        Some(payload) => {
            let mut builder = HttpResponse::Ok();
            if let Some(sid) = created_session {
                builder.insert_header(("Mcp-Session-Id", sid));
            }
            builder.json(payload)
        }
    }
}

async fn mcp_get(req: HttpRequest) -> HttpResponse {
    if !is_authorized(&req) {
        return unauthorized_response();
    }
    HttpResponse::Ok().json(json!({
        "name": "soalth",
        "version": env!("CARGO_PKG_VERSION"),
        "protocolVersion": PROTOCOL_VERSION_LATEST,
        "supportedProtocols": SUPPORTED_PROTOCOLS,
        "transport": "streamable-http",
        "toolsCount": tool_definitions().len(),
        "resourcesCount": resource_definitions().len(),
        "promptsCount": prompt_definitions().len(),
    }))
}

async fn mcp_delete(req: HttpRequest) -> HttpResponse {
    if !is_authorized(&req) {
        return unauthorized_response();
    }
    if let Some(sid) = req
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(mut set) = sessions().lock() {
            set.remove(sid.trim());
        }
    }
    HttpResponse::NoContent().finish()
}

pub(crate) fn configure_mcp_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::resource("/mcp")
            .route(web::post().to(mcp_post))
            .route(web::get().to(mcp_get))
            .route(web::delete().to(mcp_delete)),
    );
}

// ── Native Stdio MCP Bridge (`soalth --mcp-stdio`) ───────────────────────────

/// Run Soalth as a newline-delimited JSON-RPC 2.0 stdio MCP server that forwards
/// calls cleanly to the running Soalth instance's `/mcp` endpoint using the local
/// `config.json` port & API token.
pub fn run_stdio_bridge() -> Result<(), String> {
    let cfg_path = paths::config_file();
    let cfg = config::load(&cfg_path).map_err(|e| format!("Failed to load Soalth config: {e}"))?;
    let endpoint = format!("http://127.0.0.1:{}/mcp", cfg.api_server_port);
    let token = cfg.api_token;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Runtime init failed: {e}"))?;

    rt.block_on(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| format!("HTTP client error: {e}"))?;

        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut lines = BufReader::new(stdin).lines();
        let mut session_id: Option<String> = None;

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let err_json =
                        jsonrpc_err(Value::Null, -32700, format!("Invalid JSON: {e}")).to_string();
                    let _ = stdout.write_all(err_json.as_bytes()).await;
                    let _ = stdout.write_all(b"\n").await;
                    let _ = stdout.flush().await;
                    continue;
                }
            };
            let req_id = parsed.get("id").cloned();

            let mut req_builder = client
                .post(&endpoint)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(trimmed.to_string());
            if let Some(ref sid) = session_id {
                req_builder = req_builder.header("Mcp-Session-Id", sid);
            }

            match req_builder.send().await {
                Ok(resp) => {
                    if let Some(sid) = resp
                        .headers()
                        .get("mcp-session-id")
                        .and_then(|v| v.to_str().ok())
                    {
                        session_id = Some(sid.to_string());
                    }
                    if resp.status().as_u16() == 202 {
                        continue;
                    }
                    if let Ok(text) = resp.text().await {
                        let out = text.trim();
                        if !out.is_empty() {
                            let _ = stdout.write_all(out.as_bytes()).await;
                            let _ = stdout.write_all(b"\n").await;
                            let _ = stdout.flush().await;
                        }
                    }
                }
                Err(e) => {
                    if let Some(id) = req_id {
                        let err_json = jsonrpc_err(
                            id,
                            -32000,
                            format!(
                                "Cannot reach Soalth MCP server at {endpoint} ({e}). Open Soalth and start Local REST API / MCP in Workspace."
                            ),
                        )
                        .to_string();
                        let _ = stdout.write_all(err_json.as_bytes()).await;
                        let _ = stdout.write_all(b"\n").await;
                        let _ = stdout.flush().await;
                    }
                }
            }
        }
        Ok(())
    })
}
