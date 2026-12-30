use crate::api_server::AppState;
use crate::device::{error, Res};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use rand::Rng;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, IoSlice, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream as TokioTcpStream};
use tokio::sync::{broadcast, watch, Notify};

const ADB_SERVER_ADDR: ([u8; 4], u16) = ([127, 0, 0, 1], 5037);
const RAW_FRAME_MAGIC: &[u8; 4] = b"SLTH";
const GRPC_FRAME_MAGIC: &[u8; 4] = b"SLGR";
const H264_FRAME_MAGIC: &[u8; 4] = b"SLH2";
const SCRCPY_REMOTE_PATH: &str = "/data/local/tmp/soalth-scrcpy-server-5.2.jar";
const SCRCPY_VERSION: &str = "5.2";
const SCRCPY_SERVER_URL: &str =
    "https://github.com/Genymobile/scrcpy/releases/download/v5.2/scrcpy-server-v5.2";
const SCRCPY_SERVER_SHA1: &str = "51760d58d2a9c38c299c9e204e4f12a8e37166ac";
const SCRCPY_SERVER_SIZE: u32 = 734678;

// scrcpy v5.2 stream & control protocol constants (verified against Genymobile/scrcpy v5.2)
const SCRCPY_PACKET_FLAG_SESSION: u64 = 1 << 63;
const SCRCPY_PACKET_FLAG_CONFIG: u64 = 1 << 62;
const SCRCPY_PACKET_FLAG_KEY_FRAME: u64 = 1 << 61;
const SCRCPY_PACKET_PTS_MASK: u64 = (1 << 61) - 1;
const SCRCPY_MSG_INJECT_KEYCODE: u8 = 0;
const SCRCPY_MSG_INJECT_TEXT: u8 = 1;
const SCRCPY_MSG_INJECT_TOUCH: u8 = 2;
const SCRCPY_MSG_INJECT_SCROLL: u8 = 3;
const SCRCPY_MSG_SET_CLIPBOARD: u8 = 9;
const SCRCPY_POINTER_ID_FINGER: i64 = -2;

/// Decoded raw Android framebuffer (fallback when gRPC & H.264 are unavailable).
pub struct RawFrame {
    pub nat_w: u32,
    pub nat_h: u32,
    pub disp_w: u32,
    pub disp_h: u32,
    pub rgba: Vec<u8>,
}

/// Discovered Android Emulator gRPC endpoint from `avd/running/pid_<pid>.ini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcEndpoint {
    pub port: u16,
    pub token: Option<String>,
}

/// Decoded `android.emulation.control.Image` frame from `EmulatorController.streamScreenshot`.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcScreenshotFrame {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub seq: u32,
    pub rotation: u32,
    pub timestamp_us: u64,
    pub pixels: Vec<u8>,
}

/// Zero-copy borrowed view over a decoded `android.emulation.control.Image` protobuf payload.
struct GrpcImageRef<'a> {
    width: u32,
    height: u32,
    #[cfg_attr(not(test), allow(dead_code))]
    format: u32,
    seq: u32,
    rotation: u32,
    #[cfg_attr(not(test), allow(dead_code))]
    timestamp_us: u64,
    raw_pixels: &'a [u8],
    is_rgb888: bool,
}

/// Active multiplexed HTTP/2 gRPC input route (`EmulatorController.sendTouch` / `sendKey`)
/// sharing the live connection opened by `streamScreenshot` (<1 ms input injection, zero ADB).
#[derive(Clone)]
struct GrpcInputRoute {
    emu_port: u16,
    grpc_port: u16,
    token: Option<String>,
    send_req: h2::client::SendRequest<Bytes>,
    rt_handle: tokio::runtime::Handle,
    phys_w: u32,
    phys_h: u32,
    consecutive_errs: Arc<AtomicU32>,
}

/// Active `scrcpy-server` control channel for <3 ms touch, scroll, keycode, and text injection.
struct ScrcpyControl {
    emu_port: u16,
    video_w: u16,
    video_h: u16,
    /// True when launched with `video=false control=true` (scrcpy injects raw physical coordinates).
    control_only: bool,
    writer: TcpStream,
    /// Keeps the `scrcpy-server` `app_process` alive when running in `video=false control=true` mode.
    _keepalive_shell: Option<TcpStream>,
}

/// Persistent fallback touch/key session backed by Android's `monkey --port`.
struct MonkeySession {
    port: u16,
    _daemon_conn: TcpStream,
    ctrl_writer: TcpStream,
    ctrl_reader: BufReader<TcpStream>,
}

struct DisplayServerInfo {
    port: u16,
    token: String,
    state: Arc<Mutex<Arc<AppState>>>,
}

#[derive(Default)]
struct H264GopCache {
    config: Option<Arc<Vec<u8>>>,
    frames: Vec<Arc<Vec<u8>>>,
}

#[derive(Default)]
struct PacketPool {
    bufs: Mutex<Vec<Vec<u8>>>,
}

impl PacketPool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            bufs: Mutex::new(Vec::with_capacity(4)),
        })
    }

    fn take(self: &Arc<Self>, min_cap: usize) -> PooledPacket {
        let mut data = self
            .bufs
            .lock()
            .ok()
            .and_then(|mut g| g.pop())
            .unwrap_or_default();
        data.clear();
        if data.capacity() < min_cap {
            data.reserve(min_cap - data.len());
        }
        PooledPacket {
            data,
            pool: Some(self.clone()),
        }
    }
}

struct PooledPacket {
    data: Vec<u8>,
    pool: Option<Arc<PacketPool>>,
}

impl PooledPacket {
    fn unpooled(data: Vec<u8>) -> Self {
        Self { data, pool: None }
    }
}

impl std::ops::Deref for PooledPacket {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for PooledPacket {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let mut buf = std::mem::take(&mut self.data);
            if buf.capacity() > 0 && buf.capacity() <= 16 * 1024 * 1024 {
                if let Ok(mut g) = pool.bufs.lock() {
                    if g.len() < 2 {
                        buf.clear();
                        g.push(buf);
                    }
                }
            }
        }
    }
}

enum HubChannel {
    /// Latest-frame watch slot for zero-queue, O(1)-memory RGBA streaming (`SLGR` / `SLTH`).
    /// Eliminates 16-frame queue buildup (267 ms latency spikes) and shares 1 stream across
    /// both the in-app Display tab and the detached Popup Display Window.
    Latest(watch::Sender<Option<Arc<PooledPacket>>>),
    /// Broadcast + GOP cache for H.264 `SLH2` fallback streaming.
    H264 {
        tx: broadcast::Sender<Arc<Vec<u8>>>,
        gop: Arc<Mutex<H264GopCache>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HubKey {
    id: String,
    /// 0 = compact (<=720 for Grid), 1 = standard (1200 for Tab/Popup), 2 = high-res (2400 for 1:1)
    tier: u8,
}

struct DeviceStreamHub {
    key: HubKey,
    emu_port: u16,
    channel: HubChannel,
    subscribers: AtomicUsize,
    stopped: AtomicBool,
    cancel: Notify,
}

impl DeviceStreamHub {
    fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancel.notify_waiters();
    }
}

struct HubSubGuard {
    hub: Arc<DeviceStreamHub>,
}

impl Drop for HubSubGuard {
    fn drop(&mut self) {
        let prev = self.hub.subscribers.fetch_sub(1, Ordering::SeqCst);
        if prev <= 1 {
            let hub = self.hub.clone();
            tokio::spawn(async move {
                // Short grace period so switching tabs or popping out reuses the live stream in <1ms.
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if hub.subscribers.load(Ordering::SeqCst) == 0 {
                    hub.shutdown();
                    remove_hub_if_same(&hub);
                }
            });
        }
    }
}

type MonkeySlot = Arc<Mutex<Option<MonkeySession>>>;
type ScrcpyCtrlSlot = Arc<Mutex<Option<ScrcpyControl>>>;
type ActiveDimsMap = Mutex<HashMap<String, (u16, u32, u32)>>;

static STREAM_SERVER: OnceLock<Mutex<Option<DisplayServerInfo>>> = OnceLock::new();
static STREAM_HUBS: OnceLock<Mutex<HashMap<HubKey, Arc<DeviceStreamHub>>>> = OnceLock::new();
static STREAM_HUB_INIT: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static GRPC_INPUT_ROUTES: OnceLock<Mutex<HashMap<String, GrpcInputRoute>>> = OnceLock::new();
static ACTIVE_DEVICE_DIMS: OnceLock<ActiveDimsMap> = OnceLock::new();
static SCRCPY_CONTROLS: OnceLock<Mutex<HashMap<String, ScrcpyCtrlSlot>>> = OnceLock::new();
static MONKEY_SESSIONS: OnceLock<Mutex<HashMap<String, MonkeySlot>>> = OnceLock::new();
static SCRCPY_JAR_CACHE: OnceLock<Mutex<Option<Arc<Vec<u8>>>>> = OnceLock::new();
static SCRCPY_DOWNLOAD_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static CPU_STAT_PREV: OnceLock<Mutex<HashMap<String, (u64, u64)>>> = OnceLock::new();
static GRPC_BLACK_SCREEN_IDS: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

fn is_grpc_black_screen(id: &str) -> bool {
    GRPC_BLACK_SCREEN_IDS
        .get()
        .and_then(|m| m.lock().ok())
        .is_some_and(|g| g.contains(id))
}

fn mark_grpc_black_screen(id: &str) {
    let set = GRPC_BLACK_SCREEN_IDS.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    if let Ok(mut g) = set.lock() {
        g.insert(id.to_string());
    }
}

fn clear_grpc_black_screen(id: &str) {
    if let Some(set) = GRPC_BLACK_SCREEN_IDS.get() {
        if let Ok(mut g) = set.lock() {
            g.remove(id);
        }
    }
}

fn hubs_map() -> &'static Mutex<HashMap<HubKey, Arc<DeviceStreamHub>>> {
    STREAM_HUBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn grpc_routes_map() -> &'static Mutex<HashMap<String, GrpcInputRoute>> {
    GRPC_INPUT_ROUTES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_dims_map() -> &'static ActiveDimsMap {
    ACTIVE_DEVICE_DIMS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn set_active_device_dims(id: &str, emu_port: u16, phys_w: u32, phys_h: u32) {
    if emu_port == 0 {
        return;
    }
    if let Ok(mut guard) = active_dims_map().lock() {
        let entry = guard.entry(id.to_string()).or_insert((emu_port, 0, 0));
        entry.0 = emu_port;
        if phys_w > 0 && phys_h > 0 {
            entry.1 = phys_w;
            entry.2 = phys_h;
        }
    }
}

fn active_device_dims(id: &str, emu_port: u16) -> Option<(u32, u32)> {
    let guard = active_dims_map().lock().ok()?;
    let &(p, w, h) = guard.get(id)?;
    if p == emu_port && w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

fn cached_device_port(id: &str) -> Option<u16> {
    let guard = active_dims_map().lock().ok()?;
    let &(p, _, _) = guard.get(id)?;
    (p > 0).then_some(p)
}

fn set_grpc_input_route(id: &str, route: GrpcInputRoute) {
    set_active_device_dims(id, route.emu_port, route.phys_w, route.phys_h);
    if let Ok(mut guard) = grpc_routes_map().lock() {
        guard.insert(id.to_string(), route);
    }
}

fn update_grpc_input_dims(id: &str, emu_port: u16, phys_w: u32, phys_h: u32) {
    set_active_device_dims(id, emu_port, phys_w, phys_h);
    if phys_w == 0 || phys_h == 0 {
        return;
    }
    if let Ok(mut guard) = grpc_routes_map().lock() {
        if let Some(route) = guard.get_mut(id) {
            if route.emu_port == emu_port {
                route.phys_w = phys_w;
                route.phys_h = phys_h;
            }
        }
    }
}

fn get_grpc_input_route(id: &str, emu_port: u16) -> Option<GrpcInputRoute> {
    let guard = grpc_routes_map().lock().ok()?;
    let route = guard.get(id)?;
    if route.emu_port == emu_port {
        Some(route.clone())
    } else {
        None
    }
}

fn remove_grpc_input_route(id: &str, emu_port: Option<u16>) {
    if let Ok(mut guard) = grpc_routes_map().lock() {
        let should_remove = match (guard.get(id), emu_port) {
            (Some(r), Some(p)) => r.emu_port == p,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_remove {
            guard.remove(id);
        }
    }
}

fn remove_hub_if_same(hub: &Arc<DeviceStreamHub>) {
    if let Ok(mut guard) = hubs_map().lock() {
        if let Some(existing) = guard.get(&hub.key) {
            if Arc::ptr_eq(existing, hub) {
                guard.remove(&hub.key);
            }
        }
    }
}

pub(crate) fn verify_scrcpy_sha1(bytes: &[u8]) -> bool {
    if bytes.len() != SCRCPY_SERVER_SIZE as usize {
        return false;
    }
    hex::encode(Sha1::digest(bytes)) == SCRCPY_SERVER_SHA1
}

/// Fetch and verify the official `scrcpy-server-v5.2` binary once into the local cache
/// (`<data_dir>/cache/scrcpy-server-v5.2.jar`) so `soalth.exe` stays 100% clean with zero
/// embedded `.jar`/`.dex` payloads.
async fn ensure_scrcpy_jar_bytes() -> Res<Arc<Vec<u8>>> {
    let mem = SCRCPY_JAR_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = mem.lock() {
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }
    }

    let dl_lock = SCRCPY_DOWNLOAD_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _dl_guard = dl_lock.lock().await;

    if let Ok(guard) = mem.lock() {
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.clone());
        }
    }

    let cache_dir = crate::paths::data_dir().join("cache");
    let cache_path = cache_dir.join(format!("scrcpy-server-v{SCRCPY_VERSION}.jar"));
    if let Ok(disk_bytes) = std::fs::read(&cache_path) {
        if verify_scrcpy_sha1(&disk_bytes) {
            let arc = Arc::new(disk_bytes);
            if let Ok(mut guard) = mem.lock() {
                *guard = Some(arc.clone());
            }
            return Ok(arc);
        }
    }

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent("Soalth/1.0")
        .build()
        .map_err(error)?;

    let resp = client
        .get(SCRCPY_SERVER_URL)
        .send()
        .await
        .map_err(error)?
        .error_for_status()
        .map_err(error)?;
    let bytes = resp.bytes().await.map_err(error)?.to_vec();
    if !verify_scrcpy_sha1(&bytes) {
        return Err("Downloaded scrcpy-server checksum mismatch".into());
    }

    if std::fs::create_dir_all(&cache_dir).is_ok() {
        let tmp_path = cache_dir.join(format!("scrcpy-server-v{SCRCPY_VERSION}.jar.tmp"));
        if std::fs::write(&tmp_path, &bytes).is_ok() {
            let _ = std::fs::remove_file(&cache_path);
            if std::fs::rename(&tmp_path, &cache_path).is_err() {
                let _ = std::fs::write(&cache_path, &bytes);
                let _ = std::fs::remove_file(&tmp_path);
            }
        }
    }

    let arc = Arc::new(bytes);
    if let Ok(mut guard) = mem.lock() {
        *guard = Some(arc.clone());
    }
    Ok(arc)
}

fn scrcpy_ctrl_slot(id: &str) -> ScrcpyCtrlSlot {
    let map = SCRCPY_CONTROLS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone()
}

fn monkey_slot(id: &str) -> MonkeySlot {
    let map = MONKEY_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone()
}

/// Close any cached persistent stream hubs and input/control sessions when a device stops or app exits.
pub fn close_device_session(id: &str) {
    if let Some(map) = STREAM_HUBS.get() {
        if let Ok(mut guard) = map.lock() {
            let matching: Vec<HubKey> = guard.keys().filter(|k| k.id == id).cloned().collect();
            for key in matching {
                if let Some(hub) = guard.remove(&key) {
                    hub.shutdown();
                }
            }
        }
    }
    remove_grpc_input_route(id, None);
    if let Some(map) = ACTIVE_DEVICE_DIMS.get() {
        if let Ok(mut guard) = map.lock() {
            guard.remove(id);
        }
    }
    if let Some(map) = SCRCPY_CONTROLS.get() {
        if let Ok(mut guard) = map.lock() {
            if let Some(slot) = guard.remove(id) {
                if let Ok(mut s) = slot.lock() {
                    *s = None;
                }
            }
        }
    }
    if let Some(map) = MONKEY_SESSIONS.get() {
        if let Ok(mut guard) = map.lock() {
            if let Some(slot) = guard.remove(id) {
                if let Ok(mut s) = slot.lock() {
                    *s = None;
                }
            }
        }
    }
    if let Some(map) = CPU_STAT_PREV.get() {
        if let Ok(mut guard) = map.lock() {
            guard.remove(id);
        }
    }
    clear_grpc_black_screen(id);
}

