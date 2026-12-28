use crate::adb_bridge;
use crate::sdk;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FingerprintProfile {
    pub name: String,
    pub brand: String,
    pub model: String,
    pub manufacturer: String,
    pub device: String,
    pub fingerprint: String,
    pub dpi: u16,
    pub resolution_w: u16,
    pub resolution_h: u16,
    // ── Identity / SIM — optional, default to empty string ──
    #[serde(default)]
    pub imei: String,
    #[serde(default)]
    pub imei2: String,
    #[serde(default)]
    pub meid: String,
    #[serde(default)]
    pub phone_number: String,
    #[serde(default)]
    pub sim_operator: String,
    #[serde(default)]
    pub sim_operator_name: String,
    #[serde(default)]
    pub sim_country: String,
    #[serde(default)]
    pub sim_serial: String,
}

pub fn list_profiles(profiles_dir: &std::path::Path) -> Vec<FingerprintProfile> {
    let mut profiles = Vec::new();
    if let Ok(entries) = fs::read_dir(profiles_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    // Strip UTF-8 BOM — Windows tools (PowerShell Out-File, some editors) add it.
                    let content = content.strip_prefix('\u{FEFF}').unwrap_or(&content);
                    if let Ok(p) = serde_json::from_str::<FingerprintProfile>(content) {
                        profiles.push(p);
                    }
                }
            }
        }
    }
    profiles
}

fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.contains(['/', '\\', ':']) {
        return Err("Invalid profile name".into());
    }
    Ok(())
}
pub fn save_profile(
    profiles_dir: &std::path::Path,
    profile: &FingerprintProfile,
) -> Result<(), String> {
    check_name(&profile.name)?;
    let path = profiles_dir.join(format!(
        "{}.json",
        profile.name.to_lowercase().replace(' ', "_")
    ));
    if path.exists() {
        return Err("Profile already exists".into());
    }
    crate::device::atomic(
        &path,
        &serde_json::to_vec_pretty(profile).map_err(crate::device::error)?,
    )
}
pub fn delete_profile(profiles_dir: &std::path::Path, name: &str) -> Result<(), String> {
    check_name(name)?;
    let filename = format!("{}.json", name.to_lowercase().replace(' ', "_"));
    let path = profiles_dir.join(filename);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("Failed to delete profile: {}", e))
    } else {
        Err(format!("Profile '{}' not found", name))
    }
}

/// Derived identity fields parsed from an Android build fingerprint
/// (`brand/product/device:release/id/incremental:type/tags`).
struct DerivedBuildProps {
    product_name: String,
    version_release: String,
    build_id: String,
    version_incremental: String,
    build_type: String,
    build_tags: String,
}

fn parse_fingerprint(fp: &str) -> Option<DerivedBuildProps> {
    let parts: Vec<&str> = fp.split('/').collect();
    if parts.len() != 6 {
        return None;
    }
    let device_release: Vec<&str> = parts[2].split(':').collect();
    let incremental_type: Vec<&str> = parts[4].split(':').collect();
    if device_release.len() < 2 || incremental_type.len() < 2 {
        return None;
    }
    Some(DerivedBuildProps {
        product_name: parts[1].to_string(),
        version_release: device_release[1].to_string(),
        build_id: parts[3].to_string(),
        version_incremental: incremental_type[0].to_string(),
        build_type: incremental_type[1].to_string(),
        build_tags: parts[5].to_string(),
    })
}

/// Build the full boot-time `ro.*` property list for build.prop persistence.
/// Identity props only — plus the emulator tells that ARE patchable:
/// `ro.build.product` (AVD default `emulator64_arm64`) is build.prop-level and
/// verified to persist across reboot. `ro.board.platform` (AVD leaves it empty)
/// does NOT stick via build.prop on ranchu images (property context), but the
/// same list feeds `apply_to_device`'s Magisk resetprop path, which sets it at
/// runtime. Neither selects the primary HAL variant, so changing them is safe.
/// NOTE: `ro.hardware` (AVD `ranchu`) is NOT included — it comes from the
/// kernel cmdline (`androidboot.hardware`) and cannot be overridden via
/// build.prop or `-qemu -append`; it needs a custom kernel/ramdisk.
pub fn boot_props(profile: &FingerprintProfile) -> Vec<(String, String)> {
    let mut props: Vec<(String, String)> = Vec::new();
    let mut push = |k: &str, v: &str| {
        if !v.is_empty() {
            props.push((k.to_string(), v.to_string()));
        }
    };

    push("ro.product.brand", &profile.brand);
    push("ro.product.model", &profile.model);
    push("ro.product.manufacturer", &profile.manufacturer);
    push("ro.product.device", &profile.device);
    push("ro.build.fingerprint", &profile.fingerprint);
    push("ro.build.product", &profile.device);
    // AVD leaves ro.board.platform empty (a tell); real devices always set it.
    // Use the manufacturer (matches the reference emulator's runtime value).
    push("ro.board.platform", &profile.manufacturer);

    if let Some(d) = parse_fingerprint(&profile.fingerprint) {
        push("ro.product.name", &d.product_name);
        push("ro.build.version.release", &d.version_release);
        push("ro.build.version.release_or_codename", &d.version_release);
        push("ro.build.id", &d.build_id);
        push("ro.build.version.incremental", &d.version_incremental);
        push("ro.build.type", &d.build_type);
        push("ro.build.tags", &d.build_tags);
    }

    props
}

/// Map the fingerprint's Android release to its API level (Android 10..18 → 29..38).
/// Used to keep the system image's API level consistent with the spoofed
/// fingerprint — a mismatch between SDK_INT and the fingerprint release is a
/// detection signal, so the image is chosen to match the profile.
pub fn api_level(profile: &FingerprintProfile) -> Option<u8> {
    let release = profile
        .fingerprint
        .split_once(':')?
        .1
        .split('/')
        .next()?
        .to_owned();
    match release.as_str() {
        "10" => Some(29),
        "11" => Some(30),
        "12" => Some(31),
        "12L" => Some(32),
        "13" => Some(33),
        "14" => Some(34),
        "15" => Some(35),
        "16" => Some(36),
        "17" => Some(37),
        "18" => Some(38),
        _ => None,
    }
}

