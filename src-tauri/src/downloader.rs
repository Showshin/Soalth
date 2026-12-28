use crate::{device::error, library, sdk::SystemImage};
use futures::StreamExt;
use quick_xml::{events::Event, Reader};
use sha1::{Digest, Sha1};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::Emitter;

const REPO_BASE: &str = "https://dl.google.com/android/repository/";
const NUM_CONNECTIONS: usize = 8;
const MIN_MULTITHREAD_BYTES: u64 = 4 * 1024 * 1024;
const IO_BUF_BYTES: usize = 256 * 1024;

/// Primary Google Android system image XML repositories (covers >99% of emulator images).
const PRIMARY_SYSIMG_FEEDS: &[&str] = &[
    "sys-img/google_apis/sys-img2-3.xml",
    "sys-img/google_apis_playstore/sys-img2-3.xml",
    "sys-img/android/sys-img2-3.xml",
    "sys-img/google_atd/sys-img2-3.xml",
];

#[derive(Debug, Clone)]
pub struct RemotePackageInfo {
    pub path: String,
    pub api_level: u8,
    pub api_id: String,
    pub tag: String,
    pub tag_display: String,
    pub abi: String,
    pub display_name: String,
    pub revision: (u32, u32, u32),
    pub archive_url: String,
    pub size: u64,
    pub sha1: Option<String>,
    pub license_ref: String,
    pub channel_ref: String,
}

/// Parse an Android SDK system-image API segment such as `android-36`, `android-36.1`,
/// `android-37.0`, `android-37.2`, or `android-38.0-beta2` into `(major_api_level, api_id)`.
/// Rejects unsafe path chars and non-numeric codenames.
pub fn parse_api_segment(seg: &str) -> Option<(u8, String)> {
    let raw = seg.strip_prefix("android-")?;
    if raw.is_empty()
        || raw.len() > 32
        || raw.contains("..")
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    let major_end = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    if major_end == 0 {
        return None;
    }
    let major: u8 = raw[..major_end].parse().ok()?;
    if major == 0 {
        return None;
    }
    Some((major, raw.to_string()))
}

/// Semantic sort key for Android API IDs: `(major, minor, stability_rank, prerelease_num)`.
/// Stability rank: `2` = release (`37.2`, `37.0`, `36`), `1` = beta/rc (`38.0-beta2`), `0` = ext/other.
pub fn api_id_sort_key(api_id: &str) -> (u8, u16, u8, u16) {
    let major_end = api_id
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(api_id.len());
    let major = api_id[..major_end].parse::<u8>().unwrap_or(0);
    let rest = &api_id[major_end..];
    let (minor, suffix) = if let Some(after_dot) = rest.strip_prefix('.') {
        let minor_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        let m = after_dot[..minor_end].parse::<u16>().unwrap_or(0);
        (m, &after_dot[minor_end..])
    } else {
        (0, rest)
    };
    if suffix.is_empty() {
        (major, minor, 2, 0)
    } else if let Some(b) = suffix.strip_prefix("-beta") {
        (major, minor, 1, b.parse::<u16>().unwrap_or(0))
    } else if let Some(r) = suffix.strip_prefix("-rc") {
        (major, minor, 1, 100 + r.parse::<u16>().unwrap_or(0))
    } else {
        (major, minor, 0, 0)
    }
}

/// Returns `(base_major_minor, beta_number)` if `api_id` is a `-betaN` prerelease.
fn split_beta_api(api_id: &str) -> Option<(&str, u16)> {
    let (base, num) = api_id.rsplit_once("-beta")?;
    let n = num.parse::<u16>().ok()?;
    Some((base, n))
}

#[allow(deprecated)]
fn ensure_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Build an HTTP/1.1-only client so parallel Range downloads open truly independent
/// TCP sockets instead of multiplexing over a single congested HTTP/2 connection.
fn build_parallel_client() -> Result<reqwest::Client, String> {
    ensure_rustls_provider();
    reqwest::Client::builder()
        .http1_only()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(NUM_CONNECTIONS + 2)
        .user_agent("Soalth/1.0 (Android SDK Fast Downloader)")
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))
}

fn build_meta_client() -> Result<reqwest::Client, String> {
    ensure_rustls_provider();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent("Soalth/1.0 (Android SDK Fast Downloader)")
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))
}

fn host_os_tag() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macosx"
    } else {
        "linux"
    }
}

fn feed_for_tag(tag: &str) -> Option<&'static str> {
    match tag {
        "google_apis" | "google_apis_ps16k" => Some("sys-img/google_apis/sys-img2-3.xml"),
        "google_apis_playstore" | "google_apis_playstore_ps16k" => {
            Some("sys-img/google_apis_playstore/sys-img2-3.xml")
        }
        "default" | "default_ps16k" => Some("sys-img/android/sys-img2-3.xml"),
        "google_atd" => Some("sys-img/google_atd/sys-img2-3.xml"),
        "aosp_atd" => Some("sys-img/aosp_atd/sys-img2-3.xml"),
        "android-tv" => Some("sys-img/android-tv/sys-img2-3.xml"),
        "google-tv" => Some("sys-img/google-tv/sys-img2-3.xml"),
        "android-wear" => Some("sys-img/android-wear/sys-img2-3.xml"),
        "android-automotive" => Some("sys-img/android-automotive/sys-img2-3.xml"),
        "android-desktop" => Some("sys-img/android-desktop/sys-img2-3.xml"),
        "google_apis_tablet" => Some("sys-img/google_apis_tablet/sys-img2-3.xml"),
        "google_playstore_tablet" => Some("sys-img/google_playstore_tablet/sys-img2-3.xml"),
        "aosp_tablet" => Some("sys-img/aosp_tablet/sys-img2-3.xml"),
        _ => None,
    }
}

fn resolve_url(base_xml_url: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    match base_xml_url.rfind('/') {
        Some(idx) => format!("{}{}", &base_xml_url[..=idx], href.trim_start_matches('/')),
        None => format!("{REPO_BASE}{href}"),
    }
}