/// Close all cached persistent stream hubs and input/control sessions on app shutdown.
pub fn close_all_sessions() {
    if let Some(map) = STREAM_HUBS.get() {
        if let Ok(mut guard) = map.lock() {
            for (_, hub) in guard.drain() {
                hub.shutdown();
            }
        }
    }
    if let Some(map) = GRPC_INPUT_ROUTES.get() {
        if let Ok(mut guard) = map.lock() {
            guard.clear();
        }
    }
    if let Some(map) = ACTIVE_DEVICE_DIMS.get() {
        if let Ok(mut guard) = map.lock() {
            guard.clear();
        }
    }
    if let Some(map) = SCRCPY_CONTROLS.get() {
        if let Ok(mut guard) = map.lock() {
            for (_, slot) in guard.drain() {
                if let Ok(mut s) = slot.lock() {
                    *s = None;
                }
            }
        }
    }
    if let Some(map) = MONKEY_SESSIONS.get() {
        if let Ok(mut guard) = map.lock() {
            for (_, slot) in guard.drain() {
                if let Ok(mut s) = slot.lock() {
                    *s = None;
                }
            }
        }
    }
    if let Some(set) = GRPC_BLACK_SCREEN_IDS.get() {
        if let Ok(mut g) = set.lock() {
            g.clear();
        }
    }
}

// ── Native Android Emulator gRPC Discovery & Protobuf Wire Codec (Zero protoc) ──

fn grpc_discovery_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(override_dir) = std::env::var("SOALTH_GRPC_DISCOVERY_DIR") {
        if !override_dir.is_empty() {
            dirs.push(PathBuf::from(override_dir));
            return dirs;
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(
                PathBuf::from(&local)
                    .join("Temp")
                    .join("avd")
                    .join("running"),
            );
        }
        for var in ["TEMP", "TMP"] {
            if let Ok(v) = std::env::var(var) {
                dirs.push(PathBuf::from(v).join("avd").join("running"));
            }
        }
        if let Ok(up) = std::env::var("USERPROFILE") {
            dirs.push(
                PathBuf::from(up)
                    .join("AppData")
                    .join("Local")
                    .join("Temp")
                    .join("avd")
                    .join("running"),
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            dirs.push(
                home.join("Library")
                    .join("Caches")
                    .join("TemporaryItems")
                    .join("avd")
                    .join("running"),
            );
        }
        if let Ok(tmp) = std::env::var("TMPDIR") {
            dirs.push(PathBuf::from(tmp).join("avd").join("running"));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            dirs.push(PathBuf::from(xdg).join("avd").join("running"));
        }
        if let Ok(user) = std::env::var("USER") {
            dirs.push(
                PathBuf::from(format!("/tmp/android-{user}"))
                    .join("avd")
                    .join("running"),
            );
        }
        if let Ok(tmp) = std::env::var("TMPDIR") {
            dirs.push(PathBuf::from(tmp).join("avd").join("running"));
        }
        dirs.push(PathBuf::from("/tmp").join("avd").join("running"));
    }
    dirs
}

/// Parse an Android Emulator `avd/running/pid_<pid>.ini` discovery file for a target `emu_port`.
pub fn parse_emulator_discovery_ini(content: &str, emu_port: u16) -> Option<GrpcEndpoint> {
    let expected_serial = format!("emulator-{emu_port}");
    let expected_port_str = emu_port.to_string();
    let mut serial_match = false;
    let mut grpc_port: Option<u16> = None;
    let mut grpc_token: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "port.serial" => {
                if val == expected_serial || val == expected_port_str {
                    serial_match = true;
                }
            }
            "grpc.port" => {
                if let Ok(p) = val.parse::<u16>() {
                    if p > 0 {
                        grpc_port = Some(p);
                    }
                }
            }
            "grpc.token" if !val.is_empty() => {
                grpc_token = Some(val.to_string());
            }
            _ => {}
        }
    }

    if serial_match {
        grpc_port.map(|port| GrpcEndpoint {
            port,
            token: grpc_token,
        })
    } else {
        None
    }
}

/// Discover the live Android Emulator gRPC port and bearer token for `emulator-<emu_port>`.
pub fn discover_emulator_grpc(emu_port: u16) -> Option<GrpcEndpoint> {
    let mut best: Option<(SystemTime, GrpcEndpoint)> = None;
    for dir in grpc_discovery_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with("pid_") || !name_str.ends_with(".ini") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some(ep) = parse_emulator_discovery_ini(&text, emu_port) {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(prev, _)| mtime >= *prev) {
                    best = Some((mtime, ep));
                }
            }
        }
    }
    best.map(|(_, ep)| ep)
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn skip_proto_field(buf: &[u8], pos: &mut usize, wire_type: u8) -> Option<()> {
    match wire_type {
        0 => {
            read_varint(buf, pos)?;
            Some(())
        }
        1 => {
            if *pos + 8 > buf.len() {
                return None;
            }
            *pos += 8;
            Some(())
        }
        2 => {
            let len = read_varint(buf, pos)? as usize;
            if *pos + len > buf.len() {
                return None;
            }
            *pos += len;
            Some(())
        }
        5 => {
            if *pos + 4 > buf.len() {
                return None;
            }
            *pos += 4;
            Some(())
        }
        _ => None,
    }
}

/// Encode `android.emulation.control.ImageFormat` for `streamScreenshot`
/// (`format = RGBA8888 (1)`, `width = max_dim`, `height = max_dim`, `display = 0`).
pub fn encode_grpc_image_format(max_w: u32, max_h: u32) -> Vec<u8> {
    let mut proto = Vec::with_capacity(24);
    // field 1: ImgFormat format = 1 (RGBA8888, wire type 0)
    proto.push(1 << 3);
    encode_varint(1, &mut proto);
    if max_w > 0 {
        // field 3: uint32 width (wire type 0)
        proto.push(3 << 3);
        encode_varint(max_w as u64, &mut proto);
    }
    if max_h > 0 {
        // field 4: uint32 height (wire type 0)
        proto.push(4 << 3);
        encode_varint(max_h as u64, &mut proto);
    }
    // gRPC framing: [compressed=0: u8][msg_len: u32 BE][proto...]
    let mut framed = Vec::with_capacity(5 + proto.len());
    framed.push(0u8);
    framed.extend_from_slice(&(proto.len() as u32).to_be_bytes());
    framed.extend_from_slice(&proto);
    framed
}

/// Read the configured physical LCD panel dimensions (`hw.lcd.width`, `hw.lcd.height`)
/// straight from `<devices_dir>/<id>/config.ini` in <0.1 ms (never depends on ADB).
pub fn read_avd_lcd_size(devices_dir: &Path, id: &str) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(devices_dir.join(id).join("config.ini")).ok()?;
    let mut w = 0u32;
    let mut h = 0u32;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "hw.lcd.width" => {
                if let Ok(n) = v.trim().parse::<u32>() {
                    w = n;
                }
            }
            "hw.lcd.height" => {
                if let Ok(n) = v.trim().parse::<u32>() {
                    h = n;
                }
            }
            _ => {}
        }
    }
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

/// Scale coordinates `(x, y)` from a source coordinate space `(src_w, src_h)` into exact
/// target Android physical pixels `[0..phys_w-1, 0..phys_h-1]`.
pub fn scale_to_physical(
    x: i32,
    y: i32,
    src_w: u32,
    src_h: u32,
    phys_w: u32,
    phys_h: u32,
) -> (i32, i32) {
    if phys_w == 0 || phys_h == 0 {
        return (x.max(0), y.max(0));
    }
    let max_x = phys_w.saturating_sub(1) as i64;
    let max_y = phys_h.saturating_sub(1) as i64;
    if src_w == 0 || src_h == 0 || (src_w == phys_w && src_h == phys_h) {
        return (
            (x as i64).clamp(0, max_x) as i32,
            (y as i64).clamp(0, max_y) as i32,
        );
    }
    let src_max_x = src_w.saturating_sub(1).max(1) as i64;
    let src_max_y = src_h.saturating_sub(1).max(1) as i64;
    let cx = (x as i64).clamp(0, src_max_x);
    let cy = (y as i64).clamp(0, src_max_y);
    let sx = (cx * max_x + src_max_x / 2) / src_max_x;
    let sy = (cy * max_y + src_max_y / 2) / src_max_y;
    (sx.clamp(0, max_x) as i32, sy.clamp(0, max_y) as i32)
}

/// Validate a Studio input command string before dispatch.
pub fn validate_input_command(cmd: &str) -> Res<()> {
    let mut parts = cmd.split_whitespace();
    let Some(op) = parts.next() else {
        return Err("Invalid input".into());
    };
    if !matches!(
        op,
        "down" | "move" | "up" | "tap" | "swipe" | "scroll" | "keyevent" | "keycombo"
    ) || !cmd
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-' | b'.'))
    {
        return Err("Invalid input".into());
    }
    if op == "keycombo" {
        let Some(_key) = parts.next() else {
            return Err("Invalid input".into());
        };
        let Some(meta) = parts.next() else {
            return Err("Invalid input".into());
        };
        if parts.next().is_some() || meta.parse::<i32>().is_err() {
            return Err("Invalid input".into());
        }
    }
    Ok(())
}

/// Encode `android.emulation.control.TouchEvent` with a single `Touch` contact for
/// `EmulatorController.sendTouch` (5-byte gRPC frame + protobuf payload).
/// Setting `down = false` sends `pressure = 0`, releasing the Linux multitouch slot immediately.
pub fn encode_grpc_touch_event(x: i32, y: i32, down: bool) -> Vec<u8> {
    let mut touch = Vec::with_capacity(24);
    // field 1: int32 x
    touch.push(1 << 3);
    encode_varint(x.max(0) as u64, &mut touch);
    // field 2: int32 y
    touch.push(2 << 3);
    encode_varint(y.max(0) as u64, &mut touch);
    // field 3: int32 identifier = 0 (primary finger slot)
    touch.push(3 << 3);
    encode_varint(0, &mut touch);
    // field 4: int32 pressure (1024 when touching, 0 on release)
    touch.push(4 << 3);
    encode_varint(if down { 1024 } else { 0 }, &mut touch);
    if down {
        // field 5: int32 touch_major = 4
        touch.push(5 << 3);
        encode_varint(4, &mut touch);
        // field 6: int32 touch_minor = 4
        touch.push(6 << 3);
        encode_varint(4, &mut touch);
    }

    let mut event = Vec::with_capacity(touch.len() + 8);
    // field 1 (wire 2): repeated Touch touches
    event.push((1 << 3) | 2);
    encode_varint(touch.len() as u64, &mut event);
    event.extend_from_slice(&touch);
    // field 2 (wire 0): int32 display = 0 (primary display)
    event.push(2 << 3);
    encode_varint(0, &mut event);

    let mut framed = Vec::with_capacity(5 + event.len());
    framed.push(0u8);
    framed.extend_from_slice(&(event.len() as u32).to_be_bytes());
    framed.extend_from_slice(&event);
    framed
}

/// Map Android keycode names or numeric IDs into W3C `KeyboardEvent.key` strings accepted
/// by QEMU's `EmulatorController.sendKey`.
pub fn android_key_to_grpc_w3c(key: &str) -> Option<&'static str> {
    match key {
        "3" | "KEYCODE_HOME" => Some("GoHome"),
        "4" | "KEYCODE_BACK" => Some("GoBack"),
        "187" | "KEYCODE_APP_SWITCH" => Some("AppSwitch"),
        "26" | "KEYCODE_POWER" => Some("Power"),
        "24" | "KEYCODE_VOLUME_UP" => Some("AudioVolumeUp"),
        "25" | "KEYCODE_VOLUME_DOWN" => Some("AudioVolumeDown"),
        "164" | "KEYCODE_VOLUME_MUTE" => Some("AudioVolumeMute"),
        "66" | "KEYCODE_ENTER" => Some("Enter"),
        "67" | "KEYCODE_DEL" => Some("Backspace"),
        "112" | "KEYCODE_FORWARD_DEL" => Some("Delete"),
        "61" | "KEYCODE_TAB" => Some("Tab"),
        "62" | "KEYCODE_SPACE" => Some(" "),
        "19" | "KEYCODE_DPAD_UP" => Some("ArrowUp"),
        "20" | "KEYCODE_DPAD_DOWN" => Some("ArrowDown"),
        "21" | "KEYCODE_DPAD_LEFT" => Some("ArrowLeft"),
        "22" | "KEYCODE_DPAD_RIGHT" => Some("ArrowRight"),
        "122" | "KEYCODE_MOVE_HOME" => Some("Home"),
        "123" | "KEYCODE_MOVE_END" => Some("End"),
        "92" | "KEYCODE_PAGE_UP" => Some("PageUp"),
        "93" | "KEYCODE_PAGE_DOWN" => Some("PageDown"),
        _ => None,
    }
}

/// Encode `android.emulation.control.KeyboardEvent` (`eventType = keypress (2)`, `key = w3c_key`)
/// for `EmulatorController.sendKey`.
pub fn encode_grpc_key_event(w3c_key: &str) -> Vec<u8> {
    let key_bytes = w3c_key.as_bytes();
    let mut proto = Vec::with_capacity(key_bytes.len() + 8);
    // field 2 (wire 0): KeyEventType eventType = 2 (keypress)
    proto.push(2 << 3);
    encode_varint(2, &mut proto);
    // field 4 (wire 2): string key
    proto.push((4 << 3) | 2);
    encode_varint(key_bytes.len() as u64, &mut proto);
    proto.extend_from_slice(key_bytes);

    let mut framed = Vec::with_capacity(5 + proto.len());
    framed.push(0u8);
    framed.extend_from_slice(&(proto.len() as u32).to_be_bytes());
    framed.extend_from_slice(&proto);
    framed
}

/// Execute a unary RPC (`sendTouch` / `sendKey`) over the live multiplexed HTTP/2 gRPC channel.
async fn send_grpc_unary(
    send_req: &h2::client::SendRequest<Bytes>,
    port: u16,
    token: Option<&str>,
    method: &str,
    body: Vec<u8>,
) -> Res<()> {
    let mut ready_req = tokio::time::timeout(Duration::from_millis(800), send_req.clone().ready())
        .await
        .map_err(|_| "gRPC unary ready timeout".to_string())?
        .map_err(error)?;

    let uri =
        format!("http://127.0.0.1:{port}/android.emulation.control.EmulatorController/{method}");
    let mut req_builder = http::Request::builder()
        .method(http::Method::POST)
        .uri(&uri)
        .header("content-type", "application/grpc")
        .header("te", "trailers");
    if let Some(tok) = token {
        req_builder = req_builder.header("authorization", format!("Bearer {tok}"));
    }
    let req = req_builder.body(()).map_err(error)?;
    let (resp_fut, mut send_stream) = ready_req.send_request(req, false).map_err(error)?;
    send_stream
        .send_data(Bytes::from(body), true)
        .map_err(error)?;

    let resp = tokio::time::timeout(Duration::from_millis(800), resp_fut)
        .await
        .map_err(|_| format!("gRPC {method} timeout"))?
        .map_err(error)?;

    if resp.status() != http::StatusCode::OK {
        return Err(format!("gRPC {method} HTTP {}", resp.status()));
    }
    if let Some(st) = resp
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
    {
        if st != "0" {
            return Err(format!("gRPC {method} status {st}"));
        }
    }

    let mut recv = resp.into_body();
    while let Ok(Some(Ok(chunk))) =
        tokio::time::timeout(Duration::from_millis(400), recv.data()).await
    {
        let _ = recv.flow_control().release_capacity(chunk.len());
    }
    if let Ok(Ok(Some(trailers))) =
        tokio::time::timeout(Duration::from_millis(200), recv.trailers()).await
    {
        if let Some(st) = trailers.get("grpc-status").and_then(|v| v.to_str().ok()) {
            if st != "0" {
                return Err(format!("gRPC {method} trailer status {st}"));
            }
        }
    }
    Ok(())
}

