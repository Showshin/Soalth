use crate::paths;
use crate::sdk;
use std::path::PathBuf;
use std::time::Duration;

pub fn shell(sdk_path: &std::path::Path, serial: &str, cmd: &str) -> Result<String, String> {
    shell_timeout(sdk_path, serial, cmd, Duration::from_secs(60))
}

pub fn shell_timeout(
    sdk_path: &std::path::Path,
    serial: &str,
    cmd: &str,
    timeout: Duration,
) -> Result<String, String> {
    let out = crate::emulator::adb_with_timeout(sdk_path, &["-s", serial, "shell", cmd], timeout)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Restart adbd as root (`adb -s <serial> root`). Best-effort on Play Store images.
pub fn adb_root(sdk_path: &std::path::Path, serial: &str) -> Result<String, String> {
    let out = crate::emulator::adb(sdk_path, &["-s", serial, "root"], 10)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub fn setprop(
    sdk_path: &std::path::Path,
    serial: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let escaped = value.replace('\'', "'\\''");
    shell(sdk_path, serial, &format!("setprop {} '{}'", key, escaped)).map(|_| ())
}

/// Returns true if Magisk (with `su`) is available on the device.
/// When Magisk is installed, `su -c 'magisk -v'` prints a version string.
pub fn has_magisk(sdk_path: &std::path::Path, serial: &str) -> bool {
    shell(sdk_path, serial, "su -c 'magisk -v'")
        .map(|o| o.trim().chars().any(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

/// Set a property via Magisk `resetprop` — works on any system image,
/// including read-only `ro.*` props that plain `setprop` cannot touch.
pub fn magisk_resetprop(
    sdk_path: &std::path::Path,
    serial: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let v = value.replace('"', "\\\"");
    shell(
        sdk_path,
        serial,
        &format!("su -c 'magisk resetprop {} \"{}\"'", key, v),
    )
    .map(|_| ())
}

/// Run a Magisk denylist CLI command (`enable`, `disable`, `add PKG [PROC]`, `ls`, `rm`).
pub fn magisk_denylist(
    sdk_path: &std::path::Path,
    serial: &str,
    args: &str,
) -> Result<String, String> {
    su_shell(sdk_path, serial, &format!("magisk --denylist {}", args))
}

/// Enable Zygisk in the Magisk database (DenyList enforcement is Zygisk-based
/// and does nothing without it). Writes the SQL to a temp script on-device to
/// avoid nested shell quoting issues with the SQL single quotes.
pub fn magisk_enable_zygisk(sdk_path: &std::path::Path, serial: &str) -> Result<(), String> {
    let script =
        "magisk --sqlite \"INSERT OR REPLACE INTO settings (key,value) VALUES ('zygisk',1)\"";
    let local = std::env::temp_dir().join("soalth_zygisk.sh");
    std::fs::write(&local, script).map_err(|e| e.to_string())?;
    let push_res = push(
        sdk_path,
        serial,
        &local.to_string_lossy(),
        "/data/local/tmp/soalth_zygisk.sh",
    );
    let _ = std::fs::remove_file(&local);
    push_res?;
    su_shell(sdk_path, serial, "sh /data/local/tmp/soalth_zygisk.sh").map(|_| ())
}

/// Install a Magisk module from a zip already pushed to the device.
pub fn magisk_install_module(
    sdk_path: &std::path::Path,
    serial: &str,
    remote_zip: &str,
) -> Result<String, String> {
    su_shell(
        sdk_path,
        serial,
        &format!("magisk --install-module {}", remote_zip),
    )
}

/// Run a command as root via Magisk `su`.
pub fn su_shell(sdk_path: &std::path::Path, serial: &str, cmd: &str) -> Result<String, String> {
    let escaped = cmd.replace('\'', "'\\''");
    shell(sdk_path, serial, &format!("su -c '{}'", escaped))
}

pub fn install_apk(
    sdk_path: &std::path::Path,
    serial: &str,
    apk_path: &str,
) -> Result<String, String> {
    install_apk_opts(sdk_path, serial, apk_path, true)
}

/// Install a single `.apk`, or all split APKs inside a `.apkm`/`.xapk` archive.
/// `replace = true` passes `-r` so an existing app keeps its data when signatures match.
pub fn install_apk_opts(
    sdk_path: &std::path::Path,
    serial: &str,
    apk_path: &str,
    replace: bool,
) -> Result<String, String> {
    let adb = sdk::get_adb_path(sdk_path);
    let lower = apk_path.to_ascii_lowercase();
    let output = if lower.ends_with(".xapk") || lower.ends_with(".apkm") {
        let file =
            std::fs::File::open(apk_path).map_err(|e| format!("Cannot open {apk_path}: {e}"))?;
        let mut archive =
            zip::ZipArchive::new(file).map_err(|e| format!("Invalid .xapk/.apkm archive: {e}"))?;
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut apks = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            if entry.is_dir()
                || !entry
                    .name()
                    .map_err(|e| e.to_string())?
                    .to_ascii_lowercase()
                    .ends_with(".apk")
            {
                continue;
            }
            let target = tmp.path().join(format!("split_{}.apk", apks.len()));
            let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
            apks.push(target.to_string_lossy().into_owned());
        }
        if apks.is_empty() {
            return Err("Archive contains no .apk files".into());
        }
        let mut args: Vec<String> = vec!["-s".into(), serial.into(), "install-multiple".into()];
        if replace {
            args.push("-r".into());
        }
        args.extend(apks);
        sdk::new_command(&adb)
            .args(&args)
            .output()
            .map_err(|e| format!("ADB error: {e}"))?
    } else {
        let mut cmd = sdk::new_command(&adb);
        cmd.args(["-s", serial, "install"]);
        if replace {
            cmd.arg("-r");
        }
        cmd.arg(apk_path)
            .output()
            .map_err(|e| format!("ADB error: {e}"))?
    };
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(format!(
            "ADB install failed ({}): {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
            String::from_utf8_lossy(&output.stdout).trim(),
        ))
    }
}

pub fn push(
    sdk_path: &std::path::Path,
    serial: &str,
    local: &str,
    remote: &str,
) -> Result<(), String> {
    let adb = sdk::get_adb_path(sdk_path);
    let output = sdk::new_command(&adb)
        .args(["-s", serial, "push", local, remote])
        .output()
        .map_err(|e| format!("ADB error: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}

/// Capture a PNG screenshot from the device into a local file.
pub fn screenshot(
    sdk_path: &std::path::Path,
    serial: &str,
    local_path: &str,
) -> Result<(), String> {
    let adb = sdk::get_adb_path(sdk_path);
    let output = sdk::new_command(&adb)
        .args(["-s", serial, "exec-out", "screencap", "-p"])
        .output()
        .map_err(|e| format!("ADB error: {}", e))?;
    if output.status.success() {
        std::fs::write(local_path, &output.stdout).map_err(|e| e.to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}

/// Configure Magisk root hiding end-to-end: enable Zygisk, enable DenyList,
/// hide root from Google Play Services / Play Store / GSF + the given packages,
/// and install NoHello (Zygisk trace hiding). A reboot is required afterward.
pub fn hide_root_core(
    sdk_path: &std::path::Path,
    serial: &str,
    packages: &[String],
) -> Result<String, String> {
    if !has_magisk(sdk_path, serial) {
        return Err("Magisk not detected — root with Magisk first".into());
    }
    magisk_enable_zygisk(sdk_path, serial)?;
    magisk_denylist(sdk_path, serial, "enable")?;

    let mut targets: Vec<(String, String)> = vec![
        (
            "com.google.android.gms".to_string(),
            "com.google.android.gms.unstable".to_string(),
        ),
        (
            "com.google.android.gms".to_string(),
            "com.google.android.gms".to_string(),
        ),
        (
            "com.android.vending".to_string(),
            "com.android.vending".to_string(),
        ),
        (
            "com.google.android.gsf".to_string(),
            "com.google.android.gsf".to_string(),
        ),
    ];
    for p in packages {
        let p = p.trim();
        if !p.is_empty() {
            targets.push((p.to_string(), p.to_string()));
        }
    }

    let mut added = 0usize;
    for (pkg, proc) in &targets {
        if magisk_denylist(sdk_path, serial, &format!("add {} {}", pkg, proc)).is_ok() {
            added += 1;
        }
    }

    // NoHello (Zygisk trace hiding) — best-effort.
    let res_dir = paths::resource_dir();
    let exe_dir = std::env::current_exe()
        .unwrap_or_default()
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from("../src-tauri/NoHello.zip"),
        PathBuf::from("src-tauri/NoHello.zip"),
        exe_dir.join("NoHello.zip"),
    ];
    if let Some(ref rd) = res_dir {
        candidates.push(rd.join("NoHello.zip"));
    }
    let nohello_note = match candidates.iter().find(|p| p.exists()) {
        Some(zip) => {
            let remote = "/data/local/tmp/NoHello.zip";
            match push(sdk_path, serial, &zip.to_string_lossy(), remote)
                .and_then(|_| magisk_install_module(sdk_path, serial, remote))
            {
                Ok(_) => "NoHello installed (hides Zygisk traces).".to_string(),
                Err(e) => format!("NoHello install failed: {}", e),
            }
        }
        None => "NoHello.zip not bundled — plain DenyList only.".to_string(),
    };

    let ls = magisk_denylist(sdk_path, serial, "ls").unwrap_or_default();
    Ok(format!(
        "Root hiding configured — {} denylist targets (Zygisk enabled). {}\n\
         ⚠️  REBOOT required: Zygisk + DenyList + NoHello take effect on next boot.\n\n{}",
        added, nohello_note, ls
    ))
}

pub fn pull(
    sdk_path: &std::path::Path,
    serial: &str,
    remote: &str,
    local: &str,
) -> Result<(), String> {
    let adb = sdk::get_adb_path(sdk_path);
    let output = sdk::new_command(&adb)
        .args(["-s", serial, "pull", remote, local])
        .output()
        .map_err(|e| format!("ADB error: {}", e))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).to_string())
    }
}