/// Parse an Android SDK `sys-img2-*.xml` document into `RemotePackageInfo` entries.
pub fn parse_sys_img_xml(xml: &str, xml_url: &str) -> Vec<RemotePackageInfo> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut packages = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut cur_pkg: Option<PkgBuilder> = None;
    let mut cur_archive: Option<ArchiveBuilder> = None;
    let mut cur_checksum_type = String::new();
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = local_name(e.name().as_ref());
                stack.push(local.clone());
                text_buf.clear();

                if local == "remotePackage" {
                    let mut b = PkgBuilder::default();
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == "path" {
                            b.path = attr.unescape_value().unwrap_or_default().into_owned();
                        }
                    }
                    cur_pkg = Some(b);
                } else if local == "archive" && cur_pkg.is_some() {
                    cur_archive = Some(ArchiveBuilder::default());
                } else if local == "checksum" && cur_archive.is_some() {
                    cur_checksum_type.clear();
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == "type" {
                            cur_checksum_type =
                                attr.unescape_value().unwrap_or_default().into_owned();
                        }
                    }
                } else if local == "uses-license" {
                    if let Some(pkg) = cur_pkg.as_mut() {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "ref" {
                                pkg.license_ref =
                                    attr.unescape_value().unwrap_or_default().into_owned();
                            }
                        }
                    }
                } else if local == "channelRef" {
                    if let Some(pkg) = cur_pkg.as_mut() {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "ref" {
                                pkg.channel_ref =
                                    attr.unescape_value().unwrap_or_default().into_owned();
                            }
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let local = local_name(e.name().as_ref());
                if local == "uses-license" {
                    if let Some(pkg) = cur_pkg.as_mut() {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "ref" {
                                pkg.license_ref =
                                    attr.unescape_value().unwrap_or_default().into_owned();
                            }
                        }
                    }
                } else if local == "channelRef" {
                    if let Some(pkg) = cur_pkg.as_mut() {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "ref" {
                                pkg.channel_ref =
                                    attr.unescape_value().unwrap_or_default().into_owned();
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.decode() {
                    text_buf.push_str(&t);
                }
            }
            Ok(Event::End(e)) => {
                let local = local_name(e.name().as_ref());
                let val = text_buf.trim().to_string();
                let parent = if stack.len() >= 2 {
                    stack[stack.len() - 2].as_str()
                } else {
                    ""
                };

                if let Some(arch) = cur_archive.as_mut() {
                    match (parent, local.as_str()) {
                        ("archive", "host-os") => arch.host_os = Some(val.clone()),
                        ("complete", "size") => {
                            arch.size = val.parse::<u64>().unwrap_or(0);
                        }
                        ("complete", "checksum") => {
                            if cur_checksum_type.is_empty()
                                || cur_checksum_type.eq_ignore_ascii_case("sha1")
                            {
                                arch.sha1 = Some(val.clone());
                            }
                        }
                        ("complete", "url") => arch.url = val.clone(),
                        _ => {}
                    }
                } else if let Some(pkg) = cur_pkg.as_mut() {
                    match (parent, local.as_str()) {
                        ("remotePackage", "display-name") => pkg.display_name = val.clone(),
                        ("revision", "major") => pkg.rev_major = val.parse().unwrap_or(0),
                        ("revision", "minor") => pkg.rev_minor = val.parse().unwrap_or(0),
                        ("revision", "micro") => pkg.rev_micro = val.parse().unwrap_or(0),
                        ("tag", "display") => pkg.tag_display = val.clone(),
                        _ => {}
                    }
                }

                if local == "archive" {
                    if let (Some(pkg), Some(arch)) = (cur_pkg.as_mut(), cur_archive.take()) {
                        let os_ok = arch
                            .host_os
                            .as_deref()
                            .is_none_or(|os| os.eq_ignore_ascii_case(host_os_tag()));
                        if os_ok && !arch.url.is_empty() && arch.size > 0 {
                            pkg.archive = Some(arch);
                        }
                    }
                } else if local == "remotePackage" {
                    if let Some(pkg) = cur_pkg.take() {
                        if let Some(info) = pkg.finish(xml_url) {
                            packages.push(info);
                        }
                    }
                }

                stack.pop();
                text_buf.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    packages
}

fn local_name(raw: &[u8]) -> String {
    let s = std::str::from_utf8(raw).unwrap_or("");
    match s.rsplit_once(':') {
        Some((_, tail)) => tail.to_string(),
        None => s.to_string(),
    }
}

#[derive(Default)]
struct ArchiveBuilder {
    host_os: Option<String>,
    size: u64,
    sha1: Option<String>,
    url: String,
}

#[derive(Default)]
struct PkgBuilder {
    path: String,
    display_name: String,
    tag_display: String,
    rev_major: u32,
    rev_minor: u32,
    rev_micro: u32,
    license_ref: String,
    channel_ref: String,
    archive: Option<ArchiveBuilder>,
}

impl PkgBuilder {
    fn finish(self, xml_url: &str) -> Option<RemotePackageInfo> {
        if !self.path.starts_with("system-images;android-") {
            return None;
        }
        let segs: Vec<&str> = self.path.split(';').collect();
        if segs.len() < 4 {
            return None;
        }
        let (api_level, api_id) = parse_api_segment(segs[1])?;
        let tag = segs[2].to_string();
        let abi = segs[3].to_string();
        let arch = self.archive?;
        Some(RemotePackageInfo {
            path: self.path,
            api_level,
            api_id,
            tag_display: if self.tag_display.is_empty() {
                tag.clone()
            } else {
                self.tag_display
            },
            tag,
            abi,
            display_name: self.display_name,
            revision: (self.rev_major, self.rev_minor, self.rev_micro),
            archive_url: resolve_url(xml_url, &arch.url),
            size: arch.size,
            sha1: arch.sha1,
            license_ref: if self.license_ref.is_empty() {
                "android-sdk-license".to_string()
            } else {
                self.license_ref
            },
            channel_ref: if self.channel_ref.is_empty() {
                "channel-0".to_string()
            } else {
                self.channel_ref
            },
        })
    }
}

fn parse_addons_list_sysimg_urls(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut urls = Vec::new();
    let mut in_url = false;
    let mut buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if local_name(e.name().as_ref()) == "url" {
                    in_url = true;
                    buf.clear();
                }
            }
            Ok(Event::Text(e)) if in_url => {
                if let Ok(t) = e.decode() {
                    buf.push_str(&t);
                }
            }
            Ok(Event::End(e)) => {
                if local_name(e.name().as_ref()) == "url" {
                    let u = buf.trim().to_string();
                    if u.contains("sys-img") && u.ends_with(".xml") {
                        urls.push(u);
                    }
                    in_url = false;
                    buf.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    urls
}

fn run_async<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(fut))
    } else {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .map_err(|e| format!("Tokio runtime error: {e}"))?;
        rt.block_on(fut)
    }
}

/// Fast pure-Rust listing of available Google system images (~0.3s vs ~10s JVM `sdkmanager --list`).
pub fn fetch_available_images_fast(sdk_path: &Path) -> Result<Vec<SystemImage>, String> {
    run_async(async {
        let client = build_meta_client()?;
        let futs = PRIMARY_SYSIMG_FEEDS.iter().map(|rel| {
            let url = format!("{REPO_BASE}{rel}");
            let client = client.clone();
            async move {
                let resp = client.get(&url).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let text = resp.text().await.ok()?;
                Some(parse_sys_img_xml(&text, &url))
            }
        });
        let results = futures::future::join_all(futs).await;

        let mut all_pkgs: Vec<RemotePackageInfo> = Vec::new();
        let mut fetched_any = false;
        for batch in results.into_iter().flatten() {
            fetched_any = true;
            for pkg in batch {
                if pkg.channel_ref != "channel-0" {
                    continue;
                }
                all_pkgs.push(pkg);
            }
        }

        if !fetched_any {
            return Err("Could not reach Google Android SDK repository".into());
        }

        // Track released stable base versions (e.g. "37.2") and highest beta number per base (e.g. "38.0" -> 2)
        // so we surface clean releases (37.2, 37.1, 37.0, 36.1, 36, ...) + only the latest beta of unreleased APIs (38.0-beta2).
        let mut stable_bases: HashSet<String> = HashSet::new();
        let mut latest_beta: std::collections::HashMap<String, u16> =
            std::collections::HashMap::new();
        for pkg in &all_pkgs {
            if pkg.api_id.contains("-ext") {
                continue;
            }
            if let Some((base, num)) = split_beta_api(&pkg.api_id) {
                let entry = latest_beta.entry(base.to_string()).or_insert(0);
                if num > *entry {
                    *entry = num;
                }
            } else {
                stable_bases.insert(pkg.api_id.clone());
            }
        }

        let mut images = Vec::new();
        for pkg in all_pkgs {
            let installed = sdk_path
                .join("system-images")
                .join(format!("android-{}", pkg.api_id))
                .join(&pkg.tag)
                .join(&pkg.abi)
                .join("source.properties")
                .is_file();
            if !installed {
                if pkg.api_id.contains("-ext") {
                    continue;
                }
                if let Some((base, num)) = split_beta_api(&pkg.api_id) {
                    if stable_bases.contains(base)
                        || latest_beta.get(base).is_some_and(|&max_b| num < max_b)
                    {
                        continue;
                    }
                }
            }
            images.push(SystemImage {
                api_level: pkg.api_level,
                api_id: pkg.api_id,
                abi: pkg.abi,
                tag: pkg.tag,
                description: pkg.display_name,
                installed,
            });
        }

        // Also merge any locally installed custom/other-tag images so nothing disappears.
        for local in crate::sdk::list_installed_images(sdk_path) {
            images.push(local);
        }

        images.sort_by(|a, b| {
            api_id_sort_key(&b.api_id)
                .cmp(&api_id_sort_key(&a.api_id))
                .then_with(|| a.abi.cmp(&b.abi))
                .then_with(|| a.tag.cmp(&b.tag))
                .then_with(|| b.installed.cmp(&a.installed))
        });
        images.dedup_by(|a, b| a.api_id == b.api_id && a.abi == b.abi && a.tag == b.tag);
        Ok(images)
    })
}

async fn resolve_package_info(
    client: &reqwest::Client,
    package: &str,
) -> Result<RemotePackageInfo, String> {
    let segs: Vec<&str> = package.split(';').collect();
    if segs.len() != 4 || segs[0] != "system-images" {
        return Err(format!("Unsupported fast-download package: {package}"));
    }
    let tag = segs[2];

    let mut candidate_feeds: Vec<String> = Vec::new();
    if let Some(primary) = feed_for_tag(tag) {
        candidate_feeds.push(format!("{REPO_BASE}{primary}"));
    } else {
        let addons_url = format!("{REPO_BASE}addons_list-5.xml");
        if let Ok(resp) = client.get(&addons_url).send().await {
            if resp.status().is_success() {
                if let Ok(xml) = resp.text().await {
                    for rel in parse_addons_list_sysimg_urls(&xml) {
                        candidate_feeds.push(resolve_url(&addons_url, &rel));
                    }
                }
            }
        }
    }

    let mut best: Option<RemotePackageInfo> = None;
    for feed_url in candidate_feeds {
        let Ok(resp) = client.get(&feed_url).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(xml) = resp.text().await else {
            continue;
        };
        for pkg in parse_sys_img_xml(&xml, &feed_url) {
            if pkg.path != package {
                continue;
            }
            // Prefer channel-0 (stable) and highest revision.
            let is_better = match &best {
                None => true,
                Some(prev) => {
                    let prev_stable = prev.channel_ref == "channel-0";
                    let cur_stable = pkg.channel_ref == "channel-0";
                    (cur_stable, pkg.revision) > (prev_stable, prev.revision)
                }
            };
            if is_better {
                best = Some(pkg);
            }
        }
        if best.is_some() {
            break;
        }
    }

    best.ok_or_else(|| format!("Package not found in fast repository: {package}"))
}

#[allow(clippy::too_many_arguments)]
fn emit_progress(
    app: &tauri::AppHandle,
    package: &str,
    phase: &str,
    percent: u8,
    downloaded: u64,
    total: u64,
    speed_bps: u64,
    threads: usize,
    line: &str,
) {
    let _ = app.emit(
        "download-progress",
        serde_json::json!({
            "package": package,
            "phase": phase,
            "percent": percent,
            "downloaded": downloaded,
            "total": total,
            "speed_bps": speed_bps,
            "threads": threads,
            "line": line,
        }),
    );
}

fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn format_eta(remaining_bytes: u64, speed_bps: u64) -> String {
    if speed_bps == 0 {
        return "—".into();
    }
    let secs = remaining_bytes / speed_bps;
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Download `url` into `part_path` using up to 8 parallel HTTP/1.1 Range connections,
/// with per-chunk retry/resume and immediate cancellation support.
pub async fn download_file_parallel<F>(
    url: &str,
    expected_size: u64,
    part_path: &Path,
    ticket: u64,
    on_progress: F,
) -> Result<(u64, usize), String>
where
    F: Fn(u64, u64, u64, usize) + Send + Sync + 'static,
{
    let client = build_parallel_client()?;
    library::check(ticket)?;

    // Probe server for Content-Length & Range support
    let mut total_size = expected_size;
    let mut supports_ranges = false;
    if let Ok(head) = client.head(url).send().await {
        if head.status().is_success() {
            if let Some(cl) = head
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
            {
                if cl > 0 {
                    total_size = cl;
                }
            }
            if let Some(ar) = head
                .headers()
                .get(reqwest::header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
            {
                supports_ranges = ar.eq_ignore_ascii_case("bytes");
            }
        }
    }

    let threads = if supports_ranges && total_size >= MIN_MULTITHREAD_BYTES {
        NUM_CONNECTIONS
    } else {
        1
    };

    // Pre-allocate destination file once to prevent NTFS fragmentation
    {
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .map_err(|e| format!("Cannot create temp file: {e}"))?;
        if total_size > 0 {
            f.set_len(total_size)
                .map_err(|e| format!("Cannot pre-allocate temp file: {e}"))?;
        }
    }

    let downloaded = Arc::new(AtomicU64::new(0));
    let on_progress = Arc::new(on_progress);
    let started = Instant::now();

    // Progress reporter task (updates UI smoothly every 250ms without lock contention)
    let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reporter_done = done_flag.clone();
    let reporter_dl = downloaded.clone();
    let reporter_cb = on_progress.clone();
    let reporter = tokio::spawn(async move {
        let mut last_bytes = 0u64;
        let mut last_tick = Instant::now();
        let mut ema_speed = 0.0f64;
        while !reporter_done.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if reporter_done.load(Ordering::Relaxed) {
                break;
            }
            let cur = reporter_dl.load(Ordering::Relaxed);
            let dt = last_tick.elapsed().as_secs_f64();
            if dt >= 0.2 {
                let instant_speed = (cur.saturating_sub(last_bytes)) as f64 / dt;
                ema_speed = if ema_speed == 0.0 {
                    instant_speed
                } else {
                    ema_speed * 0.65 + instant_speed * 0.35
                };
                last_bytes = cur;
                last_tick = Instant::now();
                let avg_speed = if ema_speed > 0.0 {
                    ema_speed as u64
                } else {
                    let elapsed = started.elapsed().as_secs_f64().max(0.1);
                    (cur as f64 / elapsed) as u64
                };
                reporter_cb(cur, total_size, avg_speed, threads);
            }
        }
    });

    let result: Result<(), String> = if threads == 1 {
        download_single_stream(&client, url, part_path, ticket, &downloaded).await
    } else {
        let chunk_size = total_size.div_ceil(threads as u64);
        let mut handles = Vec::with_capacity(threads);

        for i in 0..threads {
            let start = (i as u64) * chunk_size;
            if start >= total_size {
                break;
            }
            let end = ((start + chunk_size).saturating_sub(1)).min(total_size - 1);
            let client = client.clone();
            let url = url.to_string();
            let path = part_path.to_path_buf();
            let counter = downloaded.clone();

            handles.push(tokio::spawn(async move {
                download_chunk_with_retry(&client, &url, &path, start, end, ticket, &counter).await
            }));
        }

        let mut first_err: Option<String> = None;
        for h in handles {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(format!("Download worker panicked: {e}"));
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    };

    done_flag.store(true, Ordering::Relaxed);
    let _ = reporter.await;

    result?;

    let final_bytes = downloaded.load(Ordering::Relaxed);
    let elapsed = started.elapsed().as_secs_f64().max(0.1);
    on_progress(
        final_bytes,
        total_size.max(final_bytes),
        (final_bytes as f64 / elapsed) as u64,
        threads,
    );
    Ok((final_bytes, threads))
}

async fn download_single_stream(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    ticket: u64,
    counter: &AtomicU64,
) -> Result<(), String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Download request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP error {}", resp.status()));
    }
    let file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(part_path)
        .map_err(error)?;
    let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, file);
    let mut stream = resp.bytes_stream();
    while let Some(item) = stream.next().await {
        library::check(ticket)?;
        let chunk = item.map_err(|e| format!("Stream read error: {e}"))?;
        writer.write_all(&chunk).map_err(error)?;
        counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    writer.flush().map_err(error)?;
    Ok(())
}

async fn download_chunk_with_retry(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    start: u64,
    end: u64,
    ticket: u64,
    counter: &AtomicU64,
) -> Result<(), String> {
    let mut cursor = start;
    let max_attempts = 5;

    for attempt in 1..=max_attempts {
        library::check(ticket)?;
        match download_chunk_once(client, url, part_path, &mut cursor, end, ticket, counter).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                if library::check(ticket).is_err() {
                    return Err("Download cancelled".into());
                }
                if attempt == max_attempts {
                    return Err(format!(
                        "Chunk {start}-{end} failed after {max_attempts} attempts: {e}"
                    ));
                }
                let backoff = Duration::from_millis(500 * (1u64 << (attempt - 1).min(4)));
                tokio::time::sleep(backoff).await;
            }
        }
    }
    Ok(())
}