/// Persist the full spoofed identity into /system/build.prop so it is present
/// from first boot on every subsequent launch (no runtime resetprop needed).
/// Requires a writable /system (`-writable-system` + `adb root` + `adb remount`).
/// Returns the number of properties written.
pub fn patch_build_prop_identity(
    sdk_path: &std::path::Path,
    serial: &str,
    profile: &FingerprintProfile,
) -> Result<usize, String> {
    let props = boot_props(profile);
    let raw = adb_bridge::shell(sdk_path, serial, "cat /system/build.prop")?;
    let content = raw.replace("\r\n", "\n").replace("\r", "\n");

    let mut new_lines: Vec<String> = Vec::new();
    let mut handled: Vec<String> = Vec::new();
    let mut patched = 0usize;

    for line in content.lines() {
        let trimmed = line.trim();
        let mut replaced = false;
        for (key, value) in &props {
            if trimmed.starts_with(&format!("{}=", key)) {
                new_lines.push(format!("{}={}", key, value));
                handled.push(key.clone());
                patched += 1;
                replaced = true;
                break;
            }
        }
        if !replaced {
            new_lines.push(line.to_string());
        }
    }

    // Append any identity props not already present in build.prop.
    for (key, value) in &props {
        if !handled.contains(key) {
            new_lines.push(format!("{}={}", key, value));
            patched += 1;
        }
    }

    let new_content = new_lines.join("\n");
    let adb = sdk::get_adb_path(sdk_path);
    let tmp_local = std::env::temp_dir().join(format!(
        "soalth_build_{}.prop",
        serial.replace([':', '/', '\\'], "_")
    ));
    std::fs::write(&tmp_local, new_content.as_bytes()).map_err(|e| e.to_string())?;
    sdk::new_command(&adb)
        .args([
            "-s",
            serial,
            "push",
            &tmp_local.to_string_lossy(),
            "/sdcard/build.prop",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    adb_bridge::shell(
        sdk_path,
        serial,
        "cp /sdcard/build.prop /system/build.prop && chmod 644 /system/build.prop && rm /sdcard/build.prop",
    )?;
    let _ = std::fs::remove_file(&tmp_local);
    Ok(patched)
}

/// Root + remount + persist identity to build.prop (best-effort wrapper).
pub fn persist_identity(
    sdk_path: &std::path::Path,
    serial: &str,
    profile: &FingerprintProfile,
) -> Result<usize, String> {
    let _ = adb_bridge::adb_root(sdk_path, serial);
    let _ = sdk::new_command(sdk::get_adb_path(sdk_path))
        .args(["-s", serial, "remount"])
        .output();
    let writable = adb_bridge::shell(sdk_path, serial, "test -w /system && echo 1 || echo 0")
        .map(|o| o.trim() == "1")
        .unwrap_or(false);
    if !writable {
        return Err("system not writable (adb remount failed)".into());
    }
    patch_build_prop_identity(sdk_path, serial, profile)
}

/// Apply mutable identity properties to a running device (requires root).
/// ro.product.* properties are immutable (from system image) — NOT applied.
/// Returns a per-field summary: which props applied and which failed.
pub fn apply_to_device(
    sdk_path: &std::path::Path,
    serial: &str,
    profile: &FingerprintProfile,
) -> Result<String, String> {
    // Restart adbd as root (google_apis images only; Magisk `su` is the fallback)
    let _ = adb_bridge::adb_root(sdk_path, serial);
    let use_magisk = adb_bridge::has_magisk(sdk_path, serial);

    // (label, prop, value) — only non-empty fields are attempted
    let mut attempts: Vec<(&str, String, String)> = Vec::new();
    let mut push = |label: &'static str, prop: &str, value: &str| {
        if !value.is_empty() {
            attempts.push((label, prop.to_string(), value.to_string()));
        }
    };

    // Mutable identity props (plain setprop; reset on reboot)
    push("IMEI", "persist.radio.imei", &profile.imei);
    push("IMEI2", "persist.radio.imei2", &profile.imei2);
    push("MEID", "persist.radio.meid", &profile.meid);
    push(
        "Phone number",
        "gsm.sim.phone_number",
        &profile.phone_number,
    );
    push(
        "Operator numeric",
        "gsm.sim.operator.numeric",
        &profile.sim_operator,
    );
    push(
        "Operator numeric (global)",
        "gsm.operator.numeric",
        &profile.sim_operator,
    );
    push(
        "Operator name",
        "gsm.sim.operator.alpha",
        &profile.sim_operator_name,
    );
    push(
        "Operator name (global)",
        "gsm.operator.alpha",
        &profile.sim_operator_name,
    );
    push(
        "SIM country",
        "gsm.sim.operator.iso-country",
        &profile.sim_country,
    );
    push(
        "Operator country",
        "gsm.operator.iso-country",
        &profile.sim_country,
    );
    push("SIM serial", "gsm.sim.serial", &profile.sim_serial);

    // Full ro.* identity — derived from the fingerprint via boot_props().
    // Immutable on stock images; Magisk resetprop overrides them in memory.
    if use_magisk {
        for (prop, value) in boot_props(profile) {
            attempts.push(("Identity", prop, value));
        }
    }

    let mut applied = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for (label, prop, value) in &attempts {
        let result = if use_magisk {
            adb_bridge::magisk_resetprop(sdk_path, serial, prop, value)
        } else {
            adb_bridge::setprop(sdk_path, serial, prop, value)
        };
        match result {
            Ok(()) => applied += 1,
            Err(e) => failed.push(format!("{}: {}", label, e)),
        }
    }

    // Persist the identity into /system/build.prop so it survives reboot (best-effort).
    let persist_note = match persist_identity(sdk_path, serial, profile) {
        Ok(n) => format!("; persisted {} props to build.prop", n),
        Err(_) => String::new(),
    };

    if applied == 0 && !failed.is_empty() {
        return Err(format!("Identity apply failed: {}", failed.join("; ")));
    }
    if failed.is_empty() {
        Ok(format!(
            "Applied {} identity properties{}",
            applied, persist_note
        ))
    } else {
        Ok(format!(
            "Applied {}/{} identity properties{}. Failed: {}",
            applied,
            applied + failed.len(),
            persist_note,
            failed.join("; ")
        ))
    }
}

/// Stable per-AVD identity (seeded once at creation and persisted in the device library).
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct DeviceIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imei: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imei2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iccid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imsi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sim_operator_alpha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sim_operator_numeric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mnc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth_mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brand: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
}

impl DeviceIdentity {
    pub fn is_empty(&self) -> bool {
        self.imei.is_none()
            && self.imei2.is_none()
            && self.meid.is_none()
            && self.phone_number.is_none()
            && self.iccid.is_none()
            && self.imsi.is_none()
            && self.sim_operator_alpha.is_none()
            && self.sim_operator_numeric.is_none()
            && self.carrier_name.is_none()
            && self.mcc.is_none()
            && self.mnc.is_none()
            && self.iso_country.is_none()
            && self.android_id.is_none()
            && self.wifi_mac.is_none()
            && self.bluetooth_mac.is_none()
            && self.bluetooth_name.is_none()
            && self.device_name.is_none()
            && self.serial.is_none()
            && self.model.is_none()
            && self.brand.is_none()
            && self.manufacturer.is_none()
            && self.device.is_none()
            && self.fingerprint.is_none()
            && self.timezone.is_none()
            && self.locale.is_none()
            && self.latitude.is_none()
            && self.longitude.is_none()
    }