/// Dispatch touch/key/swipe input directly into QEMU's `EmulatorController` over HTTP/2 gRPC (<1 ms).
async fn try_send_grpc_input(id: &str, emu_port: u16, cmd: &str) -> bool {
    let Some(route) = get_grpc_input_route(id, emu_port) else {
        return false;
    };
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    let tok = route.token.as_deref();
    let phys_w = route.phys_w;
    let phys_h = route.phys_h;

    let parse_scaled = |xs: &str, ys: &str, rest: &[&str]| -> Option<(i32, i32)> {
        let px = xs.parse::<i32>().ok()?;
        let py = ys.parse::<i32>().ok()?;
        let sw = rest
            .first()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let sh = rest.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        Some(scale_to_physical(px, py, sw, sh, phys_w, phys_h))
    };

    let res: Option<Res<()>> = match parts.as_slice() {
        ["down", x, y, rest @ ..] => {
            if let Some((tx, ty)) = parse_scaled(x, y, rest) {
                Some(
                    send_grpc_unary(
                        &route.send_req,
                        route.grpc_port,
                        tok,
                        "sendTouch",
                        encode_grpc_touch_event(tx, ty, true),
                    )
                    .await,
                )
            } else {
                None
            }
        }
        ["move", x, y, rest @ ..] => {
            if let Some((tx, ty)) = parse_scaled(x, y, rest) {
                Some(
                    send_grpc_unary(
                        &route.send_req,
                        route.grpc_port,
                        tok,
                        "sendTouch",
                        encode_grpc_touch_event(tx, ty, true),
                    )
                    .await,
                )
            } else {
                None
            }
        }
        ["up", x, y, rest @ ..] => {
            if let Some((tx, ty)) = parse_scaled(x, y, rest) {
                Some(
                    send_grpc_unary(
                        &route.send_req,
                        route.grpc_port,
                        tok,
                        "sendTouch",
                        encode_grpc_touch_event(tx, ty, false),
                    )
                    .await,
                )
            } else {
                None
            }
        }
        ["tap", x, y, rest @ ..] => {
            if let Some((tx, ty)) = parse_scaled(x, y, rest) {
                let r1 = send_grpc_unary(
                    &route.send_req,
                    route.grpc_port,
                    tok,
                    "sendTouch",
                    encode_grpc_touch_event(tx, ty, true),
                )
                .await;
                if r1.is_err() {
                    Some(r1)
                } else {
                    // Brief hold prevents 0ms DOWN+UP bursts from being dropped by Android InputDispatcher.
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    Some(
                        send_grpc_unary(
                            &route.send_req,
                            route.grpc_port,
                            tok,
                            "sendTouch",
                            encode_grpc_touch_event(tx, ty, false),
                        )
                        .await,
                    )
                }
            } else {
                None
            }
        }
        ["swipe", x1, y1, x2, y2, rest @ ..] => {
            if let (Ok(ax), Ok(ay), Ok(bx), Ok(by)) = (
                x1.parse::<i32>(),
                y1.parse::<i32>(),
                x2.parse::<i32>(),
                y2.parse::<i32>(),
            ) {
                let (sax, say) = scale_to_physical(ax, ay, 0, 0, phys_w, phys_h);
                let (sbx, sby) = scale_to_physical(bx, by, 0, 0, phys_w, phys_h);
                let dur_ms = rest
                    .first()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(160)
                    .clamp(40, 600);
                let steps: i32 = 6;
                let step_sleep = Duration::from_millis((dur_ms / steps as u64).max(6));
                let mut r = send_grpc_unary(
                    &route.send_req,
                    route.grpc_port,
                    tok,
                    "sendTouch",
                    encode_grpc_touch_event(sax, say, true),
                )
                .await;
                if r.is_ok() {
                    for i in 1..=steps {
                        tokio::time::sleep(step_sleep).await;
                        let cx = sax + (sbx - sax) * i / steps;
                        let cy = say + (sby - say) * i / steps;
                        r = send_grpc_unary(
                            &route.send_req,
                            route.grpc_port,
                            tok,
                            "sendTouch",
                            encode_grpc_touch_event(cx, cy, true),
                        )
                        .await;
                        if r.is_err() {
                            break;
                        }
                    }
                }
                if r.is_ok() {
                    r = send_grpc_unary(
                        &route.send_req,
                        route.grpc_port,
                        tok,
                        "sendTouch",
                        encode_grpc_touch_event(sbx, sby, false),
                    )
                    .await;
                }
                Some(r)
            } else {
                None
            }
        }
        ["scroll", x, y, w, h, hs, vs] => {
            if let (Ok(px), Ok(py), Ok(sw), Ok(sh), Ok(hscroll), Ok(vscroll)) = (
                x.parse::<i32>(),
                y.parse::<i32>(),
                w.parse::<u32>(),
                h.parse::<u32>(),
                hs.parse::<f32>(),
                vs.parse::<f32>(),
            ) {
                let (sx, sy) = scale_to_physical(px, py, sw, sh, phys_w, phys_h);
                let span_x = ((phys_w.max(360) as f32) * 0.22 * hscroll.clamp(-1.0, 1.0)) as i32;
                let span_y = ((phys_h.max(600) as f32) * 0.16 * vscroll.clamp(-1.0, 1.0)) as i32;
                let max_x = phys_w.saturating_sub(16).max(32) as i32;
                let max_y = phys_h.saturating_sub(16).max(32) as i32;
                let ex = (sx + span_x).clamp(16, max_x);
                let ey = (sy + span_y).clamp(16, max_y);
                let steps = 4i32;
                let mut r = send_grpc_unary(
                    &route.send_req,
                    route.grpc_port,
                    tok,
                    "sendTouch",
                    encode_grpc_touch_event(sx, sy, true),
                )
                .await;
                if r.is_ok() {
                    for i in 1..=steps {
                        tokio::time::sleep(Duration::from_millis(8)).await;
                        let cx = sx + (ex - sx) * i / steps;
                        let cy = sy + (ey - sy) * i / steps;
                        r = send_grpc_unary(
                            &route.send_req,
                            route.grpc_port,
                            tok,
                            "sendTouch",
                            encode_grpc_touch_event(cx, cy, true),
                        )
                        .await;
                        if r.is_err() {
                            break;
                        }
                    }
                }
                if r.is_ok() {
                    r = send_grpc_unary(
                        &route.send_req,
                        route.grpc_port,
                        tok,
                        "sendTouch",
                        encode_grpc_touch_event(ex, ey, false),
                    )
                    .await;
                }
                Some(r)
            } else {
                None
            }
        }
        ["keyevent", key] => {
            if let Some(w3c) = android_key_to_grpc_w3c(key) {
                Some(
                    send_grpc_unary(
                        &route.send_req,
                        route.grpc_port,
                        tok,
                        "sendKey",
                        encode_grpc_key_event(w3c),
                    )
                    .await,
                )
            } else {
                None
            }
        }
        _ => None,
    };

    match res {
        Some(Ok(())) => {
            route.consecutive_errs.store(0, Ordering::Relaxed);
            true
        }
        Some(Err(e)) => {
            let errs = route.consecutive_errs.fetch_add(1, Ordering::Relaxed) + 1;
            let lower = e.to_ascii_lowercase();
            let fatal_conn = lower.contains("closed")
                || lower.contains("broken")
                || lower.contains("reset")
                || lower.contains("goaway")
                || lower.contains("connection");
            if fatal_conn || errs >= 3 {
                remove_grpc_input_route(id, Some(emu_port));
            }
            false
        }
        None => false,
    }
}

/// Zero-copy protobuf parser for `android.emulation.control.Image` borrowing pixels directly
/// from the gRPC message buffer (eliminates 150-620 MB/s of intermediate Vec copies).
fn parse_grpc_image_ref(buf: &[u8]) -> Option<GrpcImageRef<'_>> {
    let mut pos = 0usize;
    let mut fmt = 1u32;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut legacy_w = 0u32;
    let mut legacy_h = 0u32;
    let mut seq = 0u32;
    let mut rotation = 0u32;
    let mut timestamp_us = 0u64;
    let mut pixels_slice: Option<&[u8]> = None;

    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 0x07) as u8;
        match (field, wire) {
            (1, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    return None;
                }
                let sub = &buf[pos..pos + len];
                pos += len;
                let mut sp = 0usize;
                while sp < sub.len() {
                    let stag = read_varint(sub, &mut sp)?;
                    let sfield = (stag >> 3) as u32;
                    let swire = (stag & 0x07) as u8;
                    match (sfield, swire) {
                        (1, 0) => fmt = read_varint(sub, &mut sp)? as u32,
                        (2, 2) => {
                            let rlen = read_varint(sub, &mut sp)? as usize;
                            if sp + rlen > sub.len() {
                                return None;
                            }
                            let rsub = &sub[sp..sp + rlen];
                            sp += rlen;
                            let mut rp = 0usize;
                            while rp < rsub.len() {
                                let rtag = read_varint(rsub, &mut rp)?;
                                let rfield = (rtag >> 3) as u32;
                                let rwire = (rtag & 0x07) as u8;
                                match (rfield, rwire) {
                                    (1, 0) => rotation = read_varint(rsub, &mut rp)? as u32,
                                    _ => skip_proto_field(rsub, &mut rp, rwire)?,
                                }
                            }
                        }
                        (3, 0) => width = read_varint(sub, &mut sp)? as u32,
                        (4, 0) => height = read_varint(sub, &mut sp)? as u32,
                        _ => skip_proto_field(sub, &mut sp, swire)?,
                    }
                }
            }
            (2, 0) => legacy_w = read_varint(buf, &mut pos)? as u32,
            (3, 0) => legacy_h = read_varint(buf, &mut pos)? as u32,
            (4, 2) => {
                let len = read_varint(buf, &mut pos)? as usize;
                if pos + len > buf.len() {
                    return None;
                }
                pixels_slice = Some(&buf[pos..pos + len]);
                pos += len;
            }
            (5, 0) => seq = read_varint(buf, &mut pos)? as u32,
            (6, 0) => timestamp_us = read_varint(buf, &mut pos)?,
            _ => skip_proto_field(buf, &mut pos, wire)?,
        }
    }

    let w = if width > 0 { width } else { legacy_w };
    let h = if height > 0 { height } else { legacy_h };
    let raw = pixels_slice?;
    if w == 0 || h == 0 || raw.is_empty() {
        return None;
    }

    let expected_rgba = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let expected_rgb = (w as usize).checked_mul(h as usize)?.checked_mul(3)?;
    let is_rgb888 = if fmt == 1 && raw.len() == expected_rgba {
        false
    } else if fmt == 2 && raw.len() == expected_rgb {
        true
    } else if raw.len() == expected_rgba {
        false
    } else {
        return None;
    };

    Some(GrpcImageRef {
        width: w,
        height: h,
        format: fmt,
        seq,
        rotation,
        timestamp_us,
        raw_pixels: raw,
        is_rgb888,
    })
}

/// Decode `android.emulation.control.Image` protobuf payload from `streamScreenshot`.
#[cfg(test)]
pub fn decode_grpc_image(buf: &[u8]) -> Option<GrpcScreenshotFrame> {
    let img = parse_grpc_image_ref(buf)?;
    let pixels = if img.is_rgb888 {
        let mut out = Vec::with_capacity((img.width as usize) * (img.height as usize) * 4);
        for rgb in img.raw_pixels.as_chunks::<3>().0 {
            out.push(rgb[0]);
            out.push(rgb[1]);
            out.push(rgb[2]);
            out.push(255);
        }
        out
    } else {
        img.raw_pixels.to_vec()
    };

    Some(GrpcScreenshotFrame {
        width: img.width,
        height: img.height,
        format: img.format,
        seq: img.seq,
        rotation: img.rotation,
        timestamp_us: img.timestamp_us,
        pixels,
    })
}

/// Encode a zero-copy `GrpcImageRef` directly into a pooled `SLGR` wire packet (zero page faults).
fn encode_grpc_image_ref_packet(
    nat_w: u32,
    nat_h: u32,
    img: &GrpcImageRef<'_>,
    pool: &Arc<PacketPool>,
) -> PooledPacket {
    let rgba_len = (img.width as usize) * (img.height as usize) * 4;
    let mut pkt = pool.take(24 + rgba_len);
    pkt.data.extend_from_slice(GRPC_FRAME_MAGIC);
    pkt.data.extend_from_slice(&nat_w.to_le_bytes());
    pkt.data.extend_from_slice(&nat_h.to_le_bytes());
    pkt.data.extend_from_slice(&img.width.to_le_bytes());
    pkt.data.extend_from_slice(&img.height.to_le_bytes());
    pkt.data.extend_from_slice(&(rgba_len as u32).to_le_bytes());
    if img.is_rgb888 {
        for rgb in img.raw_pixels.as_chunks::<3>().0 {
            pkt.data.push(rgb[0]);
            pkt.data.push(rgb[1]);
            pkt.data.push(rgb[2]);
            pkt.data.push(255);
        }
    } else {
        pkt.data.extend_from_slice(img.raw_pixels);
    }
    pkt
}

/// Encode a Host GPU gRPC `RGBA8888` frame into an `SLGR` wire packet:
/// `[SLGR][nat_w:u32][nat_h:u32][disp_w:u32][disp_h:u32][payload_len:u32][rgba...]`
#[cfg(test)]
pub fn encode_grpc_frame_packet(
    nat_w: u32,
    nat_h: u32,
    disp_w: u32,
    disp_h: u32,
    rgba: &[u8],
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(24 + rgba.len());
    pkt.extend_from_slice(GRPC_FRAME_MAGIC);
    pkt.extend_from_slice(&nat_w.to_le_bytes());
    pkt.extend_from_slice(&nat_h.to_le_bytes());
    pkt.extend_from_slice(&disp_w.to_le_bytes());
    pkt.extend_from_slice(&disp_h.to_le_bytes());
    pkt.extend_from_slice(&(rgba.len() as u32).to_le_bytes());
    pkt.extend_from_slice(rgba);
    pkt
}

/// Connect to the emulator's HTTP/2 gRPC server (`[::1]` first, then `127.0.0.1`) and open
/// `EmulatorController.streamScreenshot` with large flow-control windows for sustained 60 FPS.
async fn connect_emulator_grpc_stream(
    ep: &GrpcEndpoint,
    max_dim: u32,
) -> Res<(
    h2::RecvStream,
    tokio::task::JoinHandle<()>,
    h2::client::SendRequest<Bytes>,
)> {
    let addrs = [
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], ep.port)),
        SocketAddr::from(([127, 0, 0, 1], ep.port)),
    ];
    let mut tcp_opt = None;
    for addr in addrs {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_millis(600), TokioTcpStream::connect(addr)).await
        {
            let _ = stream.set_nodelay(true);
            tcp_opt = Some(stream);
            break;
        }
    }
    let tcp = tcp_opt.ok_or_else(|| format!("Emulator gRPC port {} unreachable", ep.port))?;

    let mut builder = h2::client::Builder::new();
    builder
        .initial_window_size(4 * 1024 * 1024)
        .initial_connection_window_size(8 * 1024 * 1024)
        .max_frame_size(64 * 1024);
    let (send_req, conn) = builder.handshake(tcp).await.map_err(error)?;
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut ready_req = send_req.ready().await.map_err(error)?;
    let uri = format!(
        "http://127.0.0.1:{}/android.emulation.control.EmulatorController/streamScreenshot",
        ep.port
    );
    let mut req_builder = http::Request::builder()
        .method(http::Method::POST)
        .uri(&uri)
        .header("content-type", "application/grpc")
        .header("te", "trailers");
    if let Some(ref tok) = ep.token {
        req_builder = req_builder.header("authorization", format!("Bearer {tok}"));
    }
    let req = req_builder.body(()).map_err(error)?;

    let (resp_fut, mut send_stream) = ready_req.send_request(req, false).map_err(error)?;
    let body = encode_grpc_image_format(max_dim, max_dim);
    send_stream
        .send_data(Bytes::from(body), true)
        .map_err(error)?;

    let resp = tokio::time::timeout(Duration::from_secs(3), resp_fut)
        .await
        .map_err(|_| "Emulator gRPC streamScreenshot timed out".to_string())?
        .map_err(error)?;

    if resp.status() != http::StatusCode::OK {
        conn_task.abort();
        return Err(format!("Emulator gRPC HTTP status {}", resp.status()));
    }
    if let Some(grpc_status) = resp
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
    {
        if grpc_status != "0" {
            conn_task.abort();
            return Err(format!("Emulator gRPC error status {grpc_status}"));
        }
    }

    Ok((resp.into_body(), conn_task, ready_req))
}

// ── Direct ADB Smart-Socket Protocol (127.0.0.1:5037, zero adb.exe spawns) ──

fn adb_send_cmd(stream: &mut TcpStream, cmd: &str) -> Res<()> {
    let payload = format!("{:04x}{}", cmd.len(), cmd);
    stream.write_all(payload.as_bytes()).map_err(error)?;
    let mut status = [0u8; 4];
    stream.read_exact(&mut status).map_err(error)?;
    if &status == b"OKAY" {
        return Ok(());
    }
    let mut len_hex = [0u8; 4];
    let msg = if stream.read_exact(&mut len_hex).is_ok() {
        let len = usize::from_str_radix(&String::from_utf8_lossy(&len_hex), 16).unwrap_or(0);
        let mut buf = vec![0u8; len.min(512)];
        let _ = stream.read_exact(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    } else {
        String::from_utf8_lossy(&status).into_owned()
    };
    Err(format!("ADB protocol error ({cmd}): {msg}"))
}

fn connect_adb_server(timeout: Duration) -> Res<TcpStream> {
    let mut last_err = String::new();
    for addr in [
        SocketAddr::from(ADB_SERVER_ADDR),
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], ADB_SERVER_ADDR.1)),
    ] {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("ADB server unreachable: {last_err}"))
}

#[cfg_attr(test, allow(dead_code))]
pub fn is_adb_server_listening() -> bool {
    connect_adb_server(Duration::from_millis(80)).is_ok()
}