async fn download_chunk_once(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    cursor: &mut u64,
    end: u64,
    ticket: u64,
    counter: &AtomicU64,
) -> Result<(), String> {
    if *cursor > end {
        return Ok(());
    }
    let range_hdr = format!("bytes={}-{end}", *cursor);
    let resp = client
        .get(url)
        .header(reqwest::header::RANGE, &range_hdr)
        .send()
        .await
        .map_err(|e| format!("Range request failed: {e}"))?;

    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!(
            "Server returned {} instead of 206 Partial Content",
            resp.status()
        ));
    }

    let mut file = OpenOptions::new()
        .write(true)
        .open(part_path)
        .map_err(|e| format!("Failed opening temp file: {e}"))?;
    file.seek(SeekFrom::Start(*cursor)).map_err(error)?;
    let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, file);

    let mut stream = resp.bytes_stream();
    while let Some(item) = stream.next().await {
        library::check(ticket)?;
        let chunk = item.map_err(|e| format!("Chunk stream error: {e}"))?;
        let remaining = (end - *cursor) + 1;
        let to_write = (chunk.len() as u64).min(remaining) as usize;
        writer.write_all(&chunk[..to_write]).map_err(error)?;
        *cursor += to_write as u64;
        counter.fetch_add(to_write as u64, Ordering::Relaxed);
        if *cursor > end {
            break;
        }
    }
    writer.flush().map_err(error)?;

    if *cursor <= end {
        return Err(format!(
            "Incomplete chunk: stopped at {} (expected {})",
            *cursor, end
        ));
    }
    Ok(())
}

