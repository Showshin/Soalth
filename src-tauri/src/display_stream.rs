use crate::api_server::AppState;
use crate::device::{error, Res};
use rand::Rng;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream as TokioTcpStream};

const ADB_SERVER_ADDR: ([u8; 4], u16) = ([127, 0, 0, 1], 5037);
const RAW_FRAME_MAGIC: &[u8; 4] = b"SLTH";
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

/// Decoded raw Android framebuffer (fallback when H.264 WebCodecs is unavailable).
pub struct RawFrame {
    pub nat_w: u32,
    pub nat_h: u32,
    pub disp_w: u32,
    pub disp_h: u32,
    pub rgba: Vec<u8>,
}

/// Active `scrcpy-server` control channel for <3 ms touch, scroll, keycode, and text injection.
struct ScrcpyControl {
    emu_port: u16,
    video_w: u16,
    video_h: u16,
    writer: TcpStream,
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
}

type MonkeySlot = Arc<Mutex<Option<MonkeySession>>>;
type ScrcpyCtrlSlot = Arc<Mutex<Option<ScrcpyControl>>>;

static STREAM_SERVER: OnceLock<Mutex<Option<DisplayServerInfo>>> = OnceLock::new();
static SCRCPY_CONTROLS: OnceLock<Mutex<HashMap<String, ScrcpyCtrlSlot>>> = OnceLock::new();
static MONKEY_SESSIONS: OnceLock<Mutex<HashMap<String, MonkeySlot>>> = OnceLock::new();
static SCRCPY_JAR_CACHE: OnceLock<Mutex<Option<Arc<Vec<u8>>>>> = OnceLock::new();
static SCRCPY_DOWNLOAD_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

pub(crate) fn verify_scrcpy_sha1(bytes: &[u8]) -> bool {
    if bytes.len() != SCRCPY_SERVER_SIZE as usize {
        return false;
    }
    hex::encode(Sha1::digest(bytes)) == SCRCPY_SERVER_SHA1
}

/// Fetch and verify the official `scrcpy-server-v3.1` binary once into the local cache
/// (`<data_dir>/cache/scrcpy-server-v3.1.jar`) so `soalth.exe` stays 100% clean with zero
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

/// Close any cached persistent input/control sessions when a device stops or app exits.
pub fn close_device_session(id: &str) {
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
}