fn adb_connect_transport(emu_port: u16, timeout: Duration) -> Res<TcpStream> {
    let mut stream = connect_adb_server(Duration::from_millis(500))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    adb_send_cmd(&mut stream, &format!("host:transport:emulator-{emu_port}"))?;
    Ok(stream)
}

fn adb_shell_quick(emu_port: u16, cmd: &str, timeout: Duration) -> Res<String> {
    let mut stream = adb_connect_transport(emu_port, timeout)?;
    adb_send_cmd(&mut stream, &format!("shell:{cmd}"))?;
    let mut out = Vec::with_capacity(4096);
    stream.read_to_end(&mut out).map_err(error)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Query `adb devices` directly over ADB server TCP (`127.0.0.1:5037`, zero subprocess spawns).
#[cfg_attr(test, allow(dead_code))]
pub fn adb_host_devices_fast() -> Res<String> {
    let mut stream = connect_adb_server(Duration::from_millis(300))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    adb_send_cmd(&mut stream, "host:devices")?;
    let mut len_hex = [0u8; 4];
    stream.read_exact(&mut len_hex).map_err(error)?;
    let len = usize::from_str_radix(&String::from_utf8_lossy(&len_hex), 16).map_err(error)?;
    let mut buf = vec![0u8; len.min(256 * 1024)];
    stream.read_exact(&mut buf).map_err(error)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Read a single Android system property (`getprop <prop>`) over direct ADB TCP (zero spawns).
#[cfg_attr(test, allow(dead_code))]
pub fn adb_getprop_fast(emu_port: u16, prop: &str) -> Res<String> {
    let out = adb_shell_quick(emu_port, &format!("getprop {prop}"), Duration::from_secs(2))?;
    Ok(out.trim().to_string())
}

/// Ask Android to drop idle background caches & empty cached processes over direct ADB TCP
/// (zero subprocess spawns, frees ~200–600 MB of unused guest memory without touching foreground apps).
#[cfg_attr(test, allow(dead_code))]
pub fn trim_guest_memory_fast(emu_port: u16) {
    let _ = adb_shell_quick(
        emu_port,
        "pm trim-caches 256M >/dev/null 2>&1; am kill-all >/dev/null 2>&1",
        Duration::from_secs(3),
    );
}

/// Fast O(1) sampled check (~64 pixels, <1 us) to detect solid-black gRPC frames
/// (common when `-qt-hide-window -gpu host` fails to expose a Host GPU framebuffer on Windows).
fn is_frame_all_black(img: &GrpcImageRef<'_>) -> bool {
    let bpp = if img.is_rgb888 { 3 } else { 4 };
    let total_px = img.raw_pixels.len() / bpp;
    if total_px == 0 {
        return true;
    }
    let step = (total_px / 64).max(1);
    let mut idx = 0usize;
    while idx < total_px {
        let off = idx * bpp;
        if img.raw_pixels[off] != 0 || img.raw_pixels[off + 1] != 0 || img.raw_pixels[off + 2] != 0
        {
            return false;
        }
        idx += step;
    }
    true
}

/// Parse combined `/proc/stat` + `/proc/meminfo` output (separated by `---`) into `(cpu%, ram_mb, total_mb)`.
pub fn parse_proc_stats(id: &str, raw: &str) -> Res<(Option<f64>, u64, u64)> {
    let (stat_part, mem_part) = raw.split_once("---").unwrap_or(("", raw));
    let mut cpu_pct: Option<f64> = None;

    if let Some(line) = stat_part.lines().find(|l| l.starts_with("cpu ")) {
        let nums: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        if nums.len() >= 4 {
            let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0));
            let total: u64 = nums.iter().copied().sum();
            let map = CPU_STAT_PREV.get_or_init(|| Mutex::new(HashMap::new()));
            if let Ok(mut guard) = map.lock() {
                if let Some((prev_total, prev_idle)) = guard.insert(id.to_string(), (total, idle)) {
                    let dt = total.saturating_sub(prev_total);
                    let di = idle.saturating_sub(prev_idle);
                    if dt > 0 {
                        let busy = dt.saturating_sub(di) as f64;
                        cpu_pct = Some(((busy * 100.0) / (dt as f64)).round().clamp(0.0, 100.0));
                    }
                }
            }
        }
    }

    let kb = |key: &str| {
        mem_part
            .lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let total = kb("MemTotal:");
    let avail = kb("MemAvailable:");
    if total == 0 {
        return Err("Empty /proc/meminfo".into());
    }
    Ok((cpu_pct, total.saturating_sub(avail) / 1024, total / 1024))
}

/// Read guest CPU% and RAM usage in one zero-spawn ADB TCP call (`/proc/stat` + `/proc/meminfo`),
/// avoiding `dumpsys cpuinfo` which stalls `system_server` every few seconds.
pub fn read_fast_stats(id: &str, emu_port: u16) -> Res<(Option<f64>, u64, u64)> {
    let raw = adb_shell_quick(
        emu_port,
        "head -n 1 /proc/stat; echo ---; cat /proc/meminfo",
        Duration::from_secs(2),
    )?;
    parse_proc_stats(id, &raw)
}

/// Query native Android display pixel dimensions (`wm size`) once over direct ADB TCP.
fn query_native_display_size(emu_port: u16) -> Option<(u32, u32)> {
    let out = adb_shell_quick(emu_port, "wm size", Duration::from_secs(2)).ok()?;
    let mut physical = None;
    let mut over = None;
    for line in out.lines() {
        let t = line.trim();
        let parse_dims = |s: &str| -> Option<(u32, u32)> {
            let dims = s.split(':').nth(1)?.trim();
            let (ws, hs) = dims.split_once('x')?;
            let w = ws.trim().parse::<u32>().ok()?;
            let h = hs.trim().parse::<u32>().ok()?;
            if w > 0 && h > 0 {
                Some((w, h))
            } else {
                None
            }
        };
        if t.starts_with("Override size:") {
            over = parse_dims(t);
        } else if t.starts_with("Physical size:") {
            physical = parse_dims(t);
        }
    }
    over.or(physical)
}

/// Push the cached `scrcpy-server.jar` to `/data/local/tmp/` over direct ADB `sync:`
/// (~10 ms on first connect, skipped automatically if already present with matching size).
fn ensure_scrcpy_jar_pushed(emu_port: u16, jar_bytes: Option<&[u8]>) -> Res<()> {
    let mut stream = adb_connect_transport(emu_port, Duration::from_secs(5))?;
    adb_send_cmd(&mut stream, "sync:")?;

    // Check STAT first so subsequent opens skip pushing completely (and work offline).
    let path_bytes = SCRCPY_REMOTE_PATH.as_bytes();
    stream.write_all(b"STAT").map_err(error)?;
    stream
        .write_all(&(path_bytes.len() as u32).to_le_bytes())
        .map_err(error)?;
    stream.write_all(path_bytes).map_err(error)?;
    let mut stat_reply = [0u8; 16];
    if stream.read_exact(&mut stat_reply).is_ok() && &stat_reply[0..4] == b"STAT" {
        let remote_size = u32::from_le_bytes(stat_reply[8..12].try_into().unwrap());
        if remote_size == SCRCPY_SERVER_SIZE {
            let _ = stream.write_all(b"QUIT\0\0\0\0");
            return Ok(());
        }
    }

    let jar = jar_bytes.ok_or("scrcpy-server.jar unavailable")?;

    // Push via ADB sync SEND protocol (mode 0100644 = 33188).
    let spec = format!("{SCRCPY_REMOTE_PATH},33188");
    stream.write_all(b"SEND").map_err(error)?;
    stream
        .write_all(&(spec.len() as u32).to_le_bytes())
        .map_err(error)?;
    stream.write_all(spec.as_bytes()).map_err(error)?;

    for chunk in jar.chunks(65536) {
        stream.write_all(b"DATA").map_err(error)?;
        stream
            .write_all(&(chunk.len() as u32).to_le_bytes())
            .map_err(error)?;
        stream.write_all(chunk).map_err(error)?;
    }

    stream.write_all(b"DONE").map_err(error)?;
    stream.write_all(&0u32.to_le_bytes()).map_err(error)?;

    let mut ack = [0u8; 8];
    stream.read_exact(&mut ack).map_err(error)?;
    let _ = stream.write_all(b"QUIT\0\0\0\0");
    if &ack[0..4] != b"OKAY" {
        return Err("Failed to push scrcpy-server.jar via ADB sync".into());
    }
    Ok(())
}

/// Drain incoming device messages (clipboard/ACKs) from a `scrcpy-server` control socket
/// so the Android-side control thread never blocks on a full TCP receive buffer.
fn spawn_scrcpy_ctrl_drain(ctrl_stream: &TcpStream) {
    if let Ok(mut reader) = ctrl_stream.try_clone() {
        let _ = reader.set_read_timeout(None);
        std::thread::spawn(move || {
            let mut sink = [0u8; 4096];
            while let Ok(n) = reader.read(&mut sink) {
                if n == 0 {
                    break;
                }
            }
        });
    }
}

/// Start a zero-CPU control-only `scrcpy-server v5.2` session (`video=false control=true`)
/// so touch, native scroll, keyboard, and Unicode/Vietnamese clipboard paste stay <2 ms
/// while the Host GPU gRPC stream handles 60 FPS video with zero guest CPU encoding!
fn start_scrcpy_control_only(
    id: &str,
    emu_port: u16,
    video_w: u16,
    video_h: u16,
    jar_bytes: Option<Arc<Vec<u8>>>,
) -> Res<()> {
    // Reuse existing live control channel if already connected for this port.
    if scrcpy_video_size(id, emu_port).is_some() {
        return Ok(());
    }
    ensure_scrcpy_jar_pushed(emu_port, jar_bytes.as_deref().map(Vec::as_slice))?;

    let scid: u32 = rand::thread_rng().gen_range(1..=0x7fff_ffff);
    let socket_name = format!("scrcpy_{scid:08x}");

    let shell_cmd = format!(
        "CLASSPATH={SCRCPY_REMOTE_PATH} app_process / com.genymobile.scrcpy.Server {SCRCPY_VERSION} \
         scid={scid:08x} log_level=error audio=false video=false \
         tunnel_forward=true control=true clipboard_autosync=false cleanup=false power_on=true \
         send_dummy_byte=true send_device_meta=false"
    );

    let mut shell_stream = adb_connect_transport(emu_port, Duration::from_secs(3))?;
    adb_send_cmd(&mut shell_stream, &format!("shell:{shell_cmd}"))?;
    let _ = shell_stream.set_nonblocking(true);

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut ctrl_opt = None;
    let mut last_err = String::from("scrcpy control server did not start in time");
    while Instant::now() < deadline {
        match adb_connect_transport(emu_port, Duration::from_secs(3)) {
            Ok(mut s) => {
                if adb_send_cmd(&mut s, &format!("localabstract:{socket_name}")).is_ok() {
                    let mut dummy = [0u8; 1];
                    if s.read_exact(&mut dummy).is_ok() {
                        ctrl_opt = Some(s);
                        break;
                    }
                }
            }
            Err(e) => last_err = e,
        }
        std::thread::sleep(Duration::from_millis(35));
    }

    let ctrl_stream = ctrl_opt.ok_or(last_err)?;
    let _ = ctrl_stream.set_nodelay(true);
    let _ = ctrl_stream.set_write_timeout(Some(Duration::from_secs(2)));
    spawn_scrcpy_ctrl_drain(&ctrl_stream);

    let slot = scrcpy_ctrl_slot(id);
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(ScrcpyControl {
            emu_port,
            video_w: video_w.max(1),
            video_h: video_h.max(1),
            control_only: true,
            writer: ctrl_stream,
            _keepalive_shell: Some(shell_stream),
        });
    }
    Ok(())
}

/// Active `scrcpy-server` video + shell + control sockets on a running emulator (H.264 fallback).
struct ScrcpySession {
    _shell_stream: TcpStream,
    video_stream: TcpStream,
    video_w: u32,
    video_h: u32,
}

impl ScrcpySession {
    fn start(id: &str, emu_port: u16, max_size: u32, jar_bytes: Option<Arc<Vec<u8>>>) -> Res<Self> {
        // Try low-latency Baseline/fast software-encoder options first (dramatically faster on
        // emulator `c2.android.avc.encoder`), falling back to stock options if an image rejects them.
        let fast_opts =
            "video_codec_options=profile=1,i-frame-interval=1,priority=0,operating-rate=60";
        match Self::start_with_opts(id, emu_port, max_size, jar_bytes.clone(), Some(fast_opts)) {
            Ok(sess) => Ok(sess),
            Err(_) => Self::start_with_opts(id, emu_port, max_size, jar_bytes, None),
        }
    }

    fn start_with_opts(
        id: &str,
        emu_port: u16,
        max_size: u32,
        jar_bytes: Option<Arc<Vec<u8>>>,
        codec_opts: Option<&str>,
    ) -> Res<Self> {
        ensure_scrcpy_jar_pushed(emu_port, jar_bytes.as_deref().map(Vec::as_slice))?;

        let scid: u32 = rand::thread_rng().gen_range(1..=0x7fff_ffff);
        let socket_name = format!("scrcpy_{scid:08x}");
        let max_dim = max_size.clamp(480, 2400);
        let extra = codec_opts.unwrap_or("");

        let shell_cmd = format!(
            "CLASSPATH={SCRCPY_REMOTE_PATH} app_process / com.genymobile.scrcpy.Server {SCRCPY_VERSION} \
             scid={scid:08x} log_level=error audio=false video=true video_codec=h264 \
             max_size={max_dim} max_fps=60 video_bit_rate=4000000 downsize_on_error=true \
             ignore_video_encoder_constraints=true tunnel_forward=true control=true \
             clipboard_autosync=false cleanup=false power_on=true \
             send_dummy_byte=true send_device_meta=false send_stream_meta=true send_frame_meta=true {extra}"
        );

        let mut shell_stream = adb_connect_transport(emu_port, Duration::from_secs(3))?;
        adb_send_cmd(&mut shell_stream, &format!("shell:{shell_cmd}"))?;
        let _ = shell_stream.set_nonblocking(true);

        // Poll localabstract:scrcpy_<scid> until scrcpy-server opens its LocalServerSocket (~80-350ms).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut video_stream_opt = None;
        let mut last_err = String::from("scrcpy-server did not start in time");
        while Instant::now() < deadline {
            match adb_connect_transport(emu_port, Duration::from_secs(5)) {
                Ok(mut s) => {
                    if adb_send_cmd(&mut s, &format!("localabstract:{socket_name}")).is_ok() {
                        // Read the 1-byte dummy handshake so we know the server accepted us.
                        let mut dummy = [0u8; 1];
                        if s.read_exact(&mut dummy).is_ok() {
                            video_stream_opt = Some(s);
                            break;
                        }
                    }
                }
                Err(e) => last_err = e,
            }
            std::thread::sleep(Duration::from_millis(40));
        }

        let mut video_stream = video_stream_opt.ok_or(last_err)?;

        // Connect the 2nd socket = binary control channel (<3 ms touch/scroll/keyboard/text).
        let mut ctrl_stream = adb_connect_transport(emu_port, Duration::from_secs(3))?;
        adb_send_cmd(&mut ctrl_stream, &format!("localabstract:{socket_name}"))?;
        let _ = ctrl_stream.set_nodelay(true);
        let _ = ctrl_stream.set_write_timeout(Some(Duration::from_secs(2)));
        spawn_scrcpy_ctrl_drain(&ctrl_stream);

        // scrcpy v5.2 video stream header:
        // 1) 4-byte codec_id ("h264" = 0x68323634)
        // 2) 12-byte initial session meta: [flags(bit31=1):4 BE][width:4 BE][height:4 BE]
        let mut codec_buf = [0u8; 4];
        video_stream.read_exact(&mut codec_buf).map_err(error)?;
        let codec_id = u32::from_be_bytes(codec_buf);
        if codec_id != 0x6832_3634 {
            return Err(format!(
                "Unexpected scrcpy v5.2 video codec header: 0x{codec_id:08x}"
            ));
        }
        let mut shdr = [0u8; 12];
        video_stream.read_exact(&mut shdr).map_err(error)?;
        let sflags = u32::from_be_bytes(shdr[0..4].try_into().unwrap());
        let video_w = u32::from_be_bytes(shdr[4..8].try_into().unwrap());
        let video_h = u32::from_be_bytes(shdr[8..12].try_into().unwrap());
        if (sflags & 0x8000_0000) == 0 || video_w == 0 || video_h == 0 {
            return Err(format!(
                "Unexpected scrcpy v5.2 session meta: flags=0x{sflags:08x} size={video_w}x{video_h}"
            ));
        }

        // Register active control channel for this device so taps/drags/keys hit scrcpy directly.
        let slot = scrcpy_ctrl_slot(id);
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(ScrcpyControl {
                emu_port,
                video_w: video_w as u16,
                video_h: video_h as u16,
                control_only: false,
                writer: ctrl_stream,
                _keepalive_shell: None,
            });
        };