fn verify_sha1<F>(
    path: &Path,
    expected_hex: &str,
    ticket: u64,
    on_progress: F,
) -> Result<(), String>
where
    F: Fn(u64, u64),
{
    let file = File::open(path).map_err(error)?;
    let total = file.metadata().map_err(error)?.len().max(1);
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut processed = 0u64;
    let mut last_report = Instant::now();

    loop {
        library::check(ticket)?;
        let n = reader.read(&mut buf).map_err(error)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        processed += n as u64;
        if last_report.elapsed() >= Duration::from_millis(200) {
            on_progress(processed, total);
            last_report = Instant::now();
        }
    }
    on_progress(total, total);

    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(format!(
            "SHA-1 verification failed (expected {}, got {})",
            expected_hex, actual
        ));
    }
    Ok(())
}

/// Extract a downloaded system image ZIP into `staging_dir`, stripping the single common
/// top-level folder (e.g. `x86_64/`) just like Android `sdkmanager`.
pub fn extract_system_image_zip<F>(
    zip_path: &Path,
    staging_dir: &Path,
    ticket: u64,
    on_progress: F,
) -> Result<(), String>
where
    F: Fn(u64, u64),
{
    let file = File::open(zip_path).map_err(error)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Invalid ZIP archive: {e}"))?;

    // Inspect entries to detect a single common top-level folder and total uncompressed size
    let mut total_uncompressed = 0u64;
    let mut top_dirs: HashSet<String> = HashSet::new();
    let mut has_root_files = false;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(error)?;
        let Some(rel) = entry.enclosed_name() else {
            return Err("Unsafe path inside ZIP archive".into());
        };
        let mut comps = rel.components();
        if let Some(first) = comps.next() {
            if comps.next().is_some() || entry.is_dir() {
                top_dirs.insert(first.as_os_str().to_string_lossy().into_owned());
            } else {
                has_root_files = true;
            }
        }
        if entry.is_file() {
            total_uncompressed = total_uncompressed.saturating_add(entry.size());
        }
    }

    let strip_prefix: Option<String> = if !has_root_files && top_dirs.len() == 1 {
        top_dirs.into_iter().next()
    } else {
        None
    };

    fs::create_dir_all(staging_dir).map_err(error)?;
    let mut extracted = 0u64;
    let total_den = total_uncompressed.max(1);
    let mut last_report = Instant::now();
    let mut copy_buf = vec![0u8; IO_BUF_BYTES];

    for i in 0..archive.len() {
        library::check(ticket)?;
        let mut entry = archive.by_index(i).map_err(error)?;
        let Some(enclosed) = entry.enclosed_name() else {
            return Err("Unsafe path inside ZIP archive".into());
        };
        let rel: PathBuf = match &strip_prefix {
            Some(prefix) => match enclosed.strip_prefix(prefix) {
                Ok(stripped) => stripped.to_path_buf(),
                Err(_) => enclosed.to_path_buf(),
            },
            None => enclosed.to_path_buf(),
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = staging_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(error)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(error)?;
        }
        #[cfg(unix)]
        {
            if let Some(mode) = entry.unix_mode() {
                if (mode & 0o170000) == 0o120000 {
                    let mut link_target = String::new();
                    entry.read_to_string(&mut link_target).map_err(error)?;
                    let _ = fs::remove_file(&target);
                    std::os::unix::fs::symlink(link_target.trim(), &target).map_err(error)?;
                    continue;
                }
            }
        }
        let out_file = File::create(&target).map_err(error)?;
        let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, out_file);
        loop {
            library::check(ticket)?;
            let n = entry.read(&mut copy_buf).map_err(error)?;
            if n == 0 {
                break;
            }
            writer.write_all(&copy_buf[..n]).map_err(error)?;
            extracted = extracted.saturating_add(n as u64);
            if last_report.elapsed() >= Duration::from_millis(200) {
                on_progress(extracted, total_den);
                last_report = Instant::now();
            }
        }
        writer.flush().map_err(error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                let perms = mode & 0o777;
                if perms != 0 {
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(perms));
                }
            }
        }
    }

    on_progress(total_den, total_den);
    Ok(())
}