    /// True when the identity needs read-only `ro.*` build properties patched into build.prop.
    pub fn has_build_props(&self) -> bool {
        self.fingerprint.is_some()
            || self.model.is_some()
            || self.brand.is_some()
            || self.manufacturer.is_some()
            || self.device.is_some()
            || self.carrier_name.is_some()
    }
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn take_override(args: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        let raw = args
            .get("identity")
            .and_then(|o| o.get(k))
            .or_else(|| args.get(k));
        let s = match raw? {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn take_override_f64(args: &Value, keys: &[&str]) -> Option<f64> {
    for &k in keys {
        let raw = args
            .get("identity")
            .and_then(|o| o.get(k))
            .or_else(|| args.get(k));
        let Some(raw) = raw else { continue };
        if let Some(n) = raw.as_f64() {
            return Some(n);
        }
        if let Some(n) = raw.as_str().and_then(|s| s.trim().parse::<f64>().ok()) {
            return Some(n);
        }
    }
    None
}

fn digits_only(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn hex_only(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && hex_only(p))
}

fn is_safe_text(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 96
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '"' | '\'' | '`' | '$' | '\\' | '|' | '&' | ';' | '<' | '>'
                )
        })
}

fn is_locale(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.is_empty() || parts.len() > 3 {
        return false;
    }
    let lang = parts[0];
    if !(lang.len() == 2 || lang.len() == 3) || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    parts[1..].iter().all(|p| {
        (p.len() == 2 && p.bytes().all(|b| b.is_ascii_alphabetic()))
            || (p.len() == 3 && digits_only(p))
            || (p.len() == 4 && p.bytes().all(|b| b.is_ascii_alphabetic()))
    })
}

fn is_timezone(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('/')
        && !s.contains("//")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
}

fn country_from_locale(locale: &str) -> Option<String> {
    let region = locale.split('-').nth(1)?;
    (region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| region.to_ascii_lowercase())
}

fn carrier_for_country(iso: &str) -> (&'static str, &'static str, &'static str) {
    match iso {
        "ca" => ("302", "720", "Rogers"),
        "gb" => ("234", "15", "Vodafone UK"),
        "vn" => ("452", "04", "Viettel"),
        "jp" => ("440", "10", "NTT docomo"),
        "kr" => ("450", "05", "SK Telecom"),
        "cn" => ("460", "00", "China Mobile"),
        "tw" => ("466", "89", "Taiwan Mobile"),
        "tr" => ("286", "01", "Turkcell"),
        "de" => ("262", "01", "Telekom.de"),
        "fr" => ("208", "01", "Orange"),
        "au" => ("505", "01", "Telstra"),
        "in" => ("404", "45", "Airtel"),
        "sg" => ("525", "01", "Singtel"),
        "th" => ("520", "03", "AIS"),
        "id" => ("510", "10", "Telkomsel"),
        "my" => ("502", "12", "Maxis"),
        "ph" => ("515", "02", "Globe"),
        "hk" => ("454", "00", "CSL"),
        "br" => ("724", "10", "Vivo"),
        "mx" => ("334", "020", "Telcel"),
        "es" => ("214", "07", "Movistar"),
        "it" => ("222", "10", "TIM"),
        "nl" => ("204", "08", "KPN"),
        "ru" => ("250", "01", "MTS"),
        "sa" => ("420", "01", "STC"),
        "ae" => ("424", "02", "Etisalat"),
        _ => ("310", "260", "T-Mobile"),
    }
}

fn calling_code(iso: &str) -> &'static str {
    match iso {
        "ca" => "1",
        "gb" => "44",
        "vn" => "84",
        "jp" => "81",
        "kr" => "82",
        "cn" => "86",
        "tw" => "886",
        "tr" => "90",
        "de" => "49",
        "fr" => "33",
        "au" => "61",
        "in" => "91",
        "sg" => "65",
        "th" => "66",
        "id" => "62",
        "my" => "60",
        "ph" => "63",
        "hk" => "852",
        "br" => "55",
        "mx" => "52",
        "es" => "34",
        "it" => "39",
        "nl" => "31",
        "ru" => "7",
        "sa" => "966",
        "ae" => "971",
        _ => "1",
    }
}

fn timezone_for_country(iso: &str) -> &'static str {
    match iso {
        "us" => "America/New_York",
        "ca" => "America/Toronto",
        "gb" => "Europe/London",
        "vn" => "Asia/Ho_Chi_Minh",
        "jp" => "Asia/Tokyo",
        "kr" => "Asia/Seoul",
        "cn" => "Asia/Shanghai",
        "tw" => "Asia/Taipei",
        "tr" => "Europe/Istanbul",
        "de" => "Europe/Berlin",
        "fr" => "Europe/Paris",
        "au" => "Australia/Sydney",
        "in" => "Asia/Kolkata",
        "sg" => "Asia/Singapore",
        "th" => "Asia/Bangkok",
        "id" => "Asia/Jakarta",
        "my" => "Asia/Kuala_Lumpur",
        "ph" => "Asia/Manila",
        "hk" => "Asia/Hong_Kong",
        "br" => "America/Sao_Paulo",
        "mx" => "America/Mexico_City",
        "es" => "Europe/Madrid",
        "it" => "Europe/Rome",
        "nl" => "Europe/Amsterdam",
        "ru" => "Europe/Moscow",
        "sa" => "Asia/Riyadh",
        "ae" => "Asia/Dubai",
        _ => "UTC",
    }
}

fn locale_for_country(iso: &str) -> &'static str {
    match iso {
        "us" => "en-US",
        "ca" => "en-CA",
        "gb" => "en-GB",
        "vn" => "vi-VN",
        "jp" => "ja-JP",
        "kr" => "ko-KR",
        "cn" => "zh-CN",
        "tw" => "zh-TW",
        "tr" => "tr-TR",
        "de" => "de-DE",
        "fr" => "fr-FR",
        "au" => "en-AU",
        "in" => "en-IN",
        "sg" => "en-SG",
        "th" => "th-TH",
        "id" => "id-ID",
        "my" => "ms-MY",
        "ph" => "en-PH",
        "hk" => "zh-HK",
        "br" => "pt-BR",
        "mx" => "es-MX",
        "es" => "es-ES",
        "it" => "it-IT",
        "nl" => "nl-NL",
        "ru" => "ru-RU",
        "sa" => "ar-SA",
        "ae" => "ar-AE",
        _ => "en-US",
    }
}

fn iso_from_mcc(mcc: &str) -> Option<String> {
    let iso = match mcc {
        "310" | "311" | "312" | "313" | "316" => "us",
        "302" => "ca",
        "234" | "235" => "gb",
        "452" => "vn",
        "440" | "441" => "jp",
        "450" => "kr",
        "460" => "cn",
        "466" => "tw",
        "286" => "tr",
        "262" => "de",
        "208" => "fr",
        "505" => "au",
        "404" | "405" => "in",
        "525" => "sg",
        "520" => "th",
        "510" => "id",
        "502" => "my",
        "515" => "ph",
        "454" => "hk",
        "724" => "br",
        "334" => "mx",
        "214" => "es",
        "222" => "it",
        "204" => "nl",
        "250" => "ru",
        "420" => "sa",
        "424" => "ae",
        _ => return None,
    };
    Some(iso.to_string())
}

fn gen_digits<R: Rng>(rng: &mut R, n: usize, first_nonzero: bool) -> String {
    let mut out = String::with_capacity(n);
    for i in 0..n {
        let lo = if i == 0 && first_nonzero { 1 } else { 0 };
        out.push(char::from(b'0' + rng.gen_range(lo..=9)));
    }
    out
}