        // Short read timeout so closing the display window tears down scrcpy-server promptly
        // even while the Android screen is static.
        let _ = video_stream.set_read_timeout(Some(Duration::from_millis(500)));
        Ok(Self {
            _shell_stream: shell_stream,
            video_stream,
            video_w,
            video_h,
        })
    }
}

// ── Binary Wire Packet Encoders (SLGR for gRPC GPU, SLH2 for H.264, SLTH for raw RGBA) ──

/// Encode a single H.264 NAL packet from `scrcpy-server v5.2` into our `SLH2` framing:
/// `[SLH2][video_w:u32][video_h:u32][flags:u32][pts_us_lo:u32][payload_len:u32][h264...]`
/// where `flags` bit 0 = CONFIG (SPS/PPS), bit 1 = KEYFRAME (IDR).
pub fn encode_h264_packet(
    video_w: u32,
    video_h: u32,
    pts_and_flags: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut flags = 0u32;
    if (pts_and_flags & SCRCPY_PACKET_FLAG_CONFIG) != 0 {
        flags |= 1;
    }
    if (pts_and_flags & SCRCPY_PACKET_FLAG_KEY_FRAME) != 0 {
        flags |= 2;
    }
    let pts_us = (pts_and_flags & SCRCPY_PACKET_PTS_MASK) as u32;
    let mut pkt = Vec::with_capacity(24 + payload.len());
    pkt.extend_from_slice(H264_FRAME_MAGIC);
    pkt.extend_from_slice(&video_w.to_le_bytes());
    pkt.extend_from_slice(&video_h.to_le_bytes());
    pkt.extend_from_slice(&flags.to_le_bytes());
    pkt.extend_from_slice(&pts_us.to_le_bytes());
    pkt.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

/// Encode a `RawFrame` into our fallback `SLTH` binary stream packet:
/// `[SLTH][nat_w:u32][nat_h:u32][disp_w:u32][disp_h:u32][payload_len:u32][rgba...]`
pub fn encode_frame_packet(frame: &RawFrame) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(24 + frame.rgba.len());
    pkt.extend_from_slice(RAW_FRAME_MAGIC);
    pkt.extend_from_slice(&frame.nat_w.to_le_bytes());
    pkt.extend_from_slice(&frame.nat_h.to_le_bytes());
    pkt.extend_from_slice(&frame.disp_w.to_le_bytes());
    pkt.extend_from_slice(&frame.disp_h.to_le_bytes());
    pkt.extend_from_slice(&(frame.rgba.len() as u32).to_le_bytes());
    pkt.extend_from_slice(&frame.rgba);
    pkt
}

/// Capture an uncompressed raw RGBA framebuffer (fallback only when gRPC and H.264 unavailable).
pub fn capture_raw_frame(emu_port: u16, max_dim: u32) -> Res<RawFrame> {
    let mut stream = adb_connect_transport(emu_port, Duration::from_secs(4))?;
    adb_send_cmd(&mut stream, "exec:screencap")?;

    let mut raw = Vec::with_capacity(1080 * 2400 * 4 + 32);
    stream.read_to_end(&mut raw).map_err(error)?;
    parse_and_downscale_screencap(&raw, max_dim)
}

/// Parse Android raw `screencap` bytes (12-byte API <= 27 or 16-byte API 28+ header)
/// and optionally downscale by an integer stride.
pub fn parse_and_downscale_screencap(raw: &[u8], max_dim: u32) -> Res<RawFrame> {
    if raw.len() < 16 {
        return Err("Empty screencap frame".into());
    }
    let nat_w = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let nat_h = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    let format = u32::from_le_bytes(raw[8..12].try_into().unwrap());

    if nat_w == 0 || nat_h == 0 || nat_w > 8192 || nat_h > 8192 {
        return Err(format!("Invalid framebuffer dimensions: {nat_w}x{nat_h}"));
    }
    if !matches!(format, 1 | 2 | 5) {
        return Err(format!("Unsupported framebuffer pixel format: {format}"));
    }
    let pixel_bytes = (nat_w as usize)
        .checked_mul(nat_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("Framebuffer size overflow")?;
    if raw.len() < pixel_bytes + 12 {
        return Err("Truncated screencap frame".into());
    }
    let header_len = if raw.len() == pixel_bytes + 16 {
        16
    } else if raw.len() == pixel_bytes + 12 {
        12
    } else {
        raw.len() - pixel_bytes
    };
    let pixels = &raw[header_len..header_len + pixel_bytes];

    let max_side = nat_w.max(nat_h);
    let step = if max_dim > 0 && max_side > max_dim {
        max_side.div_ceil(max_dim).clamp(1, 4)
    } else {
        1
    };
    let disp_w = (nat_w / step).max(1);
    let disp_h = (nat_h / step).max(1);

    let rgba = if step == 1 && format == 1 {
        pixels.to_vec()
    } else {
        let mut out = vec![0u8; (disp_w as usize) * (disp_h as usize) * 4];
        let row_stride = (nat_w as usize) * 4;
        let step_usize = step as usize;
        for y in 0..(disp_h as usize) {
            let src_row = (y * step_usize) * row_stride;
            let dst_row = y * (disp_w as usize) * 4;
            for x in 0..(disp_w as usize) {
                let s = src_row + (x * step_usize) * 4;
                let d = dst_row + x * 4;
                match format {
                    1 => {
                        out[d] = pixels[s];
                        out[d + 1] = pixels[s + 1];
                        out[d + 2] = pixels[s + 2];
                        out[d + 3] = pixels[s + 3];
                    }
                    2 => {
                        out[d] = pixels[s];
                        out[d + 1] = pixels[s + 1];
                        out[d + 2] = pixels[s + 2];
                        out[d + 3] = 255;
                    }
                    5 => {
                        out[d] = pixels[s + 2];
                        out[d + 1] = pixels[s + 1];
                        out[d + 2] = pixels[s];
                        out[d + 3] = pixels[s + 3];
                    }
                    _ => unreachable!(),
                }
            }
        }
        out
    };

    Ok(RawFrame {
        nat_w,
        nat_h,
        disp_w,
        disp_h,
        rgba,
    })
}

// ── Native scrcpy v5.2 Binary Control Packet Encoders (<3 ms latency) ──

/// Encode a `scrcpy` `TYPE_INJECT_TOUCH_EVENT` (32 bytes, big-endian).
pub fn encode_scrcpy_touch(action: u8, x: i32, y: i32, w: u16, h: u16) -> [u8; 32] {
    let mut buf = [0u8; 32];
    buf[0] = SCRCPY_MSG_INJECT_TOUCH;
    buf[1] = action; // 0=DOWN, 1=UP, 2=MOVE
    buf[2..10].copy_from_slice(&SCRCPY_POINTER_ID_FINGER.to_be_bytes());
    buf[10..14].copy_from_slice(&x.to_be_bytes());
    buf[14..18].copy_from_slice(&y.to_be_bytes());
    buf[18..20].copy_from_slice(&w.to_be_bytes());
    buf[20..22].copy_from_slice(&h.to_be_bytes());
    let pressure: u16 = if action == 1 { 0 } else { 0xffff };
    buf[22..24].copy_from_slice(&pressure.to_be_bytes());
    // action_button=0, buttons=0 for finger touch
    buf
}

/// Encode a `scrcpy` `TYPE_INJECT_SCROLL_EVENT` (21 bytes, big-endian).
pub fn encode_scrcpy_scroll(
    x: i32,
    y: i32,
    w: u16,
    h: u16,
    hscroll: f32,
    vscroll: f32,
) -> [u8; 21] {
    let encode_i16_fp = |v: f32| -> i16 {
        let clamped = v.clamp(-1.0, 1.0);
        if clamped >= 1.0 {
            i16::MAX
        } else if clamped <= -1.0 {
            i16::MIN
        } else {
            (clamped * 32768.0) as i16
        }
    };
    let mut buf = [0u8; 21];
    buf[0] = SCRCPY_MSG_INJECT_SCROLL;
    buf[1..5].copy_from_slice(&x.to_be_bytes());
    buf[5..9].copy_from_slice(&y.to_be_bytes());
    buf[9..11].copy_from_slice(&w.to_be_bytes());
    buf[11..13].copy_from_slice(&h.to_be_bytes());
    buf[13..15].copy_from_slice(&encode_i16_fp(hscroll).to_be_bytes());
    buf[15..17].copy_from_slice(&encode_i16_fp(vscroll).to_be_bytes());
    // buttons = 0
    buf
}

/// Encode a `scrcpy` key press with Android `metaState` (DOWN + UP = 28 bytes, big-endian).
/// For example `metaState = 0x1000` (`META_CTRL_ON`) enables native `Ctrl+A`, `Ctrl+C`, `Ctrl+X`, `Ctrl+Z`.
pub fn encode_scrcpy_key_press_with_meta(keycode: i32, metastate: i32) -> [u8; 28] {
    let mut buf = [0u8; 28];
    // ACTION_DOWN (0): [type:1][action:1][keycode:4 BE][repeat:4 BE][metastate:4 BE]
    buf[0] = SCRCPY_MSG_INJECT_KEYCODE;
    buf[1] = 0;
    buf[2..6].copy_from_slice(&keycode.to_be_bytes());
    buf[10..14].copy_from_slice(&metastate.to_be_bytes());
    // ACTION_UP (1)
    buf[14] = SCRCPY_MSG_INJECT_KEYCODE;
    buf[15] = 1;
    buf[16..20].copy_from_slice(&keycode.to_be_bytes());
    buf[24..28].copy_from_slice(&metastate.to_be_bytes());
    buf
}

/// Encode a `scrcpy` key press (DOWN + UP = 28 bytes, big-endian).
pub fn encode_scrcpy_key_press(keycode: i32) -> [u8; 28] {
    encode_scrcpy_key_press_with_meta(keycode, 0)
}

/// Encode a `scrcpy` `TYPE_INJECT_TEXT` message (UTF-8 ASCII fast typing).
pub fn encode_scrcpy_text(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(5 + bytes.len());
    buf.push(SCRCPY_MSG_INJECT_TEXT);
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    buf
}

/// Encode a `scrcpy` `TYPE_SET_CLIPBOARD` message with `paste = true` (supports full Unicode / Vietnamese!).
pub fn encode_scrcpy_clipboard_paste(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(14 + bytes.len());
    buf.push(SCRCPY_MSG_SET_CLIPBOARD);
    buf.extend_from_slice(&0u64.to_be_bytes()); // sequence = 0 (no ack needed)
    buf.push(1u8); // paste = true
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    buf
}

/// Map Android key names or numeric keycodes into Android `KeyEvent.KEYCODE_*` integers.
pub fn android_keycode_id(key: &str) -> Option<i32> {
    if let Ok(n) = key.parse::<i32>() {
        return Some(n);
    }
    match key {
        "KEYCODE_HOME" => Some(3),
        "KEYCODE_BACK" => Some(4),
        "KEYCODE_DPAD_UP" => Some(19),
        "KEYCODE_DPAD_DOWN" => Some(20),
        "KEYCODE_DPAD_LEFT" => Some(21),
        "KEYCODE_DPAD_RIGHT" => Some(22),
        "KEYCODE_VOLUME_UP" => Some(24),
        "KEYCODE_VOLUME_DOWN" => Some(25),
        "KEYCODE_POWER" => Some(26),
        "KEYCODE_A" => Some(29),
        "KEYCODE_C" => Some(31),
        "KEYCODE_V" => Some(50),
        "KEYCODE_X" => Some(52),
        "KEYCODE_Z" => Some(54),
        "KEYCODE_TAB" => Some(61),
        "KEYCODE_SPACE" => Some(62),
        "KEYCODE_ENTER" => Some(66),
        "KEYCODE_DEL" => Some(67),
        "KEYCODE_PAGE_UP" => Some(92),
        "KEYCODE_PAGE_DOWN" => Some(93),
        "KEYCODE_FORWARD_DEL" => Some(112),
        "KEYCODE_MOVE_HOME" => Some(122),
        "KEYCODE_MOVE_END" => Some(123),
        "KEYCODE_VOLUME_MUTE" => Some(164),
        "KEYCODE_APP_SWITCH" => Some(187),
        "KEYCODE_CUT" => Some(277),
        "KEYCODE_COPY" => Some(278),
        "KEYCODE_PASTE" => Some(279),
        _ => None,
    }
}

fn try_send_scrcpy_bytes(id: &str, emu_port: u16, bytes: &[u8]) -> bool {
    let slot = scrcpy_ctrl_slot(id);
    let Ok(mut guard) = slot.lock() else {
        return false;
    };
    let Some(ctrl) = guard.as_mut() else {
        return false;
    };
    if ctrl.emu_port != emu_port {
        *guard = None;
        return false;
    }
    if ctrl.writer.write_all(bytes).is_ok() {
        true
    } else {
        *guard = None;
        false
    }
}

fn update_scrcpy_ctrl_dims(id: &str, w: u32, h: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let slot = scrcpy_ctrl_slot(id);
    if let Ok(mut guard) = slot.lock() {
        if let Some(ctrl) = guard.as_mut() {
            ctrl.video_w = w.min(u16::MAX as u32) as u16;
            ctrl.video_h = h.min(u16::MAX as u32) as u16;
        }
    };
}

fn scrcpy_ctrl_info(id: &str, emu_port: u16) -> Option<(u16, u16, bool)> {
    let slot = scrcpy_ctrl_slot(id);
    let guard = slot.lock().ok()?;
    let ctrl = guard.as_ref()?;
    if ctrl.emu_port == emu_port && ctrl.video_w > 0 && ctrl.video_h > 0 {
        Some((ctrl.video_w, ctrl.video_h, ctrl.control_only))
    } else {
        None
    }
}

fn scrcpy_video_size(id: &str, emu_port: u16) -> Option<(u16, u16)> {
    scrcpy_ctrl_info(id, emu_port).map(|(w, h, _)| (w, h))
}

// ── Persistent Fallback Input Engine (`monkey --port` over direct ADB TCP) ──

fn monkey_port_for(emu_port: u16) -> u16 {
    10800u16.saturating_add(emu_port.saturating_sub(5554))
}

impl MonkeySession {
    fn connect(emu_port: u16) -> Res<Self> {
        let mport = monkey_port_for(emu_port);
        if let Ok(ctrl) = Self::connect_ctrl(emu_port, mport) {
            let daemon = adb_connect_transport(emu_port, Duration::from_secs(2))?;
            let reader_clone = ctrl.try_clone().map_err(error)?;
            return Ok(Self {
                port: emu_port,
                _daemon_conn: daemon,
                ctrl_writer: ctrl,
                ctrl_reader: BufReader::new(reader_clone),
            });
        }

        let mut daemon = adb_connect_transport(emu_port, Duration::from_secs(3))?;
        adb_send_cmd(&mut daemon, &format!("shell:monkey --port {mport}"))?;
        let _ = daemon.set_read_timeout(Some(Duration::from_millis(200)));

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut last_err = String::from("Monkey did not start");
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(60));
            match Self::connect_ctrl(emu_port, mport) {
                Ok(ctrl) => {
                    let reader_clone = ctrl.try_clone().map_err(error)?;
                    return Ok(Self {
                        port: emu_port,
                        _daemon_conn: daemon,
                        ctrl_writer: ctrl,
                        ctrl_reader: BufReader::new(reader_clone),
                    });
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn connect_ctrl(emu_port: u16, mport: u16) -> Res<TcpStream> {
        let mut ctrl = adb_connect_transport(emu_port, Duration::from_secs(2))?;
        adb_send_cmd(&mut ctrl, &format!("tcp:{mport}"))?;
        let _ = ctrl.set_nodelay(true);
        let _ = ctrl.set_read_timeout(Some(Duration::from_millis(1200)));
        let _ = ctrl.set_write_timeout(Some(Duration::from_millis(1200)));
        Ok(ctrl)
    }

    fn send_line(&mut self, line: &str) -> Res<()> {
        self.ctrl_writer
            .write_all(format!("{line}\n").as_bytes())
            .map_err(error)?;
        let mut reply = String::new();
        let n = self.ctrl_reader.read_line(&mut reply).map_err(error)?;
        if n == 0 {
            return Err("Monkey connection closed".into());
        }
        if reply.trim_start().starts_with("ERROR") {
            return Err(reply.trim().to_string());
        }
        Ok(())
    }
}

/// Map standard Android keyevent codes used by the UI into Monkey key names.
pub fn monkey_key_name(key: &str) -> &str {
    match key {
        "3" => "KEYCODE_HOME",
        "4" => "KEYCODE_BACK",
        "24" => "KEYCODE_VOLUME_UP",
        "25" => "KEYCODE_VOLUME_DOWN",
        "26" => "KEYCODE_POWER",
        "66" => "KEYCODE_ENTER",
        "67" => "KEYCODE_DEL",
        "164" => "KEYCODE_VOLUME_MUTE",
        "187" => "KEYCODE_APP_SWITCH",
        other => other,
    }
}

fn try_send_scrcpy_input(id: &str, emu_port: u16, parts: &[&str]) -> bool {
    let Some((def_w, def_h, control_only)) = scrcpy_ctrl_info(id, emu_port) else {
        return false;
    };
    let (target_w, target_h) = if control_only {
        active_device_dims(id, emu_port).unwrap_or((def_w as u32, def_h as u32))
    } else {
        (def_w as u32, def_h as u32)
    };
    let tw16 = target_w.clamp(1, u16::MAX as u32) as u16;
    let th16 = target_h.clamp(1, u16::MAX as u32) as u16;

    let map_xy = |xs: &str, ys: &str, rest: &[&str]| -> Option<(i32, i32, u16, u16)> {
        let px = xs.parse::<i32>().ok()?;
        let py = ys.parse::<i32>().ok()?;
        let sw = rest
            .first()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let sh = rest.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let (sx, sy) = scale_to_physical(px, py, sw, sh, target_w, target_h);
        Some((sx, sy, tw16, th16))
    };

    match parts {
        ["down", x, y, rest @ ..] => map_xy(x, y, rest).is_some_and(|(px, py, w, h)| {
            try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_touch(0, px, py, w, h))
        }),
        ["move", x, y, rest @ ..] => map_xy(x, y, rest).is_some_and(|(px, py, w, h)| {
            try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_touch(2, px, py, w, h))
        }),
        ["up", x, y, rest @ ..] => map_xy(x, y, rest).is_some_and(|(px, py, w, h)| {
            try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_touch(1, px, py, w, h))
        }),
        ["tap", x, y, rest @ ..] => map_xy(x, y, rest).is_some_and(|(px, py, w, h)| {
            let mut both = [0u8; 64];
            both[0..32].copy_from_slice(&encode_scrcpy_touch(0, px, py, w, h));
            both[32..64].copy_from_slice(&encode_scrcpy_touch(1, px, py, w, h));
            try_send_scrcpy_bytes(id, emu_port, &both)
        }),
        ["scroll", x, y, w, h, hscroll, vscroll] => {
            if let (Ok(px), Ok(py), Ok(sw), Ok(sh), Ok(hs), Ok(vs)) = (
                x.parse::<i32>(),
                y.parse::<i32>(),
                w.parse::<u32>(),
                h.parse::<u32>(),
                hscroll.parse::<f32>(),
                vscroll.parse::<f32>(),
            ) {
                let (sx, sy) = scale_to_physical(px, py, sw, sh, target_w, target_h);
                try_send_scrcpy_bytes(
                    id,
                    emu_port,
                    &encode_scrcpy_scroll(sx, sy, tw16, th16, hs, vs),
                )
            } else {
                false
            }
        }
        ["keyevent", key] => android_keycode_id(key)
            .is_some_and(|kc| try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_key_press(kc))),
        ["keycombo", key, meta] => {
            if let (Some(kc), Ok(ms)) = (android_keycode_id(key), meta.parse::<i32>()) {
                try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_key_press_with_meta(kc, ms))
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Blocking fallbacks (`scrcpy` -> `monkey --port` -> direct ADB TCP -> `adb` CLI),
/// scaling all coordinates to exact physical Android pixels.
fn send_fast_input_fallbacks(
    sdk: Option<&Path>,
    id: &str,
    emu_port: u16,
    cmd: &str,
) -> Res<&'static str> {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    if parts.is_empty() {
        return Err("Empty input command".into());
    }

    // 2. scrcpy v5.2 binary control socket (<3 ms, zero overhead).
    if try_send_scrcpy_input(id, emu_port, &parts) {
        return Ok("scrcpy");
    }

    let phys = active_device_dims(id, emu_port);
    let scale_pair = |xs: &str, ys: &str, sw: u32, sh: u32| -> Option<(i32, i32)> {
        let px = xs.parse::<i32>().ok()?;
        let py = ys.parse::<i32>().ok()?;
        match phys {
            Some((pw, ph)) => Some(scale_to_physical(px, py, sw, sh, pw, ph)),
            None => Some((px.max(0), py.max(0))),
        }
    };
    let parse_src_dims = |rest: &[&str]| -> (u32, u32) {
        let sw = rest
            .first()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let sh = rest.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        (sw, sh)
    };

    // 3. Fallback: persistent monkey session (with exact physical coordinate scaling).
    let monkey_lines: Option<Vec<String>> = match parts.as_slice() {
        ["down", x, y, rest @ ..] => {
            let (sw, sh) = parse_src_dims(rest);
            scale_pair(x, y, sw, sh).map(|(px, py)| vec![format!("touch down {px} {py}")])
        }
        ["move", x, y, rest @ ..] => {
            let (sw, sh) = parse_src_dims(rest);
            scale_pair(x, y, sw, sh).map(|(px, py)| vec![format!("touch move {px} {py}")])
        }
        ["up", x, y, rest @ ..] => {
            let (sw, sh) = parse_src_dims(rest);
            scale_pair(x, y, sw, sh).map(|(px, py)| vec![format!("touch up {px} {py}")])
        }
        ["tap", x, y, rest @ ..] => {
            let (sw, sh) = parse_src_dims(rest);
            scale_pair(x, y, sw, sh).map(|(px, py)| vec![format!("tap {px} {py}")])
        }
        ["keyevent", key] => Some(vec![format!("press {}", monkey_key_name(key))]),
        ["swipe", x1, y1, x2, y2, ..] => {
            if let (Some((ax, ay)), Some((bx, by))) =
                (scale_pair(x1, y1, 0, 0), scale_pair(x2, y2, 0, 0))
            {
                let steps: i32 = 5;
                let mut seq = Vec::with_capacity((steps as usize) + 2);
                seq.push(format!("touch down {ax} {ay}"));
                for i in 1..=steps {
                    let cx = ax + (bx - ax) * i / steps;
                    let cy = ay + (by - ay) * i / steps;
                    seq.push(format!("touch move {cx} {cy}"));
                }
                seq.push(format!("touch up {bx} {by}"));
                Some(seq)
            } else {
                None
            }
        }
        _ => None,
    };

    if let Some(lines) = monkey_lines {
        let delay = if lines.len() > 2 { 12 } else { 0 };
        if try_send_monkey(id, emu_port, &lines, delay).is_ok() {
            return Ok("monkey");
        }
    }

    // 4. Fallback: direct ADB TCP `shell:input ...` (zero adb.exe spawn overhead, scaled to physical).
    let fallback_owned: String = match parts.as_slice() {
        ["down" | "move" | "scroll", ..] => return Ok("adb"),
        ["keycombo", key, _meta] => match *key {
            "KEYCODE_C" | "31" => "keyevent KEYCODE_COPY".into(),
            "KEYCODE_X" | "52" => "keyevent KEYCODE_CUT".into(),
            "KEYCODE_V" | "50" => "keyevent KEYCODE_PASTE".into(),
            "KEYCODE_A" | "29" => "keycombination 113 29".into(),
            "KEYCODE_Z" | "54" => "keycombination 113 54".into(),
            _ => return Ok("adb"),
        },
        ["up", x, y, w, h, ax, ay] => {
            let sw = w.parse::<u32>().unwrap_or(0);
            let sh = h.parse::<u32>().unwrap_or(0);
            let (Some((px, py)), Some((sx, sy))) =
                (scale_pair(x, y, sw, sh), scale_pair(ax, ay, sw, sh))
            else {
                return Ok("adb");
            };
            let dx = (px - sx) as f64;
            let dy = (py - sy) as f64;
            if (dx * dx + dy * dy).sqrt() < 15.0 {
                format!("tap {px} {py}")
            } else {
                format!("swipe {sx} {sy} {px} {py} 220")
            }
        }
        ["up", x, y, ax, ay] => {
            let (Some((px, py)), Some((sx, sy))) =
                (scale_pair(x, y, 0, 0), scale_pair(ax, ay, 0, 0))
            else {
                return Ok("adb");
            };
            let dx = (px - sx) as f64;
            let dy = (py - sy) as f64;
            if (dx * dx + dy * dy).sqrt() < 15.0 {
                format!("tap {px} {py}")
            } else {
                format!("swipe {sx} {sy} {px} {py} 220")
            }
        }
        ["up", x, y, rest @ ..] => {
            let (sw, sh) = parse_src_dims(rest);
            let Some((px, py)) = scale_pair(x, y, sw, sh) else {
                return Ok("adb");
            };
            format!("tap {px} {py}")
        }
        ["tap", x, y, rest @ ..] => {
            let (sw, sh) = parse_src_dims(rest);
            let Some((px, py)) = scale_pair(x, y, sw, sh) else {
                return Ok("adb");
            };
            format!("tap {px} {py}")
        }
        _ => cmd.to_string(),
    };
    if let Ok(mut s) = adb_connect_transport(emu_port, Duration::from_secs(5)) {
        if adb_send_cmd(&mut s, &format!("shell:input {fallback_owned}")).is_ok() {
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
            return Ok("adb");
        }
    }

    // 5. Final fallback via `adb` binary (handles mocked SDK tests).
    if let Some(sdk_path) = sdk {
        crate::emulator::command(
            sdk_path,
            emu_port,
            &["shell", &format!("input {fallback_owned}")],
        )?;
        return Ok("adb");
    }
    Err("No live input channel available for device".into())
}