/// Close all cached persistent input/control sessions on app shutdown.
pub fn close_all_sessions() {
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

fn adb_connect_transport(emu_port: u16, timeout: Duration) -> Res<TcpStream> {
    let addr = SocketAddr::from(ADB_SERVER_ADDR);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(error)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    adb_send_cmd(&mut stream, &format!("host:transport:emulator-{emu_port}"))?;
    Ok(stream)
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

/// Active `scrcpy-server` video + shell + control sockets on a running emulator.
struct ScrcpySession {
    _shell_stream: TcpStream,
    video_stream: TcpStream,
    video_w: u32,
    video_h: u32,
}

impl ScrcpySession {
    fn start(id: &str, emu_port: u16, max_size: u32, jar_bytes: Option<Arc<Vec<u8>>>) -> Res<Self> {
        ensure_scrcpy_jar_pushed(emu_port, jar_bytes.as_deref().map(Vec::as_slice))?;

        let scid: u32 = rand::thread_rng().gen_range(1..=0x7fff_ffff);
        let socket_name = format!("scrcpy_{scid:08x}");
        let max_dim = max_size.clamp(480, 2400);

        let shell_cmd = format!(
            "CLASSPATH={SCRCPY_REMOTE_PATH} app_process / com.genymobile.scrcpy.Server {SCRCPY_VERSION} \
             scid={scid:08x} log_level=error audio=false video=true video_codec=h264 \
             max_size={max_dim} max_fps=60 video_bit_rate=6000000 downsize_on_error=true \
             ignore_video_encoder_constraints=true tunnel_forward=true control=true \
             clipboard_autosync=false cleanup=false power_on=true \
             send_dummy_byte=true send_device_meta=false send_stream_meta=true send_frame_meta=true"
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
                writer: ctrl_stream,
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

// ── Binary Wire Packet Encoders (SLH2 for H.264, SLTH for raw RGBA fallback) ──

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

/// Capture an uncompressed raw RGBA framebuffer (fallback only when H.264/WebCodecs unavailable).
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

// ── Native scrcpy v3.1 Binary Control Packet Encoders (<3 ms latency) ──

/// Encode a `scrcpy v3.1` `TYPE_INJECT_TOUCH_EVENT` (32 bytes, big-endian).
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

/// Encode a `scrcpy v3.1` `TYPE_INJECT_SCROLL_EVENT` (21 bytes, big-endian).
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

/// Encode a `scrcpy v3.1` key press (DOWN + UP = 28 bytes, big-endian).
pub fn encode_scrcpy_key_press(keycode: i32) -> [u8; 28] {
    let mut buf = [0u8; 28];
    // ACTION_DOWN (0)
    buf[0] = SCRCPY_MSG_INJECT_KEYCODE;
    buf[1] = 0;
    buf[2..6].copy_from_slice(&keycode.to_be_bytes());
    // ACTION_UP (1)
    buf[14] = SCRCPY_MSG_INJECT_KEYCODE;
    buf[15] = 1;
    buf[16..20].copy_from_slice(&keycode.to_be_bytes());
    buf
}

/// Encode a `scrcpy v3.1` `TYPE_INJECT_TEXT` message (UTF-8 ASCII fast typing).
pub fn encode_scrcpy_text(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut buf = Vec::with_capacity(5 + bytes.len());
    buf.push(SCRCPY_MSG_INJECT_TEXT);
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    buf
}

/// Encode a `scrcpy v3.1` `TYPE_SET_CLIPBOARD` message with `paste = true` (supports full Unicode / Vietnamese!).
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

fn scrcpy_video_size(id: &str, emu_port: u16) -> Option<(u16, u16)> {
    let slot = scrcpy_ctrl_slot(id);
    let guard = slot.lock().ok()?;
    let ctrl = guard.as_ref()?;
    if ctrl.emu_port == emu_port && ctrl.video_w > 0 && ctrl.video_h > 0 {
        Some((ctrl.video_w, ctrl.video_h))
    } else {
        None
    }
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

/// Send a touch, scroll, swipe, or key command via the live `scrcpy` binary control channel (<3 ms),
/// falling back to `monkey --port`, direct ADB TCP `shell:input`, and finally `adb`.
pub fn send_fast_input(sdk: &Path, id: &str, emu_port: u16, cmd: &str) -> Res<()> {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    if parts.is_empty() {
        return Err("Empty input command".into());
    }

    // 1. Primary path: scrcpy v3.1 binary control socket (<3 ms, zero overhead).
    if let Some((def_w, def_h)) = scrcpy_video_size(id, emu_port) {
        let handled = match parts.as_slice() {
            ["down", x, y, rest @ ..] => {
                if let (Ok(px), Ok(py)) = (x.parse::<i32>(), y.parse::<i32>()) {
                    let w = rest
                        .first()
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(def_w);
                    let h = rest
                        .get(1)
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(def_h);
                    try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_touch(0, px, py, w, h))
                } else {
                    false
                }
            }
            ["move", x, y, rest @ ..] => {
                if let (Ok(px), Ok(py)) = (x.parse::<i32>(), y.parse::<i32>()) {
                    let w = rest
                        .first()
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(def_w);
                    let h = rest
                        .get(1)
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(def_h);
                    try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_touch(2, px, py, w, h))
                } else {
                    false
                }
            }
            ["up", x, y, rest @ ..] => {
                if let (Ok(px), Ok(py)) = (x.parse::<i32>(), y.parse::<i32>()) {
                    let w = rest
                        .first()
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(def_w);
                    let h = rest
                        .get(1)
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(def_h);
                    try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_touch(1, px, py, w, h))
                } else {
                    false
                }
            }
            ["tap", x, y] => {
                if let (Ok(px), Ok(py)) = (x.parse::<i32>(), y.parse::<i32>()) {
                    let mut both = [0u8; 64];
                    both[0..32].copy_from_slice(&encode_scrcpy_touch(0, px, py, def_w, def_h));
                    both[32..64].copy_from_slice(&encode_scrcpy_touch(1, px, py, def_w, def_h));
                    try_send_scrcpy_bytes(id, emu_port, &both)
                } else {
                    false
                }
            }
            ["scroll", x, y, w, h, hscroll, vscroll] => {
                if let (Ok(px), Ok(py), Ok(sw), Ok(sh), Ok(hs), Ok(vs)) = (
                    x.parse::<i32>(),
                    y.parse::<i32>(),
                    w.parse::<u16>(),
                    h.parse::<u16>(),
                    hscroll.parse::<f32>(),
                    vscroll.parse::<f32>(),
                ) {
                    try_send_scrcpy_bytes(
                        id,
                        emu_port,
                        &encode_scrcpy_scroll(px, py, sw, sh, hs, vs),
                    )
                } else {
                    false
                }
            }
            ["keyevent", key] => {
                if let Some(kc) = android_keycode_id(key) {
                    try_send_scrcpy_bytes(id, emu_port, &encode_scrcpy_key_press(kc))
                } else {
                    false
                }
            }
            _ => false,
        };
        if handled {
            return Ok(());
        }
    }

    // 2. Fallback: persistent monkey session.
    let monkey_lines: Option<Vec<String>> = match parts.as_slice() {
        ["down", x, y, ..] => Some(vec![format!("touch down {x} {y}")]),
        ["move", x, y, ..] => Some(vec![format!("touch move {x} {y}")]),
        ["up", x, y, ..] => Some(vec![format!("touch up {x} {y}")]),
        ["tap", x, y] => Some(vec![format!("tap {x} {y}")]),
        ["keyevent", key] => Some(vec![format!("press {}", monkey_key_name(key))]),
        ["swipe", x1, y1, x2, y2, ..] => {
            if let (Ok(ax), Ok(ay), Ok(bx), Ok(by)) = (
                x1.parse::<i32>(),
                y1.parse::<i32>(),
                x2.parse::<i32>(),
                y2.parse::<i32>(),
            ) {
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
            return Ok(());
        }
    }

    // 3. Fallback: direct ADB TCP `shell:input ...` (zero adb.exe spawn overhead).
    let fallback_owned: String = match parts.as_slice() {
        ["down" | "move" | "scroll", ..] => return Ok(()),
        ["up", x, y, _, _, ax, ay] | ["up", x, y, ax, ay] => {
            let (Ok(px), Ok(py), Ok(sx), Ok(sy)) = (
                x.parse::<i32>(),
                y.parse::<i32>(),
                ax.parse::<i32>(),
                ay.parse::<i32>(),
            ) else {
                return Ok(());
            };
            let dx = (px - sx) as f64;
            let dy = (py - sy) as f64;
            if (dx * dx + dy * dy).sqrt() < 15.0 {
                format!("tap {px} {py}")
            } else {
                format!("swipe {sx} {sy} {px} {py} 220")
            }
        }
        ["up", x, y, ..] => format!("tap {x} {y}"),
        _ => cmd.to_string(),
    };
    if let Ok(mut s) = adb_connect_transport(emu_port, Duration::from_secs(5)) {
        if adb_send_cmd(&mut s, &format!("shell:input {fallback_owned}")).is_ok() {
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
            return Ok(());
        }
    }

    // 4. Final fallback via `adb` binary (handles mocked SDK tests).
    crate::emulator::command(
        sdk,
        emu_port,
        &["shell", &format!("input {fallback_owned}")],
    )?;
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

/// Type text (uppercase, `@`, all symbols, and even Unicode/Vietnamese via clipboard paste!)
/// in <3 ms via `scrcpy`, falling back to `monkey` → direct ADB TCP → `adb`.
pub fn send_fast_text(sdk: &Path, id: &str, emu_port: u16, raw: &str) -> Res<()> {
    if raw.is_empty() || raw.len() > 2048 {
        return Err("Text must be between 1 and 2048 characters".into());
    }
    if raw
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err("Control characters are not allowed in input_text".into());
    }

    // 1. Primary path: scrcpy binary control channel (<2 ms).
    if scrcpy_video_size(id, emu_port).is_some() {
        let is_short_ascii = raw.len() <= 300 && raw.bytes().all(|b| (0x20..=0x7e).contains(&b));
        let pkt = if is_short_ascii {
            encode_scrcpy_text(raw)
        } else {
            encode_scrcpy_clipboard_paste(raw)
        };
        if try_send_scrcpy_bytes(id, emu_port, &pkt) {
            return Ok(());
        }
    }

    // 2. Fallbacks (ASCII only)
    let encoded = crate::mcp::format_adb_input_text(raw)?;
    let monkey_lines = encode_monkey_text_lines(raw);
    if !monkey_lines.is_empty() && try_send_monkey(id, emu_port, &monkey_lines, 0).is_ok() {
        return Ok(());
    }
    if let Ok(mut s) = adb_connect_transport(emu_port, Duration::from_secs(5)) {
        if adb_send_cmd(&mut s, &format!("shell:input text {encoded}")).is_ok() {
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
            return Ok(());
        }
    }
    crate::emulator::command(sdk, emu_port, &["shell", &format!("input text {encoded}")])?;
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

// ── Lightweight Loopback Binary Stream Server (127.0.0.1:0) ──

fn random_token() -> String {
    let bytes: [u8; 16] = rand::thread_rng().gen();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Ensure the local loopback streaming server is running and return `(base_url, token)`.
pub fn ensure_stream_server(state: Arc<AppState>) -> Res<(String, String)> {
    let lock = STREAM_SERVER.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().map_err(error)?;
    if let Some(info) = guard.as_ref() {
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

    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            let Ok(listener) = TcpListener::from_std(std_listener) else {
                return;
            };
            while !state.emulator_store.is_shutting_down() {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        let _ = socket.set_nodelay(true);
                        let st = state.clone();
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
    socket.write_all(header.as_bytes()).await?;
    socket.write_all(data).await?;
    socket.write_all(b"\r\n").await?;
    socket.flush().await
}

async fn handle_http_stream(
    mut socket: TokioTcpStream,
    state: Arc<AppState>,
    expected_token: String,
) -> std::io::Result<()> {
    let mut req_buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut req_buf))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(0);
    if n == 0 {
        return Ok(());
    }
    let req_str = String::from_utf8_lossy(&req_buf[..n]);
    let first_line = req_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method == "OPTIONS" {
        let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\nAccess-Control-Allow-Headers: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let provided_token = parse_query_param(query, "token").unwrap_or("");
    if method != "GET" || provided_token != expected_token {
        let resp = "HTTP/1.1 401 Unauthorized\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    let Some(id) = path.strip_prefix("/stream/") else {
        let resp = "HTTP/1.1 404 Not Found\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp.as_bytes()).await?;
        return Ok(());
    };
    let id = id.to_string();
    let codec_pref = parse_query_param(query, "codec").unwrap_or("h264");
    let max_dim: u32 = parse_query_param(query, "max")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1200)
        .clamp(480, 2400);

    let Ok(dev) = state.device(&id) else {
        let resp = "HTTP/1.1 404 Not Found\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp.as_bytes()).await?;
        return Ok(());
    };
    if dev.status != "running" || dev.port == 0 {
        let resp = "HTTP/1.1 409 Conflict\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        socket.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    // Wake ADB server if direct TCP is down.
    if TcpStream::connect_timeout(
        &SocketAddr::from(ADB_SERVER_ADDR),
        Duration::from_millis(300),
    )
    .is_err()
    {
        if let Ok(sdk) = state.sdk() {
            let _ = crate::emulator::adb(&sdk, &["start-server"], 5);
        }
    }

    let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store, no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: keep-alive\r\n\r\n";
    socket.write_all(headers.as_bytes()).await?;
    socket.flush().await?;

    // Primary path: hardware-accelerated 60 FPS H.264 stream via scrcpy-server v3.1!
    if codec_pref == "h264" {
        let jar_bytes = ensure_scrcpy_jar_bytes().await.ok();
        let id_c = id.clone();
        let port = dev.port;
        let session_res = tokio::task::spawn_blocking(move || {
            ScrcpySession::start(&id_c, port, max_dim, jar_bytes)
        })
        .await;

        if let Ok(Ok(session)) = session_res {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
            let st_reader = state.clone();
            let id_reader = id.clone();
            let reader_task = tokio::task::spawn_blocking(move || {
                let mut sess = session;
                let mut frame_hdr = [0u8; 12];
                while !st_reader.emulator_store.is_shutting_down() {
                    if let Some(cur) = st_reader.device_store.get(&id_reader) {
                        if cur.status != "running" || cur.port == 0 {
                            break;
                        }
                    } else {
                        break;
                    }
                    match sess.video_stream.read_exact(&mut frame_hdr) {
                        Ok(()) => {
                            let pts_and_flags =
                                u64::from_be_bytes(frame_hdr[0..8].try_into().unwrap());
                            // scrcpy v5.2 dynamic session resize / orientation change packet:
                            // bit 63 set => [flags:4 BE][new_w:4 BE][new_h:4 BE], no payload.
                            if (pts_and_flags & SCRCPY_PACKET_FLAG_SESSION) != 0 {
                                let new_w = u32::from_be_bytes(frame_hdr[4..8].try_into().unwrap());
                                let new_h =
                                    u32::from_be_bytes(frame_hdr[8..12].try_into().unwrap());
                                if new_w > 0 && new_h > 0 {
                                    sess.video_w = new_w;
                                    sess.video_h = new_h;
                                    let slot = scrcpy_ctrl_slot(&id_reader);
                                    if let Ok(mut guard) = slot.lock() {
                                        if let Some(ctrl) = guard.as_mut() {
                                            ctrl.video_w = new_w as u16;
                                            ctrl.video_h = new_h as u16;
                                        }
                                    };
                                }
                                continue;
                            }
                            let pkt_size =
                                u32::from_be_bytes(frame_hdr[8..12].try_into().unwrap()) as usize;
                            if pkt_size == 0 || pkt_size > 16 * 1024 * 1024 {
                                break;
                            }
                            let mut payload = vec![0u8; pkt_size];
                            if sess.video_stream.read_exact(&mut payload).is_err() {
                                break;
                            }
                            let pkt = encode_h264_packet(
                                sess.video_w,
                                sess.video_h,
                                pts_and_flags,
                                &payload,
                            );
                            if tx.blocking_send(pkt).is_err() {
                                break;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            if tx.is_closed() {
                                break;
                            }
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            });

            while let Some(pkt) = rx.recv().await {
                if write_chunk(&mut socket, &pkt).await.is_err() {
                    break;
                }
            }
            drop(rx);
            reader_task.abort();
            let _ = socket.write_all(b"0\r\n\r\n").await;
            return Ok(());
        }
    }

    // Fallback path: raw RGBA stream (only if browser lacks WebCodecs or scrcpy-server fails).
    let mut consecutive_errors = 0u32;
    while !state.emulator_store.is_shutting_down() {
        let t0 = Instant::now();
        let Some(cur) = state.device_store.get(&id) else {
            break;
        };
        if cur.status != "running" || cur.port == 0 {
            break;
        }
        let port = cur.port;
        let captured = tokio::task::spawn_blocking(move || capture_raw_frame(port, max_dim)).await;
        match captured {
            Ok(Ok(frame)) => {
                consecutive_errors = 0;
                let pkt = encode_frame_packet(&frame);
                if write_chunk(&mut socket, &pkt).await.is_err() {
                    break;
                }
            }
            _ => {
                consecutive_errors += 1;
                if consecutive_errors >= 12 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                continue;
            }
        }
        let elapsed = t0.elapsed();
        if elapsed < Duration::from_millis(16) {
            tokio::time::sleep(Duration::from_millis(16) - elapsed).await;
        }
    }

    let _ = socket.write_all(b"0\r\n\r\n").await;
    Ok(())
}