fn luhn_imei_check(first14: &str) -> char {
    let mut sum = 0u32;
    for (i, ch) in first14.chars().enumerate() {
        let mut d = ch.to_digit(10).unwrap_or(0);
        if i % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    char::from(b'0' + ((10 - (sum % 10)) % 10) as u8)
}

fn gen_imei<R: Rng>(rng: &mut R) -> String {
    let mut base = String::from("35");
    base.push_str(&gen_digits(rng, 12, false));
    let check = luhn_imei_check(&base);
    format!("{base}{check}")
}

fn gen_hex<R: Rng>(rng: &mut R, n: usize, upper: bool) -> String {
    (0..n)
        .map(|_| {
            let d = rng.gen_range(0u8..16);
            let c = char::from(if d < 10 { b'0' + d } else { b'a' + d - 10 });
            if upper {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect()
}

fn gen_mac<R: Rng>(rng: &mut R) -> String {
    loop {
        let bytes: [u8; 6] = rng.gen();
        let first = (bytes[0] & 0xfe) | 0x02;
        let mac = format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            first, bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
        );
        if mac != "02:15:b2:00:00:00" && mac != "01:00:00:bb:bb:bb" {
            return mac;
        }
    }
}

fn gen_serial<R: Rng>(rng: &mut R) -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ0123456789";
    (0..12)
        .map(|_| char::from(CHARS[rng.gen_range(0..CHARS.len())]))
        .collect()
}

fn gen_phone<R: Rng>(rng: &mut R, iso: &str) -> String {
    let code = calling_code(iso);
    if code == "1" {
        let areas = ["212", "415", "312", "646", "713", "305", "206"];
        let area = areas[rng.gen_range(0..areas.len())];
        format!(
            "+1{}{}{}",
            area,
            gen_digits(rng, 3, true),
            gen_digits(rng, 4, false)
        )
    } else {
        let n = if code.len() >= 3 { 8 } else { 9 };
        format!(
            "+{}{}{}",
            code,
            gen_digits(rng, 1, true),
            gen_digits(rng, n - 1, false)
        )
    }
}

fn validate_identity(id: &mut DeviceIdentity) -> Result<(), String> {
    if let Some(v) = &id.imei {
        if !digits_only(v) || v.len() != 15 {
            return Err("Invalid imei: expected 15 digits".into());
        }
    }
    if let Some(v) = &id.imei2 {
        if !digits_only(v) || v.len() != 15 {
            return Err("Invalid imei2: expected 15 digits".into());
        }
    }
    if let Some(v) = &mut id.meid {
        *v = v.to_ascii_uppercase();
        if !hex_only(v) || v.len() != 14 {
            return Err("Invalid meid: expected 14 hex digits".into());
        }
    }
    if let Some(v) = &id.iccid {
        if !digits_only(v) || !(18..=22).contains(&v.len()) {
            return Err("Invalid iccid: expected 18-22 digits".into());
        }
    }
    if let Some(v) = &id.imsi {
        if !digits_only(v) || !(14..=15).contains(&v.len()) {
            return Err("Invalid imsi: expected 14-15 digits".into());
        }
    }
    if let Some(v) = &id.sim_operator_numeric {
        if !digits_only(v) || !(5..=6).contains(&v.len()) {
            return Err("Invalid sim_operator_numeric: expected 5-6 digits (MCC+MNC)".into());
        }
    }
    if let Some(v) = &id.mcc {
        if !digits_only(v) || v.len() != 3 {
            return Err("Invalid mcc: expected 3 digits".into());
        }
    }
    if let Some(v) = &id.mnc {
        if !digits_only(v) || !(2..=3).contains(&v.len()) {
            return Err("Invalid mnc: expected 2-3 digits".into());
        }
    }
    if let Some(v) = &mut id.iso_country {
        *v = v.to_ascii_lowercase();
        if v.len() != 2 || !v.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err("Invalid iso_country: expected 2-letter ISO code (e.g. us)".into());
        }
    }
    if let Some(v) = &mut id.android_id {
        *v = v.to_ascii_lowercase();
        if !hex_only(v) || v.len() != 16 {
            return Err("Invalid android_id: expected 16 hex characters".into());
        }
    }
    for (label, mac) in [
        ("wifi_mac", &mut id.wifi_mac),
        ("bluetooth_mac", &mut id.bluetooth_mac),
    ] {
        if let Some(v) = mac {
            *v = v.to_ascii_lowercase();
            if !is_mac(v) {
                return Err(format!(
                    "Invalid {label}: expected colon-separated MAC like 02:11:22:33:44:55"
                ));
            }
        }
    }
    if let Some(v) = &mut id.phone_number {
        let cleaned: String = v
            .chars()
            .filter(|c| !matches!(c, ' ' | '-' | '(' | ')'))
            .collect();
        let has_plus = cleaned.starts_with('+');
        let body = cleaned.strip_prefix('+').unwrap_or(&cleaned);
        if cleaned.matches('+').count() > 1 || !digits_only(body) || !(5..=15).contains(&body.len())
        {
            return Err(
                "Invalid phone_number: expected E.164 style digits (e.g. +12125550123)".into(),
            );
        }
        *v = if has_plus || (body.len() == 11 && body.starts_with('1')) {
            format!("+{body}")
        } else {
            body.to_string()
        };
    }
    if let Some(v) = &mut id.locale {
        *v = v.replace('_', "-");
        if !is_locale(v) {
            return Err("Invalid locale: expected language-region like en-US or vi-VN".into());
        }
    }
    if let Some(v) = &id.timezone {
        if !is_timezone(v) {
            return Err("Invalid timezone: expected IANA zone like America/New_York or UTC".into());
        }
    }
    for (label, value) in [
        ("sim_operator_alpha", &id.sim_operator_alpha),
        ("carrier_name", &id.carrier_name),
        ("bluetooth_name", &id.bluetooth_name),
        ("device_name", &id.device_name),
        ("serial", &id.serial),
        ("model", &id.model),
        ("brand", &id.brand),
        ("manufacturer", &id.manufacturer),
        ("device", &id.device),
        ("fingerprint", &id.fingerprint),
    ] {
        if let Some(v) = value {
            if !is_safe_text(v) {
                return Err(format!("Invalid {label}: contains disallowed characters"));
            }
        }
    }
    if let Some(v) = &id.fingerprint {
        if parse_fingerprint(v).is_none() {
            return Err(
                "Invalid fingerprint: expected brand/product/device:release/id/incremental:type/tags"
                    .into(),
            );
        }
    }
    match (id.latitude, id.longitude) {
        (Some(lat), Some(lon)) => {
            if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                return Err(
                    "Coordinates out of range (latitude -90..90, longitude -180..180)".into(),
                );
            }
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err("Both latitude and longitude are required together".into());
        }
        (None, None) => {}
    }
    Ok(())
}