/// Async ultra-low-latency input dispatcher used by the loopback `POST /input/{id}` endpoint.
/// Zero SQLite queries, zero Tauri IPC: prioritizes native QEMU gRPC `sendTouch`/`sendKey` (<1 ms).
pub async fn send_fast_input_async(
    state: &Arc<AppState>,
    id: &str,
    emu_port: u16,
    cmd: &str,
) -> Res<&'static str> {
    let first = cmd.split_whitespace().next().unwrap_or("");
    if first.is_empty() {
        return Err("Empty input command".into());
    }

    // For mouse-wheel scroll, prefer scrcpy's native smooth wheel injection when connected,
    // otherwise fall back to gRPC swipe gesture instantly.
    if first == "scroll" {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if try_send_scrcpy_input(id, emu_port, &parts) {
            return Ok("scrcpy");
        }
        if try_send_grpc_input(id, emu_port, cmd).await {
            return Ok("grpc");
        }
        return Ok("none");
    }

    // 1. Primary path: Native QEMU HTTP/2 gRPC EmulatorController.sendTouch / sendKey (<1 ms).
    if try_send_grpc_input(id, emu_port, cmd).await {
        return Ok("grpc");
    }

    // 2..5. Blocking fallbacks (scrcpy -> monkey -> ADB TCP -> adb CLI).
    let sdk = state.sdk().ok();
    let id_owned = id.to_string();
    let cmd_owned = cmd.to_string();
    tokio::task::spawn_blocking(move || {
        send_fast_input_fallbacks(sdk.as_deref(), &id_owned, emu_port, &cmd_owned)
    })
    .await
    .map_err(error)?
}

/// Send a touch, scroll, swipe, or key command via native QEMU gRPC (<1 ms) or `scrcpy`,
/// falling back to `monkey --port`, direct ADB TCP `shell:input`, and finally `adb`.
pub fn send_fast_input(sdk: &Path, id: &str, emu_port: u16, cmd: &str) -> Res<()> {
    let first = cmd.split_whitespace().next().unwrap_or("");
    if first.is_empty() {
        return Err("Empty input command".into());
    }

    // 1. Primary path: Native QEMU HTTP/2 gRPC EmulatorController.sendTouch / sendKey (<1 ms).
    if first != "scroll" {
        if let Some(route) = get_grpc_input_route(id, emu_port) {
            let handled = route
                .rt_handle
                .block_on(try_send_grpc_input(id, emu_port, cmd));
            if handled {
                return Ok(());
            }
        }
    }

    let _ = send_fast_input_fallbacks(Some(sdk), id, emu_port, cmd)?;
    Ok(())
}

/// Convert printable ASCII text (uppercase, lowercase, `@`, symbols, spaces, quotes, backslashes)
/// into exact Android Monkey commands without shell-escaping or quote-splitting bugs.
pub fn encode_monkey_text_lines(raw: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut chunk = String::new();
    let flush = |chunk: &mut String, lines: &mut Vec<String>| {
        if !chunk.is_empty() {
            lines.push(format!("type {chunk}"));
            chunk.clear();
        }
    };
    for ch in raw.chars() {
        match ch {
            ' ' => {
                flush(&mut chunk, &mut lines);
                lines.push("press KEYCODE_SPACE".into());
            }
            '"' => {
                flush(&mut chunk, &mut lines);
                lines.push("key down KEYCODE_SHIFT_LEFT".into());
                lines.push("press KEYCODE_APOSTROPHE".into());
                lines.push("key up KEYCODE_SHIFT_LEFT".into());
            }
            '\\' => {
                flush(&mut chunk, &mut lines);
                lines.push("press KEYCODE_BACKSLASH".into());
            }
            c if c.is_ascii() && !c.is_ascii_control() => chunk.push(c),
            _ => {}
        }
    }
    flush(&mut chunk, &mut lines);
    lines
}

fn validate_text_input(raw: &str) -> Res<()> {
    if raw.is_empty() || raw.len() > 2048 {
        return Err("Text must be between 1 and 2048 characters".into());
    }
    if raw
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err("Control characters are not allowed in input_text".into());
    }
    Ok(())
}

fn send_fast_text_scrcpy(id: &str, emu_port: u16, raw: &str) -> bool {
    if scrcpy_video_size(id, emu_port).is_none() {
        return false;
    }
    let is_short_ascii = raw.len() <= 300 && raw.bytes().all(|b| (0x20..=0x7e).contains(&b));
    let pkt = if is_short_ascii {
        encode_scrcpy_text(raw)
    } else {
        encode_scrcpy_clipboard_paste(raw)
    };
    try_send_scrcpy_bytes(id, emu_port, &pkt)
}

fn send_fast_text_fallbacks(
    sdk: Option<&Path>,
    id: &str,
    emu_port: u16,
    raw: &str,
) -> Res<&'static str> {
    let encoded = crate::mcp::format_adb_input_text(raw)?;
    // Guest-side `input text` uses Android's own KeyCharacterMap, so symbols stay correct
    // on non-US layouts (e.g. en-GB `@`/`#`/`£`); QEMU gRPC text injection uses a US keymap.
    if let Ok(mut s) = adb_connect_transport(emu_port, Duration::from_secs(5)) {
        if adb_send_cmd(&mut s, &format!("shell:input text {encoded}")).is_ok() {
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
            return Ok("adb");
        }
    }
    let monkey_lines = encode_monkey_text_lines(raw);
    if !monkey_lines.is_empty() && try_send_monkey(id, emu_port, &monkey_lines, 0).is_ok() {
        return Ok("monkey");
    }
    if let Some(sdk_path) = sdk {
        crate::emulator::command(
            sdk_path,
            emu_port,
            &["shell", &format!("input text {encoded}")],
        )?;
        return Ok("adb");
    }
    Err("No live text input channel available".into())
}

pub async fn send_fast_text_async(
    state: &Arc<AppState>,
    id: &str,
    emu_port: u16,
    raw: &str,
) -> Res<&'static str> {
    validate_text_input(raw)?;
    if send_fast_text_scrcpy(id, emu_port, raw) {
        return Ok("scrcpy");
    }
    // QEMU gRPC `sendKey(text)` translates characters through the US keymap, producing wrong
    // symbols on non-US Android keyboard layouts. Fall back to guest-side ADB `input text`.
    let sdk = state.sdk().ok();
    let id_owned = id.to_string();
    let raw_owned = raw.to_string();
    tokio::task::spawn_blocking(move || {
        send_fast_text_fallbacks(sdk.as_deref(), &id_owned, emu_port, &raw_owned)
    })
    .await
    .map_err(error)?
}

/// Type text (uppercase, `@`, all symbols, and even Unicode/Vietnamese via clipboard paste!)
/// in <3 ms via `scrcpy`, falling back to direct ADB `input text` → `monkey` → `adb`.
pub fn send_fast_text(sdk: &Path, id: &str, emu_port: u16, raw: &str) -> Res<()> {
    validate_text_input(raw)?;
    if send_fast_text_scrcpy(id, emu_port, raw) {
        return Ok(());
    }
    let _ = send_fast_text_fallbacks(Some(sdk), id, emu_port, raw)?;
    Ok(())
}

fn try_send_monkey(id: &str, emu_port: u16, lines: &[String], step_delay_ms: u64) -> Res<()> {
    let slot = monkey_slot(id);
    let mut guard = slot.lock().map_err(error)?;

    if guard.as_ref().is_some_and(|s| s.port != emu_port) {
        *guard = None;
    }

    for attempt in 0..2 {
        if guard.is_none() {
            *guard = Some(MonkeySession::connect(emu_port)?);
        }
        let session = guard.as_mut().unwrap();
        let mut ok = true;
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 && step_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(step_delay_ms));
            }
            if session.send_line(line).is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            return Ok(());
        }
        *guard = None;
        if attempt == 1 {
            return Err("Monkey input failed".into());
        }
    }
    Err("Monkey input failed".into())
}

