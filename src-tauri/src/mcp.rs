use crate::{
    adb_bridge,
    api_server::{AppState, API_TOKEN},
    config,
    emulator::{adb, command},
    extras, fingerprint, paths, sdk,
};
use actix_web::{web, HttpRequest, HttpResponse};
use base64::Engine;
use quick_xml::{events::Event, Reader};
use rand::Rng;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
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

/// Complete catalog of 29 native Soalth MCP tools.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        // ── Lifecycle ──
        json!({
            "name": "list_devices",
            "description": "ALWAYS call this FIRST before starting or creating any device. Lists all managed Soalth Android virtual devices (AVDs) with canonical IDs, status, ADB port, API level, profile, and any external emulators.",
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
                    "id": { "type": "string", "description": "Device ID or display name." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "create_device",
            "description": "Create a NEW Android virtual device (AVD) managed by Soalth. DO NOT call this if list_devices already has a usable device — REUSE the existing device with start_device instead! If devices already exist, creation is refused unless allow_create_when_devices_exist=true is explicitly passed because the user asked for an additional emulator.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Display name for the new device (letters, digits, underscores, spaces)." },
                    "api_level": { "type": "integer", "description": "Android major API level (e.g. 37 for Android 17, 36 for Android 16, 35 for Android 15)." },
                    "api_id": { "type": "string", "description": "Optional exact SDK API segment (e.g. '37.2', '37.0', '36.1', '38.0-beta2')." },
                    "profile": { "type": "string", "description": "Optional hardware/fingerprint profile name from list_profiles (e.g. 'Pixel 9 Pro'; brand-prefixed forms like 'Google Pixel 9 Pro' and case/spacing variations are accepted). Applies the profile's build fingerprint, hardware dimensions, and SIM identity defaults." },
                    "abi": { "type": "string", "description": "Optional ABI override (defaults to host native ABI)." },
                    "tag": { "type": "string", "description": "Optional system image tag (e.g. 'google_apis', 'google_apis_playstore', 'google_apis_ps16k')." },
                    "ram_mb": { "type": "integer", "description": "RAM allocation in MB (e.g. 3072 or 4096)." },
                    "cpu_cores": { "type": "integer", "description": "Virtual CPU core count (e.g. 4)." },
                    "imei": { "type": "string", "description": "Primary IMEI (15 digits). Defaults to profile IMEI or a stable Luhn-valid seeded value." },
                    "imei2": { "type": "string", "description": "Secondary IMEI (15 digits)." },
                    "meid": { "type": "string", "description": "MEID (14 hex digits)." },
                    "phone_number": { "type": "string", "description": "SIM phone number in E.164 form (e.g. +12125550123). Defaults coherent with the SIM country." },
                    "iccid": { "type": "string", "description": "SIM ICCID (18-22 digits). Alias: sim_serial." },
                    "imsi": { "type": "string", "description": "SIM IMSI (14-15 digits, starts with MCC+MNC)." },
                    "sim_operator_alpha": { "type": "string", "description": "SIM operator display name (e.g. 'T-Mobile'). Alias: sim_operator_name." },
                    "sim_operator_numeric": { "type": "string", "description": "SIM operator MCC+MNC numeric (e.g. '310260'). Alias: sim_operator." },
                    "carrier_name": { "type": "string", "description": "Carrier name written to ro.carrier and SIM display/carrier fields." },
                    "mcc": { "type": "string", "description": "Mobile country code (3 digits, e.g. '310'). Parsed from sim_operator_numeric when omitted." },
                    "mnc": { "type": "string", "description": "Mobile network code (2-3 digits, e.g. '260'). Parsed from sim_operator_numeric when omitted." },
                    "iso_country": { "type": "string", "description": "SIM ISO country code (2 letters, e.g. 'us'). Alias: sim_country." },
                    "android_id": { "type": "string", "description": "Android ID (16 hex characters). Seeded randomly per AVD when omitted." },
                    "wifi_mac": { "type": "string", "description": "Wi-Fi MAC address (e.g. 02:11:22:33:44:55). Seeded locally-administered per AVD when omitted." },
                    "bluetooth_mac": { "type": "string", "description": "Bluetooth MAC address (e.g. 02:11:22:33:44:66). Seeded per AVD when omitted." },
                    "bluetooth_name": { "type": "string", "description": "Bluetooth/device display name (defaults to model or display name)." },
                    "serial": { "type": "string", "description": "Device serial number (defaults to a seeded 12-character value)." },
                    "model": { "type": "string", "description": "Build model (e.g. 'Pixel 9 Pro'); defaults to the selected profile model." },
                    "brand": { "type": "string", "description": "Build brand (e.g. 'google')." },
                    "manufacturer": { "type": "string", "description": "Build manufacturer (e.g. 'Google')." },
                    "device": { "type": "string", "description": "Build device codename (e.g. 'caiman')." },
                    "fingerprint": { "type": "string", "description": "Full Android build fingerprint (brand/product/device:release/id/incremental:type/tags)." },
                    "timezone": { "type": "string", "description": "IANA timezone (e.g. 'America/New_York'). Defaults coherent with the profile/locale country." },
                    "locale": { "type": "string", "description": "BCP-47 locale (e.g. 'en-US'). Defaults coherent with the SIM country." },
                    "latitude": { "type": "number", "minimum": -90, "maximum": 90, "description": "Initial mock GPS latitude (-90..90); requires longitude." },
                    "longitude": { "type": "number", "minimum": -180, "maximum": 180, "description": "Initial mock GPS longitude (-180..180); requires latitude." },
                    "allow_create_when_devices_exist": { "type": "boolean", "description": "Must be true to create an additional device when Soalth already has existing device(s). Only set true if the user explicitly asked to create a brand-new emulator." }
                },
                "required": ["name"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "start_device",
            "description": "Start (or focus if already running) an existing Soalth-managed Android virtual device. Always prefer this over create_device, and never launch emulator.exe directly so UI, 60 FPS Display Popup, and library state stay synchronized.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Device ID or display name (from list_devices)." },
                    "headless": { "type": "boolean", "description": "Start without opening Soalth's Display Popup window (default false)." },
                    "cold_boot": { "type": "boolean", "description": "Bypass Quick Boot snapshot and perform a clean cold boot (default false)." },
                    "wait_until_ready": { "type": "boolean", "description": "If true, wait until Android finishes booting AND identity provisioning completes, then return status='running' (default false: returns immediately with status='starting')." },
                    "timeout_secs": { "type": "integer", "minimum": 5, "maximum": 600, "description": "Maximum wait time when wait_until_ready=true (default 360 seconds; first boot with identity provisioning may reboot twice)." }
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
            "description": "Capture a live PNG screenshot of a running Android device and return it as a native MCP image block. Metadata reports image_width/image_height, device_width/device_height, scale_x/scale_y (tap = image coordinate * scale), and optional file_path when save_path is given.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "save_path": { "type": "string", "description": "Optional host path to save the PNG (alias: savePath). If an existing directory or a path ending with a slash is given, a timestamped .png file is created inside it." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "ui_tree",
            "description": "Dump the current Android UI accessibility hierarchy. Returns raw uiautomator XML by default; set compact=true (or use clickable_only/filter) to return compact JSON nodes with text, content_desc, resource_id, class, bounds, center, clickable, long_clickable, checkable, checked, enabled, focused, scrollable, selected.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "compact": { "type": "boolean", "description": "Return compact JSON nodes instead of raw XML (default false; forced true when clickable_only or filter is used)." },
                    "clickable_only": { "type": "boolean", "description": "Only include clickable nodes (implies compact JSON). Alias: clickableOnly." },
                    "filter": { "type": "string", "description": "Case-insensitive substring or `|`-separated alternatives matched against text, content-desc, resource-id, and class (implies compact JSON)." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "tap",
            "description": "Tap the Android screen at exact device pixel coordinates (x, y). Use ui_tree bounds/center for exact coordinates.",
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
            "name": "tap_text",
            "description": "Find a visible UI node by text or content-desc (exact case-insensitive match preferred, then substring) and tap the center of its bounds. Returns the matched node and coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "text": { "type": "string", "description": "Text or content-desc to find and tap." }
                },
                "required": ["id", "text"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "tap_resource_id",
            "description": "Find a visible UI node by Android resource-id (full `pkg:id/name` or a suffix such as `name`) and tap the center of its bounds. Prefers clickable nodes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "resource_id": { "type": "string", "description": "Resource id to find and tap (e.g. `search_action_bar` or `com.android.settings:id/search_action_bar`). Alias: resourceId." }
                },
                "required": ["id", "resource_id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "wait_for_text",
            "description": "Poll the UI hierarchy until a node with matching text or content-desc appears, then return the matched node and center coordinates. Fails with visible text hints on timeout.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "text": { "type": "string", "description": "Text or content-desc to wait for (exact case-insensitive preferred, then substring)." },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000, "description": "Maximum wait time in milliseconds (default 10000). Alias: timeoutMs." }
                },
                "required": ["id", "text"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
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
            "name": "long_press",
            "description": "Long-press at exact device pixel coordinates (x, y) for duration_ms.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "x": { "type": "integer", "minimum": 0, "description": "Horizontal pixel coordinate." },
                    "y": { "type": "integer", "minimum": 0, "description": "Vertical pixel coordinate." },
                    "duration_ms": { "type": "integer", "minimum": 200, "maximum": 10000, "description": "Press duration in milliseconds (default 800)." }
                },
                "required": ["id", "x", "y"],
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
            "description": "Execute an adb shell command on a running Android device. Supports timeout_ms, retries once on timeout/transient connection errors, and reports device status + boot_completed + command on failure. Required parameter name is `cmd` (alias `command`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "cmd": { "type": "string", "description": "Shell command to execute inside Android (preferred parameter name: `cmd`)." },
                    "command": { "type": "string", "description": "Alias for `cmd`." },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 600000, "description": "Per-attempt timeout in milliseconds (default 60000). Alias: timeoutMs." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        json!({
            "name": "install_apk",
            "description": "Install a local .apk or split archive (.apkm/.xapk) onto a running Android device. Passes `-r` by default so existing app data/login is kept when signatures match, and returns package/version_name/version_code when detectable. Required parameter name is `apk_path` (alias `path`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "apk_path": { "type": "string", "description": "Absolute host file path to the .apk, .apkm, or .xapk file (preferred parameter name: `apk_path`)." },
                    "path": { "type": "string", "description": "Alias for `apk_path`." },
                    "replace": { "type": "boolean", "description": "Keep existing app data and replace an installed package with `adb install -r` (default true). Set false to fail if the package is already installed." }
                },
                "required": ["id"],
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
            "description": "Read recent Android logcat entries from a running device with optional line count, substring/alternation filter, and buffer clearing. Always returns structured JSON {count, lines, cleared, filter, lines_requested} (an empty match is count=0, lines=[]).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Number of recent logcat lines to read (default 150)." },
                    "filter": { "type": "string", "description": "Optional case-insensitive substring filter; supports `|`-separated alternatives (e.g. 'FATAL EXCEPTION|VerifyError')." },
                    "grep": { "type": "string", "description": "Alias for `filter`." },
                    "clear": { "type": "boolean", "description": "If true, clear the device logcat buffer after returning the requested lines (default false)." }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        }),
        // ── System Images ──
        json!({
            "name": "list_system_images",
            "description": "List available (and locally installed) Android SDK system images for create_device. Call this when list_devices is empty or create_device reports a missing system image, then install one with install_system_image.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional case-insensitive substring filter matching api_id, tag, abi, or description (e.g. '37', 'google_apis', 'x86_64')." },
                    "installed_only": { "type": "boolean", "description": "If true, return only images already installed locally (default false)." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        }),
        json!({
            "name": "install_system_image",
            "description": "Download and install an Android SDK system image package (e.g. 'system-images;android-37.0;google_apis;x86_64') using Soalth's 8-thread native downloader with SHA-1 verification. Call list_system_images first to get the exact package name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "package": { "type": "string", "description": "Exact SDK package path: system-images;android-<api_id>;<tag>;<abi>." }
                },
                "required": ["package"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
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
            "description": "Apply a hardware/identity fingerprint profile (and persist it for future boots) on a running device.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Running device ID." },
                    "profile_name": { "type": "string", "description": "Profile name from list_profiles (display name or brand-prefixed name, case-insensitive)." }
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

fn resolve_device_or_err(state: &AppState, raw: &str) -> Result<String, String> {
    state.resolve_device_id(raw).ok_or_else(|| {
        let existing: Vec<String> = state
            .device_store
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|d| format!("'{}' (id='{}', {})", d.display_name, d.id, d.status))
            .collect();
        if existing.is_empty() {
            format!("Device not found: {raw}")
        } else {
            format!(
                "Device not found: {raw}. Existing Soalth device(s): {}",
                existing.join(", ")
            )
        }
    })
}