/// Write a standard Android SDK `package.xml` so `sdkmanager` and `avdmanager` recognize
/// the fast-installed system image natively.
fn write_package_xml(target_dir: &Path, info: &RemotePackageInfo) -> Result<(), String> {
    let (maj, min, mic) = info.revision;
    let minor_xml = if min > 0 || mic > 0 {
        format!("<minor>{min}</minor>")
    } else {
        String::new()
    };
    let micro_xml = if mic > 0 {
        format!("<micro>{mic}</micro>")
    } else {
        String::new()
    };
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<ns2:repository xmlns:ns2="http://schemas.android.com/repository/android/common/02" xmlns:ns3="http://schemas.android.com/sdk/android/repo/sys-img2/03" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <localPackage path="{path}" obsolete="false">
    <type-details xsi:type="ns3:sysImgDetailsType">
      <api-level>{api}</api-level>
      <tag>
        <id>{tag}</id>
        <display>{tag_display}</display>
      </tag>
      <abi>{abi}</abi>
    </type-details>
    <revision><major>{maj}</major>{minor_xml}{micro_xml}</revision>
    <display-name>{display_name}</display-name>
    <uses-license ref="{license_ref}"/>
  </localPackage>
</ns2:repository>
"#,
        path = esc(&info.path),
        api = info.api_level,
        tag = esc(&info.tag),
        tag_display = esc(&info.tag_display),
        abi = esc(&info.abi),
        display_name = esc(&info.display_name),
        license_ref = esc(&info.license_ref),
    );
    fs::write(target_dir.join("package.xml"), xml).map_err(error)
}

/// Record accepted Android SDK license hashes after user confirmation so `avdmanager`
/// never blocks waiting for interactive license prompts.
fn record_android_sdk_license(sdk_path: &Path) {
    let licenses_dir = sdk_path.join("licenses");
    if fs::create_dir_all(&licenses_dir).is_err() {
        return;
    }
    let lic_file = licenses_dir.join("android-sdk-license");
    let existing = fs::read_to_string(&lic_file).unwrap_or_default();
    let hashes = [
        "24333f8a63b6825ea9c5514f83c2829b004d1fee",
        "d56f5187479451eabf01fb78af6dfcb131a6481e",
        "8933bad161af4178b1185d1a37fbf41ea5269c55",
    ];
    let mut updated = existing;
    for h in hashes {
        if !updated.contains(h) {
            if !updated.ends_with('\n') && !updated.is_empty() {
                updated.push('\n');
            }
            updated.push_str(h);
            updated.push('\n');
        }
    }
    let _ = fs::write(lic_file, updated);
}