// ── Shared DeviceStreamHub (1 Upstream Engine -> N Viewers: Display Tab + Popup + Grid) ──

async fn get_or_start_hub(
    state: Arc<AppState>,
    id: &str,
    emu_port: u16,
    codec_pref: &str,
    max_dim: u32,
) -> Option<(Arc<DeviceStreamHub>, HubSubGuard)> {
    let tier = if max_dim >= 1800 {
        2
    } else if max_dim <= 720 {
        0
    } else {
        1
    };
    let key = HubKey {
        id: id.to_string(),
        tier,
    };

    // Fast path: reuse live hub for this device (Display Tab + Popup share 1 upstream stream!).
    {
        if let Ok(guard) = hubs_map().lock() {
            if let Some(hub) = guard.get(&key) {
                if !hub.stopped.load(Ordering::SeqCst) && hub.emu_port == emu_port {
                    hub.subscribers.fetch_add(1, Ordering::SeqCst);
                    return Some((hub.clone(), HubSubGuard { hub: hub.clone() }));
                }
            }
        }
    }

    let init_lock = STREAM_HUB_INIT.get_or_init(|| tokio::sync::Mutex::new(()));
    let _init_guard = init_lock.lock().await;

    // Re-check under init lock so simultaneous Display Tab + Popup opens start only 1 engine.
    {
        if let Ok(guard) = hubs_map().lock() {
            if let Some(hub) = guard.get(&key) {
                if !hub.stopped.load(Ordering::SeqCst) && hub.emu_port == emu_port {
                    hub.subscribers.fetch_add(1, Ordering::SeqCst);
                    return Some((hub.clone(), HubSubGuard { hub: hub.clone() }));
                }
            }
        }
    }

    let target_dim = match key.tier {
        0 => max_dim.clamp(480, 720),
        2 => max_dim.clamp(1800, 2400),
        _ => max_dim.clamp(720, 1200),
    };

    // Engine 1 (Primary): Native Android Emulator Host GPU gRPC `streamScreenshot` (true 60 FPS,
    // zero guest CPU encoding, zero H.264 stutter, zero 16-frame queue buildup).
    if codec_pref != "raw" && !is_grpc_black_screen(id) {
        let ep_opt = tokio::task::spawn_blocking(move || discover_emulator_grpc(emu_port))
            .await
            .ok()
            .flatten();
        if let Some(ep) = ep_opt {
            if let Ok((recv_stream, conn_task, keep_req)) =
                connect_emulator_grpc_stream(&ep, target_dim).await
            {
                let (tx, _) = watch::channel::<Option<Arc<PooledPacket>>>(None);
                let hub = Arc::new(DeviceStreamHub {
                    key: key.clone(),
                    emu_port,
                    channel: HubChannel::Latest(tx.clone()),
                    subscribers: AtomicUsize::new(1),
                    stopped: AtomicBool::new(false),
                    cancel: Notify::new(),
                });

                if let Ok(mut guard) = hubs_map().lock() {
                    if let Some(old) = guard.insert(key.clone(), hub.clone()) {
                        old.shutdown();
                    }
                }

                // Read physical AVD LCD dimensions from config.ini in <0.1 ms so the VERY FIRST
                // frame and VERY FIRST touch event use exact physical coordinates (zero ADB wait!).
                let dev_dir = state.device_store.devices_dir.clone();
                let id_lcd = id.to_string();
                let initial_lcd =
                    tokio::task::spawn_blocking(move || read_avd_lcd_size(&dev_dir, &id_lcd))
                        .await
                        .ok()
                        .flatten();
                let (init_w, init_h) = initial_lcd.unwrap_or((0, 0));
                set_grpc_input_route(
                    id,
                    GrpcInputRoute {
                        emu_port,
                        grpc_port: ep.port,
                        token: ep.token.clone(),
                        send_req: keep_req.clone(),
                        rt_handle: tokio::runtime::Handle::current(),
                        phys_w: init_w,
                        phys_h: init_h,
                        consecutive_errs: Arc::new(AtomicU32::new(0)),
                    },
                );

                // Start zero-CPU control-only scrcpy-server in background for native mouse-wheel
                // scroll & Unicode/Vietnamese clipboard paste (touches/keys already go over gRPC <1 ms).
                let id_ctrl = id.to_string();
                let hub_ctrl = hub.clone();
                let fallback_lcd = initial_lcd;
                tokio::spawn(async move {
                    let jar = ensure_scrcpy_jar_bytes().await.ok();
                    if hub_ctrl.stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    let _ = tokio::task::spawn_blocking(move || {
                        let (nw, nh) = query_native_display_size(emu_port)
                            .or(fallback_lcd)
                            .unwrap_or((1080, 2400));
                        let _ = start_scrcpy_control_only(
                            &id_ctrl,
                            emu_port,
                            nw.min(u16::MAX as u32) as u16,
                            nh.min(u16::MAX as u32) as u16,
                            jar,
                        );
                    })
                    .await;
                });

                let hub_bg = hub.clone();
                let st_bg = state.clone();
                let id_bg = id.to_string();
                tokio::spawn(async move {
                    run_grpc_hub_pump(
                        st_bg,
                        id_bg,
                        emu_port,
                        initial_lcd,
                        hub_bg,
                        tx,
                        recv_stream,
                        conn_task,
                        keep_req,
                    )
                    .await;
                });

                return Some((hub.clone(), HubSubGuard { hub }));
            }
        }
    }

    // Engine 2 (Fallback): Single shared tuned `scrcpy-server v5.2` H.264 stream (Baseline profile,
    // 1s IDR interval, zero duplicate encoders across Display Tab + Popup).
    if codec_pref == "h264" || codec_pref == "auto" {
        let jar_bytes = ensure_scrcpy_jar_bytes().await.ok();
        let id_c = id.to_string();
        let session_res = tokio::task::spawn_blocking(move || {
            ScrcpySession::start(&id_c, emu_port, target_dim, jar_bytes)
        })
        .await;

        if let Ok(Ok(session)) = session_res {
            let dev_dir = state.device_store.devices_dir.clone();
            let id_lcd = id.to_string();
            if let Ok(Some((pw, ph))) =
                tokio::task::spawn_blocking(move || read_avd_lcd_size(&dev_dir, &id_lcd)).await
            {
                let is_land = session.video_w > session.video_h;
                let base_land = pw > ph;
                let (nw, nh) = if is_land == base_land {
                    (pw, ph)
                } else {
                    (ph, pw)
                };
                set_active_device_dims(id, emu_port, nw, nh);
            }
            let (tx, _) = broadcast::channel::<Arc<Vec<u8>>>(16);
            let gop = Arc::new(Mutex::new(H264GopCache::default()));
            let hub = Arc::new(DeviceStreamHub {
                key: key.clone(),
                emu_port,
                channel: HubChannel::H264 {
                    tx: tx.clone(),
                    gop: gop.clone(),
                },
                subscribers: AtomicUsize::new(1),
                stopped: AtomicBool::new(false),
                cancel: Notify::new(),
            });

            if let Ok(mut guard) = hubs_map().lock() {
                if let Some(old) = guard.insert(key.clone(), hub.clone()) {
                    old.shutdown();
                }
            }

            let hub_bg = hub.clone();
            let st_bg = state.clone();
            let id_bg = id.to_string();
            tokio::task::spawn_blocking(move || {
                run_scrcpy_h264_hub_pump(st_bg, id_bg, hub_bg, tx, gop, session);
            });

            return Some((hub.clone(), HubSubGuard { hub }));
        }
    }

    // Engine 3 (Final Fallback): Single shared direct-ADB raw RGBA framebuffer pump (`SLTH`).
    let (tx, _) = watch::channel::<Option<Arc<PooledPacket>>>(None);
    let hub = Arc::new(DeviceStreamHub {
        key: key.clone(),
        emu_port,
        channel: HubChannel::Latest(tx.clone()),
        subscribers: AtomicUsize::new(1),
        stopped: AtomicBool::new(false),
        cancel: Notify::new(),
    });
    if let Ok(mut guard) = hubs_map().lock() {
        if let Some(old) = guard.insert(key.clone(), hub.clone()) {
            old.shutdown();
        }
    }
    let hub_bg = hub.clone();
    let st_bg = state.clone();
    let id_bg = id.to_string();
    tokio::spawn(async move {
        run_raw_fallback_hub_pump(st_bg, id_bg, emu_port, target_dim, hub_bg, tx).await;
    });

    Some((hub.clone(), HubSubGuard { hub }))
}

#[allow(clippy::too_many_arguments)]
async fn run_grpc_hub_pump(
    state: Arc<AppState>,
    id: String,
    emu_port: u16,
    initial_lcd: Option<(u32, u32)>,
    hub: Arc<DeviceStreamHub>,
    tx: watch::Sender<Option<Arc<PooledPacket>>>,
    mut recv_stream: h2::RecvStream,
    conn_task: tokio::task::JoinHandle<()>,
    _keep_req: h2::client::SendRequest<Bytes>,
) {
    // Seed base physical dimensions immediately from AVD `config.ini` (<0.1 ms), then refine
    // via ADB `wm size` in background if the user applied a custom runtime `wm size` override.
    let base_native: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(initial_lcd));
    let base_native_bg = base_native.clone();
    tokio::spawn(async move {
        if let Ok(Some(sz)) =
            tokio::task::spawn_blocking(move || query_native_display_size(emu_port)).await
        {
            if let Ok(mut guard) = base_native_bg.lock() {
                *guard = Some(sz);
            }
        }
    });

    // Reusable 2 MiB accumulation buffer + 2-slot pooled packet allocator: keeps pre-faulted
    // memory warm across 60 FPS frames while staying lean in RAM.
    let mut acc = BytesMut::with_capacity(2 * 1024 * 1024);
    let pool = PacketPool::new();
    let mut last_dims = (0u32, 0u32);
    let mut last_seq = 0u32;
    let mut last_state_check = Instant::now();
    let mut unreleased_cap = 0usize;
    let pump_started = Instant::now();
    let mut non_black_seen = false;
    let mut black_streak = 0u32;
    let idle_sleep = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(idle_sleep);

    while !hub.stopped.load(Ordering::SeqCst) && !state.emulator_store.is_shutting_down() {
        // Check SQLite device status at most once per second (instead of ~2,400 times/sec per 64KB
        // HTTP/2 chunk!) because `close_device_session` already notifies `hub.cancel` immediately.
        if last_state_check.elapsed() >= Duration::from_secs(1) {
            last_state_check = Instant::now();
            let store = state.device_store.clone();
            let id_chk = id.clone();
            let still_running = tokio::task::spawn_blocking(move || {
                store
                    .get(&id_chk)
                    .is_some_and(|cur| cur.status == "running" && cur.port == emu_port)
            })
            .await
            .unwrap_or(false);
            if !still_running {
                break;
            }
        }

        let next_chunk = tokio::select! {
            biased;
            _ = hub.cancel.notified() => break,
            chunk = recv_stream.data() => Ok(chunk),
            _ = &mut idle_sleep => Err(()),
        };

        match next_chunk {
            Ok(Some(Ok(chunk))) => {
                unreleased_cap += chunk.len();
                if unreleased_cap >= 512 * 1024 {
                    let _ = recv_stream.flow_control().release_capacity(unreleased_cap);
                    unreleased_cap = 0;
                }
                acc.put_slice(&chunk);

                // Scan complete gRPC frames in-place without splitting or allocating; only parse
                // and encode the single newest complete message in this burst.
                let mut cursor = 0usize;
                let mut latest_range: Option<(usize, usize)> = None;
                let mut protocol_err = false;
                while acc.len().saturating_sub(cursor) >= 5 {
                    let compressed = acc[cursor];
                    let msg_len = u32::from_be_bytes([
                        acc[cursor + 1],
                        acc[cursor + 2],
                        acc[cursor + 3],
                        acc[cursor + 4],
                    ]) as usize;
                    if msg_len > 64 * 1024 * 1024 {
                        protocol_err = true;
                        break;
                    }
                    let total = 5 + msg_len;
                    if acc.len().saturating_sub(cursor) < total {
                        break;
                    }
                    if compressed == 0 {
                        latest_range = Some((cursor + 5, cursor + total));
                    }
                    cursor += total;
                }
                if protocol_err {
                    hub.shutdown();
                    break;
                }

                if let Some((start, end)) = latest_range {
                    idle_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + Duration::from_secs(2));
                    if unreleased_cap > 0 {
                        let _ = recv_stream.flow_control().release_capacity(unreleased_cap);
                        unreleased_cap = 0;
                    }
                    if let Some(img) = parse_grpc_image_ref(&acc[start..end]) {
                        if !non_black_seen {
                            if is_frame_all_black(&img) {
                                black_streak = black_streak.saturating_add(1);
                                // If Host GPU gRPC yields only black frames for >3.5s, switch this
                                // session to scrcpy H.264 / SLTH instead of trapping the user on black.
                                if black_streak >= 15
                                    && pump_started.elapsed() >= Duration::from_millis(3500)
                                {
                                    mark_grpc_black_screen(&id);
                                    break;
                                }
                            } else {
                                non_black_seen = true;
                                black_streak = 0;
                            }
                        }
                        // Skip duplicate static frames when the emulator reports a nonzero sequence ID.
                        if img.seq == 0 || img.seq != last_seq {
                            last_seq = img.seq;
                            let native_opt = base_native.lock().ok().and_then(|g| *g);
                            let (nat_w, nat_h) = match native_opt {
                                Some((bw, bh)) => {
                                    let is_land = img.width > img.height
                                        || img.rotation == 1
                                        || img.rotation == 3;
                                    let base_land = bw > bh;
                                    if is_land == base_land {
                                        (bw, bh)
                                    } else {
                                        (bh, bw)
                                    }
                                }
                                None => (img.width, img.height),
                            };
                            if last_dims != (nat_w, nat_h) {
                                last_dims = (nat_w, nat_h);
                                update_grpc_input_dims(&id, emu_port, nat_w, nat_h);
                                update_scrcpy_ctrl_dims(&id, nat_w, nat_h);
                            }
                            let pkt = encode_grpc_image_ref_packet(nat_w, nat_h, &img, &pool);
                            let _ = tx.send(Some(Arc::new(pkt)));
                        }
                    }
                }

                if cursor > 0 {
                    acc.advance(cursor);
                }
            }
            Ok(Some(Err(_))) | Ok(None) => break,
            Err(()) => {
                // If gRPC delivered only black frames and then went idle for >3.5s, fall back to H.264/SLTH.
                if !non_black_seen
                    && black_streak > 0
                    && pump_started.elapsed() >= Duration::from_millis(3500)
                {
                    mark_grpc_black_screen(&id);
                    break;
                }
                // Static screen timeout (2s without new frame): keep stream alive & check state.
                idle_sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + Duration::from_secs(2));
                if unreleased_cap > 0 {
                    let _ = recv_stream.flow_control().release_capacity(unreleased_cap);
                    unreleased_cap = 0;
                }
                continue;
            }
        }
    }

    hub.shutdown();
    remove_grpc_input_route(&id, Some(emu_port));
    conn_task.abort();
    remove_hub_if_same(&hub);
}