/// Resolve a profile by display name, brand-prefixed name, or sanitized filename.
/// Invalid names return the full list of valid profile names so agents can self-correct.
pub fn resolve_profile(
    profiles: &[FingerprintProfile],
    query: &str,
) -> Result<FingerprintProfile, String> {
    let q = query.trim();
    let q_lower = q.to_lowercase();
    let q_norm: String = q_lower
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !q.is_empty() {
        if let Some(p) = profiles.iter().find(|p| {
            let name = p.name.to_lowercase();
            let brand = p.brand.to_lowercase();
            let model = p.model.to_lowercase();
            let brand_name = format!("{brand} {name}");
            let brand_model = format!("{brand} {model}");
            let candidates = [name.clone(), brand_name, brand_model, p.model.to_string()];
            candidates.iter().any(|c| {
                let norm: String = c
                    .to_lowercase()
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                c.to_lowercase() == q_lower || norm == q_norm
            })
        }) {
            return Ok(p.clone());
        }
    }
    let mut names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
    names.sort_unstable();
    let matching: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| n.to_lowercase().contains(&q_lower))
        .collect();
    let hint = if !q.is_empty() && !matching.is_empty() {
        format!("Close matches: {}. ", matching.join(", "))
    } else {
        String::new()
    };
    Err(format!(
        "Unknown profile: '{q}'. {hint}Valid profiles ({}): {}",
        names.len(),
        names.join(", ")
    ))
}

/// Build a coherent, fully populated identity for a new device.
/// Explicit arguments override profile values; missing values are seeded randomly once and stored.
pub fn build_identity(
    profile: Option<&FingerprintProfile>,
    args: &Value,
    display_name: &str,
) -> Result<DeviceIdentity, String> {
    let mut rng = rand::thread_rng();
    let mut id = DeviceIdentity::default();

    if let Some(p) = profile {
        // Per-AVD hardware identifiers (IMEI/IMEI2/MEID) are seeded uniquely below so two
        // devices using the same profile never share the same identifier.
        id.phone_number = non_empty(&p.phone_number);
        id.sim_operator_numeric = non_empty(&p.sim_operator);
        id.sim_operator_alpha = non_empty(&p.sim_operator_name);
        id.carrier_name = non_empty(&p.sim_operator_name);
        id.iso_country = non_empty(&p.sim_country).map(|s| s.to_ascii_lowercase());
        id.iccid = non_empty(&p.sim_serial);
        id.model = non_empty(&p.model);
        id.brand = non_empty(&p.brand);
        id.manufacturer = non_empty(&p.manufacturer);
        id.device = non_empty(&p.device);
        id.fingerprint = non_empty(&p.fingerprint);
    }

    let phone_override = take_override(args, &["phone_number"]);
    if phone_override.is_some() {
        id.phone_number = phone_override.clone();
    }
    if let Some(v) = take_override(args, &["imei"]) {
        id.imei = Some(v);
    }
    if let Some(v) = take_override(args, &["imei2"]) {
        id.imei2 = Some(v);
    }
    if let Some(v) = take_override(args, &["meid"]) {
        id.meid = Some(v);
    }
    if let Some(v) = take_override(args, &["iccid", "sim_serial"]) {
        id.iccid = Some(v);
    }
    if let Some(v) = take_override(args, &["imsi"]) {
        id.imsi = Some(v);
    }
    if let Some(v) = take_override(args, &["sim_operator_alpha", "sim_operator_name"]) {
        id.sim_operator_alpha = Some(v);
    }
    if let Some(v) = take_override(args, &["sim_operator_numeric", "sim_operator"]) {
        id.sim_operator_numeric = Some(v);
    }
    if let Some(v) = take_override(args, &["carrier_name"]) {
        id.carrier_name = Some(v);
    }
    if let Some(v) = take_override(args, &["mcc"]) {
        id.mcc = Some(v);
    }
    if let Some(v) = take_override(args, &["mnc"]) {
        id.mnc = Some(v);
    }
    if let Some(v) = take_override(args, &["iso_country", "sim_country"]) {
        id.iso_country = Some(v.to_ascii_lowercase());
    }
    if let Some(v) = take_override(args, &["android_id"]) {
        id.android_id = Some(v);
    }
    if let Some(v) = take_override(args, &["wifi_mac"]) {
        id.wifi_mac = Some(v);
    }
    if let Some(v) = take_override(args, &["bluetooth_mac"]) {
        id.bluetooth_mac = Some(v);
    }
    if let Some(v) = take_override(args, &["bluetooth_name"]) {
        id.bluetooth_name = Some(v);
    }
    let device_name_override = take_override(args, &["device_name"]);
    if device_name_override.is_some() {
        id.device_name = device_name_override.clone();
    }
    if let Some(v) = take_override(args, &["serial"]) {
        id.serial = Some(v);
    }
    if let Some(v) = take_override(args, &["model"]) {
        id.model = Some(v);
    }
    if let Some(v) = take_override(args, &["brand"]) {
        id.brand = Some(v);
    }
    if let Some(v) = take_override(args, &["manufacturer"]) {
        id.manufacturer = Some(v);
    }
    if let Some(v) = take_override(args, &["device"]) {
        id.device = Some(v);
    }
    if let Some(v) = take_override(args, &["fingerprint"]) {
        id.fingerprint = Some(v);
    }
    let locale_override = take_override(args, &["locale"]).map(|v| v.replace('_', "-"));
    if locale_override.is_some() {
        id.locale = locale_override.clone();
    }
    if let Some(v) = take_override(args, &["timezone"]) {
        id.timezone = Some(v);
    }
    if let Some(lat) = take_override_f64(args, &["latitude", "lat"]) {
        id.latitude = Some(lat);
    }
    if let Some(lon) = take_override_f64(args, &["longitude", "lon"]) {
        id.longitude = Some(lon);
    }

    validate_identity(&mut id)?;

    // Derive missing build fields from an explicit fingerprint.
    if let Some(fp) = &id.fingerprint {
        if parse_fingerprint(fp).is_some() {
            let parts: Vec<&str> = fp.split('/').collect();
            if id.brand.is_none() && !parts[0].is_empty() {
                id.brand = Some(parts[0].to_string());
            }
            if id.device.is_none() {
                if let Some(dev) = parts.get(2).and_then(|p| p.split(':').next()) {
                    if !dev.is_empty() {
                        id.device = Some(dev.to_string());
                    }
                }
            }
        }
    }

    // Coherent country defaults: explicit > profile > locale region > MCC > US.
    if id.iso_country.is_none() {
        id.iso_country = locale_override
            .as_deref()
            .and_then(country_from_locale)
            .or_else(|| {
                id.sim_operator_numeric
                    .as_deref()
                    .and_then(|n| n.get(..3))
                    .and_then(iso_from_mcc)
            });
    }
    let iso = id.iso_country.clone().unwrap_or_else(|| "us".to_string());
    id.iso_country = Some(iso.clone());
    let (def_mcc, def_mnc, def_carrier) = carrier_for_country(&iso);

    if id.sim_operator_numeric.is_none() {
        id.sim_operator_numeric = Some(format!("{def_mcc}{def_mnc}"));
    }
    let numeric = id.sim_operator_numeric.clone().unwrap_or_default();
    if id.mcc.is_none() && numeric.len() >= 5 {
        id.mcc = Some(numeric[..3].to_string());
    }
    if id.mnc.is_none() && numeric.len() > 3 {
        id.mnc = Some(numeric[3..].to_string());
    }
    if id.sim_operator_alpha.is_none() {
        let default_numeric = format!("{def_mcc}{def_mnc}");
        id.sim_operator_alpha = Some(if numeric == default_numeric {
            def_carrier.to_string()
        } else {
            "Mobile".to_string()
        });
    }
    if id.carrier_name.is_none() {
        id.carrier_name = id.sim_operator_alpha.clone();
    }

    if id.locale.is_none() {
        id.locale = Some(locale_for_country(&iso).to_string());
    }
    if id.timezone.is_none() {
        let tz = locale_override
            .as_deref()
            .and_then(country_from_locale)
            .map(|c| timezone_for_country(&c).to_string())
            .unwrap_or_else(|| timezone_for_country(&iso).to_string());
        id.timezone = Some(tz);
    }

    // Keep the phone number coherent with the chosen country unless explicitly overridden.
    let code = calling_code(&iso);
    let matches_country = |phone: &str| {
        let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
        digits.starts_with(code) && (code != "1" || digits.len() == 11)
    };
    let phone_ok = id.phone_number.as_deref().is_some_and(matches_country);
    if phone_override.is_none() && !phone_ok {
        id.phone_number = Some(gen_phone(&mut rng, &iso));
    }

    if id.iccid.is_none() {
        id.iccid = Some(format!("89{}", gen_digits(&mut rng, 17, false)));
    }
    if id.imsi.is_none() {
        let mcc = id.mcc.clone().unwrap_or_else(|| def_mcc.to_string());
        let mnc = id.mnc.clone().unwrap_or_else(|| def_mnc.to_string());
        let prefix = format!("{mcc}{mnc}");
        let remaining = 15usize.saturating_sub(prefix.len());
        id.imsi = Some(format!(
            "{prefix}{}",
            gen_digits(&mut rng, remaining, false)
        ));
    }
    if id.imei.is_none() {
        id.imei = Some(gen_imei(&mut rng));
    }
    if id.imei2.is_none() {
        let mut second = gen_imei(&mut rng);
        while Some(&second) == id.imei.as_ref() {
            second = gen_imei(&mut rng);
        }
        id.imei2 = Some(second);
    }
    if id.meid.is_none() {
        id.meid = Some(gen_hex(&mut rng, 14, true));
    }
    if id.android_id.is_none() {
        id.android_id = Some(gen_hex(&mut rng, 16, false));
    }
    if id.wifi_mac.is_none() {
        id.wifi_mac = Some(gen_mac(&mut rng));
    }
    if id.bluetooth_mac.is_none() {
        let mut bt = gen_mac(&mut rng);
        while Some(&bt) == id.wifi_mac.as_ref() {
            bt = gen_mac(&mut rng);
        }
        id.bluetooth_mac = Some(bt);
    }
    if id.serial.is_none() {
        id.serial = Some(gen_serial(&mut rng));
    }
    let default_name = id
        .model
        .clone()
        .or_else(|| non_empty(display_name))
        .unwrap_or_else(|| "Android".to_string());
    if id.bluetooth_name.is_none() {
        id.bluetooth_name = Some(default_name.clone());
    }
    if id.device_name.is_none() {
        id.device_name = Some(default_name);
    }
    // Final validation of all generated values.
    validate_identity(&mut id)?;
    Ok(id)
}