/// Install a system image via native 8-thread Rust downloader + SHA-1 verification + native ZIP extract.
/// Returns `Ok(true)` if installed via fast path, or `Ok(false)` if caller should fall back to `sdkmanager`.
pub fn install_system_image_fast(
    app: &tauri::AppHandle,
    sdk_path: &Path,
    package: &str,
) -> Result<bool, String> {
    let ticket = library::CANCEL.load(Ordering::Relaxed);
    let segs: Vec<&str> = package.split(';').collect();
    if segs.len() != 4 || segs[0] != "system-images" {
        return Ok(false);
    }

    emit_progress(
        app,
        package,
        "resolving",
        0,
        0,
        0,
        0,
        NUM_CONNECTIONS,
        &format!("Resolving {package} from Google repository…"),
    );

    let info = match run_async(async {
        let client = build_meta_client()?;
        resolve_package_info(&client, package).await
    }) {
        Ok(info) => info,
        Err(_) => return Ok(false), // Fallback cleanly to sdkmanager
    };

    library::check(ticket)?;

    let target_dir = sdk_path
        .join("system-images")
        .join(format!("android-{}", info.api_id))
        .join(&info.tag)
        .join(&info.abi);
    if target_dir.join("source.properties").is_file() {
        emit_progress(
            app,
            package,
            "done",
            100,
            info.size,
            info.size,
            0,
            0,
            "System image is already installed.",
        );
        return Ok(true);
    }

    let dl_dir = sdk_path.join(".soalth-dl");
    fs::create_dir_all(&dl_dir).map_err(error)?;

    // Safety guard: ensure enough free disk space for both the zip and the extracted image
    // so we never fill up the user's SSD or crash Windows.
    let required_space = info.size.saturating_mul(3).saturating_add(512 << 20);
    if let Ok(free) = fs2::available_space(&dl_dir) {
        if free < required_space {
            return Err(format!(
                "Insufficient disk space on SDK drive (need ~{}, available {})",
                format_mb(required_space),
                format_mb(free)
            ));
        }
    }

    let filename = info
        .archive_url
        .rsplit('/')
        .next()
        .unwrap_or("system-image.zip");
    let part_path = dl_dir.join(format!("{}-{}.part", filename, std::process::id()));

    // Guard to always delete temp `.part` file on exit or cancellation
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _part_guard = TempGuard(part_path.clone());

    emit_progress(
        app,
        package,
        "downloading",
        1,
        0,
        info.size,
        0,
        NUM_CONNECTIONS,
        &format!(
            "Starting {NUM_CONNECTIONS}-thread fast download: {filename} ({})…",
            format_mb(info.size)
        ),
    );

    let app_dl = app.clone();
    let pkg_dl = package.to_string();
    let fname_dl = filename.to_string();
    let (downloaded_bytes, used_threads) = run_async(async {
        download_file_parallel(
            &info.archive_url,
            info.size,
            &part_path,
            ticket,
            move |cur, total, speed, threads| {
                let dl_pct = cur
                    .saturating_mul(85)
                    .checked_div(total.max(1))
                    .unwrap_or(0)
                    .min(85) as u8;
                let speed_mb = speed as f64 / (1024.0 * 1024.0);
                let eta = format_eta(total.saturating_sub(cur), speed);
                let line = format!(
                    "{dl_pct}% • {} / {} • {:.1} MB/s ({threads}x) • ETA {eta} • {fname_dl}",
                    format_mb(cur),
                    format_mb(total),
                    speed_mb,
                );
                emit_progress(
                    &app_dl,
                    &pkg_dl,
                    "downloading",
                    dl_pct,
                    cur,
                    total,
                    speed,
                    threads,
                    &line,
                );
            },
        )
        .await
    })?;

    library::check(ticket)?;

    // Verify SHA-1 checksum if provided by Google's repository XML
    if let Some(expected_sha1) = &info.sha1 {
        let app_v = app.clone();
        let pkg_v = package.to_string();
        verify_sha1(&part_path, expected_sha1, ticket, move |cur, total| {
            let pct = 85
                + cur
                    .saturating_mul(5)
                    .checked_div(total.max(1))
                    .unwrap_or(0)
                    .min(5) as u8;
            let line = format!(
                "{pct}% • Verifying SHA-1 integrity ({} / {})…",
                format_mb(cur),
                format_mb(total)
            );
            emit_progress(
                &app_v,
                &pkg_v,
                "verifying",
                pct,
                cur,
                total,
                0,
                used_threads,
                &line,
            );
        })?;
    }

    library::check(ticket)?;

    // Extract into staging dir on the same drive as SDK for atomic rename
    let parent_dir = target_dir.parent().ok_or("Invalid target directory")?;
    fs::create_dir_all(parent_dir).map_err(error)?;
    let staging_dir = parent_dir.join(format!(".staging-{}-{}", info.abi, std::process::id()));
    let _ = fs::remove_dir_all(&staging_dir);

    struct DirGuard(PathBuf, bool);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
    let mut stage_guard = DirGuard(staging_dir.clone(), true);

    let app_ex = app.clone();
    let pkg_ex = package.to_string();
    extract_system_image_zip(&part_path, &staging_dir, ticket, move |cur, total| {
        let pct = 90
            + cur
                .saturating_mul(9)
                .checked_div(total.max(1))
                .unwrap_or(0)
                .min(9) as u8;
        let line = format!(
            "{pct}% • Extracting system image ({} / {})…",
            format_mb(cur),
            format_mb(total)
        );
        emit_progress(
            &app_ex,
            &pkg_ex,
            "extracting",
            pct,
            cur,
            total,
            0,
            used_threads,
            &line,
        );
    })?;

    if !staging_dir.join("source.properties").is_file() {
        return Err("Extracted archive is missing source.properties".into());
    }

    write_package_xml(&staging_dir, &info)?;
    record_android_sdk_license(sdk_path);

    // Delete zip archive immediately before final rename to free disk space ASAP
    let _ = fs::remove_file(&part_path);
    let _ = fs::remove_dir(&dl_dir); // only removes if empty

    // Atomic move into final SDK path
    if target_dir.exists() {
        let backup = parent_dir.join(format!(".old-{}-{}", info.abi, std::process::id()));
        let _ = fs::remove_dir_all(&backup);
        library::rename_retry(&target_dir, &backup)?;
        if let Err(e) = library::rename_retry(&staging_dir, &target_dir) {
            let _ = library::rename_retry(&backup, &target_dir);
            return Err(e);
        }
        let _ = fs::remove_dir_all(&backup);
    } else {
        library::rename_retry(&staging_dir, &target_dir)?;
    }
    stage_guard.1 = false;

    crate::sdk::invalidate_image_cache();

    emit_progress(
        app,
        package,
        "done",
        100,
        downloaded_bytes,
        downloaded_bytes,
        0,
        used_threads,
        &format!("100% • Installed {package} ({used_threads}-thread fast download)."),
    );

    Ok(true)
}

// ── Native 8-Thread Android SDK Core Installer (cmdline-tools, platform-tools, emulator) ──

const SDK_REPO_XML_URL: &str = "https://dl.google.com/android/repository/repository2-3.xml";

#[derive(Debug, Clone)]
pub struct SdkToolInfo {
    pub path: String,
    pub display_name: String,
    pub revision: (u32, u32, u32),
    pub archive_url: String,
    pub size: u64,
    pub sha1: Option<String>,
}

fn host_arch_tag() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x64"
    }
}