fn running_device(state: &AppState, raw_id: &str) -> Result<(u16, String), String> {
    let id = resolve_device_or_err(state, raw_id)?;
    let dev = state
        .device_store
        .get(&id)
        .ok_or_else(|| format!("Device not found: {raw_id}"))?;
    if dev.status != "running" || dev.port == 0 {
        return Err(format!(
            "Device '{}' (id='{id}') must be running (current status: {}). Call start_device(id='{id}') first.",
            dev.display_name, dev.status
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

/// Dump the Android UI hierarchy to a temp file and return its XML.
/// API 34+ `uiautomator dump /dev/tty` no longer prints XML (only a status line), so file-based
/// dump is primary and `/dev/tty` is kept as a legacy fallback; failures include raw diagnostics.
fn dump_ui_tree(sdk: &std::path::Path, serial: &str) -> Result<String, String> {
    let remote = "/data/local/tmp/soalth_ui_dump.xml";
    let dump_diag = match adb_bridge::shell(
        sdk,
        serial,
        &format!("rm -f {remote}; uiautomator dump {remote} 2>&1"),
    ) {
        Ok(out) => out.trim().to_string(),
        Err(e) => format!("uiautomator dump error: {e}"),
    };
    let file_out = adb_bridge::shell(sdk, serial, &format!("cat {remote} 2>&1; rm -f {remote}"));
    let file_diag = match &file_out {
        Ok(out) => {
            let trimmed = out.trim();
            if trimmed.starts_with("<?xml") || trimmed.starts_with("<hierarchy") {
                return Ok(trimmed.to_string());
            }
            trimmed.chars().take(200).collect::<String>()
        }
        Err(e) => format!("cat {remote} error: {e}"),
    };
    if let Ok(legacy) = adb_bridge::shell(sdk, serial, "uiautomator dump /dev/tty 2>&1") {
        if let Some(pos) = legacy.find("<?xml") {
            let xml = legacy[pos..].trim();
            if xml.contains("</hierarchy>") {
                return Ok(xml.to_string());
            }
        }
    }
    Err(format!(
        "UI hierarchy dump failed. uiautomator output: {}; file output: {}",
        if dump_diag.is_empty() {
            "(empty)"
        } else {
            &dump_diag
        },
        if file_diag.is_empty() {
            "(empty)"
        } else {
            &file_diag
        }
    ))
}

fn parse_wx_size(raw: &str) -> Option<(u32, u32)> {
    let raw = raw.trim();
    let (w, h) = raw.split_once('x').or_else(|| raw.split_once('X'))?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

fn device_display_size(sdk: &std::path::Path, serial: &str) -> Option<(u32, u32)> {
    let out = adb_bridge::shell_timeout(sdk, serial, "wm size", Duration::from_secs(5)).ok()?;
    let mut physical = None;
    let mut override_size = None;
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Physical size:") {
            physical = parse_wx_size(rest);
        } else if let Some(rest) = line.strip_prefix("Override size:") {
            override_size = parse_wx_size(rest);
        }
    }
    override_size.or(physical)
}

pub fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    Some((
        u32::from_be_bytes(png[16..20].try_into().ok()?),
        u32::from_be_bytes(png[20..24].try_into().ok()?),
    ))
}

pub fn parse_bounds(raw: &str) -> Option<(i32, i32, i32, i32)> {
    let rest = raw.trim().strip_prefix('[')?;
    let (a, b) = rest.split_once("][")?;
    let b = b.strip_suffix(']')?;
    let (x1, y1) = a.split_once(',')?;
    let (x2, y2) = b.split_once(',')?;
    Some((
        x1.parse().ok()?,
        y1.parse().ok()?,
        x2.parse().ok()?,
        y2.parse().ok()?,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiNode {
    pub text: String,
    pub content_desc: String,
    pub resource_id: String,
    pub class_name: String,
    pub package: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub clickable: bool,
    pub long_clickable: bool,
    pub checkable: bool,
    pub checked: bool,
    pub enabled: bool,
    pub focusable: bool,
    pub focused: bool,
    pub scrollable: bool,
    pub selected: bool,
}

impl UiNode {
    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }

    pub fn area(&self) -> i64 {
        (self.right - self.left).max(0) as i64 * (self.bottom - self.top).max(0) as i64
    }

    pub fn to_json(&self) -> Value {
        let (cx, cy) = self.center();
        json!({
            "text": self.text,
            "content_desc": self.content_desc,
            "resource_id": self.resource_id,
            "class": self.class_name,
            "package": self.package,
            "bounds": {
                "left": self.left,
                "top": self.top,
                "right": self.right,
                "bottom": self.bottom,
            },
            "center": [cx, cy],
            "clickable": self.clickable,
            "long_clickable": self.long_clickable,
            "checkable": self.checkable,
            "checked": self.checked,
            "enabled": self.enabled,
            "focusable": self.focusable,
            "focused": self.focused,
            "scrollable": self.scrollable,
            "selected": self.selected,
        })
    }
}

pub fn parse_ui_nodes(xml: &str) -> Vec<UiNode> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut nodes = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.name().as_ref() != &b"node"[..] {
                    continue;
                }
                let mut attrs = HashMap::new();
                for attr in e.attributes().flatten() {
                    let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
                    let val = attr
                        .unescape_value()
                        .map(|v| v.into_owned())
                        .unwrap_or_default();
                    attrs.insert(key, val);
                }
                let get = |key: &str| attrs.get(key).map(String::as_str).unwrap_or("");
                let Some((left, top, right, bottom)) = parse_bounds(get("bounds")) else {
                    continue;
                };
                nodes.push(UiNode {
                    text: get("text").to_string(),
                    content_desc: get("content-desc").to_string(),
                    resource_id: get("resource-id").to_string(),
                    class_name: get("class").to_string(),
                    package: get("package").to_string(),
                    left,
                    top,
                    right,
                    bottom,
                    clickable: get("clickable") == "true",
                    long_clickable: get("long-clickable") == "true",
                    checkable: get("checkable") == "true",
                    checked: get("checked") == "true",
                    enabled: get("enabled") == "true",
                    focusable: get("focusable") == "true",
                    focused: get("focused") == "true",
                    scrollable: get("scrollable") == "true",
                    selected: get("selected") == "true",
                });
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    nodes
}

pub fn filter_ui_nodes(nodes: Vec<UiNode>, filter: &str, clickable_only: bool) -> Vec<UiNode> {
    let terms: Vec<String> = filter
        .split('|')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    nodes
        .into_iter()
        .filter(|n| !clickable_only || n.clickable)
        .filter(|n| {
            if terms.is_empty() {
                return true;
            }
            let hay = format!(
                "{} {} {} {}",
                n.text, n.content_desc, n.resource_id, n.class_name
            )
            .to_lowercase();
            terms.iter().any(|t| hay.contains(t.as_str()))
        })
        .collect()
}

fn ui_node_text_matches(node: &UiNode, needle_lower: &str, exact: bool) -> bool {
    [&node.text, &node.content_desc].iter().any(|value| {
        let v = value.to_lowercase();
        if exact {
            v == needle_lower
        } else {
            v.contains(needle_lower)
        }
    })
}

fn visible_texts(nodes: &[UiNode]) -> String {
    let mut seen = HashSet::new();
    let mut texts = Vec::new();
    for n in nodes {
        for value in [&n.text, &n.content_desc] {
            let v = value.trim();
            if !v.is_empty() && seen.insert(v.to_string()) {
                texts.push(v.to_string());
                if texts.len() >= 20 {
                    return format!("Visible text: {}", texts.join(" | "));
                }
            }
        }
    }
    if texts.is_empty() {
        "No visible text found.".to_string()
    } else {
        format!("Visible text: {}", texts.join(" | "))
    }
}

fn find_node_by_text(nodes: &[UiNode], needle: &str) -> Result<UiNode, String> {
    let needle_lower = needle.to_lowercase();
    let exact: Vec<&UiNode> = nodes
        .iter()
        .filter(|n| ui_node_text_matches(n, &needle_lower, true))
        .collect();
    let candidates: Vec<&UiNode> = if exact.is_empty() {
        nodes
            .iter()
            .filter(|n| ui_node_text_matches(n, &needle_lower, false))
            .collect()
    } else {
        exact
    };
    candidates
        .into_iter()
        .min_by_key(|n| n.area())
        .cloned()
        .ok_or_else(|| {
            format!(
                "Text not found in current UI: '{needle}'. {}",
                visible_texts(nodes)
            )
        })
}

fn find_node_by_resource_id(nodes: &[UiNode], rid: &str) -> Result<UiNode, String> {
    let suffix = format!(":id/{rid}");
    nodes
        .iter()
        .filter(|n| {
            n.resource_id == rid || (!rid.contains(':') && n.resource_id.ends_with(&suffix))
        })
        .min_by_key(|n| (!n.clickable, n.area()))
        .cloned()
        .ok_or_else(|| {
            format!(
                "Resource id not found in current UI: '{rid}'. {}",
                visible_texts(nodes)
            )
        })
}

pub fn parse_package_paths(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let Some(rest) = line.trim().strip_prefix("package:") else {
            continue;
        };
        if let Some((path, pkg)) = rest.rsplit_once('=') {
            let pkg = pkg.trim();
            if !pkg.is_empty() {
                map.insert(pkg.to_string(), path.trim().to_string());
            }
        }
    }
    map
}

pub fn detect_installed_package(
    before: Option<&HashMap<String, String>>,
    after: Option<&HashMap<String, String>>,
) -> Option<String> {
    let (before, after) = (before?, after?);
    let mut changed: Vec<&String> = after
        .iter()
        .filter(|(pkg, path)| before.get(*pkg) != Some(*path))
        .map(|(pkg, _)| pkg)
        .collect();
    if changed.len() == 1 {
        Some(changed.remove(0).clone())
    } else {
        None
    }
}

fn package_version_info(
    sdk_path: &std::path::Path,
    serial: &str,
    pkg: &str,
) -> Option<(Option<String>, Option<String>)> {
    if !pkg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
    {
        return None;
    }
    let raw = adb_bridge::shell_timeout(
        sdk_path,
        serial,
        &format!("dumpsys package {pkg}"),
        Duration::from_secs(10),
    )
    .ok()?;
    let mut version_name = None;
    let mut version_code = None;
    for line in raw.lines() {
        let line = line.trim();
        if let (true, Some(v)) = (version_name.is_none(), line.strip_prefix("versionName=")) {
            version_name = Some(v.trim().to_string());
            continue;
        }
        if let (true, Some(v)) = (version_code.is_none(), line.strip_prefix("versionCode=")) {
            version_code = Some(v.split_whitespace().next().unwrap_or("").to_string());
        }
    }
    Some((version_name, version_code))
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
            if !list.is_empty() {
                payload["hint"] = json!(
                    "Reuse an existing managed device above with start_device(id=...) instead of calling create_device."
                );
            }
            if !external.is_empty() {
                payload["external_emulators"] = json!(external);
            }
            Ok(tool_json(&payload))
        }
        "get_device" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let dev = state
                .device_store
                .get(&id)
                .ok_or_else(|| format!("Device not found: {raw_id}"))?;
            let ini_path = state.device_store.devices_dir.join(&id).join("config.ini");
            let mut resources = serde_json::Map::new();
            if let Ok(raw) = fs::read_to_string(ini_path) {
                for line in raw.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        resources.insert(k.trim().to_string(), json!(v.trim()));
                    }
                }
            }
            let identity = dev.identity.clone();
            Ok(tool_json(&json!({
                "device": dev,
                "identity": identity,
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
            let allow_extra = args
                .get("allow_create_when_devices_exist")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let existing = state.device_store.list()?;
            if !existing.is_empty() && !allow_extra {
                let summary: Vec<String> = existing
                    .iter()
                    .map(|d| {
                        format!(
                            "{} (id='{}', API {}, status='{}')",
                            d.display_name, d.id, d.api_level, d.status
                        )
                    })
                    .collect();
                let first_id = &existing[0].id;
                return Err(format!(
                    "Refused to auto-create a duplicate device because Soalth already has existing device(s): {}. Reuse an existing device via start_device(id='{first_id}') instead of creating a new one. Only pass allow_create_when_devices_exist=true if the user explicitly asked to create an additional emulator.",
                    summary.join(", ")
                ));
            }
            let data = state.execute("create", "", args.clone())?;
            Ok(tool_json(&data))
        }
        "start_device" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let headless = args
                .get("headless")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cold_boot = args
                .get("cold_boot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let wait = args
                .get("wait_until_ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(360)
                .clamp(5, 600);
            let mut data: Option<Value> = None;
            // Idempotent start for MCP agents: if the device is already running/booting
            // (and cold_boot was not requested), focus Soalth's Display Popup and return OK.
            let mut already = false;
            if !cold_boot {
                if let Some(dev) = state.device_store.get(&id) {
                    if dev.port != 0
                        && matches!(dev.status.as_str(), "running" | "starting" | "booting")
                    {
                        if !headless {
                            if let Ok(guard) = state.app_handle.lock() {
                                if let Some(app) = guard.as_ref() {
                                    let app_c = app.clone();
                                    let id_c = dev.id.clone();
                                    let name_c = dev.display_name.clone();
                                    let port_c = dev.port;
                                    let _ = app.run_on_main_thread(move || {
                                        let _ = crate::studio::open_display_window_for(
                                            &app_c, &id_c, &name_c, port_c,
                                        );
                                    });
                                }
                            }
                        }
                        if !wait {
                            return Ok(tool_json(&json!({
                                "id": dev.id,
                                "port": dev.port,
                                "status": dev.status,
                                "already_running": dev.status == "running",
                            })));
                        }
                        already = true;
                        data = Some(json!({
                            "id": dev.id,
                            "port": dev.port,
                            "status": dev.status,
                            "already_running": dev.status == "running",
                        }));
                    }
                }
            }
            if !already {
                data = Some(state.execute(
                    "start",
                    &id,
                    json!({ "headless": headless, "cold_boot": cold_boot }),
                )?);
            }
            if !wait {
                return Ok(tool_json(&data.unwrap_or(Value::Null)));
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
            loop {
                let Some(dev) = state.device_store.get(&id) else {
                    return Err(format!("Device not found: {raw_id}"));
                };
                if dev.status == "failed" {
                    return Err(format!(
                        "Device '{}' failed to start. See get_device / ui logs.",
                        dev.display_name
                    ));
                }
                if dev.status == "stopped" {
                    return Err(format!(
                        "Device '{}' was stopped while waiting to become ready",
                        dev.display_name
                    ));
                }
                if dev.status == "running" && dev.port != 0 {
                    let key = format!("{}:{}", dev.id, dev.port);
                    let existing = state
                        .identity_state
                        .lock()
                        .ok()
                        .and_then(|st| st.get(&key).cloned());
                    let has_identity =
                        !dev.identity.is_empty() || dev.fingerprint_profile.is_some();
                    if !has_identity {
                        let mut payload = data.take().unwrap_or_else(|| json!({}));
                        payload["id"] = json!(dev.id);
                        payload["port"] = json!(dev.port);
                        payload["status"] = json!("running");
                        payload["ready"] = json!(true);
                        return Ok(tool_json(&payload));
                    }
                    match existing.as_deref() {
                        Some(s) if s.starts_with("done:") || s.starts_with("error:") => {
                            let mut payload = data.take().unwrap_or_else(|| json!({}));
                            payload["id"] = json!(dev.id);
                            payload["port"] = json!(dev.port);
                            payload["status"] = json!("running");
                            payload["ready"] = json!(true);
                            payload["identity_provisioning"] = json!(s);
                            return Ok(tool_json(&payload));
                        }
                        Some(_) => {}
                        None => {
                            let sdk_path = sdk_path_of(state)?;
                            let entry = crate::service::run_identity_provision(
                                &state.device_store,
                                &state.identity_state,
                                &sdk_path,
                                &dev,
                            );
                            if entry.starts_with("done:") || entry.starts_with("error:") {
                                let mut payload = data.take().unwrap_or_else(|| json!({}));
                                payload["id"] = json!(dev.id);
                                payload["port"] = json!(dev.port);
                                payload["status"] = json!("running");
                                payload["ready"] = json!(true);
                                payload["identity_provisioning"] = json!(entry);
                                return Ok(tool_json(&payload));
                            }
                        }
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "Timed out after {timeout_secs}s waiting for '{}' to become ready (current status: {})",
                        dev.display_name, dev.status
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(700));
            }
        }
        "stop_device" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let data = state.execute("stop", &id, json!({ "force": force }))?;
            Ok(tool_json(&data))
        }
        "clone_device" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let target_name = require_str(args, "name")?;
            let data = state.execute("clone", &id, json!({ "name": target_name }))?;
            Ok(tool_json(&data))
        }
        "delete_device" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let data = state.execute("delete", &id, Value::Null)?;
            Ok(tool_json(&data))
        }
        "snapshot" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let action = require_str(args, "action")?;
            let snap_name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let data = state.execute(
                "snapshot",
                &id,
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
            let (image_w, image_h) = png_dimensions(&png).unwrap_or((0, 0));
            let (device_w, device_h) = device_display_size(&sdk_path, &serial)
                .filter(|(w, h)| *w > 0 && *h > 0)
                .unwrap_or((image_w, image_h));
            let scale_x = if image_w > 0 {
                device_w as f64 / image_w as f64
            } else {
                1.0
            };
            let scale_y = if image_h > 0 {
                device_h as f64 / image_h as f64
            } else {
                1.0
            };

            let save_path = args
                .get("save_path")
                .and_then(Value::as_str)
                .or_else(|| args.get("savePath").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut saved_path: Option<String> = None;
            if let Some(raw_path) = save_path {
                let mut path = PathBuf::from(raw_path);
                let as_dir = path.is_dir() || raw_path.ends_with('/') || raw_path.ends_with('\\');
                if as_dir {
                    let safe_id: String = id
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    path.push(format!(
                        "soalth_{safe_id}_{}.png",
                        chrono::Local::now().format("%Y%m%d_%H%M%S")
                    ));
                }
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create screenshot directory {}: {e}",
                            parent.display()
                        )
                    })?;
                }
                fs::write(&path, &png)
                    .map_err(|e| format!("Failed to save screenshot to {}: {e}", path.display()))?;
                let abs = fs::canonicalize(&path).unwrap_or(path);
                saved_path = Some(abs.to_string_lossy().into_owned());
            }

            let mut meta = serde_json::Map::new();
            meta.insert("id".into(), json!(id));
            meta.insert("image_width".into(), json!(image_w));
            meta.insert("image_height".into(), json!(image_h));
            meta.insert("device_width".into(), json!(device_w));
            meta.insert("device_height".into(), json!(device_h));
            meta.insert("scale_x".into(), json!(scale_x));
            meta.insert("scale_y".into(), json!(scale_y));
            meta.insert("bytes".into(), json!(png.len()));
            if let Some(ref path) = saved_path {
                meta.insert("file_path".into(), json!(path));
            }
            let metadata = Value::Object(meta);
            let saved_note = saved_path
                .as_ref()
                .map(|p| format!(" Saved to {p}."))
                .unwrap_or_default();
            let summary = format!(
                "Captured PNG screenshot from {id}: image={image_w}x{image_h}, device={device_w}x{device_h}, scale=({scale_x:.4},{scale_y:.4}), {} bytes.{saved_note} Tap coordinates = image coordinate * scale.",
                png.len()
            );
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
                        "text": summary
                    }
                ],
                "structuredContent": metadata,
                "isError": false
            }))
        }
        "ui_tree" => {
            let id = require_str(args, "id")?;
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let xml = dump_ui_tree(&sdk_path, &serial)?;
            let clickable_only = args
                .get("clickable_only")
                .and_then(Value::as_bool)
                .or_else(|| args.get("clickableOnly").and_then(Value::as_bool))
                .unwrap_or(false);
            let filter = args
                .get("filter")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let compact = args
                .get("compact")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || clickable_only
                || !filter.is_empty();
            if !compact {
                return Ok(tool_text(xml));
            }
            let nodes = filter_ui_nodes(parse_ui_nodes(&xml), filter, clickable_only);
            Ok(tool_json(&json!({
                "count": nodes.len(),
                "nodes": nodes.iter().map(UiNode::to_json).collect::<Vec<_>>(),
            })))
        }
        "tap" => {
            let id = require_str(args, "id")?;
            let x = require_u64(args, "x")?;
            let y = require_u64(args, "y")?;
            let resolved_id = resolve_device_or_err(state, id)?;
            let (port, _) = running_device(state, &resolved_id)?;
            let sdk_path = sdk_path_of(state)?;
            crate::display_stream::send_fast_input(
                &sdk_path,
                &resolved_id,
                port,
                &format!("tap {x} {y}"),
            )?;
            Ok(tool_text(format!("Tapped ({x}, {y}) on {id}")))
        }
        "tap_text" => {
            let id = require_str(args, "id")?;
            let text = require_str(args, "text")?;
            let resolved_id = resolve_device_or_err(state, id)?;
            let (port, serial) = running_device(state, &resolved_id)?;
            let sdk_path = sdk_path_of(state)?;
            let xml = dump_ui_tree(&sdk_path, &serial)?;
            let node = find_node_by_text(&parse_ui_nodes(&xml), text)?;
            let (x, y) = node.center();
            crate::display_stream::send_fast_input(
                &sdk_path,
                &resolved_id,
                port,
                &format!("tap {x} {y}"),
            )?;
            Ok(tool_json(&json!({
                "tapped": true,
                "id": id,
                "query": text,
                "x": x,
                "y": y,
                "node": node.to_json(),
            })))
        }
        "tap_resource_id" => {
            let id = require_str(args, "id")?;
            let rid = args
                .get("resource_id")
                .and_then(Value::as_str)
                .or_else(|| args.get("resourceId").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .ok_or("Missing required string argument: resource_id (alias: resourceId)")?;
            let resolved_id = resolve_device_or_err(state, id)?;
            let (port, serial) = running_device(state, &resolved_id)?;
            let sdk_path = sdk_path_of(state)?;
            let xml = dump_ui_tree(&sdk_path, &serial)?;
            let node = find_node_by_resource_id(&parse_ui_nodes(&xml), rid.trim())?;
            let (x, y) = node.center();
            crate::display_stream::send_fast_input(
                &sdk_path,
                &resolved_id,
                port,
                &format!("tap {x} {y}"),
            )?;
            Ok(tool_json(&json!({
                "tapped": true,
                "id": id,
                "resource_id": rid.trim(),
                "x": x,
                "y": y,
                "node": node.to_json(),
            })))
        }
        "wait_for_text" => {
            let id = require_str(args, "id")?;
            let text = require_str(args, "text")?;
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .or_else(|| args.get("timeoutMs").and_then(Value::as_u64))
                .unwrap_or(10000)
                .clamp(100, 60000);
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let last_detail = loop {
                let detail = match dump_ui_tree(&sdk_path, &serial) {
                    Ok(xml) => {
                        let nodes = parse_ui_nodes(&xml);
                        if let Ok(node) = find_node_by_text(&nodes, text) {
                            let (x, y) = node.center();
                            return Ok(tool_json(&json!({
                                "found": true,
                                "id": id,
                                "text": text,
                                "x": x,
                                "y": y,
                                "node": node.to_json(),
                            })));
                        }
                        visible_texts(&nodes)
                    }
                    Err(e) => format!("UI dump error: {e}"),
                };
                if Instant::now() >= deadline {
                    break detail;
                }
                std::thread::sleep(Duration::from_millis(300));
            };
            Err(format!(
                "Timed out after {timeout_ms}ms waiting for text '{text}'. {last_detail}"
            ))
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
            let resolved_id = resolve_device_or_err(state, id)?;
            let (port, _) = running_device(state, &resolved_id)?;
            let sdk_path = sdk_path_of(state)?;
            crate::display_stream::send_fast_input(
                &sdk_path,
                &resolved_id,
                port,
                &format!("swipe {x1} {y1} {x2} {y2} {dur}"),
            )?;
            Ok(tool_text(format!(
                "Swiped ({x1},{y1}) -> ({x2},{y2}) over {dur}ms on {id}"
            )))
        }
        "long_press" => {
            let id = require_str(args, "id")?;
            let x = require_u64(args, "x")?;
            let y = require_u64(args, "y")?;
            let dur = args
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(800)
                .clamp(200, 10000);
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            command(
                &sdk_path,
                port,
                &["shell", &format!("input swipe {x} {y} {x} {y} {dur}")],
            )?;
            Ok(tool_text(format!(
                "Long-pressed ({x}, {y}) for {dur}ms on {id}"
            )))
        }
        "input_text" => {
            let id = require_str(args, "id")?;
            let text = require_str(args, "text")?;
            let resolved_id = resolve_device_or_err(state, id)?;
            let (port, _) = running_device(state, &resolved_id)?;
            let sdk_path = sdk_path_of(state)?;
            crate::display_stream::send_fast_text(&sdk_path, &resolved_id, port, text)?;
            Ok(tool_text(format!("Typed text into {id}")))
        }
        "press_key" => {
            let id = require_str(args, "id")?;
            let key = normalize_keyevent(require_str(args, "key")?)?;
            let resolved_id = resolve_device_or_err(state, id)?;
            let (port, _) = running_device(state, &resolved_id)?;
            let sdk_path = sdk_path_of(state)?;
            crate::display_stream::send_fast_input(
                &sdk_path,
                &resolved_id,
                port,
                &format!("keyevent {key}"),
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
            let cmd = args
                .get("cmd")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    args.get("command")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                })
                .ok_or("Missing required string argument: cmd (alias: command)")?;
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .or_else(|| args.get("timeoutMs").and_then(Value::as_u64))
                .unwrap_or(60000)
                .clamp(100, 600000);
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let timeout = Duration::from_millis(timeout_ms);
            let mut attempt = 0u32;
            let last_err = loop {
                attempt += 1;
                match adb_bridge::shell_timeout(&sdk_path, &serial, cmd, timeout) {
                    Ok(out) => return Ok(tool_text(out)),
                    Err(e) => {
                        let lower = e.to_lowercase();
                        let retryable = lower.contains("timeout")
                            || lower.contains("offline")
                            || lower.contains("closed");
                        if attempt == 1 && retryable {
                            continue;
                        }
                        break e;
                    }
                }
            };
            let status = state
                .resolve_device_id(id)
                .and_then(|rid| state.device_store.get(&rid))
                .map(|d| d.status)
                .unwrap_or_else(|| "unknown".into());
            let boot = adb_bridge::shell_timeout(
                &sdk_path,
                &serial,
                "getprop sys.boot_completed",
                Duration::from_secs(2),
            )
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into());
            let cmd_preview: String = if cmd.chars().count() > 180 {
                format!("{}…", cmd.chars().take(180).collect::<String>())
            } else {
                cmd.to_string()
            };
            Err(format!(
                "ADB shell failed after {attempt} attempt(s) (timeout={timeout_ms}ms, device='{id}' status={status}, boot_completed={boot}): {last_err}; command={cmd_preview}"
            ))
        }
        "install_apk" => {
            let id = require_str(args, "id")?;
            let apk_path = args
                .get("apk_path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    args.get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                })
                .ok_or("Missing required string argument: apk_path (alias: path)")?;
            let replace = args.get("replace").and_then(Value::as_bool).unwrap_or(true);
            let (_port, serial) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let before = adb_bridge::shell_timeout(
                &sdk_path,
                &serial,
                "pm list packages -3 -f",
                Duration::from_secs(10),
            )
            .ok()
            .map(|raw| parse_package_paths(&raw));
            let out = adb_bridge::install_apk_opts(&sdk_path, &serial, apk_path, replace)?;
            let after = adb_bridge::shell_timeout(
                &sdk_path,
                &serial,
                "pm list packages -3 -f",
                Duration::from_secs(10),
            )
            .ok()
            .map(|raw| parse_package_paths(&raw));
            let package = detect_installed_package(before.as_ref(), after.as_ref());
            let (version_name, version_code) = package
                .as_deref()
                .and_then(|pkg| package_version_info(&sdk_path, &serial, pkg))
                .unwrap_or((None, None));
            Ok(tool_json(&json!({
                "installed": true,
                "package": package,
                "version_name": version_name,
                "version_code": version_code,
                "replaced": replace,
                "output": out.trim(),
            })))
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
            let requested = args
                .get("lines")
                .and_then(Value::as_u64)
                .unwrap_or(150)
                .clamp(1, 2000);
            let filter_raw = args
                .get("filter")
                .and_then(Value::as_str)
                .or_else(|| args.get("grep").and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_string();
            let terms: Vec<String> = filter_raw
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect();
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let (port, _) = running_device(state, id)?;
            let sdk_path = sdk_path_of(state)?;
            let count_arg = requested.to_string();
            let raw = command(&sdk_path, port, &["logcat", "-d", "-t", &count_arg])?;
            let matched: Vec<String> = raw
                .lines()
                .filter(|l| {
                    terms.is_empty() || {
                        let lower = l.to_lowercase();
                        terms.iter().any(|t| lower.contains(t.as_str()))
                    }
                })
                .map(str::to_string)
                .collect();
            let mut cleared = false;
            if clear {
                cleared = command(&sdk_path, port, &["logcat", "-c"]).is_ok();
            }
            Ok(tool_json(&json!({
                "count": matched.len(),
                "lines": matched,
                "cleared": cleared,
                "filter": filter_raw,
                "lines_requested": requested,
            })))
        }
        "list_system_images" => {
            let sdk_path = sdk_path_of(state)?;
            let q = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let installed_only = args
                .get("installed_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut images = sdk::list_available_images(&sdk_path)?;
            if installed_only {
                images.retain(|i| i.installed);
            }
            if !q.is_empty() {
                images.retain(|i| {
                    i.api_id.to_lowercase().contains(&q)
                        || i.tag.to_lowercase().contains(&q)
                        || i.abi.to_lowercase().contains(&q)
                        || i.description.to_lowercase().contains(&q)
                });
            }
            Ok(tool_json(
                &json!({ "images": images, "count": images.len() }),
            ))
        }
        "install_system_image" => {
            let package = require_str(args, "package")?;
            if !crate::service::package(package) {
                return Err(
                    "Invalid package. Expected system-images;android-<api_id>;<tag>;<abi> (e.g. system-images;android-37.0;google_apis;x86_64)"
                        .into(),
                );
            }
            let sdk_path = match sdk_path_of(state) {
                Ok(p) => p,
                Err(_) => {
                    let def = sdk::default_sdk_dir()
                        .ok_or("SDK not configured and default Android SDK location not found")?;
                    if let Ok(mut cfg) = state.config.lock() {
                        cfg.sdk_path = Some(def.to_string_lossy().to_string());
                        let _ = config::save(&paths::config_file(), &cfg);
                    }
                    def
                }
            };
            let app = state.app_handle.lock().ok().and_then(|g| g.clone());
            let pkg = package.to_string();
            if let Some(app) = app {
                sdk::install_system_image(&app, &sdk_path, &pkg)?;
            } else {
                sdk::install_system_image_cli(&sdk_path, &pkg)?;
            }
            sdk::invalidate_image_cache();
            Ok(tool_json(&json!({
                "package": package,
                "installed": true,
                "sdk_path": sdk_path.to_string_lossy(),
            })))
        }
        "apply_profile" => {
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
            let profile_name = require_str(args, "profile_name")?;
            let dev = state
                .device_store
                .get(&id)
                .ok_or_else(|| format!("Device not found: {raw_id}"))?;
            if dev.status != "running" || dev.port == 0 {
                return Err(format!(
                    "Device '{}' must be running (current status: {})",
                    dev.display_name, dev.status
                ));
            }
            let sdk_path = sdk_path_of(state)?;
            let serial = format!("emulator-{}", dev.port);
            let profiles = fingerprint::list_profiles(&paths::profiles_dir());
            let profile = fingerprint::resolve_profile(&profiles, profile_name)?;
            let identity =
                fingerprint::build_identity(Some(&profile), &json!({}), &dev.display_name)?;
            let summary = fingerprint::apply_identity_runtime(&sdk_path, &serial, &identity)?;
            if let Some(mut updated) = state.device_store.get(&id) {
                updated.identity = identity;
                updated.fingerprint_profile = Some(profile.name.clone());
                let _ = state.device_store.update(&updated);
            }
            Ok(tool_text(format!(
                "Applied profile '{}' to {id}: {summary}",
                profile.name
            )))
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
            let raw_id = require_str(args, "id")?;
            let id = resolve_device_or_err(state, raw_id)?;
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
                &id,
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
                            "Inspect Android device '{device_id}':\n1. Call `screenshot` with id='{device_id}' to view the live screen.\n2. Call `ui_tree` with id='{device_id}', compact=true, clickable_only=true (or filter='...') to extract compact nodes with text, bounds, and center coordinates.\n3. Summarize the current screen state and interactive elements."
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
                "instructions": "Soalth native Android Emulator Studio MCP server. ALWAYS call list_devices first and REUSE an existing Soalth device via start_device(id=...) instead of calling create_device. NEVER create a new device if a usable device already exists unless the user explicitly asked for a new emulator. NEVER run avdmanager or emulator.exe directly via shell — always manage devices through Soalth MCP so the UI, library, and 60 FPS Display Popup stay synchronized."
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