fn run_scrcpy_h264_hub_pump(
    state: Arc<AppState>,
    id: String,
    hub: Arc<DeviceStreamHub>,
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    gop: Arc<Mutex<H264GopCache>>,
    mut sess: ScrcpySession,
) {
    let base_lcd = read_avd_lcd_size(&state.device_store.devices_dir, &id);
    let mut frame_hdr = [0u8; 12];
    let mut last_state_check = Instant::now();
    while !hub.stopped.load(Ordering::SeqCst) && !state.emulator_store.is_shutting_down() {
        if last_state_check.elapsed() >= Duration::from_secs(1) {
            last_state_check = Instant::now();
            if let Some(cur) = state.device_store.get(&id) {
                if cur.status != "running" || cur.port != hub.emu_port {
                    break;
                }
            } else {
                break;
            }
        }
        match sess.video_stream.read_exact(&mut frame_hdr) {
            Ok(()) => {
                let pts_and_flags = u64::from_be_bytes(frame_hdr[0..8].try_into().unwrap());
                // scrcpy v5.2 dynamic session resize / orientation change packet:
                // bit 63 set => [flags:4 BE][new_w:4 BE][new_h:4 BE], no payload.
                if (pts_and_flags & SCRCPY_PACKET_FLAG_SESSION) != 0 {
                    let new_w = u32::from_be_bytes(frame_hdr[4..8].try_into().unwrap());
                    let new_h = u32::from_be_bytes(frame_hdr[8..12].try_into().unwrap());
                    if new_w > 0 && new_h > 0 {
                        sess.video_w = new_w;
                        sess.video_h = new_h;
                        update_scrcpy_ctrl_dims(&id, new_w, new_h);
                        if let Some((pw, ph)) = base_lcd {
                            let is_land = new_w > new_h;
                            let base_land = pw > ph;
                            let (nw, nh) = if is_land == base_land {
                                (pw, ph)
                            } else {
                                (ph, pw)
                            };
                            set_active_device_dims(&id, hub.emu_port, nw, nh);
                        }
                    }
                    continue;
                }
                let pkt_size = u32::from_be_bytes(frame_hdr[8..12].try_into().unwrap()) as usize;
                if pkt_size == 0 || pkt_size > 16 * 1024 * 1024 {
                    break;
                }
                let mut payload = vec![0u8; pkt_size];
                if sess.video_stream.read_exact(&mut payload).is_err() {
                    break;
                }
                let pkt = Arc::new(encode_h264_packet(
                    sess.video_w,
                    sess.video_h,
                    pts_and_flags,
                    &payload,
                ));
                let is_cfg = (pts_and_flags & SCRCPY_PACKET_FLAG_CONFIG) != 0;
                let is_key = (pts_and_flags & SCRCPY_PACKET_FLAG_KEY_FRAME) != 0;
                if let Ok(mut g) = gop.lock() {
                    if is_cfg {
                        g.config = Some(pkt.clone());
                        g.frames.clear();
                    } else if is_key {
                        g.frames.clear();
                        g.frames.push(pkt.clone());
                    } else if !g.frames.is_empty() && g.frames.len() < 90 {
                        g.frames.push(pkt.clone());
                    }
                }
                let _ = tx.send(pkt);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    hub.shutdown();
    remove_hub_if_same(&hub);
}

async fn run_raw_fallback_hub_pump(
    state: Arc<AppState>,
    id: String,
    emu_port: u16,
    max_dim: u32,
    hub: Arc<DeviceStreamHub>,
    tx: watch::Sender<Option<Arc<PooledPacket>>>,
) {
    let mut consecutive_errors = 0u32;
    let mut last_dims = (0u32, 0u32);
    let mut last_state_check = Instant::now() - Duration::from_secs(2);
    while !hub.stopped.load(Ordering::SeqCst) && !state.emulator_store.is_shutting_down() {
        let t0 = Instant::now();
        if last_state_check.elapsed() >= Duration::from_secs(1) {
            last_state_check = Instant::now();
            let store = state.device_store.clone();
            let id_chk = id.clone();
            let still_running = tokio::task::spawn_blocking(move || {
                store
                    .get(&id_chk)
                    .is_some_and(|cur| cur.status == "running" && cur.port == emu_port)
            })
            .await
            .unwrap_or(false);
            if !still_running {
                break;
            }
        }
        let captured =
            tokio::task::spawn_blocking(move || capture_raw_frame(emu_port, max_dim)).await;
        match captured {
            Ok(Ok(frame)) => {
                consecutive_errors = 0;
                if last_dims != (frame.nat_w, frame.nat_h) {
                    last_dims = (frame.nat_w, frame.nat_h);
                    set_active_device_dims(&id, emu_port, frame.nat_w, frame.nat_h);
                }
                let pkt = Arc::new(PooledPacket::unpooled(encode_frame_packet(&frame)));
                let _ = tx.send(Some(pkt));
            }
            _ => {
                consecutive_errors += 1;
                if consecutive_errors >= 12 {
                    break;
                }
                tokio::select! {
                    _ = hub.cancel.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(120)) => continue,
                }
            }
        }
        let elapsed = t0.elapsed();
        if elapsed < Duration::from_millis(16) {
            tokio::select! {
                _ = hub.cancel.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(16) - elapsed) => {}
            }
        }
    }
    hub.shutdown();
    remove_hub_if_same(&hub);
}

// ── Lightweight Loopback Binary Stream & Ultra-Low-Latency Input Server (127.0.0.1:0) ──

fn random_token() -> String {
    let bytes: [u8; 16] = rand::thread_rng().gen();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Ensure the local loopback streaming server is running and return `(base_url, token)`.
pub fn ensure_stream_server(state: Arc<AppState>) -> Res<(String, String)> {
    let lock = STREAM_SERVER.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().map_err(error)?;
    if let Some(info) = guard.as_ref() {
        if let Ok(mut s) = info.state.lock() {
            *s = state;
        }
        return Ok((
            format!("http://127.0.0.1:{}", info.port),
            info.token.clone(),
        ));
    }

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(error)?;
    std_listener.set_nonblocking(true).map_err(error)?;
    let port = std_listener.local_addr().map_err(error)?.port();
    let token = random_token();
    let token_bg = token.clone();
    let shared_state = Arc::new(Mutex::new(state));
    let state_bg = shared_state.clone();

    std::thread::spawn(move || {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(4);
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            let Ok(listener) = TcpListener::from_std(std_listener) else {
                return;
            };
            loop {
                let current_state = state_bg
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|e| e.into_inner().clone());
                if current_state.emulator_store.is_shutting_down() {
                    break;
                }
                match listener.accept().await {
                    Ok((socket, _)) => {
                        let _ = socket.set_nodelay(true);
                        let st = state_bg
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_else(|e| e.into_inner().clone());
                        let tok = token_bg.clone();
                        tokio::spawn(async move {
                            let _ = handle_http_stream(socket, st, tok).await;
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        });
    });

    *guard = Some(DisplayServerInfo {
        port,
        token: token.clone(),
        state: shared_state,
    });
    Ok((format!("http://127.0.0.1:{port}"), token))
}

fn parse_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

async fn write_chunk(socket: &mut TokioTcpStream, data: &[u8]) -> std::io::Result<()> {
    let header = format!("{:x}\r\n", data.len());
    let h_bytes = header.as_bytes();
    let tail = b"\r\n";
    let total = h_bytes.len() + data.len() + tail.len();
    let mut written = 0usize;
    while written < total {
        let h_off = written.min(h_bytes.len());
        let d_off = written.saturating_sub(h_bytes.len()).min(data.len());
        let t_off = written
            .saturating_sub(h_bytes.len() + data.len())
            .min(tail.len());
        let slices = [
            IoSlice::new(&h_bytes[h_off..]),
            IoSlice::new(&data[d_off..]),
            IoSlice::new(&tail[t_off..]),
        ];
        let n = socket.write_vectored(&slices).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write stream chunk",
            ));
        }
        written += n;
    }
    Ok(())
}

struct ParsedHttpReq {
    method: String,
    target: String,
    body: Vec<u8>,
    keep_alive: bool,
}

async fn read_http_request(
    socket: &mut TokioTcpStream,
    buf: &mut BytesMut,
    idle_timeout: Duration,
) -> Option<ParsedHttpReq> {
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 32 * 1024 {
            return None;
        }
        let n = tokio::time::timeout(idle_timeout, socket.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.put_slice(&tmp[..n]);
    };

    let header_bytes = buf.split_to(header_end);
    let header_str = String::from_utf8_lossy(&header_bytes);
    let mut lines = header_str.lines();
    let first_line = lines.next().unwrap_or("");
    let mut first_parts = first_line.split_whitespace();
    let method = first_parts.next()?.to_string();
    let target = first_parts.next()?.to_string();

    let mut content_len = 0usize;
    let mut keep_alive = true;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if kl == "content-length" {
                content_len = val.parse::<usize>().unwrap_or(0);
            } else if kl == "connection" && val.eq_ignore_ascii_case("close") {
                keep_alive = false;
            }
        }
    }
    if content_len > 16 * 1024 {
        return None;
    }

    while buf.len() < content_len {
        let n = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.put_slice(&tmp[..n]);
    }
    let body = buf.split_to(content_len).to_vec();
    Some(ParsedHttpReq {
        method,
        target,
        body,
        keep_alive,
    })
}

async fn write_simple_resp(
    socket: &mut TokioTcpStream,
    status: &str,
    body: &str,
    engine: Option<&str>,
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let extra = match engine {
        Some(eng) => {
            format!("Access-Control-Expose-Headers: X-Input-Engine\r\nX-Input-Engine: {eng}\r\n")
        }
        None => String::new(),
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\n{extra}Content-Length: {}\r\nConnection: {conn}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(resp.as_bytes()).await
}

async fn resolve_running_port_async(state: &Arc<AppState>, id: &str) -> Option<u16> {
    if let Some(p) = cached_device_port(id) {
        return Some(p);
    }
    let st = state.clone();
    let id_owned = id.to_string();
    tokio::task::spawn_blocking(move || {
        let dev = st.device(&id_owned).ok()?;
        if dev.status == "running" && dev.port > 0 {
            let (pw, ph) =
                read_avd_lcd_size(&st.device_store.devices_dir, &id_owned).unwrap_or((0, 0));
            set_active_device_dims(&id_owned, dev.port, pw, ph);
            Some(dev.port)
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten()
}

async fn handle_http_stream(
    mut socket: TokioTcpStream,
    state: Arc<AppState>,
    expected_token: String,
) -> std::io::Result<()> {
    let mut read_buf = BytesMut::with_capacity(4096);
    let mut first_req = true;

    loop {
        let idle = if first_req {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(15)
        };
        first_req = false;

        let Some(req) = read_http_request(&mut socket, &mut read_buf, idle).await else {
            return Ok(());
        };

        if req.method == "OPTIONS" {
            write_simple_resp(&mut socket, "204 No Content", "", None, req.keep_alive).await?;
            if !req.keep_alive {
                return Ok(());
            }
            continue;
        }

        let (path, query) = req
            .target
            .split_once('?')
            .unwrap_or((req.target.as_str(), ""));
        let provided_token = parse_query_param(query, "token").unwrap_or("");
        if provided_token != expected_token {
            write_simple_resp(&mut socket, "401 Unauthorized", "", None, false).await?;
            return Ok(());
        }

        // Ultra-low-latency direct input endpoint (zero Tauri IPC, zero SQLite queries).
        if req.method == "POST" {
            if let Some(id) = path.strip_prefix("/input/") {
                let cmd = String::from_utf8_lossy(&req.body).trim().to_string();
                if validate_input_command(&cmd).is_err() {
                    write_simple_resp(
                        &mut socket,
                        "400 Bad Request",
                        "Invalid input",
                        None,
                        req.keep_alive,
                    )
                    .await?;
                } else if let Some(emu_port) = resolve_running_port_async(&state, id).await {
                    match send_fast_input_async(&state, id, emu_port, &cmd).await {
                        Ok(engine) => {
                            write_simple_resp(
                                &mut socket,
                                "200 OK",
                                "OK",
                                Some(engine),
                                req.keep_alive,
                            )
                            .await?;
                        }
                        Err(e) => {
                            write_simple_resp(
                                &mut socket,
                                "500 Internal Server Error",
                                &e,
                                None,
                                req.keep_alive,
                            )
                            .await?;
                        }
                    }
                } else {
                    write_simple_resp(
                        &mut socket,
                        "409 Conflict",
                        "Device not running",
                        None,
                        req.keep_alive,
                    )
                    .await?;
                }
                if !req.keep_alive {
                    return Ok(());
                }
                continue;
            }

            if let Some(id) = path.strip_prefix("/text/") {
                let raw = String::from_utf8_lossy(&req.body).to_string();
                if let Some(emu_port) = resolve_running_port_async(&state, id).await {
                    match send_fast_text_async(&state, id, emu_port, &raw).await {
                        Ok(engine) => {
                            write_simple_resp(
                                &mut socket,
                                "200 OK",
                                "OK",
                                Some(engine),
                                req.keep_alive,
                            )
                            .await?;
                        }
                        Err(e) => {
                            write_simple_resp(
                                &mut socket,
                                "400 Bad Request",
                                &e,
                                None,
                                req.keep_alive,
                            )
                            .await?;
                        }
                    }
                } else {
                    write_simple_resp(
                        &mut socket,
                        "409 Conflict",
                        "Device not running",
                        None,
                        req.keep_alive,
                    )
                    .await?;
                }
                if !req.keep_alive {
                    return Ok(());
                }
                continue;
            }

            write_simple_resp(&mut socket, "404 Not Found", "", None, req.keep_alive).await?;
            if !req.keep_alive {
                return Ok(());
            }
            continue;
        }

        if req.method != "GET" {
            write_simple_resp(&mut socket, "405 Method Not Allowed", "", None, false).await?;
            return Ok(());
        }

        let Some(id) = path.strip_prefix("/stream/") else {
            write_simple_resp(&mut socket, "404 Not Found", "", None, false).await?;
            return Ok(());
        };
        let id = id.to_string();
        let codec_pref = parse_query_param(query, "codec").unwrap_or("auto");
        let max_dim: u32 = parse_query_param(query, "max")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(1200)
            .clamp(480, 2400);

        let st_lookup = state.clone();
        let id_lookup = id.clone();
        let dev_res = tokio::task::spawn_blocking(move || st_lookup.device(&id_lookup)).await;
        let Ok(Ok(dev)) = dev_res else {
            write_simple_resp(&mut socket, "404 Not Found", "", None, false).await?;
            return Ok(());
        };
        if dev.status != "running" || dev.port == 0 {
            write_simple_resp(&mut socket, "409 Conflict", "", None, false).await?;
            return Ok(());
        }

        // Offload blocking config.ini read + optional ADB server wake so active streams never stall.
        let st_init = state.clone();
        let id_init = id.clone();
        let dev_port = dev.port;
        let _ = tokio::task::spawn_blocking(move || {
            let (init_w, init_h) =
                read_avd_lcd_size(&st_init.device_store.devices_dir, &id_init).unwrap_or((0, 0));
            set_active_device_dims(&id_init, dev_port, init_w, init_h);
            if discover_emulator_grpc(dev_port).is_none()
                && TcpStream::connect_timeout(
                    &SocketAddr::from(ADB_SERVER_ADDR),
                    Duration::from_millis(300),
                )
                .is_err()
            {
                if let Ok(sdk) = st_init.sdk() {
                    let _ = crate::emulator::adb(&sdk, &["start-server"], 5);
                }
            }
        })
        .await;

        let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store, no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: keep-alive\r\n\r\n";
        socket.write_all(headers.as_bytes()).await?;

        let Some((hub, _sub_guard)) =
            get_or_start_hub(state.clone(), &id, dev.port, codec_pref, max_dim).await
        else {
            let _ = socket.write_all(b"0\r\n\r\n").await;
            return Ok(());
        };

        match &hub.channel {
            HubChannel::Latest(watch_tx) => {
                let mut rx = watch_tx.subscribe();
                let initial_pkt = rx.borrow_and_update().clone();
                if let Some(pkt) = initial_pkt {
                    if write_chunk(&mut socket, &pkt).await.is_err() {
                        return Ok(());
                    }
                }
                while !hub.stopped.load(Ordering::SeqCst) {
                    let changed = tokio::select! {
                        _ = hub.cancel.notified() => break,
                        res = rx.changed() => res,
                    };
                    if changed.is_err() {
                        break;
                    }
                    let next_pkt = rx.borrow_and_update().clone();
                    if let Some(pkt) = next_pkt {
                        if write_chunk(&mut socket, &pkt).await.is_err() {
                            break;
                        }
                    }
                }
            }
            HubChannel::H264 { tx, gop } => {
                // Subscribe BEFORE reading GOP cache so zero frames are missed between catch-up & live.
                let mut rx = tx.subscribe();
                let catchup: Vec<Arc<Vec<u8>>> = if let Ok(g) = gop.lock() {
                    let mut v = Vec::with_capacity(1 + g.frames.len());
                    if let Some(ref cfg) = g.config {
                        v.push(cfg.clone());
                    }
                    v.extend(g.frames.iter().cloned());
                    v
                } else {
                    Vec::new()
                };
                for pkt in catchup {
                    if write_chunk(&mut socket, &pkt).await.is_err() {
                        return Ok(());
                    }
                }

                let mut waiting_for_idr = false;
                while !hub.stopped.load(Ordering::SeqCst) {
                    let item = tokio::select! {
                        _ = hub.cancel.notified() => break,
                        res = rx.recv() => res,
                    };
                    match item {
                        Ok(pkt) => {
                            if waiting_for_idr {
                                // flags bit 0 (CONFIG) or bit 1 (KEYFRAME) at bytes 12..16
                                let flags = if pkt.len() >= 16 {
                                    u32::from_le_bytes([pkt[12], pkt[13], pkt[14], pkt[15]])
                                } else {
                                    0
                                };
                                if (flags & 3) == 0 {
                                    continue;
                                }
                                waiting_for_idr = false;
                            }
                            if write_chunk(&mut socket, &pkt).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Drop stale queued frames immediately instead of building 267ms lag.
                            waiting_for_idr = true;
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }

        let _ = socket.write_all(b"0\r\n\r\n").await;
        return Ok(());
    }
}