fn remote_script(sdk: &Path, serial: &str, name: &str, script: &str) -> Result<String, String> {
    let local = std::env::temp_dir().join(format!(
        "soalth_{}_{}.sh",
        name,
        serial.replace([':', '/', '\\'], "_")
    ));
    fs::write(&local, script.as_bytes()).map_err(|e| e.to_string())?;
    let remote = format!("/data/local/tmp/{name}");
    let pushed = adb_bridge::push(sdk, serial, &local.to_string_lossy(), &remote);
    let _ = fs::remove_file(&local);
    pushed?;
    let out = adb_bridge::shell(sdk, serial, &format!("sh {remote} 2>&1; rm -f {remote}"));
    out
}

fn adb_root_and_wait(sdk: &Path, serial: &str) {
    let _ = adb_bridge::adb_root(sdk, serial);
    for _ in 0..20 {
        if crate::emulator::adb(sdk, &["-s", serial, "shell", "echo", "1"], 3).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn wait_boot_completed(
    sdk: &Path,
    serial: &str,
    timeout_secs: u64,
    active: &dyn Fn() -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if !active() {
            return false;
        }
        if let Ok(out) = crate::emulator::adb(
            sdk,
            &["-s", serial, "shell", "getprop", "sys.boot_completed"],
            5,
        ) {
            if String::from_utf8_lossy(&out).trim() == "1" {
                return true;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    false
}

fn reboot_and_wait(sdk: &Path, serial: &str, active: &dyn Fn() -> bool) -> Result<(), String> {
    if !active() {
        return Err("Device stopped during identity provisioning".into());
    }
    crate::emulator::adb(sdk, &["-s", serial, "reboot"], 10)?;
    // Wait until the guest actually drops ADB so a stale `sys.boot_completed=1` is not
    // mistaken for the rebooted system finishing boot.
    let drop_deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < drop_deadline {
        if !active() {
            return Err("Device stopped during identity provisioning".into());
        }
        if crate::emulator::adb(
            sdk,
            &["-s", serial, "shell", "getprop", "sys.boot_completed"],
            2,
        )
        .is_err()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if !wait_boot_completed(sdk, serial, 180, active) {
        return Err("Device did not finish rebooting for identity provisioning".into());
    }
    adb_root_and_wait(sdk, serial);
    Ok(())
}

fn remount_raw(sdk: &Path, serial: &str) -> Result<String, String> {
    let out = sdk::new_command(sdk::get_adb_path(sdk))
        .args(["-s", serial, "remount"])
        .output()
        .map_err(|e| format!("ADB remount error: {e}"))?;
    Ok(format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

fn getprop(sdk: &Path, serial: &str, key: &str) -> String {
    crate::emulator::adb(sdk, &["-s", serial, "shell", "getprop", key], 5)
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default()
}

fn build_props_match(sdk: &Path, serial: &str, id: &DeviceIdentity) -> bool {
    let checks = [
        ("ro.product.model", &id.model),
        ("ro.product.brand", &id.brand),
        ("ro.product.manufacturer", &id.manufacturer),
        ("ro.product.device", &id.device),
        ("ro.build.fingerprint", &id.fingerprint),
        ("ro.carrier", &id.carrier_name),
    ];
    for (prop, expected) in checks {
        if let Some(v) = expected {
            if getprop(sdk, serial, prop) != v.trim() {
                return false;
            }
        }
    }
    true
}

pub fn build_prop_patch_script(id: &DeviceIdentity) -> String {
    let parsed = id.fingerprint.as_deref().and_then(parse_fingerprint);
    let product_name = parsed
        .as_ref()
        .map(|d| d.product_name.clone())
        .or_else(|| id.device.clone());
    let mut s = String::from("#!/system/bin/sh\n");
    s.push_str("replace_only() { f=\"$1\"; k=\"$2\"; v=\"$3\"; if [ -f \"$f\" ] && grep -q \"^$k=\" \"$f\"; then sed -i \"s|^$k=.*|$k=$v|\" \"$f\"; fi; }\n");
    s.push_str("patch_part() { f=\"$1\"; p=\"$2\"; fp=\"$3\"; [ -f \"$f\" ] || return 0;\n");
    if let Some(v) = &id.brand {
        s.push_str(&format!(
            "  replace_only \"$f\" \"ro.product.$p.brand\" \"{v}\"\n"
        ));
    }
    if let Some(v) = &id.model {
        s.push_str(&format!(
            "  replace_only \"$f\" \"ro.product.$p.model\" \"{v}\"\n"
        ));
    }
    if let Some(v) = &id.manufacturer {
        s.push_str(&format!(
            "  replace_only \"$f\" \"ro.product.$p.manufacturer\" \"{v}\"\n"
        ));
    }
    if let Some(v) = &id.device {
        s.push_str(&format!(
            "  replace_only \"$f\" \"ro.product.$p.device\" \"{v}\"\n"
        ));
    }
    if let Some(v) = &product_name {
        s.push_str(&format!(
            "  replace_only \"$f\" \"ro.product.$p.name\" \"{v}\"\n"
        ));
    }
    s.push_str("  if [ -n \"$fp\" ]; then replace_only \"$f\" \"$4\" \"$fp\"; fi\n}\n");
    for (file, part, fp_key) in [
        (
            "/system/build.prop",
            "system",
            "ro.system.build.fingerprint",
        ),
        (
            "/product/etc/build.prop",
            "product",
            "ro.product.build.fingerprint",
        ),
        (
            "/vendor/build.prop",
            "vendor",
            "ro.vendor.build.fingerprint",
        ),
        (
            "/vendor/odm/etc/build.prop",
            "odm",
            "ro.odm.build.fingerprint",
        ),
        (
            "/system_ext/etc/build.prop",
            "system_ext",
            "ro.system_ext.build.fingerprint",
        ),
    ] {
        let fp = id.fingerprint.as_deref().unwrap_or("");
        s.push_str(&format!(
            "patch_part \"{file}\" \"{part}\" \"{fp}\" \"{fp_key}\"\n"
        ));
    }
    if let Some(d) = &parsed {
        for (key, val) in [
            ("ro.build.id", Some(d.build_id.as_str())),
            (
                "ro.build.version.incremental",
                Some(d.version_incremental.as_str()),
            ),
            ("ro.build.type", Some(d.build_type.as_str())),
            ("ro.build.tags", Some(d.build_tags.as_str())),
            ("ro.build.version.release", Some(d.version_release.as_str())),
            (
                "ro.build.version.release_or_codename",
                Some(d.version_release.as_str()),
            ),
        ] {
            if let Some(v) = val {
                s.push_str(&format!(
                    "for f in /system/build.prop /product/etc/build.prop /vendor/build.prop /vendor/odm/etc/build.prop /system_ext/etc/build.prop; do replace_only \"$f\" \"{key}\" \"{v}\"; done\n"
                ));
            }
        }
    }
    if let Some(v) = &id.device {
        s.push_str(&format!(
            "for f in /system/build.prop /product/etc/build.prop /vendor/build.prop /vendor/odm/etc/build.prop /system_ext/etc/build.prop; do replace_only \"$f\" \"ro.build.product\" \"{v}\"; done\n"
        ));
    }
    if let Some(v) = &id.carrier_name {
        s.push_str(&format!(
            "for f in /vendor/build.prop /system/build.prop /product/etc/build.prop; do replace_only \"$f\" \"ro.carrier\" \"{v}\"; done\n"
        ));
    }
    if let Some(v) = &id.locale {
        s.push_str(&format!(
            "for f in /system/build.prop /product/etc/build.prop /vendor/build.prop; do replace_only \"$f\" \"ro.product.locale\" \"{v}\"; done\n"
        ));
    }
    s.push_str("sync\n");
    s
}

fn identity_runtime_script(id: &DeviceIdentity) -> String {
    let mut s = String::from("#!/system/bin/sh\n");
    let mut prop = |k: &str, v: &str| {
        s.push_str(&format!("setprop {k} '{v}' 2>/dev/null\n"));
    };
    if let Some(v) = &id.imei {
        prop("persist.radio.imei", v);
        prop("ril.gsm.imei", v);
    }
    if let Some(v) = &id.imei2 {
        prop("persist.radio.imei2", v);
    }
    if let Some(v) = &id.meid {
        prop("persist.radio.meid", v);
    }
    if let Some(v) = &id.iccid {
        prop("gsm.sim.serial", v);
        prop("persist.radio.iccid", v);
    }
    if let Some(v) = &id.imsi {
        prop("gsm.sim.imsi", v);
        prop("persist.radio.imsi", v);
    }
    if let Some(v) = &id.sim_operator_numeric {
        prop("gsm.sim.operator.numeric", v);
        prop("gsm.operator.numeric", v);
    }
    if let Some(v) = &id.sim_operator_alpha {
        prop("gsm.sim.operator.alpha", v);
        prop("gsm.operator.alpha", v);
    }
    if let Some(v) = &id.iso_country {
        prop("gsm.sim.operator.iso-country", v);
        prop("gsm.operator.iso-country", v);
    }
    if let Some(v) = &id.phone_number {
        prop("gsm.sim.phone_number", v);
    }
    if let Some(v) = &id.android_id {
        s.push_str(&format!(
            "settings put secure android_id '{v}' 2>/dev/null\n"
        ));
    }
    if let Some(v) = &id.timezone {
        s.push_str(&format!(
            "settings put global time_zone '{v}' 2>/dev/null\nsetprop persist.sys.timezone '{v}' 2>/dev/null\n"
        ));
    }
    if let Some(v) = &id.locale {
        s.push_str(&format!(
            "settings put system system_locales '{v}' 2>/dev/null\nsettings put system locale '{v}' 2>/dev/null\nsetprop persist.sys.locale '{v}' 2>/dev/null\nam broadcast -a android.intent.action.LOCALE_CHANGED >/dev/null 2>&1\n"
        ));
    }
    if let Some(v) = &id.device_name {
        s.push_str(&format!(
            "settings put global device_name '{v}' 2>/dev/null\nsetprop persist.sys.device_name '{v}' 2>/dev/null\n"
        ));
    }
    if let Some(v) = &id.bluetooth_name {
        s.push_str(&format!(
            "settings put secure bluetooth_name '{v}' 2>/dev/null\nsetprop persist.bluetooth.name '{v}' 2>/dev/null\n"
        ));
    }
    if let Some(v) = &id.bluetooth_mac {
        s.push_str(&format!(
            "settings put secure bluetooth_address '{v}' 2>/dev/null\nsetprop persist.bluetooth.bdaddr '{v}' 2>/dev/null\n"
        ));
    }
    if let Some(v) = &id.wifi_mac {
        s.push_str(&format!(
            "ip link set dev wlan0 down 2>/dev/null\nip link set dev wlan0 address '{v}' 2>/dev/null\nip link set dev wlan0 up 2>/dev/null\nsvc wifi enable 2>/dev/null\n"
        ));
    }
    if let (Some(lat), Some(lon)) = (id.latitude, id.longitude) {
        s.push_str(&format!(
            "settings put secure location_mode 3 2>/dev/null\ncmd location set-location-enabled true 2>/dev/null\ncmd location providers add-test-provider gps --requiresSatellite --supportsAltitude --supportsSpeed --supportsBearing 2>/dev/null\ncmd location providers set-test-provider-enabled gps true 2>/dev/null\ncmd location providers set-test-provider-location gps --location {lat},{lon} --accuracy 10 2>/dev/null\n"
        ));
    }
    let mut binds: Vec<String> = Vec::new();
    if let Some(v) = &id.phone_number {
        binds.push(format!("number:s:'{v}'"));
    }
    if let Some(v) = &id.carrier_name {
        binds.push(format!("display_name:s:'{v}'"));
        binds.push(format!("carrier_name:s:'{v}'"));
    }
    if let Some(v) = &id.iccid {
        binds.push(format!("icc_id:s:'{v}'"));
        binds.push(format!("card_id:s:'{v}'"));
    }
    if let Some(v) = &id.imsi {
        binds.push(format!("imsi:s:'{v}'"));
    }
    if let Some(v) = &id.mcc {
        binds.push(format!("mcc:s:'{v}'"));
        binds.push(format!("mcc_string:s:'{v}'"));
    }
    if let Some(v) = &id.mnc {
        binds.push(format!("mnc:s:'{v}'"));
        binds.push(format!("mnc_string:s:'{v}'"));
    }
    if let Some(v) = &id.iso_country {
        binds.push(format!("iso_country_code:s:'{v}'"));
    }
    if !binds.is_empty() {
        s.push_str(&format!(
            "content update --uri content://telephony/siminfo --where '1=1' --bind {} >/dev/null 2>&1\n",
            binds.join(" --bind ")
        ));
    }
    s.push_str("echo SOALTH_IDENTITY_OK\n");
    s
}

fn identity_summary(id: &DeviceIdentity) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (label, v) in [
        ("imei", &id.imei),
        ("meid", &id.meid),
        ("phone", &id.phone_number),
        ("imsi", &id.imsi),
        ("iccid", &id.iccid),
        ("carrier", &id.carrier_name),
        ("android_id", &id.android_id),
        ("wifi_mac", &id.wifi_mac),
        ("bluetooth_mac", &id.bluetooth_mac),
        ("serial", &id.serial),
        ("locale", &id.locale),
        ("timezone", &id.timezone),
    ] {
        if let Some(v) = v {
            parts.push(format!("{label}={v}"));
        }
    }
    if let (Some(lat), Some(lon)) = (id.latitude, id.longitude) {
        parts.push(format!("gps={lat},{lon}"));
    }
    parts.join(", ")
}

/// Apply mutable identity fields to an already-booted device (settings, properties, SIM DB, MAC, GPS).
pub fn apply_identity_runtime(
    sdk: &Path,
    serial: &str,
    id: &DeviceIdentity,
) -> Result<String, String> {
    if id.is_empty() {
        return Ok("No identity configured".into());
    }
    adb_root_and_wait(sdk, serial);
    let script = identity_runtime_script(id);
    let out = remote_script(sdk, serial, "soalth_identity.sh", &script)?;
    if !out.contains("SOALTH_IDENTITY_OK") {
        return Err(format!(
            "Identity runtime apply failed: {}",
            out.trim().lines().take(4).collect::<Vec<_>>().join(" | ")
        ));
    }
    if let (Some(lat), Some(lon)) = (id.latitude, id.longitude) {
        let _ = crate::extras::set_gps(sdk, serial, lat, lon);
    }
    Ok(identity_summary(id))
}

/// Provision an identity on a running device:
/// 1. Persist read-only `ro.*` build props into partition build.prop files (first boot with `-writable-system`
///    may reboot twice while verity is disabled and overlayfs is enabled).
/// 2. Apply mutable runtime identity after boot.
pub fn provision_identity(
    sdk: &Path,
    serial: &str,
    id: &DeviceIdentity,
    active: &dyn Fn() -> bool,
) -> Result<String, String> {
    if id.is_empty() {
        return Ok("No identity configured".into());
    }
    let mut notes: Vec<String> = Vec::new();
    if id.has_build_props() && !build_props_match(sdk, serial, id) {
        adb_root_and_wait(sdk, serial);
        let mut remount_out = remount_raw(sdk, serial).unwrap_or_default();
        let needs_reboot = remount_out.contains("Now reboot")
            || remount_out.contains("Verity disabled")
            || remount_out.contains("Successfully disabled verity");
        if needs_reboot {
            if !active() {
                return Err("Device stopped during identity provisioning".into());
            }
            reboot_and_wait(sdk, serial, active)?;
            remount_out = remount_raw(sdk, serial).unwrap_or_default();
        }
        let rw = remount_out.contains("Remounted")
            || remount_out.to_lowercase().contains("remount succeeded")
            || remount_out.contains("Using overlayfs");
        if rw {
            let script = build_prop_patch_script(id);
            let out = remote_script(sdk, serial, "soalth_patch_props.sh", &script)?;
            if !out.trim().is_empty() {
                notes.push(format!(
                    "patch output: {}",
                    out.trim().lines().next().unwrap_or("")
                ));
            }
            reboot_and_wait(sdk, serial, active)?;
            if build_props_match(sdk, serial, id) {
                notes.push("build props applied".into());
            } else {
                notes.push("build props patched but verification mismatch".into());
            }
        } else if adb_bridge::has_magisk(sdk, serial) {
            let mut applied = 0usize;
            for (k, v) in [
                ("ro.product.model", &id.model),
                ("ro.product.brand", &id.brand),
                ("ro.product.manufacturer", &id.manufacturer),
                ("ro.product.device", &id.device),
                ("ro.build.fingerprint", &id.fingerprint),
                ("ro.carrier", &id.carrier_name),
            ] {
                if let Some(v) = v {
                    if adb_bridge::magisk_resetprop(sdk, serial, k, v).is_ok() {
                        applied += 1;
                    }
                }
            }
            notes.push(format!("magisk resetprop applied {applied} props"));
        } else {
            notes.push(
                "build props skipped: system not writable (use google_apis image with -writable-system)"
                    .into(),
            );
        }
    } else if id.has_build_props() {
        notes.push("build props verified".into());
    }
    if !active() {
        return Err("Device stopped during identity provisioning".into());
    }
    wait_boot_completed(sdk, serial, 60, active);
    let summary = apply_identity_runtime(sdk, serial, id)?;
    notes.push(summary);
    Ok(notes.join("; "))
}