/// Parse Google's official `repository2-3.xml` and pick the latest stable (`channel-0`)
/// archive for a core SDK tool (`cmdline-tools;latest`, `platform-tools`, or `emulator`)
/// matching `(target_os, target_arch)`.
pub fn parse_sdk_repo_xml(
    xml: &str,
    xml_url: &str,
    target_os: &str,
    target_arch: &str,
    package_path: &str,
) -> Option<SdkToolInfo> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut best: Option<SdkToolInfo> = None;
    let mut in_pkg = false;
    let mut cur_path = String::new();
    let mut cur_display = String::new();
    let mut cur_channel = String::new();
    let mut rev_major = 0u32;
    let mut rev_minor = 0u32;
    let mut rev_micro = 0u32;

    let mut in_archive = false;
    let mut cur_host_os = String::new();
    let mut cur_host_arch = String::new();
    let mut cur_url = String::new();
    let mut cur_size = 0u64;
    let mut cur_sha1: Option<String> = None;
    let mut best_archive: Option<(String, u64, Option<String>, u8)> = None;

    let mut tag_stack: Vec<String> = Vec::new();
    let mut buf = Vec::with_capacity(4096);

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "remotePackage" {
                    let mut p = String::new();
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"path" {
                            p = String::from_utf8_lossy(&attr.value).into_owned();
                        }
                    }
                    if p == package_path {
                        in_pkg = true;
                        cur_path = p;
                        cur_display.clear();
                        cur_channel.clear();
                        rev_major = 0;
                        rev_minor = 0;
                        rev_micro = 0;
                        best_archive = None;
                    }
                } else if in_pkg && name == "channelRef" {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"ref" {
                            cur_channel = String::from_utf8_lossy(&attr.value).into_owned();
                        }
                    }
                } else if in_pkg && name == "archive" {
                    in_archive = true;
                    cur_host_os.clear();
                    cur_host_arch.clear();
                    cur_url.clear();
                    cur_size = 0;
                    cur_sha1 = None;
                }
                tag_stack.push(name);
            }
            Ok(Event::Empty(ref e)) => {
                if in_pkg && e.local_name().as_ref() == b"channelRef" {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"ref" {
                            cur_channel = String::from_utf8_lossy(&attr.value).into_owned();
                        }
                    }
                }
            }
            Ok(Event::Text(ref e)) if in_pkg => {
                let text = e.decode().map(|c| c.into_owned()).unwrap_or_default();
                let cur_tag = tag_stack.last().map(String::as_str).unwrap_or("");
                let parent_tag = tag_stack
                    .len()
                    .checked_sub(2)
                    .and_then(|i| tag_stack.get(i))
                    .map(String::as_str)
                    .unwrap_or("");

                if in_archive {
                    match cur_tag {
                        "host-os" => cur_host_os = text,
                        "host-arch" => cur_host_arch = text,
                        "url" if parent_tag == "complete" => cur_url = text,
                        "size" if parent_tag == "complete" => {
                            cur_size = text.parse().unwrap_or(0);
                        }
                        "checksum" if parent_tag == "complete" && !text.is_empty() => {
                            cur_sha1 = Some(text.to_lowercase());
                        }
                        _ => {}
                    }
                } else {
                    match cur_tag {
                        "display-name" => cur_display = text,
                        "major" if parent_tag == "revision" => {
                            rev_major = text.parse().unwrap_or(0);
                        }
                        "minor" if parent_tag == "revision" => {
                            rev_minor = text.parse().unwrap_or(0);
                        }
                        "micro" if parent_tag == "revision" => {
                            rev_micro = text.parse().unwrap_or(0);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if in_pkg && name == "archive" && in_archive {
                    in_archive = false;
                    let os_ok = cur_host_os.is_empty() || cur_host_os == target_os;
                    // Exact arch match scores 2, arch-agnostic scores 1, mismatched arch rejected.
                    let arch_score = if cur_host_arch == target_arch {
                        2u8
                    } else if cur_host_arch.is_empty() {
                        1u8
                    } else {
                        0u8
                    };
                    if os_ok && arch_score > 0 && !cur_url.is_empty() {
                        let better = best_archive
                            .as_ref()
                            .is_none_or(|(_, _, _, prev_s)| arch_score > *prev_s);
                        if better {
                            best_archive = Some((
                                resolve_url(xml_url, &cur_url),
                                cur_size,
                                cur_sha1.clone(),
                                arch_score,
                            ));
                        }
                    }
                } else if in_pkg && name == "remotePackage" {
                    in_pkg = false;
                    if cur_channel.is_empty() || cur_channel == "channel-0" {
                        if let Some((archive_url, size, sha1, _)) = best_archive.take() {
                            let rev = (rev_major, rev_minor, rev_micro);
                            let better = best.as_ref().is_none_or(|prev| rev > prev.revision);
                            if better {
                                best = Some(SdkToolInfo {
                                    path: cur_path.clone(),
                                    display_name: if cur_display.is_empty() {
                                        cur_path.clone()
                                    } else {
                                        cur_display.clone()
                                    },
                                    revision: rev,
                                    archive_url,
                                    size,
                                    sha1,
                                });
                            }
                        }
                    }
                }
                tag_stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    best
}

fn write_sdk_tool_package_xml(dir: &Path, info: &SdkToolInfo) -> Result<(), String> {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<ns2:repository xmlns:ns2=\"http://schemas.android.com/repository/android/common/02\" xmlns:ns3=\"http://schemas.android.com/repository/android/generic/02\">\n\
  <localPackage path=\"{path}\" obsolete=\"false\">\n\
    <type-details xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"ns3:genericDetailsType\"/>\n\
    <revision><major>{maj}</major><minor>{min}</minor><micro>{mic}</micro></revision>\n\
    <display-name>{display}</display-name>\n\
  </localPackage>\n\
</ns2:repository>\n",
        path = info.path,
        maj = info.revision.0,
        min = info.revision.1,
        mic = info.revision.2,
        display = info
            .display_name
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
    );
    fs::write(dir.join("package.xml"), xml).map_err(error)
}

/// Download and install a core Android SDK tool (`cmdline-tools;latest`, `platform-tools`,
/// or `emulator`) directly from Google's official `repository2-3.xml` using 8 parallel
/// streams, SHA-1 verification, and pure-Rust ZIP extraction (zero Java required).
pub fn install_sdk_tool_fast(
    app: &tauri::AppHandle,
    sdk_path: &Path,
    package: &str,
) -> Result<bool, String> {
    let target_dir = match package {
        "cmdline-tools;latest" => sdk_path.join("cmdline-tools").join("latest"),
        "platform-tools" => sdk_path.join("platform-tools"),
        "emulator" => sdk_path.join("emulator"),
        _ => return Ok(false),
    };

    let ticket = library::CANCEL.load(Ordering::Relaxed);
    emit_progress(
        app,
        package,
        "resolving",
        0,
        0,
        0,
        0,
        NUM_CONNECTIONS,
        &format!("Resolving {package} from Google Android SDK repository…"),
    );

    let xml: String = run_async(async {
        let client = build_meta_client()?;
        let resp = client
            .get(SDK_REPO_XML_URL)
            .send()
            .await
            .map_err(|e| format!("Failed to reach Google Android SDK repository: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "Google Android SDK repository returned HTTP {}",
                resp.status()
            ));
        }
        resp.text()
            .await
            .map_err(|e| format!("Failed to read SDK repository manifest: {e}"))
    })?;
    let Some(info) = parse_sdk_repo_xml(
        &xml,
        SDK_REPO_XML_URL,
        host_os_tag(),
        host_arch_tag(),
        package,
    ) else {
        return Ok(false);
    };

    library::check(ticket)?;
    fs::create_dir_all(sdk_path).map_err(error)?;

    let dl_dir = sdk_path.join(".soalth-dl");
    fs::create_dir_all(&dl_dir).map_err(error)?;

    let required_space = info.size.saturating_mul(3).saturating_add(256 << 20);
    if let Ok(free) = fs2::available_space(&dl_dir) {
        if free < required_space {
            return Err(format!(
                "Insufficient disk space on SDK drive (need ~{}, available {})",
                format_mb(required_space),
                format_mb(free)
            ));
        }
    }

    let filename = info
        .archive_url
        .rsplit('/')
        .next()
        .unwrap_or("sdk-tool.zip");
    let part_path = dl_dir.join(format!("{}-{}.part", filename, std::process::id()));

    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _part_guard = TempGuard(part_path.clone());

    emit_progress(
        app,
        package,
        "downloading",
        1,
        0,
        info.size,
        0,
        NUM_CONNECTIONS,
        &format!(
            "Downloading {package} ({}) via {NUM_CONNECTIONS} threads…",
            format_mb(info.size)
        ),
    );

    let app_dl = app.clone();
    let pkg_dl = package.to_string();
    let fname_dl = filename.to_string();
    let (downloaded_bytes, used_threads) = run_async(async {
        download_file_parallel(
            &info.archive_url,
            info.size,
            &part_path,
            ticket,
            move |cur, total, speed, threads| {
                let dl_pct = cur
                    .saturating_mul(85)
                    .checked_div(total.max(1))
                    .unwrap_or(0)
                    .min(85) as u8;
                let speed_mb = speed as f64 / (1024.0 * 1024.0);
                let eta = format_eta(total.saturating_sub(cur), speed);
                let line = format!(
                    "{dl_pct}% • {} / {} • {:.1} MB/s ({threads}x) • ETA {eta} • {fname_dl}",
                    format_mb(cur),
                    format_mb(total),
                    speed_mb,
                );
                emit_progress(
                    &app_dl,
                    &pkg_dl,
                    "downloading",
                    dl_pct,
                    cur,
                    total,
                    speed,
                    threads,
                    &line,
                );
            },
        )
        .await
    })?;

    library::check(ticket)?;

    if let Some(expected_sha1) = &info.sha1 {
        let app_v = app.clone();
        let pkg_v = package.to_string();
        verify_sha1(&part_path, expected_sha1, ticket, move |cur, total| {
            let pct = 85
                + cur
                    .saturating_mul(5)
                    .checked_div(total.max(1))
                    .unwrap_or(0)
                    .min(5) as u8;
            let line = format!(
                "{pct}% • Verifying SHA-1 ({} / {})…",
                format_mb(cur),
                format_mb(total)
            );
            emit_progress(
                &app_v,
                &pkg_v,
                "verifying",
                pct,
                cur,
                total,
                0,
                used_threads,
                &line,
            );
        })?;
    }

    library::check(ticket)?;

    let parent_dir = target_dir.parent().ok_or("Invalid SDK target directory")?;
    fs::create_dir_all(parent_dir).map_err(error)?;
    let safe_name = package.replace(';', "-");
    let staging_dir = parent_dir.join(format!(".staging-{}-{}", safe_name, std::process::id()));
    let _ = fs::remove_dir_all(&staging_dir);

    struct DirGuard(PathBuf, bool);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
    let mut stage_guard = DirGuard(staging_dir.clone(), true);

    let app_ex = app.clone();
    let pkg_ex = package.to_string();
    extract_system_image_zip(&part_path, &staging_dir, ticket, move |cur, total| {
        let pct = 90
            + cur
                .saturating_mul(9)
                .checked_div(total.max(1))
                .unwrap_or(0)
                .min(9) as u8;
        let line = format!(
            "{pct}% • Extracting {pkg_ex} ({} / {})…",
            format_mb(cur),
            format_mb(total)
        );
        emit_progress(
            &app_ex,
            &pkg_ex,
            "extracting",
            pct,
            cur,
            total,
            0,
            used_threads,
            &line,
        );
    })?;

    write_sdk_tool_package_xml(&staging_dir, &info)?;
    record_android_sdk_license(sdk_path);

    let _ = fs::remove_file(&part_path);
    let _ = fs::remove_dir(&dl_dir);

    if target_dir.exists() {
        let backup = parent_dir.join(format!(".old-{}-{}", safe_name, std::process::id()));
        let _ = fs::remove_dir_all(&backup);
        library::rename_retry(&target_dir, &backup)?;
        if let Err(e) = library::rename_retry(&staging_dir, &target_dir) {
            let _ = library::rename_retry(&backup, &target_dir);
            return Err(e);
        }
        let _ = fs::remove_dir_all(&backup);
    } else {
        library::rename_retry(&staging_dir, &target_dir)?;
    }
    stage_guard.1 = false;

    crate::sdk::invalidate_image_cache();

    emit_progress(
        app,
        package,
        "done",
        100,
        downloaded_bytes,
        downloaded_bytes,
        0,
        used_threads,
        &format!("100% • Installed {package}."),
    );
    Ok(true)
}

/// 1-click installer for all missing core Android SDK components (`cmdline-tools;latest`,
/// `platform-tools`, and `emulator`) into `sdk_path` using the 8-thread native downloader.
pub fn install_full_sdk_fast(
    app: &tauri::AppHandle,
    sdk_path: &Path,
) -> Result<Vec<String>, String> {
    fs::create_dir_all(sdk_path).map_err(error)?;
    let mut installed = Vec::new();
    let checks: [(&str, bool); 3] = [
        (
            "cmdline-tools;latest",
            crate::sdk::check_sdk_tools(sdk_path).is_ok(),
        ),
        (
            "platform-tools",
            crate::sdk::get_adb_path(sdk_path).is_file(),
        ),
        (
            "emulator",
            crate::sdk::get_emulator_path(sdk_path).is_file(),
        ),
    ];
    for (pkg, already_ok) in checks {
        if already_ok {
            continue;
        }
        let ok = install_sdk_tool_fast(app, sdk_path, pkg)?;
        if !ok {
            return Err(format!("Could not find {pkg} in Google SDK repository"));
        }
        installed.push(pkg.to_string());
    }
    Ok(installed)
}
