use super::*;
use crate::api_server::AppState;
use std::fs;
fn fixture() -> (tempfile::TempDir, Device) {
    let tmp = tempfile::tempdir().unwrap();
    let d = Device {
        id: "alpha".into(),
        display_name: "Alpha".into(),
        avd_name: "soalth_alpha".into(),
        profile: None,
        fingerprint_profile: None,
        api_level: 31,
        status: "stopped".into(),
        port: 0,
        root_enabled: false,
        adb_enabled: true,
        writable_system: false,
        identity: Default::default(),
        created_at: "2026-12-14".into(),
    };
    let dir = tmp.path().join("alpha");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("config.ini"),
        "image.sysdir.1=system-images/android-31/google_apis/arm64-v8a\nhw.ramSize=2048\n",
    )
    .unwrap();
    (tmp, d)
}
fn state(dir: &std::path::Path) -> AppState {
    AppState {
        device_store: Arc::new(DeviceStore::new(dir.into()).unwrap()),
        emulator_store: Default::default(),
        config: Default::default(),
        proxy_store: Arc::new(ProxyStore::new(dir.join("proxy.json")).unwrap()),
        rec_store: Arc::new(RecordingStore::new()),
        app_handle: Mutex::new(None),
        identity_state: Arc::new(Mutex::new(std::collections::HashMap::new())),
    }
}
#[test]
fn corrupted_library_preserved() {
    let (tmp, _) = fixture();
    let f = tmp.path().join("devices.json");
    fs::write(&f, "{").unwrap();
    assert!(DeviceStore::new(tmp.path().into()).is_err());
    assert_eq!(fs::read_to_string(&f).unwrap(), "{");
    fs::write(&f, "{}").unwrap();
    assert!(DeviceStore::new(tmp.path().into()).is_ok());
}
#[test]
fn migration_once() {
    let (tmp, d) = fixture();
    let f = tmp.path().join("devices.json");
    let raw = json!({"alpha":d}).to_string();
    fs::write(&f, &raw).unwrap();
    {
        let s = state(tmp.path());
        assert_eq!(s.device("alpha").unwrap().api_level, 31);
        s.device_store.remove("alpha").unwrap();
    }
    assert!(state(tmp.path()).device_store.list().unwrap().is_empty());
    assert_eq!(fs::read_to_string(f).unwrap(), raw)
}
#[test]
fn library_lock() {
    let (tmp, _) = fixture();
    let _s = state(tmp.path());
    assert!(DeviceStore::new(tmp.path().into()).is_err())
}
#[test]
fn collisions() {
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    assert!(s.device_store.insert(&d).is_err());
    for name in ["Alpha", "---", "???", ""] {
        assert!(library::available(&s.device_store, name).is_err())
    }
}
#[test]
fn locked_device() {
    use fs2::FileExt;
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    let lock_path = tmp.path().join("alpha/multiinstance.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock_exclusive().unwrap();
    assert!(s.execute("delete", "alpha", Value::Null).is_err());
    assert!(s.device("alpha").is_ok());
    drop(lock_file);
}
#[test]
fn stale_multiinstance_lock_cleaned_up() {
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    // Simulate Windows Android Emulator leaving an unlocked 0-byte multiinstance.lock behind after clean stop.
    let lock_path = tmp.path().join("alpha/multiinstance.lock");
    fs::write(&lock_path, "").unwrap();
    assert!(lock_path.exists());
    // Must NOT block idle check, hardware edits, or deletion — and should remove the stale lock file.
    library::idle(&tmp.path().join("alpha")).unwrap();
    assert!(!lock_path.exists());
    fs::write(&lock_path, "").unwrap();
    s.execute("resources", "alpha", json!({"hw.ramSize": 3072}))
        .unwrap();
    assert!(!lock_path.exists());
}
#[test]
fn stale_lock_dir_with_dead_pid_cleaned_up() {
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    let lock_dir = tmp.path().join("alpha/hardware-qemu.ini.lock");
    fs::create_dir(&lock_dir).unwrap();
    fs::write(lock_dir.join("pid"), "99999999").unwrap();
    library::idle(&tmp.path().join("alpha")).unwrap();
    assert!(!lock_dir.exists());
}
#[test]
fn stop_dead_unresponsive_device_resets_cleanly() {
    let (tmp, mut d) = fixture();
    d.port = 5592;
    d.status = "unresponsive".into();
    let s = state(tmp.path());
    s.config.lock().unwrap().sdk_path = Some(tmp.path().to_string_lossy().into());
    s.device_store.insert(&d).unwrap();
    fs::write(tmp.path().join("alpha/multiinstance.lock"), "").unwrap();
    // Port 5592 is free & no process running: stop must succeed and reset to stopped/port 0
    // instead of looping on "Cannot verify device ownership".
    s.execute("stop", "alpha", Value::Null).unwrap();
    let updated = s.device("alpha").unwrap();
    assert_eq!(updated.status, "stopped");
    assert_eq!(updated.port, 0);
    assert!(!tmp.path().join("alpha/multiinstance.lock").exists());
}
#[test]
fn running_guard() {
    let (tmp, mut d) = fixture();
    d.port = 5554;
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    for op in [
        "clone",
        "delete",
        "start",
        "resources",
        "export",
        "optimize",
    ] {
        assert!(s.execute(op, "alpha", json!({"name":"other"})).is_err())
    }
}
#[test]
fn ports_reused() {
    let (_tmp, mut d) = fixture();
    let a = emulator::choose_with(&[], |p| p > 5554).unwrap();
    d.port = a;
    assert_ne!(a, emulator::choose_with(&[d], |p| p > 5554).unwrap());
    assert_eq!(a, emulator::choose_with(&[], |p| p > 5554).unwrap())
}
#[test]
fn settings_atomic() {
    let (tmp, _) = fixture();
    let path = tmp.path().join("cfg");
    let a = config::load(&path).unwrap();
    assert_eq!(a.api_token.len(), 64);
    assert_eq!(a.api_token, config::load(&path).unwrap().api_token);
    fs::write(&path, "bad").unwrap();
    assert!(config::load(&path).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "bad")
}
#[test]
fn hardware_validation_gpu_and_optimize() {
    let (tmp, mut d) = fixture();
    d.api_level = 34;
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    // Start with slow defaults: 1536M RAM + GPU disabled
    fs::write(
        tmp.path().join("alpha/config.ini"),
        "image.sysdir.1=system-images/android-34/google_apis/x86_64\nhw.ramSize=1536M\nhw.gpu.enabled=no\nhw.lcd.width=1440\n",
    )
    .unwrap();
    assert!(s
        .execute("resources", "alpha", json!({"hw.cpu.ncore":0}))
        .is_err());
    s.execute(
        "resources",
        "alpha",
        json!({"hw.ramSize":4096,"hw.gpu.mode":"auto"}),
    )
    .unwrap();
    let ini = fs::read_to_string(tmp.path().join("alpha/config.ini")).unwrap();
    assert!(ini.contains("hw.ramSize=4096M"));
    assert!(ini.contains("hw.gpu.enabled=yes"));
    assert!(ini.contains("hw.gpu.mode=auto"));

    s.execute("resources", "alpha", json!({"hw.gpu.mode":"off"}))
        .unwrap();
    let ini = fs::read_to_string(tmp.path().join("alpha/config.ini")).unwrap();
    assert!(ini.contains("hw.gpu.enabled=no"));

    // Optimize should restore GPU enabled + auto, trim bloated 4096M RAM down to lean 2048M + 2 CPU,
    // disable VirtualScene/audio/sdCard/unused sensors, and reclaim bloated default_boot RAM snapshot.
    let stale_snap = tmp.path().join("alpha/snapshots/default_boot");
    fs::create_dir_all(&stale_snap).unwrap();
    fs::write(stale_snap.join("ram.bin"), vec![0u8; 2 * 1024 * 1024]).unwrap();
    let opt_msg = s.execute("optimize", "alpha", Value::Null).unwrap();
    let ini = fs::read_to_string(tmp.path().join("alpha/config.ini")).unwrap();
    assert!(ini.contains("hw.ramSize=2048M"), "{ini}");
    assert!(ini.contains("hw.cpu.ncore=2"), "{ini}");
    assert!(ini.contains("vm.heapSize=256"), "{ini}");
    assert!(ini.contains("disk.cachePartition.size=64MB"), "{ini}");
    assert!(ini.contains("hw.gpu.enabled=yes"));
    assert!(ini.contains("hw.gpu.mode=auto"));
    assert!(ini.contains("hw.camera.back=none"));
    assert!(ini.contains("hw.audioInput=no"));
    assert!(ini.contains("hw.sdCard=no"));
    assert!(ini.contains("fastboot.forceFastBoot=yes"));
    assert!(ini.contains("fastboot.forceColdBoot=no"));
    assert!(!stale_snap.exists());
    assert!(opt_msg.as_str().unwrap().contains("freed 2.0 MB disk"));
}
#[test]
fn cancel_copy() {
    assert!(library::check(u64::MAX).is_err())
}
#[test]
fn profiles() {
    let profiles = fingerprint::list_profiles(&PathBuf::from("../profiles"));
    assert_eq!(profiles.len(), 78);
    assert!(profiles.iter().all(|p| fingerprint::api_level(p).is_some()));
    for level in 36..=38 {
        let found = profiles
            .iter()
            .any(|p| fingerprint::api_level(p) == Some(level));
        assert!(found, "missing bundled profile for API {level}");
    }
}
#[test]
fn package_selection() {
    assert!(service::package(
        "system-images;android-31;google_apis;arm64-v8a"
    ));
    assert!(!service::package("invalid"))
}
#[test]
fn preferences_saved() {
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    s.execute("edit", "alpha", json!({"name":"Test","favorite":true}))
        .unwrap();
    drop(s);
    let s = state(tmp.path());
    assert_eq!(s.device("alpha").unwrap().display_name, "Test");
    assert_eq!(
        s.device_store.preferences("alpha", None).unwrap()["favorite"],
        true
    )
}
#[test]
#[ignore = "Requires local ARM64 API 31 image, isolated AVD directory, and virtualization"]
fn real_boot() -> Res<()> {
    let temp = tempfile::tempdir().map_err(error)?;
    std::env::set_var("ANDROID_AVD_HOME", temp.path().join("registrations"));
    fs::create_dir_all(library::root()?).map_err(error)?;
    let s = state(temp.path());
    s.config.lock().unwrap().sdk_path = Some(
        sdk::detect_sdk()
            .ok_or("SDK missing")?
            .to_string_lossy()
            .into(),
    );
    s.execute(
        "create",
        "",
        json!({"name":"Smoke","api_level":31,"abi":"arm64-v8a","tag":"google_apis"}),
    )?;
    s.execute("clone", "smoke", json!({"name":"Copy"}))?;
    let archive = s.execute("export", "copy", json!({"path":temp.path()}))?;
    s.execute("import", "", json!({"path":archive,"name":"Restore"}))?;
    s.execute("delete", "copy", Value::Null)?;
    s.execute("start", "restore", json!({"headless":true}))?;
    let result = (|| -> Res<()> {
        let mut misses = Default::default();
        for _ in 0..80 {
            std::thread::sleep(std::time::Duration::from_secs(2));
            s.refresh(&mut misses)?;
            let d = s.device("restore")?;
            println!("{}", d.status);
            if d.status == "failed" {
                return Err("Spawn failed".into());
            }
            if d.status == "running" {
                let bytes = emulator::adb(
                    &s.sdk()?,
                    &[
                        "-s",
                        &format!("emulator-{}", d.port),
                        "exec-out",
                        "screencap",
                        "-p",
                    ],
                    10,
                )?;
                if !bytes.starts_with(b"\x89PNG") {
                    return Err("No frame".into());
                }
                let serial = format!("emulator-{}", d.port);
                extras::start_recording(&s.sdk()?, &serial, "restore", &s.rec_store)?;
                std::thread::sleep(std::time::Duration::from_secs(3));
                println!("Stopping recording");
                let mp4 = extras::stop_recording(
                    &s.sdk()?,
                    &serial,
                    "restore",
                    &s.rec_store,
                    temp.path(),
                )?;
                assert!(mp4.metadata().map_err(error)?.len() > 100);
                for action in ["save", "list", "load", "delete"] {
                    println!("Snapshot {action}");
                    let data = s.execute(
                        "snapshot",
                        "restore",
                        json!({"action":action,"name":"baseline"}),
                    )?;
                    println!("{action}: {data}");
                    if action == "list" && !data.to_string().contains("baseline") {
                        return Err("Snapshot missing".into());
                    }
                }
                return Ok(());
            }
        }
        Err("Boot timeout".into())
    })();
    if result.is_err() {
        s.rec_store.children.lock().unwrap().clear();
    }
    let stop = s.execute("stop", "restore", Value::Null);
    result?;
    stop?;
    Ok(())
}
#[test]
fn backup_contents_and_recovery() {
    let _guard = cancel_test_lock().blocking_read();
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    let ticket = library::CANCEL.load(std::sync::atomic::Ordering::Relaxed);
    library::auto_backup(&s.device_store, &d, ticket).unwrap();
    let files = library::files(&tmp.path().join(".backups"), true).unwrap();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(&files[0]).unwrap(),
    ));
    let targets: Vec<_> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().into_owned())
        .collect();
    assert!(targets.contains(&PathBuf::from("manifest.json")));
    assert!(targets.contains(&PathBuf::from("avd/config.ini")));
}
#[test]
fn no_ports_left() {
    assert!(emulator::choose_with(&[], |_| false).is_err())
}
#[test]
fn invalid_archive_rollback() {
    let (tmp, _) = fixture();
    let s = state(tmp.path());
    let path = tmp.path().join("invalid.tar.gz");
    fs::write(&path, "broken").unwrap();
    assert!(s
        .execute("import", "", json!({"path":path,"name":"invalid"}))
        .is_err());
    assert!(!tmp.path().join("invalid").exists());
    assert!(s.device_store.list().unwrap().is_empty())
}
#[test]
fn proxy_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("proxy.json");
    ProxyStore::new(f.clone())
        .unwrap()
        .save(
            "a",
            Some(ProxyConfig {
                host: "localhost".into(),
                port: 8000,
                enabled: true,
            }),
        )
        .unwrap();
    let store = ProxyStore::new(f.clone()).unwrap();
    assert_eq!(store.get("a").unwrap().port, 8000);
    store.save("a", None).unwrap();
    assert!(ProxyStore::new(f).unwrap().get("a").is_none())
}
fn api_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn cancel_test_lock() -> &'static tokio::sync::RwLock<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::RwLock<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::RwLock::new(()))
}

struct AvdHomeGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    restore: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl AvdHomeGuard {
    fn set(path: &std::path::Path) -> Self {
        Self::set_vars(&[("ANDROID_AVD_HOME", Some(path.as_os_str().to_os_string()))])
    }
    fn set_vars(vars: &[(&'static str, Option<std::ffi::OsString>)]) -> Self {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let lock = LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut restore = Vec::new();
        for (k, v) in vars {
            restore.push((*k, std::env::var_os(k)));
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        Self {
            _lock: lock,
            restore,
        }
    }
}

impl Drop for AvdHomeGuard {
    fn drop(&mut self) {
        for (k, old) in &self.restore {
            match old {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[actix_web::test]
async fn rest_contract() {
    use actix_web::{test, web, App};
    let _guard = api_test_lock().lock().await;
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    *api_server::API_TOKEN.lock().unwrap() = Some("test-only".into());
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(s))
            .configure(api_server::configure_routes),
    )
    .await;
    let get = || test::TestRequest::get().uri("/api/devices");
    assert!(!test::call_service(&app, get().to_request())
        .await
        .status()
        .is_success());
    let auth = |r: test::TestRequest| r.insert_header(("x-api-token", "test-only")).to_request();
    let data: Value = test::call_and_read_body_json(&app, auth(get())).await;
    assert_eq!(data[0]["id"], "alpha");
    let create = test::TestRequest::post()
        .uri("/api/devices")
        .set_json(json!({"name":"Alpha"}));
    assert_eq!(test::call_service(&app, auth(create)).await.status(), 400);
    let missing = test::TestRequest::delete().uri("/api/devices/missing");
    assert_eq!(test::call_service(&app, auth(missing)).await.status(), 404);
    let spec: Value = test::call_and_read_body_json(
        &app,
        auth(test::TestRequest::get().uri("/api/openapi.json")),
    )
    .await;
    assert_eq!(spec["info"]["version"], env!("CARGO_PKG_VERSION"));
    *api_server::API_TOKEN.lock().unwrap() = None;
}

#[cfg(unix)]
#[test]
fn mock_adb_reconnect_and_boot() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, device) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&device).unwrap();
    let tools = tmp.path().join("platform-tools");
    fs::create_dir(&tools).unwrap();
    let adb = tools.join("adb");
    fs::write(
        &adb,
        r#"#!/bin/sh
case "$*" in
 devices) echo 'emulator-5578 device';;
 *"emu avd name") echo soalth_alpha;;
 *"getprop sys.boot_completed") if test -f "$0.ready"; then echo 1; else echo 0; fi;;
 *) exit 2;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&adb, fs::Permissions::from_mode(0o700)).unwrap();
    s.config.lock().unwrap().sdk_path = Some(tmp.path().to_string_lossy().into());
    let mut misses = Default::default();
    s.refresh(&mut misses).unwrap();
    assert_eq!(s.device("alpha").unwrap().status, "booting");
    assert_eq!(s.device("alpha").unwrap().port, 5578);
    fs::write(adb.with_extension("ready"), "").unwrap();
    s.refresh(&mut misses).unwrap();
    assert_eq!(s.device("alpha").unwrap().status, "running");
    fs::write(&adb, "#!/bin/sh\nexit 1\n").unwrap();
    assert!(s.refresh(&mut misses).is_err());
    assert_eq!(s.device("alpha").unwrap().port, 5578);
}

#[test]
fn incomplete_mp4_is_never_reported_as_saved() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("partial.mp4");
    fs::write(&file, b"\0\0\0\x0cmdatDATA").unwrap();
    assert!(!extras::complete_mp4(&file).unwrap());
    fs::write(&file, b"\0\0\0\x0cmdatDATA\0\0\0\x0cmoovMETA").unwrap();
    assert!(extras::complete_mp4(&file).unwrap());
    fs::write(&file, b"\0\0\0\x0cmdatDATA\0\0\0\x0cmoovME").unwrap();
    assert!(!extras::complete_mp4(&file).unwrap())
}

#[test]
fn parse_google_sys_img_xml_extracts_archive_metadata() {
    let sample = r#"<?xml version="1.0" encoding="utf-8"?>
<sys-img:sdk-sys-img xmlns:sys-img="http://schemas.android.com/sdk/android/repo/sys-img2/03" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <remotePackage path="system-images;android-35;google_apis;x86_64">
    <type-details xsi:type="sys-img:sysImgDetailsType">
      <api-level>35</api-level>
      <tag><id>google_apis</id><display>Google APIs</display></tag>
      <abi>x86_64</abi>
    </type-details>
    <revision><major>9</major></revision>
    <display-name>Google APIs Intel x86_64 Atom System Image</display-name>
    <uses-license ref="android-sdk-license" />
    <channelRef ref="channel-0" />
    <archives>
      <archive>
        <complete>
          <size>1738815903</size>
          <checksum type="sha1">0103e6dab21290c4b9d16550a3ce99476f884eef</checksum>
          <url>x86_64-35_r09.zip</url>
        </complete>
      </archive>
    </archives>
  </remotePackage>
</sys-img:sdk-sys-img>"#;
    let parsed = downloader::parse_sys_img_xml(
        sample,
        "https://dl.google.com/android/repository/sys-img/google_apis/sys-img2-3.xml",
    );
    assert_eq!(parsed.len(), 1);
    let p = &parsed[0];
    assert_eq!(p.api_level, 35);
    assert_eq!(p.tag, "google_apis");
    assert_eq!(p.abi, "x86_64");
    assert_eq!(p.revision, (9, 0, 0));
    assert_eq!(p.size, 1738815903);
    assert_eq!(
        p.sha1.as_deref(),
        Some("0103e6dab21290c4b9d16550a3ce99476f884eef")
    );
    assert_eq!(
        p.archive_url,
        "https://dl.google.com/android/repository/sys-img/google_apis/x86_64-35_r09.zip"
    );
}

#[test]
fn extract_system_image_zip_strips_top_dir() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("img.zip");
    {
        let file = fs::File::create(&zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("x86_64/source.properties", opts).unwrap();
        zw.write_all(b"SystemImage.TagDisplay=Google APIs\n")
            .unwrap();
        zw.start_file("x86_64/data/local.prop", opts).unwrap();
        zw.write_all(b"ro.test=1\n").unwrap();
        zw.finish().unwrap();
    }
    let _guard = cancel_test_lock().blocking_read();
    let out = tmp.path().join("extracted");
    let ticket = library::CANCEL.load(std::sync::atomic::Ordering::Relaxed);
    downloader::extract_system_image_zip(&zip_path, &out, ticket, |_, _| {}).unwrap();
    assert!(out.join("source.properties").is_file());
    assert_eq!(
        fs::read_to_string(out.join("data/local.prop")).unwrap(),
        "ro.test=1\n"
    );
}

#[tokio::test]
async fn parallel_range_downloader_reassembles_8_chunks_identically() {
    use actix_web::{web, App, HttpRequest, HttpResponse, HttpServer};
    // 5 MB deterministic payload (> 4 MB threshold so 8 parallel Range threads activate)
    let payload: Vec<u8> = (0..(5 * 1024 * 1024))
        .map(|i| ((i * 31 + 17) & 0xFF) as u8)
        .collect();
    let data = std::sync::Arc::new(payload.clone());
    let data_head = data.clone();
    let data_get = data.clone();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = HttpServer::new(move || {
        let dh = data_head.clone();
        let dg = data_get.clone();
        App::new()
            .route(
                "/image.zip",
                web::method(actix_web::http::Method::HEAD).to(move || {
                    let len = dh.len();
                    async move {
                        HttpResponse::Ok()
                            .insert_header(("Accept-Ranges", "bytes"))
                            .insert_header(("Content-Length", len.to_string()))
                            .finish()
                    }
                }),
            )
            .route(
                "/image.zip",
                web::get().to(move |req: HttpRequest| {
                    let bytes = dg.clone();
                    async move {
                        if let Some(hdr) = req.headers().get("range").and_then(|v| v.to_str().ok())
                        {
                            if let Some(spec) = hdr.strip_prefix("bytes=") {
                                if let Some((s, e)) = spec.split_once('-') {
                                    let start: usize = s.parse().unwrap_or(0);
                                    let end: usize =
                                        e.parse().unwrap_or(bytes.len() - 1).min(bytes.len() - 1);
                                    let slice = bytes[start..=end].to_vec();
                                    return HttpResponse::PartialContent()
                                        .insert_header((
                                            "Content-Range",
                                            format!("bytes {start}-{end}/{}", bytes.len()),
                                        ))
                                        .body(slice);
                                }
                            }
                        }
                        HttpResponse::Ok().body(bytes.as_ref().clone())
                    }
                }),
            )
    })
    .listen(listener)
    .unwrap()
    .run();

    let srv_handle = server.handle();
    tokio::spawn(server);

    let _guard = cancel_test_lock().read().await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out.part");
    let ticket = library::CANCEL.load(std::sync::atomic::Ordering::Relaxed);
    let url = format!("http://{addr}/image.zip");
    let (n, threads) = downloader::download_file_parallel(
        &url,
        payload.len() as u64,
        &dest,
        ticket,
        |_, _, _, _| {},
    )
    .await
    .unwrap();

    srv_handle.stop(true).await;

    assert_eq!(threads, 8);
    assert_eq!(n as usize, payload.len());
    assert_eq!(fs::read(&dest).unwrap(), payload);
}

fn avd_env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[test]
fn native_avd_creation_is_instant_and_writes_optimal_config() {
    let _env_guard = avd_env_lock().lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let sdk = tmp.path().join("sdk");
    let img_dir = sdk.join("system-images/android-35/google_apis/x86_64");
    fs::create_dir_all(&img_dir).unwrap();
    fs::write(
        img_dir.join("source.properties"),
        "Pkg.Revision=9\nSystemImage.TagDisplay=Google APIs\n",
    )
    .unwrap();

    let devices_dir = tmp.path().join("devices");
    fs::create_dir_all(&devices_dir).unwrap();
    // Point ANDROID_AVD_HOME to tmp so we don't touch the user's real ~/.android/avd
    let avd_home = tmp.path().join("avd_home");
    fs::create_dir_all(&avd_home).unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);

    let hw = avd_manager::HardwareOptions {
        ram_mb: Some(4096),
        cpu_cores: Some(4),
        disk_gb: Some(6),
        gpu_mode: Some("auto".into()),
    };
    let dev = avd_manager::create_avd(
        &sdk,
        "fast_test_dev",
        "Fast Test",
        35,
        None,
        "x86_64",
        "google_apis",
        None,
        Some(1080),
        Some(2400),
        Some(420),
        true,
        &hw,
        None,
        None,
        &devices_dir,
    )
    .unwrap();

    assert_eq!(dev.id, "fast_test_dev");
    assert_eq!(dev.api_level, 35);
    let ini = fs::read_to_string(devices_dir.join("fast_test_dev/config.ini")).unwrap();
    assert!(ini.contains("hw.ramSize=4096M"));
    assert!(ini.contains("hw.gpu.enabled=yes"));
    assert!(ini.contains("hw.gpu.mode=auto"));
    assert!(ini.contains("fastboot.forceFastBoot=yes"));
    assert!(ini.contains("image.sysdir.1=system-images/android-35/google_apis/x86_64/"));
    let ptr = fs::read_to_string(avd_home.join("soalth_fast_test_dev.ini")).unwrap();
    assert!(ptr.contains("target=android-35"));
}

#[actix_web::test]
async fn mcp_streamable_http_full_lifecycle() {
    use actix_web::{test, web, App};
    let _guard = api_test_lock().lock().await;
    let (tmp, d) = fixture();
    let s = state(tmp.path());
    s.device_store.insert(&d).unwrap();
    *api_server::API_TOKEN.lock().unwrap() = Some("mcp-secret-token".into());

    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(s))
            .configure(api_server::configure_routes),
    )
    .await;

    // 1. Unauthenticated POST & GET must return 401 Unauthorized
    let unauth = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .set_json(json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .to_request(),
    )
    .await;
    assert_eq!(unauth.status(), 401);

    let unauth_get =
        test::call_service(&app, test::TestRequest::get().uri("/mcp").to_request()).await;
    assert_eq!(unauth_get.status(), 401);

    // 2. GET /mcp discovery with Authorization: Bearer token
    let info: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::get()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .to_request(),
    )
    .await;
    assert_eq!(info["name"], "soalth");
    assert_eq!(info["transport"], "streamable-http");
    assert_eq!(info["toolsCount"], 29);
    assert_eq!(info["resourcesCount"], 4);
    assert_eq!(info["promptsCount"], 2);

    // 3. initialize handshake returns protocolVersion + Mcp-Session-Id header
    let init_resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "1.0" }
                }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(init_resp.status(), 200);
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .expect("Mcp-Session-Id header missing")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(session_id.len(), 32);
    let init_body: Value = test::read_body_json(init_resp).await;
    assert_eq!(init_body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init_body["result"]["serverInfo"]["name"], "soalth");

    // 4. notifications/initialized returns 202 Accepted with empty body
    let notif_resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .insert_header(("Mcp-Session-Id", session_id.as_str()))
            .set_json(json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .to_request(),
    )
    .await;
    assert_eq!(notif_resp.status(), 202);

    // 5. tools/list returns all 29 tools with valid inputSchema (using x-api-token header too)
    let tools_body: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("x-api-token", "mcp-secret-token"))
            .set_json(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .to_request(),
    )
    .await;
    let tools = tools_body["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 29);
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));

    // 6. tools/call -> list_devices & get_device
    let list_body: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "list_devices", "arguments": {} }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(list_body["result"]["isError"], false);
    assert_eq!(list_body["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        list_body["result"]["structuredContent"]["devices"][0]["id"],
        "alpha"
    );

    let dev_body: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "get_device", "arguments": { "id": "alpha" } }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(dev_body["result"]["isError"], false);
    assert_eq!(
        dev_body["result"]["structuredContent"]["resources"]["hw.ramSize"],
        "2048"
    );

    // 7. tools/call on stopped device returns isError=true cleanly (not 500)
    let stopped_err: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "tap", "arguments": { "id": "alpha", "x": 100, "y": 200 } }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(stopped_err["result"]["isError"], true);
    assert!(stopped_err["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("must be running"));

    // 8. resources/list & resources/read (soalth://devices & soalth://workspace & soalth://openapi)
    let res_list: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({"jsonrpc":"2.0","id":6,"method":"resources/list"}))
            .to_request(),
    )
    .await;
    assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 4);

    let res_read: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "resources/read",
                "params": { "uri": "soalth://devices" }
            }))
            .to_request(),
    )
    .await;
    assert!(res_read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"alpha\""));

    // 9. prompts/list & prompts/get
    let prompt_get: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "prompts/get",
                "params": { "name": "inspect-app-screen", "arguments": { "device_id": "alpha" } }
            }))
            .to_request(),
    )
    .await;
    assert!(prompt_get["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("ui_tree"));

    // 10. Batch JSON-RPC request & unknown tool error
    let batch: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .set_json(json!([
                {"jsonrpc":"2.0","id":9,"method":"ping"},
                {"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"does_not_exist"}}
            ]))
            .to_request(),
    )
    .await;
    assert_eq!(batch.as_array().unwrap().len(), 2);
    assert_eq!(batch[0]["result"], json!({}));
    assert_eq!(batch[1]["error"]["code"], -32602);

    // 11. DELETE /mcp tears down session cleanly
    let del_resp = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer mcp-secret-token"))
            .insert_header(("Mcp-Session-Id", session_id.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(del_resp.status(), 204);

    *api_server::API_TOKEN.lock().unwrap() = None;
}

#[test]
fn mcp_input_sanitizers_and_validators() {
    assert_eq!(
        mcp::format_adb_input_text("hello world").unwrap(),
        "hello%sworld"
    );
    assert_eq!(mcp::format_adb_input_text("a&b;c").unwrap(), "a\\&b\\;c");
    assert_eq!(
        mcp::format_adb_input_text("User@Gmail.com! #1").unwrap(),
        "User@Gmail.com\\!%s\\#1"
    );
    assert!(mcp::format_adb_input_text("").is_err());
    assert!(mcp::format_adb_input_text("bad\nline").is_err());

    assert_eq!(mcp::normalize_keyevent("back").unwrap(), "KEYCODE_BACK");
    assert_eq!(
        mcp::normalize_keyevent("KEYCODE_HOME").unwrap(),
        "KEYCODE_HOME"
    );
    assert_eq!(mcp::normalize_keyevent("26").unwrap(), "26");
    assert!(mcp::normalize_keyevent("BACK;rm -rf").is_err());

    assert_eq!(
        mcp::validate_open_url("myapp://profile/42?tab=info").unwrap(),
        "myapp://profile/42?tab=info"
    );
    assert!(mcp::validate_open_url("not-a-url").is_err());
    assert!(mcp::validate_open_url("https://a.com';id").is_err());
}

#[test]
fn mcp_ui_tree_parser_screenshot_metadata_and_package_detection() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
    <hierarchy rotation="0">
      <node text="Theme" resource-id="com.chess:id/theme" class="android.widget.TextView" package="com.chess" checkable="false" checked="false" clickable="false" bounds="[10,20][110,80]">
        <node text="Sound" content-desc="Sound toggle" resource-id="com.chess:id/sound" class="android.widget.Switch" package="com.chess" checkable="true" checked="true" clickable="true" bounds="[0,100][200,200]" />
      </node>
    </hierarchy>"#;
    let nodes = mcp::parse_ui_nodes(xml);
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0].center(), (60, 50));
    assert_eq!(nodes[0].to_json()["bounds"]["right"], 110);
    assert_eq!(nodes[1].resource_id, "com.chess:id/sound");
    assert!(nodes[1].clickable && nodes[1].checkable && nodes[1].checked);
    assert_eq!(mcp::filter_ui_nodes(nodes.clone(), "", true).len(), 1);
    assert_eq!(
        mcp::filter_ui_nodes(nodes.clone(), "theme|switch", false).len(),
        2
    );
    assert_eq!(
        mcp::filter_ui_nodes(nodes, "sound toggle", false)[0].text,
        "Sound"
    );
    assert_eq!(
        mcp::parse_bounds("[10,20][110,80]"),
        Some((10, 20, 110, 80))
    );

    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&[0u8; 8]);
    png.extend_from_slice(&900u32.to_be_bytes());
    png.extend_from_slice(&1950u32.to_be_bytes());
    assert_eq!(mcp::png_dimensions(&png), Some((900, 1950)));
    assert_eq!(mcp::png_dimensions(b"not-a-png"), None);

    let before = mcp::parse_package_paths(
        "package:/data/app/a/base.apk=com.one\npackage:/data/app/b/base.apk=com.two\n",
    );
    let after_update = mcp::parse_package_paths(
        "package:/data/app/a/base.apk=com.one\npackage:/data/app/b2/base.apk=com.two\n",
    );
    assert_eq!(
        mcp::detect_installed_package(Some(&before), Some(&after_update)).as_deref(),
        Some("com.two")
    );
    let after_new = mcp::parse_package_paths(
        "package:/data/app/a/base.apk=com.one\npackage:/data/app/b/base.apk=com.two\npackage:/data/app/c/base.apk=com.three\n",
    );
    assert_eq!(
        mcp::detect_installed_package(Some(&before), Some(&after_new)).as_deref(),
        Some("com.three")
    );
    assert_eq!(mcp::detect_installed_package(Some(&before), None), None);
}

#[test]
fn parse_avd_name_skips_daemon_and_ok_banners() {
    assert_eq!(
        emulator::parse_avd_name(
            "* daemon not running; starting now at tcp:5037\r\n* daemon started successfully\r\nsoalth_testchess\r\nOK\r\n"
        )
        .as_deref(),
        Some("soalth_testchess")
    );
    assert_eq!(
        emulator::parse_avd_name("Android Console: type 'help'\nOK\n"),
        None
    );
    assert_eq!(emulator::parse_avd_name("KO: missing auth\n"), None);
}

#[cfg(unix)]
#[test]
fn booting_device_never_drops_to_offline_and_recovers_via_getprop_fallback() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, mut device) = fixture();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    device.port = port;
    device.status = "starting".into();
    let s = state(tmp.path());
    s.device_store.insert(&device).unwrap();

    let tools = tmp.path().join("platform-tools");
    fs::create_dir(&tools).unwrap();
    let adb = tools.join("adb");
    let state_file = tmp.path().join("adb_mode");
    fs::write(&state_file, "offline").unwrap();
    fs::write(
        &adb,
        format!(
            r#"#!/bin/sh
mode=$(cat "{}")
case "$*" in
  devices)
    if [ "$mode" = "offline" ]; then
      echo "emulator-{port} offline"
    else
      echo "emulator-{port} device"
    fi
    ;;
  *"emu avd name")
    # Simulate Windows console auth mismatch failing emu avd name
    echo "KO: missing authentication"
    exit 1
    ;;
  *"getprop ro.boot.qemu.avd_name")
    if [ "$mode" = "ready" ]; then echo "soalth_alpha"; else exit 1; fi
    ;;
  *"getprop sys.boot_completed")
    if [ "$mode" = "ready" ]; then echo "1"; else echo "0"; fi
    ;;
  "reconnect offline")
    exit 0
    ;;
  *) exit 1;;
esac
"#,
            state_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&adb, fs::Permissions::from_mode(0o700)).unwrap();
    s.config.lock().unwrap().sdk_path = Some(tmp.path().to_string_lossy().into());

    let mut misses = Default::default();
    // Simulate > 60 ticks while ADB reports offline (previously flipped to "offline" at tick 61).
    for _ in 0..70 {
        s.refresh(&mut misses).unwrap();
        assert_eq!(s.device("alpha").unwrap().status, "booting");
    }

    // Now ADB comes online as `device` and boots; `emu avd name` still fails,
    // so `getprop ro.boot.qemu.avd_name` fallback must identify the device and mark it running.
    fs::write(&state_file, "ready").unwrap();
    s.refresh(&mut misses).unwrap();
    assert_eq!(s.device("alpha").unwrap().status, "running");
    assert_eq!(s.device("alpha").unwrap().port, port);
    drop(listener);
}

#[cfg(unix)]
#[test]
fn offline_device_start_recovers_and_reports_immediate_emulator_crash() {
    use std::os::unix::fs::PermissionsExt;
    let _env_guard = avd_env_lock().lock().unwrap();
    let (tmp, mut device) = fixture();
    device.port = 5620;
    device.status = "offline".into();

    let avd_home = tmp.path().join("avd_home");
    fs::create_dir_all(&avd_home).unwrap();
    let ptr = avd_home.join("soalth_alpha.ini");
    fs::write(
        &ptr,
        format!(
            "avd.ini.encoding=UTF-8\npath={}\ntarget=android-31\n",
            tmp.path().join("alpha").display()
        ),
    )
    .unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);

    let emu_dir = tmp.path().join("emulator");
    fs::create_dir_all(&emu_dir).unwrap();
    let emu_bin = emu_dir.join("emulator");
    // Simulate an emulator that immediately crashes with a virtualization error.
    fs::write(
        &emu_bin,
        "#!/bin/sh\necho 'ERROR | x86_64 emulation currently requires hardware acceleration (WHPX/KVM).' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&emu_bin, fs::Permissions::from_mode(0o700)).unwrap();

    let s = state(tmp.path());
    s.config.lock().unwrap().sdk_path = Some(tmp.path().to_string_lossy().into());
    s.device_store.insert(&device).unwrap();

    // Starting an `offline` device must NOT fail with "Already active";
    // it must clean up, spawn, detect the immediate crash, reset port to 0, and return the real error.
    let err = s
        .execute("start", "alpha", json!({"headless": true}))
        .unwrap_err();
    assert!(!err.contains("Already active"), "unexpected error: {err}");
    assert!(err.contains("WHPX/KVM"), "expected log reason, got: {err}");
    let after = s.device("alpha").unwrap();
    assert_eq!(after.port, 0);
    assert_eq!(after.status, "failed");
}

#[cfg(unix)]
#[test]
fn shutdown_all_stops_running_emulators_and_resets_state_cleanly() {
    let _guard = cancel_test_lock().blocking_write();
    let (tmp, mut device) = fixture();
    device.port = 5624;
    device.status = "running".into();
    let s = state(tmp.path());
    s.device_store.insert(&device).unwrap();
    let lock_file = tmp.path().join("alpha/multiinstance.lock");
    fs::write(&lock_file, "").unwrap();

    // Track a real long-running child process to verify shutdown_all terminates & reaps it.
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    s.emulator_store.processes.lock().unwrap().insert(
        "alpha".into(),
        emulator::TrackedChild {
            child,
            pid,
            port: 0,
            quickboot_fp: String::new(),
        },
    );

    s.shutdown_all(None);
    // Idempotent second call must return immediately.
    s.shutdown_all(None);

    assert!(s.emulator_store.processes.lock().unwrap().is_empty());
    assert!(!library::pid_alive(pid));
    let after = s.device("alpha").unwrap();
    assert_eq!(after.status, "stopped");
    assert_eq!(after.port, 0);
    assert!(!lock_file.exists());
    assert!(s
        .execute("start", "alpha", Value::Null)
        .unwrap_err()
        .contains("shutting down"));
}

#[test]
fn reconcile_on_startup_clears_stale_offline_ports_and_locks() {
    let (tmp, mut device) = fixture();
    let avd_home = tmp.path().join(".avd_home");
    fs::create_dir_all(&avd_home).unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);
    device.port = 5626;
    device.status = "offline".into();
    let s = state(tmp.path());
    s.device_store.insert(&device).unwrap();
    let lock_file = tmp.path().join("alpha/multiinstance.lock");
    fs::write(&lock_file, "").unwrap();

    s.reconcile_on_startup();

    let after = s.device("alpha").unwrap();
    assert_eq!(after.status, "stopped");
    assert_eq!(after.port, 0);
    assert!(!lock_file.exists());
}

#[test]
fn display_stream_parses_12_and_16_byte_screencap_downscales_and_encodes_slth() {
    // 1. 16-byte API 28+ header, 4x4 RGBA_8888 downscaled to max_dim=2 (step=2 -> 2x2)
    let mut raw16 = Vec::new();
    raw16.extend_from_slice(&4u32.to_le_bytes());
    raw16.extend_from_slice(&4u32.to_le_bytes());
    raw16.extend_from_slice(&1u32.to_le_bytes()); // RGBA_8888
    raw16.extend_from_slice(&1u32.to_le_bytes()); // colorspace (API 28+)
    for y in 0..4u8 {
        for x in 0..4u8 {
            raw16.extend_from_slice(&[x * 10, y * 20, 128, 255]);
        }
    }
    let f = display_stream::parse_and_downscale_screencap(&raw16, 2).unwrap();
    assert_eq!((f.nat_w, f.nat_h), (4, 4));
    assert_eq!((f.disp_w, f.disp_h), (2, 2));
    assert_eq!(f.rgba.len(), 2 * 2 * 4);
    assert_eq!(&f.rgba[0..4], &[0, 0, 128, 255]);
    assert_eq!(&f.rgba[4..8], &[20, 0, 128, 255]);
    assert_eq!(&f.rgba[8..12], &[0, 40, 128, 255]);
    assert_eq!(&f.rgba[12..16], &[20, 40, 128, 255]);

    let pkt = display_stream::encode_frame_packet(&f);
    assert_eq!(&pkt[0..4], b"SLTH");
    assert_eq!(u32::from_le_bytes(pkt[4..8].try_into().unwrap()), 4);
    assert_eq!(u32::from_le_bytes(pkt[8..12].try_into().unwrap()), 4);
    assert_eq!(u32::from_le_bytes(pkt[12..16].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(pkt[16..20].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(pkt[20..24].try_into().unwrap()), 16);
    assert_eq!(&pkt[24..], &f.rgba[..]);

    // 2. 12-byte API <= 27 header, 2x2 BGRA_8888 -> RGBA swizzle
    let mut raw12_bgra = Vec::new();
    raw12_bgra.extend_from_slice(&2u32.to_le_bytes());
    raw12_bgra.extend_from_slice(&2u32.to_le_bytes());
    raw12_bgra.extend_from_slice(&5u32.to_le_bytes()); // BGRA_8888
    for _ in 0..4 {
        raw12_bgra.extend_from_slice(&[10, 20, 30, 255]); // B=10, G=20, R=30, A=255
    }
    let fb = display_stream::parse_and_downscale_screencap(&raw12_bgra, 0).unwrap();
    assert_eq!(&fb.rgba[0..4], &[30, 20, 10, 255]);

    // 3. RGBX_8888 forces opaque alpha=255
    let mut raw16_rgbx = Vec::new();
    raw16_rgbx.extend_from_slice(&1u32.to_le_bytes());
    raw16_rgbx.extend_from_slice(&1u32.to_le_bytes());
    raw16_rgbx.extend_from_slice(&2u32.to_le_bytes()); // RGBX_8888
    raw16_rgbx.extend_from_slice(&0u32.to_le_bytes());
    raw16_rgbx.extend_from_slice(&[7, 8, 9, 0]);
    let fx = display_stream::parse_and_downscale_screencap(&raw16_rgbx, 0).unwrap();
    assert_eq!(&fx.rgba[0..4], &[7, 8, 9, 255]);

    // 4. Truncated & invalid headers error cleanly
    assert!(display_stream::parse_and_downscale_screencap(&raw16[..10], 0).is_err());
    assert!(display_stream::parse_and_downscale_screencap(&raw16[..20], 0).is_err());

    // 5. Monkey key name mapping & text encoding (uppercase, @, symbols, quotes, backslash, spaces)
    assert_eq!(display_stream::monkey_key_name("3"), "KEYCODE_HOME");
    assert_eq!(display_stream::monkey_key_name("4"), "KEYCODE_BACK");
    assert_eq!(display_stream::monkey_key_name("26"), "KEYCODE_POWER");
    assert_eq!(display_stream::monkey_key_name("187"), "KEYCODE_APP_SWITCH");
    assert_eq!(
        display_stream::monkey_key_name("KEYCODE_ENTER"),
        "KEYCODE_ENTER"
    );
    assert_eq!(
        display_stream::encode_monkey_text_lines("User@Gmail.com!"),
        vec!["type User@Gmail.com!"]
    );
    assert_eq!(
        display_stream::encode_monkey_text_lines("Hi \"A\"\\B"),
        vec![
            "type Hi",
            "press KEYCODE_SPACE",
            "key down KEYCODE_SHIFT_LEFT",
            "press KEYCODE_APOSTROPHE",
            "key up KEYCODE_SHIFT_LEFT",
            "type A",
            "key down KEYCODE_SHIFT_LEFT",
            "press KEYCODE_APOSTROPHE",
            "key up KEYCODE_SHIFT_LEFT",
            "press KEYCODE_BACKSLASH",
            "type B",
        ]
    );
}

#[test]
fn scrcpy_h264_and_control_binary_protocol_encoders_match_v52_spec() {
    // 1. SLH2 H.264 CONFIG & KEYFRAME packet framing (scrcpy v5.2: bit62=CONFIG, bit61=KEY_FRAME)
    let sps = [0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x1e];
    let cfg_pkt = display_stream::encode_h264_packet(544, 1200, 1u64 << 62, &sps);
    assert_eq!(&cfg_pkt[0..4], b"SLH2");
    assert_eq!(u32::from_le_bytes(cfg_pkt[4..8].try_into().unwrap()), 544);
    assert_eq!(u32::from_le_bytes(cfg_pkt[8..12].try_into().unwrap()), 1200);
    assert_eq!(u32::from_le_bytes(cfg_pkt[12..16].try_into().unwrap()), 1); // CONFIG flag
    assert_eq!(u32::from_le_bytes(cfg_pkt[20..24].try_into().unwrap()), 8);
    assert_eq!(&cfg_pkt[24..], &sps[..]);

    let key_pkt =
        display_stream::encode_h264_packet(544, 1200, (1u64 << 61) | 33_333, &[0x65, 0x88]);
    assert_eq!(u32::from_le_bytes(key_pkt[12..16].try_into().unwrap()), 2); // KEYFRAME flag
    assert_eq!(
        u32::from_le_bytes(key_pkt[16..20].try_into().unwrap()),
        33_333
    );

    // 2. TYPE_INJECT_TOUCH_EVENT (32 bytes BE, finger pointer_id = -2)
    let touch_down = display_stream::encode_scrcpy_touch(0, 272, 600, 544, 1200);
    assert_eq!(touch_down[0], 2);
    assert_eq!(touch_down[1], 0);
    assert_eq!(
        i64::from_be_bytes(touch_down[2..10].try_into().unwrap()),
        -2
    );
    assert_eq!(
        i32::from_be_bytes(touch_down[10..14].try_into().unwrap()),
        272
    );
    assert_eq!(
        i32::from_be_bytes(touch_down[14..18].try_into().unwrap()),
        600
    );
    assert_eq!(
        u16::from_be_bytes(touch_down[18..20].try_into().unwrap()),
        544
    );
    assert_eq!(
        u16::from_be_bytes(touch_down[20..22].try_into().unwrap()),
        1200
    );
    assert_eq!(
        u16::from_be_bytes(touch_down[22..24].try_into().unwrap()),
        0xffff
    );
    let touch_up = display_stream::encode_scrcpy_touch(1, 272, 600, 544, 1200);
    assert_eq!(u16::from_be_bytes(touch_up[22..24].try_into().unwrap()), 0);

    // 3. TYPE_INJECT_SCROLL_EVENT (21 bytes BE)
    let scroll = display_stream::encode_scrcpy_scroll(200, 400, 544, 1200, 0.0, -0.5);
    assert_eq!(scroll[0], 3);
    assert_eq!(i16::from_be_bytes(scroll[13..15].try_into().unwrap()), 0);
    assert_eq!(
        i16::from_be_bytes(scroll[15..17].try_into().unwrap()),
        -16384
    );

    // 4. TYPE_INJECT_KEYCODE (DOWN + UP = 28 bytes BE)
    assert_eq!(
        display_stream::android_keycode_id("KEYCODE_POWER"),
        Some(26)
    );
    assert_eq!(display_stream::android_keycode_id("KEYCODE_BACK"), Some(4));
    assert_eq!(display_stream::android_keycode_id("187"), Some(187));
    let key = display_stream::encode_scrcpy_key_press(26);
    assert_eq!(key[0], 0);
    assert_eq!(key[1], 0); // DOWN
    assert_eq!(i32::from_be_bytes(key[2..6].try_into().unwrap()), 26);
    assert_eq!(key[14], 0);
    assert_eq!(key[15], 1); // UP
    assert_eq!(i32::from_be_bytes(key[16..20].try_into().unwrap()), 26);

    // 5. TYPE_INJECT_TEXT & TYPE_SET_CLIPBOARD (paste=true for Unicode/Vietnamese)
    let txt = display_stream::encode_scrcpy_text("Admin@2026!");
    assert_eq!(txt[0], 1);
    assert_eq!(u32::from_be_bytes(txt[1..5].try_into().unwrap()), 11);
    assert_eq!(&txt[5..], b"Admin@2026!");

    let clip = display_stream::encode_scrcpy_clipboard_paste("Xin chào");
    assert_eq!(clip[0], 9);
    assert_eq!(clip[9], 1); // paste = true
    assert_eq!(
        u32::from_be_bytes(clip[10..14].try_into().unwrap()) as usize,
        "Xin chào".len()
    );
    assert_eq!(&clip[14..], "Xin chào".as_bytes());

    // 6. On-demand scrcpy-server v5.2 SHA-1 guard rejects tampered or wrong-size payloads
    assert!(!display_stream::verify_scrcpy_sha1(b"not-a-valid-jar"));
    assert!(!display_stream::verify_scrcpy_sha1(&vec![0u8; 734678]));
}

#[test]
fn delete_permanently_removes_files_and_unblocks_image_uninstall() {
    let (tmp, d) = fixture();
    let pkg = "system-images;android-35;google_apis_playstore;x86_64";
    let dev_dir = tmp.path().join(&d.id);
    fs::write(
        dev_dir.join("config.ini"),
        "image.sysdir.1=system-images/android-35/google_apis_playstore/x86_64/\nhw.ramSize=4096\n",
    )
    .unwrap();

    // Create fake SDK system image folder.
    let sdk_dir = tmp.path().join("sdk");
    let img_dir = sdk_dir.join("system-images/android-35/google_apis_playstore/x86_64");
    fs::create_dir_all(&img_dir).unwrap();
    fs::write(img_dir.join("source.properties"), "Pkg.Revision=1\n").unwrap();

    let s = state(tmp.path());
    s.config.lock().unwrap().sdk_path = Some(sdk_dir.to_string_lossy().into());
    s.device_store.insert(&d).unwrap();

    // Active device blocks uninstall with its clear name.
    let err = studio::uninstall_system_image(&s, pkg).unwrap_err();
    assert!(
        err.contains("Alpha"),
        "expected device name in error: {err}"
    );
    assert!(img_dir.is_dir());

    // Delete device permanently removes folder and leaves nothing in .trash.
    s.execute("delete", &d.id, Value::Null).unwrap();
    assert!(!dev_dir.exists());
    assert!(!tmp.path().join(".trash").exists());
    assert!(s.device(&d.id).is_err());

    // Legacy trash folder referencing the image must be auto-purged instead of blocking uninstall.
    let legacy_trash = tmp.path().join(".trash/old_deleted-12345");
    fs::create_dir_all(&legacy_trash).unwrap();
    fs::write(
        legacy_trash.join("config.ini"),
        "image.sysdir.1=system-images/android-35/google_apis_playstore/x86_64/\n",
    )
    .unwrap();

    studio::uninstall_system_image(&s, pkg).unwrap();
    assert!(!legacy_trash.exists());
    assert!(!img_dir.exists());
    assert!(!sdk_dir.join("system-images/android-35").exists());
}

#[test]
fn clean_uninstall_plan_and_selective_execution_respect_guards() {
    let _guard = cancel_test_lock().blocking_write();

    let (tmp, d) = fixture();
    // Isolate global env paths so cleanup never touches the real user's AVD pointers or config.
    let avd_home = tmp.path().join("avd_home");
    fs::create_dir_all(&avd_home).unwrap();
    let soalth_home = tmp.path().join("soalth_home");
    let profiles_copy = soalth_home.join("profiles");
    fs::create_dir_all(&profiles_copy).unwrap();
    if let Ok(entries) = fs::read_dir(PathBuf::from("../profiles")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "json") {
                let _ = fs::copy(&p, profiles_copy.join(entry.file_name()));
            }
        }
    }
    let _env_guard = AvdHomeGuard::set_vars(&[
        (
            "ANDROID_AVD_HOME",
            Some(avd_home.as_os_str().to_os_string()),
        ),
        ("SOALTH_HOME", Some(soalth_home.as_os_str().to_os_string())),
    ]);
    let sdk_tmp = tempfile::tempdir().unwrap();
    let sdk_dir = sdk_tmp.path().join("sdk");
    let img_dir = sdk_dir.join("system-images/android-35/google_apis_playstore/x86_64");
    fs::create_dir_all(&img_dir).unwrap();
    fs::write(img_dir.join("source.properties"), "Pkg.Revision=1\n").unwrap();
    fs::write(img_dir.join("system.img"), vec![0u8; 4096]).unwrap();

    // Safe SDK guard accepts valid SDK folders and rejects arbitrary folders.
    assert!(uninstaller::is_safe_sdk_dir(&sdk_dir));
    assert!(!uninstaller::is_safe_sdk_dir(tmp.path()));

    let s = state(tmp.path());
    s.config.lock().unwrap().sdk_path = Some(sdk_dir.to_string_lossy().into());
    s.device_store.insert(&d).unwrap();

    // 1. Plan reports live device & image counts and non-zero sizes (and no appUninstall entry).
    let plan = uninstaller::plan(&s).unwrap();
    assert_eq!(plan["items"]["devices"]["count"], 1);
    assert_eq!(plan["items"]["systemImages"]["count"], 1);
    assert!(plan["items"]["systemImages"]["bytes"].as_u64().unwrap() >= 4096);
    assert_eq!(plan["items"]["androidSdk"]["exists"], true);
    assert!(plan["items"]["appUninstall"].is_null());

    // 2. Selective cleanup removes devices & system images while preserving SDK root.
    let res = uninstaller::execute(
        &s,
        &json!({
            "stopEmulators": true,
            "removeDevices": true,
            "removeAppData": false,
            "removeSystemImages": true,
            "removeAndroidSdk": false
        }),
    )
    .unwrap();
    assert!(res["warnings"].as_array().unwrap().is_empty());
    assert!(!tmp.path().join(&d.id).exists());
    assert!(s.device_store.list().unwrap().is_empty());
    assert!(!sdk_dir.join("system-images").exists());
    assert!(sdk_dir.is_dir());

    // 3. Full SDK cleanup removes verified SDK directory and clears config sdk_path.
    fs::create_dir_all(sdk_dir.join("platform-tools")).unwrap();
    let res2 = uninstaller::execute(
        &s,
        &json!({
            "stopEmulators": false,
            "removeDevices": false,
            "removeAppData": false,
            "removeSystemImages": false,
            "removeAndroidSdk": true
        }),
    )
    .unwrap();
    assert!(res2["warnings"].as_array().unwrap().is_empty());
    assert!(!sdk_dir.exists());
    assert!(s.config.lock().unwrap().sdk_path.is_none());

    // 4. Regression guard: Delete All Data MUST NOT mark Soalth as shutting down, so the user
    // can immediately install SDK and create/start new devices without restarting the app.
    assert!(
        !s.emulator_store.is_shutting_down(),
        "Delete All Data must not latch shutting_down"
    );
    let post_err = s
        .execute("start", "nonexistent_dev", Value::Null)
        .unwrap_err();
    assert_ne!(
        post_err, "Soalth is shutting down",
        "App operations must stay enabled after Delete All Data"
    );
}

#[test]
fn grpc_discovery_proto_and_host_gpu_promotion() {
    // 1. Discovery INI parsing matches port.serial and extracts grpc.port + grpc.token
    let ini = "\
port.serial=emulator-5554
port.adb=5555
avd.name=soalth_pixel_9_pro
grpc.port=8554
grpc.token=secret_grpc_tok_123
";
    let ep = display_stream::parse_emulator_discovery_ini(ini, 5554).unwrap();
    assert_eq!(ep.port, 8554);
    assert_eq!(ep.token.as_deref(), Some("secret_grpc_tok_123"));
    assert!(display_stream::parse_emulator_discovery_ini(ini, 5556).is_none());

    // 2. Request framing for ImageFormat (RGBA8888, 1200x1200)
    let req = display_stream::encode_grpc_image_format(1200, 1200);
    assert_eq!(req[0], 0); // uncompressed gRPC frame
    let msg_len = u32::from_be_bytes(req[1..5].try_into().unwrap()) as usize;
    assert_eq!(req.len(), 5 + msg_len);

    // 3. Decode Image (RGBA8888) and Image (RGB888 -> RGBA8888 expansion)
    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    let build_image_proto = |fmt: u32, w: u32, h: u32, seq: u32, pixels: &[u8]| -> Vec<u8> {
        let mut sub = Vec::new();
        sub.push(0x08);
        encode_varint(fmt as u64, &mut sub);
        sub.push(0x18);
        encode_varint(w as u64, &mut sub);
        sub.push(0x20);
        encode_varint(h as u64, &mut sub);

        let mut msg = Vec::new();
        msg.push(0x0a); // field 1: ImageFormat
        encode_varint(sub.len() as u64, &mut msg);
        msg.extend_from_slice(&sub);
        msg.push(0x22); // field 4: bytes image
        encode_varint(pixels.len() as u64, &mut msg);
        msg.extend_from_slice(pixels);
        msg.push(0x28); // field 5: uint32 seq
        encode_varint(seq as u64, &mut msg);
        msg
    };

    let rgba = [
        10u8, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let img_rgba =
        display_stream::decode_grpc_image(&build_image_proto(1, 2, 2, 7, &rgba)).unwrap();
    assert_eq!((img_rgba.width, img_rgba.height, img_rgba.seq), (2, 2, 7));
    assert_eq!(img_rgba.pixels, rgba);

    let rgb = [1u8, 2, 3, 4, 5, 6];
    let img_rgb = display_stream::decode_grpc_image(&build_image_proto(2, 2, 1, 9, &rgb)).unwrap();
    assert_eq!(img_rgb.pixels, vec![1, 2, 3, 255, 4, 5, 6, 255]);

    let pkt = display_stream::encode_grpc_frame_packet(1080, 2400, 2, 2, &rgba);
    assert_eq!(&pkt[0..4], b"SLGR");
    assert_eq!(u32::from_le_bytes(pkt[4..8].try_into().unwrap()), 1080);
    assert_eq!(u32::from_le_bytes(pkt[8..12].try_into().unwrap()), 2400);
    assert_eq!(u32::from_le_bytes(pkt[12..16].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(pkt[16..20].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(pkt[20..24].try_into().unwrap()), 16);

    // 4. Host GPU promotion when using -qt-hide-window (prefer_host=true)
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("config.ini"),
        "hw.gpu.enabled=yes\nhw.gpu.mode=auto\n",
    )
    .unwrap();
    assert_eq!(
        emulator::resolve_gpu_arg(tmp.path(), true).as_deref(),
        Some("host")
    );
    assert_eq!(
        emulator::resolve_gpu_arg(tmp.path(), false).as_deref(),
        Some("auto")
    );
    fs::write(
        tmp.path().join("config.ini"),
        "hw.gpu.enabled=yes\nhw.gpu.mode=swiftshader_indirect\n",
    )
    .unwrap();
    assert_eq!(
        emulator::resolve_gpu_arg(tmp.path(), true).as_deref(),
        Some("swiftshader_indirect")
    );
    fs::write(
        tmp.path().join("config.ini"),
        "hw.gpu.enabled=no\nhw.gpu.mode=auto\n",
    )
    .unwrap();
    assert_eq!(
        emulator::resolve_gpu_arg(tmp.path(), true).as_deref(),
        Some("off")
    );
}

#[tokio::test]
async fn grpc_stream_hub_60fps_fanout_and_low_latency_benchmark() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let _guard = cancel_test_lock().write().await;

    // 1. Start a real HTTP/2 gRPC mock Android Emulator streaming 540x1200 RGBA8888 at 60 FPS.
    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_port = grpc_listener.local_addr().unwrap().port();
    let rpc_count = Arc::new(AtomicUsize::new(0));
    let rpc_count_srv = rpc_count.clone();

    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    let w = 540u32;
    let h = 1200u32;
    let pixel_len = (w * h * 4) as usize;
    let mut sub = Vec::new();
    sub.push(0x08);
    varint(1, &mut sub); // RGBA8888
    sub.push(0x18);
    varint(w as u64, &mut sub);
    sub.push(0x20);
    varint(h as u64, &mut sub);
    let mut proto_hdr = Vec::new();
    proto_hdr.push(0x0a);
    varint(sub.len() as u64, &mut proto_hdr);
    proto_hdr.extend_from_slice(&sub);
    proto_hdr.push(0x22);
    varint(pixel_len as u64, &mut proto_hdr);

    let mut frame_template = Vec::with_capacity(5 + proto_hdr.len() + pixel_len);
    frame_template.push(0u8);
    frame_template.extend_from_slice(&((proto_hdr.len() + pixel_len) as u32).to_be_bytes());
    frame_template.extend_from_slice(&proto_hdr);
    frame_template.resize(5 + proto_hdr.len() + pixel_len, 0x7f);
    let frame_bytes = bytes::Bytes::from(frame_template);

    let srv_task = tokio::spawn(async move {
        while let Ok((tcp, _)) = grpc_listener.accept().await {
            let _ = tcp.set_nodelay(true);
            let rpc_c = rpc_count_srv.clone();
            let fb = frame_bytes.clone();
            tokio::spawn(async move {
                let mut builder = h2::server::Builder::new();
                builder
                    .initial_window_size(16 * 1024 * 1024)
                    .initial_connection_window_size(32 * 1024 * 1024)
                    .max_frame_size(64 * 1024);
                let Ok(mut conn) = builder.handshake(tcp).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    assert_eq!(
                        req.uri().path(),
                        "/android.emulation.control.EmulatorController/streamScreenshot"
                    );
                    assert_eq!(
                        req.headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok()),
                        Some("Bearer bench_tok_60fps")
                    );
                    rpc_c.fetch_add(1, Ordering::SeqCst);
                    let resp = http::Response::builder()
                        .status(200)
                        .header("content-type", "application/grpc")
                        .body(())
                        .unwrap();
                    let Ok(mut send) = respond.send_response(resp, false) else {
                        return;
                    };
                    let fb_stream = fb.clone();
                    tokio::spawn(async move {
                        let mut ticker =
                            tokio::time::interval(std::time::Duration::from_micros(16_666));
                        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        for _ in 0..140 {
                            ticker.tick().await;
                            let mut rem = fb_stream.clone();
                            while !rem.is_empty() {
                                send.reserve_capacity(rem.len().min(65536));
                                let cap =
                                    match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
                                        Some(Ok(c)) if c > 0 => c,
                                        _ => return,
                                    };
                                let chunk = rem.split_to(cap.min(rem.len()));
                                if send.send_data(chunk, false).is_err() {
                                    return;
                                }
                            }
                        }
                        let mut trailers = http::HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        let _ = send.send_trailers(trailers);
                    });
                }
            });
        }
    });

    // 2. Write discovery file & register a running mock device in AppState.
    let disc_dir = tempfile::tempdir().unwrap();
    let emu_port = 5678u16;
    fs::write(
        disc_dir.path().join("pid_4242.ini"),
        format!(
            "port.serial=emulator-{emu_port}\ngrpc.port={grpc_port}\ngrpc.token=bench_tok_60fps\n"
        ),
    )
    .unwrap();
    std::env::set_var("SOALTH_GRPC_DISCOVERY_DIR", disc_dir.path());

    let (tmp, mut d) = fixture();
    d.id = "bench_gpu_60fps".into();
    d.status = "running".into();
    d.port = emu_port;
    let s = Arc::new(state(tmp.path()));
    s.device_store.insert(&d).unwrap();

    let (base_url, token) = display_stream::ensure_stream_server(s.clone()).unwrap();
    let stream_port: u16 = base_url.rsplit(':').next().unwrap().parse().unwrap();

    // 3. Connect TWO concurrent HTTP viewers (Display Tab + Detached Display Popup simultaneously).
    async fn run_viewer(port: u16, id: &str, token: &str, target_frames: usize) -> (usize, f64) {
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let _ = sock.set_nodelay(true);
        let req = format!(
            "GET /stream/{id}?codec=auto&max=1200&token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        );
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut reader = BufReader::with_capacity(256 * 1024, sock);
        // Skip HTTP headers
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        let mut frames = 0usize;
        let mut first_at = None;
        while frames < target_frames {
            let mut sz_line = String::new();
            let n = reader.read_line(&mut sz_line).await.unwrap();
            if n == 0 {
                break;
            }
            let sz = usize::from_str_radix(sz_line.trim(), 16).unwrap_or(0);
            if sz == 0 {
                break;
            }
            let mut pkt = vec![0u8; sz];
            reader.read_exact(&mut pkt).await.unwrap();
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).await.unwrap();
            assert_eq!(&pkt[0..4], b"SLGR");
            assert_eq!(u32::from_le_bytes(pkt[12..16].try_into().unwrap()), 540);
            assert_eq!(u32::from_le_bytes(pkt[16..20].try_into().unwrap()), 1200);
            if first_at.is_none() {
                first_at = Some(std::time::Instant::now());
            }
            frames += 1;
        }
        let elapsed = first_at
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(1.0)
            .max(0.001);
        let fps = ((frames.saturating_sub(1)) as f64) / elapsed;
        (frames, fps)
    }

    let (v1, v2) = tokio::join!(
        run_viewer(stream_port, &d.id, &token, 75),
        run_viewer(stream_port, &d.id, &token, 75),
    );

    // Cleanup before assertions so env var is always restored.
    display_stream::close_device_session(&d.id);
    std::env::remove_var("SOALTH_GRPC_DISCOVERY_DIR");
    srv_task.abort();

    // Exactly ONE upstream gRPC stream served BOTH Display Tab and Popup!
    assert_eq!(
        rpc_count.load(Ordering::SeqCst),
        1,
        "Expected 1 shared gRPC stream for 2 viewers, got {}",
        rpc_count.load(Ordering::SeqCst)
    );
    assert_eq!(v1.0, 75);
    assert_eq!(v2.0, 75);
    // Both concurrent viewers sustained >= 45 FPS at 540x1200 RGBA8888 (~300 MB/s combined fan-out!).
    assert!(
        v1.1 >= 45.0 && v2.1 >= 45.0,
        "Expected >= 45 FPS on both Display Tab ({:.1} FPS) and Popup ({:.1} FPS)",
        v1.1,
        v2.1
    );
}

#[test]
fn popup_window_bounds_always_fit_inside_monitor_work_area_across_dpi() {
    let cases = [
        // (name, wa_x, wa_y, wa_w, wa_h, scale, main_right)
        ("1080p@100%", 0, 0, 1920, 1040, 1.0, Some(1300)),
        ("1080p@125%", 0, 0, 1920, 1030, 1.25, Some(1600)),
        ("1080p@150% laptop", 0, 0, 1920, 1020, 1.5, Some(1800)),
        ("768p@100% laptop", 0, 0, 1366, 728, 1.0, Some(1200)),
        ("4K@200%", 0, 0, 3840, 2080, 2.0, Some(2500)),
        ("Left secondary monitor", -1920, 40, 1920, 1000, 1.25, None),
    ];
    for (label, wx, wy, ww, wh, scale, main_right) in cases {
        for stagger in 0..4 {
            let (x, y, w, h) =
                studio::compute_popup_bounds(wx, wy, ww, wh, scale, main_right, stagger);
            assert!(
                x >= wx && x + (w as i32) <= wx + (ww as i32),
                "{label} stagger={stagger}: horizontal overflow x={x} w={w} wa=[{wx}..{}]",
                wx + (ww as i32)
            );
            assert!(
                y >= wy && y + (h as i32) <= wy + (wh as i32),
                "{label} stagger={stagger}: vertical overflow y={y} h={h} wa=[{wy}..{}]",
                wy + (wh as i32)
            );
            assert!(
                y >= wy + 8,
                "{label} stagger={stagger}: titlebar too close to top edge y={y} wy={wy}"
            );
            assert!(w >= 260 && h >= 380, "{label}: degenerate size {w}x{h}");
        }
    }
}

#[test]
fn parse_sdk_repo_xml_selects_latest_stable_tool_for_os_and_arch() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sdk:sdk-repository xmlns:sdk="http://schemas.android.com/sdk/android/repo/repository2/03">
  <remotePackage path="cmdline-tools;latest">
    <revision><major>12</major><minor>0</minor></revision>
    <display-name>Android SDK Command-line Tools (latest)</display-name>
    <channelRef ref="channel-0"/>
    <archives>
      <archive>
        <complete>
          <size>150000000</size>
          <checksum type="sha1">aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</checksum>
          <url>commandlinetools-win-11076708_latest.zip</url>
        </complete>
        <host-os>windows</host-os>
      </archive>
    </archives>
  </remotePackage>
  <remotePackage path="cmdline-tools;latest">
    <revision><major>19</major><minor>0</minor></revision>
    <display-name>Android SDK Command-line Tools (latest)</display-name>
    <channelRef ref="channel-0"/>
    <archives>
      <archive>
        <complete>
          <size>165000000</size>
          <checksum type="sha1">bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb</checksum>
          <url>commandlinetools-win-13114758_latest.zip</url>
        </complete>
        <host-os>windows</host-os>
      </archive>
      <archive>
        <complete>
          <size>160000000</size>
          <checksum type="sha1">cccccccccccccccccccccccccccccccccccccccc</checksum>
          <url>commandlinetools-linux-13114758_latest.zip</url>
        </complete>
        <host-os>linux</host-os>
      </archive>
    </archives>
  </remotePackage>
  <remotePackage path="cmdline-tools;latest">
    <revision><major>99</major><minor>0</minor></revision>
    <display-name>Canary CLI</display-name>
    <channelRef ref="channel-3"/>
    <archives>
      <archive>
        <complete>
          <size>170000000</size>
          <checksum type="sha1">dddddddddddddddddddddddddddddddddddddddd</checksum>
          <url>commandlinetools-win-canary.zip</url>
        </complete>
        <host-os>windows</host-os>
      </archive>
    </archives>
  </remotePackage>
  <remotePackage path="emulator">
    <revision><major>35</major><minor>4</minor><micro>9</micro></revision>
    <display-name>Android Emulator</display-name>
    <channelRef ref="channel-0"/>
    <archives>
      <archive>
        <complete>
          <size>350000000</size>
          <checksum type="sha1">1111111111111111111111111111111111111111</checksum>
          <url>emulator-darwin_aarch64-13025442.zip</url>
        </complete>
        <host-os>macosx</host-os>
        <host-arch>aarch64</host-arch>
      </archive>
      <archive>
        <complete>
          <size>360000000</size>
          <checksum type="sha1">2222222222222222222222222222222222222222</checksum>
          <url>emulator-darwin_x64-13025442.zip</url>
        </complete>
        <host-os>macosx</host-os>
        <host-arch>x64</host-arch>
      </archive>
      <archive>
        <complete>
          <size>340000000</size>
          <checksum type="sha1">3333333333333333333333333333333333333333</checksum>
          <url>emulator-windows_x64-13025442.zip</url>
        </complete>
        <host-os>windows</host-os>
        <host-arch>x64</host-arch>
      </archive>
    </archives>
  </remotePackage>
</sdk:sdk-repository>"#;

    let base = "https://dl.google.com/android/repository/repository2-3.xml";

    // Picks revision 19.0 over 12.0 and ignores canary channel-3 revision 99.0.
    let win_cli =
        downloader::parse_sdk_repo_xml(xml, base, "windows", "x64", "cmdline-tools;latest")
            .unwrap();
    assert_eq!(win_cli.revision, (19, 0, 0));
    assert_eq!(
        win_cli.archive_url,
        "https://dl.google.com/android/repository/commandlinetools-win-13114758_latest.zip"
    );
    assert_eq!(
        win_cli.sha1.as_deref(),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
    );

    let linux_cli =
        downloader::parse_sdk_repo_xml(xml, base, "linux", "x64", "cmdline-tools;latest").unwrap();
    assert!(linux_cli
        .archive_url
        .ends_with("commandlinetools-linux-13114758_latest.zip"));

    // Respects host-arch on macOS (arm64 vs x64) and Windows x64.
    let mac_arm =
        downloader::parse_sdk_repo_xml(xml, base, "macosx", "aarch64", "emulator").unwrap();
    assert!(mac_arm
        .archive_url
        .ends_with("emulator-darwin_aarch64-13025442.zip"));
    let mac_x64 = downloader::parse_sdk_repo_xml(xml, base, "macosx", "x64", "emulator").unwrap();
    assert!(mac_x64
        .archive_url
        .ends_with("emulator-darwin_x64-13025442.zip"));
    let win_emu = downloader::parse_sdk_repo_xml(xml, base, "windows", "x64", "emulator").unwrap();
    assert!(win_emu
        .archive_url
        .ends_with("emulator-windows_x64-13025442.zip"));
    assert_eq!(win_emu.revision, (35, 4, 9));

    // Missing package returns None.
    assert!(
        downloader::parse_sdk_repo_xml(xml, base, "windows", "x64", "platform-tools").is_none()
    );
}

#[test]
fn grpc_touch_key_encoders_scaling_and_avd_lcd_size() {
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

    fn decode_touch_frame(framed: &[u8]) -> (i32, i32, i32, i32, i32) {
        assert_eq!(framed[0], 0);
        let len = u32::from_be_bytes(framed[1..5].try_into().unwrap()) as usize;
        let payload = &framed[5..5 + len];
        let mut pos = 0;
        let mut touch_slice: &[u8] = &[];
        let mut display = -1i32;
        while pos < payload.len() {
            let tag = read_varint(payload, &mut pos).unwrap();
            match (tag >> 3, tag & 7) {
                (1, 2) => {
                    let l = read_varint(payload, &mut pos).unwrap() as usize;
                    touch_slice = &payload[pos..pos + l];
                    pos += l;
                }
                (2, 0) => display = read_varint(payload, &mut pos).unwrap() as i32,
                _ => panic!("unexpected TouchEvent tag {tag}"),
            }
        }
        let mut tp = 0;
        let (mut x, mut y, mut id, mut pressure) = (-1, -1, -1, -1);
        while tp < touch_slice.len() {
            let tag = read_varint(touch_slice, &mut tp).unwrap();
            let v = read_varint(touch_slice, &mut tp).unwrap() as i32;
            match tag >> 3 {
                1 => x = v,
                2 => y = v,
                3 => id = v,
                4 => pressure = v,
                5 | 6 => {}
                other => panic!("unexpected Touch field {other}"),
            }
        }
        (x, y, id, pressure, display)
    }

    // 1. TouchEvent down (pressure = 1024) & up (pressure = 0)
    let down = display_stream::encode_grpc_touch_event(540, 2208, true);
    assert_eq!(decode_touch_frame(&down), (540, 2208, 0, 1024, 0));
    let up = display_stream::encode_grpc_touch_event(540, 2208, false);
    assert_eq!(decode_touch_frame(&up), (540, 2208, 0, 0, 0));

    // 2. KeyboardEvent W3C mapping & encoding
    assert_eq!(
        display_stream::android_key_to_grpc_w3c("KEYCODE_HOME"),
        Some("GoHome")
    );
    assert_eq!(display_stream::android_key_to_grpc_w3c("4"), Some("GoBack"));
    assert_eq!(
        display_stream::android_key_to_grpc_w3c("KEYCODE_APP_SWITCH"),
        Some("AppSwitch")
    );
    assert_eq!(
        display_stream::android_key_to_grpc_w3c("KEYCODE_POWER"),
        Some("Power")
    );
    let key_pkt = display_stream::encode_grpc_key_event("GoHome");
    assert_eq!(key_pkt[0], 0);
    assert!(key_pkt.windows(6).any(|w| w == b"GoHome"));

    // 3. Physical coordinate scaling (half-res -> full-res, QHD, landscape, clamping)
    // 270 / 539 * 1079 = 540.501 -> 541; 1104 / 1199 * 2399 = 2208.921 -> 2209
    assert_eq!(
        display_stream::scale_to_physical(270, 1104, 540, 1200, 1080, 2400),
        (541, 2209)
    );
    assert_eq!(
        display_stream::scale_to_physical(539, 1199, 540, 1200, 1080, 2400),
        (1079, 2399)
    );
    assert_eq!(
        display_stream::scale_to_physical(0, 0, 540, 1200, 1440, 3120),
        (0, 0)
    );
    assert_eq!(
        display_stream::scale_to_physical(1200, 540, 1200, 540, 2400, 1080),
        (2399, 1079)
    );
    assert_eq!(
        display_stream::scale_to_physical(9999, -50, 1080, 2400, 1080, 2400),
        (1079, 0)
    );

    // 4. Instant AVD config.ini LCD dimension reader
    let tmp = tempfile::tempdir().unwrap();
    let avd = tmp.path().join("pixel_test");
    fs::create_dir_all(&avd).unwrap();
    fs::write(
        avd.join("config.ini"),
        "avd.ini.encoding=UTF-8\nhw.lcd.width=1080\nhw.lcd.height=2400\nhw.lcd.density=420\n",
    )
    .unwrap();
    assert_eq!(
        display_stream::read_avd_lcd_size(tmp.path(), "pixel_test"),
        Some((1080, 2400))
    );
    assert_eq!(
        display_stream::read_avd_lcd_size(tmp.path(), "missing"),
        None
    );
}

#[tokio::test]
async fn grpc_live_touch_key_and_http_input_accuracy() {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let _guard = cancel_test_lock().write().await;

    fn varint(mut v: u64, out: &mut Vec<u8>) {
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

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecEvent {
        Touch(i32, i32, i32),
        Key(String),
    }

    let recorded: Arc<Mutex<Vec<RecEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_srv = recorded.clone();

    // Build a small scaled 54x120 RGBA screenshot frame (matching 1080x2400 aspect ratio).
    let w = 54u32;
    let h = 120u32;
    let pixel_len = (w * h * 4) as usize;
    let mut sub = Vec::new();
    sub.push(0x08);
    varint(1, &mut sub);
    sub.push(0x18);
    varint(w as u64, &mut sub);
    sub.push(0x20);
    varint(h as u64, &mut sub);
    let mut proto_hdr = Vec::new();
    proto_hdr.push(0x0a);
    varint(sub.len() as u64, &mut proto_hdr);
    proto_hdr.extend_from_slice(&sub);
    proto_hdr.push(0x22);
    varint(pixel_len as u64, &mut proto_hdr);
    let mut frame_template = Vec::with_capacity(5 + proto_hdr.len() + pixel_len);
    frame_template.push(0u8);
    frame_template.extend_from_slice(&((proto_hdr.len() + pixel_len) as u32).to_be_bytes());
    frame_template.extend_from_slice(&proto_hdr);
    frame_template.resize(5 + proto_hdr.len() + pixel_len, 0x42);
    let frame_bytes = bytes::Bytes::from(frame_template);

    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_port = grpc_listener.local_addr().unwrap().port();

    let srv_task = tokio::spawn(async move {
        while let Ok((tcp, _)) = grpc_listener.accept().await {
            let _ = tcp.set_nodelay(true);
            let fb = frame_bytes.clone();
            let rec = recorded_srv.clone();
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::Builder::new().handshake(tcp).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    let path = req.uri().path().to_string();
                    if path.ends_with("/streamScreenshot") {
                        let resp = http::Response::builder()
                            .status(200)
                            .header("content-type", "application/grpc")
                            .body(())
                            .unwrap();
                        let Ok(mut send) = respond.send_response(resp, false) else {
                            return;
                        };
                        let fb_stream = fb.clone();
                        tokio::spawn(async move {
                            for _ in 0..40 {
                                let mut rem = fb_stream.clone();
                                while !rem.is_empty() {
                                    send.reserve_capacity(rem.len().min(65536));
                                    let cap =
                                        match std::future::poll_fn(|cx| send.poll_capacity(cx))
                                            .await
                                        {
                                            Some(Ok(c)) if c > 0 => c,
                                            _ => return,
                                        };
                                    let chunk = rem.split_to(cap.min(rem.len()));
                                    if send.send_data(chunk, false).is_err() {
                                        return;
                                    }
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            }
                        });
                    } else if path.ends_with("/sendTouch") || path.ends_with("/sendKey") {
                        let rec_inner = rec.clone();
                        tokio::spawn(async move {
                            let mut body_stream = req.into_body();
                            let mut raw = Vec::new();
                            while let Some(Ok(chunk)) = body_stream.data().await {
                                let _ = body_stream.flow_control().release_capacity(chunk.len());
                                raw.extend_from_slice(&chunk);
                            }
                            if raw.len() >= 5 {
                                let mlen =
                                    u32::from_be_bytes(raw[1..5].try_into().unwrap()) as usize;
                                let msg = &raw[5..5 + mlen.min(raw.len() - 5)];
                                if path.ends_with("/sendTouch") {
                                    let mut pos = 0;
                                    while pos < msg.len() {
                                        let tag = read_varint(msg, &mut pos).unwrap();
                                        if (tag >> 3) == 1 && (tag & 7) == 2 {
                                            let l = read_varint(msg, &mut pos).unwrap() as usize;
                                            let sub = &msg[pos..pos + l];
                                            pos += l;
                                            let mut sp = 0;
                                            let (mut x, mut y, mut p) = (0, 0, 0);
                                            while sp < sub.len() {
                                                let st = read_varint(sub, &mut sp).unwrap();
                                                let sv = read_varint(sub, &mut sp).unwrap() as i32;
                                                match st >> 3 {
                                                    1 => x = sv,
                                                    2 => y = sv,
                                                    4 => p = sv,
                                                    _ => {}
                                                }
                                            }
                                            rec_inner
                                                .lock()
                                                .unwrap()
                                                .push(RecEvent::Touch(x, y, p));
                                        } else if (tag & 7) == 0 {
                                            let _ = read_varint(msg, &mut pos);
                                        }
                                    }
                                } else {
                                    let mut pos = 0;
                                    while pos < msg.len() {
                                        let tag = read_varint(msg, &mut pos).unwrap();
                                        if (tag >> 3) == 4 && (tag & 7) == 2 {
                                            let l = read_varint(msg, &mut pos).unwrap() as usize;
                                            let k = String::from_utf8_lossy(&msg[pos..pos + l])
                                                .to_string();
                                            pos += l;
                                            rec_inner.lock().unwrap().push(RecEvent::Key(k));
                                        } else if (tag & 7) == 0 {
                                            let _ = read_varint(msg, &mut pos);
                                        } else if (tag & 7) == 2 {
                                            let l = read_varint(msg, &mut pos).unwrap() as usize;
                                            pos += l;
                                        }
                                    }
                                }
                            }
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-type", "application/grpc")
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let mut trailers = http::HeaderMap::new();
                                trailers.insert("grpc-status", "0".parse().unwrap());
                                let _ = send.send_trailers(trailers);
                            }
                        });
                    }
                }
            });
        }
    });

    let disc_dir = tempfile::tempdir().unwrap();
    let emu_port = 5690u16;
    fs::write(
        disc_dir.path().join("pid_9191.ini"),
        format!("port.serial=emulator-{emu_port}\ngrpc.port={grpc_port}\ngrpc.token=tok_touch\n"),
    )
    .unwrap();
    std::env::set_var("SOALTH_GRPC_DISCOVERY_DIR", disc_dir.path());

    let (tmp, mut d) = fixture();
    d.id = "touch_grpc_e2e".into();
    d.status = "running".into();
    d.port = emu_port;
    let s = Arc::new(state(tmp.path()));
    // Write AVD config.ini with physical 1080x2400 LCD so frame 1 & touch have exact physical size.
    let avd_dir = s.device_store.devices_dir.join(&d.id);
    fs::create_dir_all(&avd_dir).unwrap();
    fs::write(
        avd_dir.join("config.ini"),
        "hw.lcd.width=1080\nhw.lcd.height=2400\n",
    )
    .unwrap();
    s.device_store.insert(&d).unwrap();

    let (base_url, token) = display_stream::ensure_stream_server(s.clone()).unwrap();
    let stream_port: u16 = base_url.rsplit(':').next().unwrap().parse().unwrap();

    // 1. Open GET /stream and verify first SLGR frame immediately advertises 1080x2400 physical size.
    let mut stream_sock = tokio::net::TcpStream::connect(("127.0.0.1", stream_port))
        .await
        .unwrap();
    stream_sock
        .write_all(
            format!(
                "GET /stream/{}?codec=auto&max=1200&token={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                d.id, token
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut stream_reader = BufReader::new(stream_sock);
    loop {
        let mut line = String::new();
        stream_reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
    }
    let mut size_line = String::new();
    stream_reader.read_line(&mut size_line).await.unwrap();
    let chunk_len = usize::from_str_radix(size_line.trim(), 16).unwrap();
    let mut first_pkt = vec![0u8; chunk_len];
    stream_reader.read_exact(&mut first_pkt).await.unwrap();
    assert_eq!(&first_pkt[0..4], b"SLGR");
    assert_eq!(
        u32::from_le_bytes(first_pkt[4..8].try_into().unwrap()),
        1080
    );
    assert_eq!(
        u32::from_le_bytes(first_pkt[8..12].try_into().unwrap()),
        2400
    );
    assert_eq!(u32::from_le_bytes(first_pkt[12..16].try_into().unwrap()), w);
    assert_eq!(u32::from_le_bytes(first_pkt[16..20].try_into().unwrap()), h);

    // 2. Send 5 ordered inputs over ONE persistent keep-alive HTTP/1.1 connection to POST /input.
    let in_sock = tokio::net::TcpStream::connect(("127.0.0.1", stream_port))
        .await
        .unwrap();
    let _ = in_sock.set_nodelay(true);
    let mut in_reader = BufReader::new(in_sock);
    let cmds = [
        "down 540 2160 1080 2400",
        "move 540 1200 1080 2400",
        "up 540 1200 1080 2400 540 2160",
        "down 270 1080 540 1200", // half-res input -> must scale to physical (540, 2161)
        "keyevent KEYCODE_HOME",
    ];
    let t0 = std::time::Instant::now();
    for cmd in cmds {
        let req = format!(
            "POST /input/{}?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            d.id,
            token,
            cmd.len(),
            cmd
        );
        in_reader.get_mut().write_all(req.as_bytes()).await.unwrap();
        let mut status = String::new();
        in_reader.read_line(&mut status).await.unwrap();
        assert!(
            status.starts_with("HTTP/1.1 200 OK"),
            "unexpected: {status}"
        );
        let mut engine_hdr = String::new();
        let mut clen = 0usize;
        loop {
            let mut hline = String::new();
            in_reader.read_line(&mut hline).await.unwrap();
            if hline == "\r\n" || hline.is_empty() {
                break;
            }
            if let Some(v) = hline.strip_prefix("X-Input-Engine:") {
                engine_hdr = v.trim().to_string();
            }
            if let Some(v) = hline.strip_prefix("Content-Length:") {
                clen = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; clen];
        in_reader.read_exact(&mut body).await.unwrap();
        assert_eq!(body, b"OK");
        assert_eq!(engine_hdr, "grpc");
    }
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        elapsed_ms < 250,
        "5 keep-alive gRPC inputs should finish in a few ms, took {elapsed_ms}ms"
    );

    let events = recorded.lock().unwrap().clone();
    assert_eq!(events.len(), 5, "expected 5 gRPC events, got {events:?}");
    assert_eq!(events[0], RecEvent::Touch(540, 2160, 1024));
    assert_eq!(events[1], RecEvent::Touch(540, 1200, 1024));
    assert_eq!(events[2], RecEvent::Touch(540, 1200, 0));
    // Half-res (270, 1080) in 540x1200 maps to physical (~540, ~2161) in 1080x2400
    match events[3] {
        RecEvent::Touch(x, y, p) => {
            assert!((x - 540).abs() <= 2, "scaled x={x}");
            assert!((y - 2161).abs() <= 2, "scaled y={y}");
            assert_eq!(p, 1024);
        }
        ref other => panic!("expected scaled Touch, got {other:?}"),
    }
    assert_eq!(events[4], RecEvent::Key("GoHome".into()));

    drop(stream_reader);
    display_stream::close_device_session(&d.id);
    srv_task.abort();
    std::env::remove_var("SOALTH_GRPC_DISCOVERY_DIR");
}

#[test]
fn reconcile_on_startup_recovers_valid_orphans_and_cleans_broken_leftovers_and_dangling_pointers() {
    let tmp = tempfile::tempdir().unwrap();
    let devices_dir = tmp.path().join("devices");
    let avd_home = tmp.path().join("avd_home");
    let other_lib = tmp.path().join("other_lib_avd");
    fs::create_dir_all(&devices_dir).unwrap();
    fs::create_dir_all(&avd_home).unwrap();
    fs::create_dir_all(&other_lib).unwrap();
    fs::write(
        other_lib.join("config.ini"),
        "image.sysdir.1=system-images/android-34/google_apis/x86_64/\n",
    )
    .unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);

    // 1. Valid orphaned AVD folder left on disk after DB wipe (`0/0` devices in SQLite).
    let chess_dir = devices_dir.join("chess");
    fs::create_dir_all(&chess_dir).unwrap();
    fs::write(
        chess_dir.join("config.ini"),
        "image.sysdir.1=system-images/android-34/google_apis/x86_64/\nhw.ramSize=3072\n",
    )
    .unwrap();
    fs::write(chess_dir.join("multiinstance.lock"), "").unwrap();

    // 2. Incomplete/broken leftover directory with no `config.ini`.
    let broken_dir = devices_dir.join("broken_avd");
    fs::create_dir_all(&broken_dir).unwrap();
    fs::write(broken_dir.join("leftover.tmp"), "junk").unwrap();

    // 3. Dangling `soalth_ghost.ini` pointer pointing to a deleted folder.
    let ghost_ptr = avd_home.join("soalth_ghost.ini");
    fs::write(
        &ghost_ptr,
        format!(
            "avd.ini.encoding=UTF-8\npath={}\ntarget=android-34\n",
            devices_dir.join("ghost").display()
        ),
    )
    .unwrap();

    // 4. Valid `soalth_other.ini` belonging to another live library outside `devices_dir` (must be kept).
    let other_ptr = avd_home.join("soalth_other.ini");
    fs::write(
        &other_ptr,
        format!(
            "avd.ini.encoding=UTF-8\npath={}\ntarget=android-34\n",
            other_lib.display()
        ),
    )
    .unwrap();

    let s = state(&devices_dir);
    assert!(s.device_store.list().unwrap().is_empty());

    s.reconcile_on_startup();

    // Valid orphan `chess` is automatically recovered and visible instead of hidden behind `0/0`.
    let list = s.device_store.list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "chess");
    assert_eq!(list[0].api_level, 34);
    assert_eq!(list[0].status, "stopped");
    assert_eq!(list[0].port, 0);
    assert!(!chess_dir.join("multiinstance.lock").exists());
    assert!(avd_home.join("soalth_chess.ini").is_file());

    // Incomplete leftover folder and dangling pointer are both cleaned up.
    assert!(!broken_dir.exists());
    assert!(!ghost_ptr.exists());

    // Live pointer belonging to another library is untouched.
    assert!(other_ptr.is_file());
}

#[test]
fn available_auto_cleans_dangling_pointer_and_empty_leftover_dir_for_recreation() {
    let tmp = tempfile::tempdir().unwrap();
    let devices_dir = tmp.path().join("devices");
    let avd_home = tmp.path().join("avd_home");
    fs::create_dir_all(&devices_dir).unwrap();
    fs::create_dir_all(&avd_home).unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);

    let s = state(&devices_dir);
    assert!(s.device_store.list().unwrap().is_empty());

    // Simulate geek.exe deleting `%APPDATA%\soalth` while leaving `~/.android/avd/soalth_chess.ini`.
    let dangling_ptr = avd_home.join("soalth_chess.ini");
    fs::write(
        &dangling_ptr,
        format!(
            "avd.ini.encoding=UTF-8\npath={}\ntarget=android-34\n",
            devices_dir.join("chess").display()
        ),
    )
    .unwrap();
    assert_eq!(
        library::available(&s.device_store, "Chess").unwrap(),
        "chess"
    );
    assert!(
        !dangling_ptr.exists(),
        "dangling soalth_chess.ini should have been removed automatically"
    );

    // Simulate an empty/broken leftover directory without `config.ini`.
    let empty_dir = devices_dir.join("checkers");
    fs::create_dir_all(&empty_dir).unwrap();
    assert_eq!(
        library::available(&s.device_store, "Checkers").unwrap(),
        "checkers"
    );
    assert!(
        !empty_dir.exists(),
        "broken leftover folder without config.ini should have been removed automatically"
    );

    // A valid unmanaged AVD folder WITH `config.ini` must NOT be deleted by `available()`.
    let live_orphan = devices_dir.join("live_orphan");
    fs::create_dir_all(&live_orphan).unwrap();
    fs::write(
        live_orphan.join("config.ini"),
        "image.sysdir.1=system-images/android-34/google_apis/x86_64/\n",
    )
    .unwrap();
    let err = library::available(&s.device_store, "Live Orphan").unwrap_err();
    assert!(err.contains("Already exists: live_orphan"), "got: {err}");
    assert!(live_orphan.join("config.ini").is_file());
}

#[test]
fn modern_android_sdk_api_36_1_37_38_beta_and_ps16k_supported() {
    // 1. Package & API segment parsing
    assert_eq!(
        downloader::parse_api_segment("android-36"),
        Some((36, "36".into()))
    );
    assert_eq!(
        downloader::parse_api_segment("android-36.1"),
        Some((36, "36.1".into()))
    );
    assert_eq!(
        downloader::parse_api_segment("android-37.0"),
        Some((37, "37.0".into()))
    );
    assert_eq!(
        downloader::parse_api_segment("android-37.2"),
        Some((37, "37.2".into()))
    );
    assert_eq!(
        downloader::parse_api_segment("android-38.0-beta2"),
        Some((38, "38.0-beta2".into()))
    );
    assert_eq!(downloader::parse_api_segment("android-CANARY"), None);
    assert_eq!(downloader::parse_api_segment("android-../37"), None);

    // 2. Semantic descending sort order: 38.0-beta2 > 37.2 > 37.1 > 37.0 > 36.1 > 36
    let mut ids = vec!["36", "37.0", "38.0-beta2", "36.1", "37.2", "37.1"];
    ids.sort_by_key(|a| std::cmp::Reverse(downloader::api_id_sort_key(a)));
    assert_eq!(
        ids,
        vec!["38.0-beta2", "37.2", "37.1", "37.0", "36.1", "36"]
    );

    // 3. `service::package` accepts modern minor/beta + ps16k packages
    assert!(service::package(
        "system-images;android-36.1;google_apis;x86_64"
    ));
    assert!(service::package(
        "system-images;android-37.2;google_apis_playstore;x86_64"
    ));
    assert!(service::package(
        "system-images;android-38.0-beta2;google_apis_ps16k;x86_64"
    ));

    // 4. XML parsing extracts 37.2 + 38.0-beta2 ps16k packages
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sdk:sdk-sys-img xmlns:sdk="http://schemas.android.com/sdk/android/repo/sys-img2/03">
  <remotePackage path="system-images;android-37.2;google_apis;x86_64">
    <revision><major>2</major></revision>
    <display-name>Google APIs Intel x86_64 Atom System Image</display-name>
    <uses-license ref="android-sdk-license"/>
    <channelRef ref="channel-0"/>
    <archives><archive><complete><size>1200000000</size><checksum type="sha1">abc123</checksum><url>x86_64-37_2.zip</url></complete></archive></archives>
  </remotePackage>
  <remotePackage path="system-images;android-38.0-beta2;google_apis_ps16k;x86_64">
    <revision><major>1</major></revision>
    <display-name>16 KB Page Size Google APIs Intel x86_64 Atom System Image</display-name>
    <uses-license ref="android-sdk-license"/>
    <channelRef ref="channel-0"/>
    <archives><archive><complete><size>1300000000</size><checksum type="sha1">def456</checksum><url>x86_64-38_0_beta2.zip</url></complete></archive></archives>
  </remotePackage>
</sdk:sdk-sys-img>"#;
    let pkgs = downloader::parse_sys_img_xml(
        xml,
        "https://dl.google.com/android/repository/sys-img/google_apis/sys-img2-3.xml",
    );
    assert_eq!(pkgs.len(), 2);
    assert_eq!(pkgs[0].api_level, 37);
    assert_eq!(pkgs[0].api_id, "37.2");
    assert_eq!(pkgs[1].api_level, 38);
    assert_eq!(pkgs[1].api_id, "38.0-beta2");
    assert_eq!(pkgs[1].tag, "google_apis_ps16k");

    // 5. Local SDK scan + native AVD creation with api_id=37.2 and auto-resolve when api_id=None
    let tmp = tempfile::tempdir().unwrap();
    let sdk_dir = tmp.path().join("sdk");
    let img_dir = sdk_dir.join("system-images/android-37.2/google_apis_playstore_ps16k/x86_64");
    fs::create_dir_all(&img_dir).unwrap();
    fs::write(
        img_dir.join("source.properties"),
        "Pkg.Revision=2\nSystemImage.TagDisplay=Google Play (16 KB)\n",
    )
    .unwrap();
    let installed = sdk::list_installed_images(&sdk_dir);
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].api_level, 37);
    assert_eq!(installed[0].api_id, "37.2");

    let avd_home = tmp.path().join("avd_home");
    let devices_dir = tmp.path().join("devices");
    fs::create_dir_all(&avd_home).unwrap();
    fs::create_dir_all(&devices_dir).unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);

    let dev = avd_manager::create_avd(
        &sdk_dir,
        "android17_dev",
        "Android 17",
        37,
        None, // must auto-resolve to installed android-37.2
        "x86_64",
        "google_apis_playstore_ps16k",
        None,
        Some(1080),
        Some(2400),
        Some(420),
        true,
        &avd_manager::HardwareOptions::default(),
        None,
        None,
        &devices_dir,
    )
    .unwrap();
    assert_eq!(dev.api_level, 37);
    let ini = fs::read_to_string(devices_dir.join("android17_dev/config.ini")).unwrap();
    assert!(ini
        .contains("image.sysdir.1=system-images/android-37.2/google_apis_playstore_ps16k/x86_64/"));
    assert!(ini.contains("PlayStore.enabled=true"));
    let ptr = fs::read_to_string(avd_home.join("soalth_android17_dev.ini")).unwrap();
    assert!(ptr.contains("target=android-37.2"));
}

#[test]
fn discover_external_avds_surfaces_unmanaged_avds_and_excludes_managed_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let devices_dir = tmp.path().join("devices");
    let avd_home = tmp.path().join("avd_home");
    fs::create_dir_all(&devices_dir).unwrap();
    fs::create_dir_all(&avd_home).unwrap();
    let _avd_guard = AvdHomeGuard::set(&avd_home);

    // Managed Soalth device (should NOT appear in external_emulators)
    let managed_dir = devices_dir.join("pixel");
    fs::create_dir_all(&managed_dir).unwrap();
    fs::write(
        managed_dir.join("config.ini"),
        "image.sysdir.1=system-images/android-35/google_apis/x86_64/\n",
    )
    .unwrap();
    fs::write(
        avd_home.join("soalth_pixel.ini"),
        format!("path={}\ntarget=android-35\n", managed_dir.display()),
    )
    .unwrap();

    // Unmanaged external AVD (e.g. created outside Soalth by Android Studio or an AI agent)
    let ext_dir = avd_home.join("Chess.avd");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(
        ext_dir.join("config.ini"),
        "image.sysdir.1=system-images/android-36.1/google_apis_playstore/x86_64/\n",
    )
    .unwrap();
    fs::write(
        avd_home.join("Chess.ini"),
        format!("path={}\ntarget=android-36.1\n", ext_dir.display()),
    )
    .unwrap();

    let s = state(&devices_dir);
    s.reconcile_orphans_on_startup();
    assert_eq!(s.device_store.list().unwrap().len(), 1);

    let external = s.discover_external_avds();
    assert_eq!(
        external.len(),
        1,
        "expected only unmanaged Chess AVD, got: {external:?}"
    );
    assert_eq!(external[0]["name"], "Chess");
    assert_eq!(external[0]["avd_name"], "Chess");
    assert_eq!(external[0]["api_level"], 36);
    assert_eq!(external[0]["status"], "stopped");
}

#[actix_web::test]
async fn mcp_enforces_device_reuse_case_insensitive_lookup_and_idempotent_start() {
    use actix_web::{test, web, App};
    let _guard = api_test_lock().lock().await;
    assert!(
        config::Config::default().auto_start_api,
        "auto_start_api must default to true so agents can reach Soalth MCP immediately"
    );

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("soalth");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.ini"),
        "image.sysdir.1=system-images/android-37.2/google_apis/x86_64/\nhw.ramSize=4096\n",
    )
    .unwrap();
    let dev = Device {
        id: "soalth".into(),
        display_name: "SoAlth".into(),
        avd_name: "soalth_soalth".into(),
        profile: None,
        fingerprint_profile: None,
        api_level: 37,
        status: "running".into(),
        port: 5554,
        root_enabled: false,
        adb_enabled: true,
        writable_system: false,
        identity: Default::default(),
        created_at: "2026-12-28".into(),
    };

    let s = state(tmp.path());
    s.device_store.insert(&dev).unwrap();
    assert_eq!(s.resolve_device_id("SoAlth").as_deref(), Some("soalth"));
    assert_eq!(s.resolve_device_id("soalth").as_deref(), Some("soalth"));
    assert_eq!(
        s.resolve_device_id("soalth_soalth").as_deref(),
        Some("soalth")
    );

    *api_server::API_TOKEN.lock().unwrap() = Some("reuse-token".into());
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(s))
            .configure(api_server::configure_routes),
    )
    .await;

    // 1. Calling create_device when SoAlth already exists MUST be blocked with reuse instructions.
    let create_res: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer reuse-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "create_device",
                    "arguments": { "name": "NewTestPhone", "api_level": 37 }
                }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(create_res["result"]["isError"], true);
    let err_txt = create_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        err_txt.contains("Refused to auto-create") && err_txt.contains("start_device(id='soalth')"),
        "unexpected create guard text: {err_txt}"
    );

    // 2. Calling get_device with display name "SoAlth" resolves to canonical id "soalth".
    let get_res: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer reuse-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "get_device",
                    "arguments": { "id": "SoAlth" }
                }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(get_res["result"]["isError"], false);
    assert_eq!(
        get_res["result"]["structuredContent"]["device"]["id"],
        "soalth"
    );

    // 3. Calling start_device("SoAlth") on already-running device returns idempotent OK.
    let start_res: Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer reuse-token"))
            .set_json(json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "start_device",
                    "arguments": { "id": "SoAlth" }
                }
            }))
            .to_request(),
    )
    .await;
    assert_eq!(start_res["result"]["isError"], false);
    assert_eq!(start_res["result"]["structuredContent"]["id"], "soalth");
    assert_eq!(
        start_res["result"]["structuredContent"]["already_running"],
        true
    );
}

fn luhn_imei_ok(imei: &str) -> bool {
    if imei.len() != 15 || !imei.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sum = 0u32;
    for (i, ch) in imei.chars().enumerate() {
        let mut d = ch.to_digit(10).unwrap();
        if i % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    sum.is_multiple_of(10)
}

#[test]
fn identity_profile_resolution_and_coherent_defaults() {
    let profiles = fingerprint::list_profiles(&PathBuf::from("../profiles"));
    let p = fingerprint::resolve_profile(&profiles, "Google Pixel 9 Pro").unwrap();
    assert_eq!(p.name, "Pixel 9 Pro");
    assert_eq!(
        fingerprint::resolve_profile(&profiles, "google pixel 9 pro")
            .unwrap()
            .name,
        "Pixel 9 Pro"
    );
    assert_eq!(
        fingerprint::resolve_profile(&profiles, "pixel_9_pro")
            .unwrap()
            .name,
        "Pixel 9 Pro"
    );
    let err = fingerprint::resolve_profile(&profiles, "Nonexistent Phone 99").unwrap_err();
    assert!(err.contains("Unknown profile"));
    assert!(err.contains("Valid profiles"));
    assert!(err.contains("Pixel 9 Pro"));

    let id = fingerprint::build_identity(Some(&p), &json!({}), "Pixel Lab").unwrap();
    assert_eq!(id.model.as_deref(), Some("Pixel 9 Pro"));
    assert_eq!(id.brand.as_deref(), Some("google"));
    assert_eq!(id.manufacturer.as_deref(), Some("Google"));
    assert_eq!(id.device.as_deref(), Some("caiman"));
    assert_eq!(id.fingerprint.as_deref(), Some(p.fingerprint.as_str()));
    assert_eq!(id.iso_country.as_deref(), Some("us"));
    assert_eq!(id.sim_operator_numeric.as_deref(), Some("310260"));
    assert_eq!(id.sim_operator_alpha.as_deref(), Some("T-Mobile"));
    assert_eq!(id.carrier_name.as_deref(), Some("T-Mobile"));
    assert_eq!(id.mcc.as_deref(), Some("310"));
    assert_eq!(id.mnc.as_deref(), Some("260"));
    assert_eq!(id.timezone.as_deref(), Some("America/New_York"));
    assert_eq!(id.locale.as_deref(), Some("en-US"));
    // The bundled profile has a +90 phone with a US SIM; defaults keep it coherent (+1).
    let phone = id.phone_number.clone().unwrap();
    assert!(
        phone.starts_with("+1") && phone.len() == 12,
        "phone {phone}"
    );
    let imei = id.imei.clone().unwrap();
    let imei2 = id.imei2.clone().unwrap();
    assert!(luhn_imei_ok(&imei), "imei {imei}");
    assert!(luhn_imei_ok(&imei2), "imei2 {imei2}");
    assert_ne!(imei, imei2);
    let meid = id.meid.clone().unwrap();
    assert_eq!(meid.len(), 14);
    assert!(meid.bytes().all(|b| b.is_ascii_hexdigit()));
    let android_id = id.android_id.clone().unwrap();
    assert_eq!(android_id.len(), 16);
    assert!(android_id.bytes().all(|b| b.is_ascii_hexdigit()));
    let wifi = id.wifi_mac.clone().unwrap();
    let bt = id.bluetooth_mac.clone().unwrap();
    assert_ne!(wifi, bt);
    assert_ne!(wifi, "02:15:b2:00:00:00");
    assert_eq!(id.bluetooth_name.as_deref(), Some("Pixel 9 Pro"));
    assert_eq!(id.device_name.as_deref(), Some("Pixel 9 Pro"));
    assert_eq!(id.serial.as_ref().unwrap().len(), 12);
    assert_eq!(id.iccid.as_ref().unwrap().len(), 19);
    let imsi = id.imsi.clone().unwrap();
    assert!(
        imsi.starts_with("310260") && imsi.len() == 15,
        "imsi {imsi}"
    );

    // Values are seeded per AVD at creation and stay stable once stored.
    let id2 = fingerprint::build_identity(Some(&p), &json!({}), "Pixel Lab").unwrap();
    assert_ne!(id.imei, id2.imei);
    assert_ne!(id.android_id, id2.android_id);
    assert_ne!(id.wifi_mac, id2.wifi_mac);
    assert_eq!(
        id,
        serde_json::from_str::<fingerprint::DeviceIdentity>(&serde_json::to_string(&id).unwrap())
            .unwrap()
    );
}

#[test]
fn identity_overrides_coherence_validation_and_patch_script() {
    let id = fingerprint::build_identity(
        None,
        &json!({
            "locale": "vi_VN",
            "imei": "356938035643809",
            "wifi_mac": "02:11:22:33:44:55",
            "bluetooth_mac": "02:11:22:33:44:66",
            "android_id": "0123456789ABCDEF",
            "latitude": 21.0278,
            "longitude": 105.8342,
            "carrier_name": "Viettel",
            "device_name": "My Phone"
        }),
        "Lab Phone",
    )
    .unwrap();
    assert_eq!(id.locale.as_deref(), Some("vi-VN"));
    assert_eq!(id.iso_country.as_deref(), Some("vn"));
    assert_eq!(id.timezone.as_deref(), Some("Asia/Ho_Chi_Minh"));
    assert_eq!(id.carrier_name.as_deref(), Some("Viettel"));
    assert_eq!(id.sim_operator_numeric.as_deref(), Some("45204"));
    assert_eq!(id.mcc.as_deref(), Some("452"));
    assert_eq!(id.mnc.as_deref(), Some("04"));
    assert!(id.phone_number.as_deref().unwrap().starts_with("+84"));
    assert_eq!(id.android_id.as_deref(), Some("0123456789abcdef"));
    assert_eq!(id.wifi_mac.as_deref(), Some("02:11:22:33:44:55"));
    assert_eq!(id.latitude, Some(21.0278));
    assert_eq!(id.longitude, Some(105.8342));
    assert_eq!(id.bluetooth_name.as_deref(), Some("Lab Phone"));
    assert_eq!(id.device_name.as_deref(), Some("My Phone"));

    let bad = |args: Value| fingerprint::build_identity(None, &args, "Bad").unwrap_err();
    assert!(bad(json!({"imei": "12345"})).contains("Invalid imei"));
    assert!(bad(json!({"wifi_mac": "not-a-mac"})).contains("Invalid wifi_mac"));
    assert!(bad(json!({"latitude": 10.0})).contains("Both latitude and longitude"));
    assert!(bad(json!({"timezone": "Bad Zone"})).contains("Invalid timezone"));
    assert!(bad(json!({"locale": "english"})).contains("Invalid locale"));
    assert!(bad(json!({"iso_country": "USA"})).contains("Invalid iso_country"));
    assert!(bad(json!({"model": "Pixel\"; rm -rf /"})).contains("Invalid model"));

    let profiles = fingerprint::list_profiles(&PathBuf::from("../profiles"));
    let p = fingerprint::resolve_profile(&profiles, "Pixel 9 Pro").unwrap();
    let full = fingerprint::build_identity(
        Some(&p),
        &json!({"latitude": -33.8688, "longitude": 151.2093}),
        "Pixel Lab",
    )
    .unwrap();
    let script = fingerprint::build_prop_patch_script(&full);
    assert!(script.contains("ro.product.$p.model"));
    for (part, file) in [
        ("system", "/system/build.prop"),
        ("product", "/product/etc/build.prop"),
        ("vendor", "/vendor/build.prop"),
        ("odm", "/vendor/odm/etc/build.prop"),
        ("system_ext", "/system_ext/etc/build.prop"),
    ] {
        assert!(
            script.contains(&format!("patch_part \"{file}\" \"{part}\"")),
            "missing {part}"
        );
    }
    assert!(script.contains(&p.fingerprint));
    assert!(script.contains("ro.product.locale"));
    assert!(script.contains("ro.carrier"));
    assert!(script.contains("sync"));
}

#[actix_web::test]
async fn mcp_exposes_identity_schema_new_tools_and_parameter_aliases() {
    use actix_web::{test, web, App};
    let _guard = api_test_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("soalth");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.ini"),
        "image.sysdir.1=system-images/android-37.0/google_apis/x86_64/\n",
    )
    .unwrap();
    let dev = Device {
        id: "alpha".into(),
        display_name: "Alpha".into(),
        avd_name: "soalth_alpha".into(),
        profile: None,
        fingerprint_profile: None,
        api_level: 37,
        status: "running".into(),
        port: 5554,
        root_enabled: false,
        adb_enabled: true,
        writable_system: false,
        identity: fingerprint::DeviceIdentity {
            imei: Some("356938035643809".into()),
            ..Default::default()
        },
        created_at: "2026-12-28".into(),
    };
    let s = state(tmp.path());
    s.device_store.insert(&dev).unwrap();
    *api_server::API_TOKEN.lock().unwrap() = Some("ident-token".into());
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(s))
            .configure(api_server::configure_routes),
    )
    .await;

    let rpc = |body: Value| {
        test::TestRequest::post()
            .uri("/mcp")
            .insert_header(("Authorization", "Bearer ident-token"))
            .set_json(body)
            .to_request()
    };

    // tools/list exposes identity params + new tools + aliases.
    let list_res: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}})),
    )
    .await;
    let tools = list_res["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 29);
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    let props = &tool("create_device")["inputSchema"]["properties"];
    for key in [
        "imei",
        "meid",
        "phone_number",
        "iccid",
        "imsi",
        "sim_operator_alpha",
        "sim_operator_numeric",
        "carrier_name",
        "mcc",
        "mnc",
        "iso_country",
        "android_id",
        "wifi_mac",
        "bluetooth_mac",
        "serial",
        "model",
        "brand",
        "manufacturer",
        "device",
        "fingerprint",
        "timezone",
        "locale",
        "latitude",
        "longitude",
    ] {
        assert!(props.get(key).is_some(), "create_device missing {key}");
    }
    assert!(tool("list_system_images").is_object());
    assert!(tool("install_system_image").is_object());
    assert!(tool("start_device")["inputSchema"]["properties"]["wait_until_ready"].is_object());
    assert!(tool("get_logcat")["inputSchema"]["properties"]["clear"].is_object());
    assert!(tool("get_logcat")["inputSchema"]["properties"]["grep"].is_object());
    assert!(tool("adb_shell")["inputSchema"]["properties"]["command"].is_object());
    assert!(tool("adb_shell")["inputSchema"]["properties"]["timeout_ms"].is_object());
    assert!(tool("install_apk")["inputSchema"]["properties"]["path"].is_object());
    assert!(tool("install_apk")["inputSchema"]["properties"]["replace"].is_object());
    assert!(tool("screenshot")["inputSchema"]["properties"]["save_path"].is_object());
    assert!(tool("ui_tree")["inputSchema"]["properties"]["compact"].is_object());
    assert!(tool("ui_tree")["inputSchema"]["properties"]["clickable_only"].is_object());
    assert!(tool("ui_tree")["inputSchema"]["properties"]["filter"].is_object());
    assert!(tool("tap_text").is_object());
    assert!(tool("tap_resource_id").is_object());
    assert!(tool("wait_for_text").is_object());
    assert!(tool("long_press").is_object());

    // get_device surfaces persisted identity.
    let get_res: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_device","arguments":{"id":"Alpha"}}})),
    )
    .await;
    assert_eq!(get_res["result"]["isError"], false);
    assert_eq!(
        get_res["result"]["structuredContent"]["identity"]["imei"],
        "356938035643809"
    );
    assert_eq!(
        get_res["result"]["structuredContent"]["device"]["identity"]["imei"],
        "356938035643809"
    );

    // Parameter aliases are accepted (not rejected as missing required arg).
    let shell_res: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"adb_shell","arguments":{"id":"missing","command":"echo 1"}}})),
    )
    .await;
    assert_eq!(shell_res["result"]["isError"], true);
    let shell_err = shell_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(shell_err.contains("Device not found"), "{shell_err}");
    let apk_res: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"install_apk","arguments":{"id":"missing","path":"/tmp/a.apk"}}})),
    )
    .await;
    assert!(apk_res["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Device not found"));

    // install_system_image validates package names before touching network.
    let pkg_res: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"install_system_image","arguments":{"package":"bad;package"}}})),
    )
    .await;
    assert_eq!(pkg_res["result"]["isError"], true);
    assert!(pkg_res["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Invalid package"));

    // Display-name profile resolution + valid-profile list on typo (before SDK check).
    paths::ensure_default_profiles();
    let typo: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"create_device","arguments":{"name":"Probe","profile":"Google Pixel 9 Pro Max","allow_create_when_devices_exist":true}}})),
    )
    .await;
    assert_eq!(typo["result"]["isError"], true);
    let typo_txt = typo["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        typo_txt.contains("Unknown profile") && typo_txt.contains("Valid profiles"),
        "{typo_txt}"
    );

    let ok_profile: Value = test::call_and_read_body_json(
        &app,
        rpc(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"create_device","arguments":{"name":"Probe","profile":"Google Pixel 9 Pro","allow_create_when_devices_exist":true}}})),
    )
    .await;
    assert_eq!(ok_profile["result"]["isError"], true);
    let ok_txt = ok_profile["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ok_txt.contains("Configure Android SDK first"), "{ok_txt}");

    *api_server::API_TOKEN.lock().unwrap() = None;
}

#[test]
fn proc_stats_keycombo_and_meta_encoders_work() {
    // 1. Lightweight /proc/stat + /proc/meminfo parser (replaces heavy dumpsys cpuinfo fallback).
    let sample1 = "cpu  1000 0 500 8500 0 0 0 0 0 0\n---\nMemTotal:        4096000 kB\nMemAvailable:    1024000 kB\n";
    let sample2 = "cpu  1300 0 700 9000 0 0 0 0 0 0\n---\nMemTotal:        4096000 kB\nMemAvailable:    2048000 kB\n";
    let (cpu1, used1, total1) = display_stream::parse_proc_stats("unit_proc_dev", sample1).unwrap();
    assert_eq!(cpu1, None); // First sample seeds baseline
    assert_eq!(total1, 4000);
    assert_eq!(used1, 3000);

    // Delta: total +1000, idle +500 => 50% busy
    let (cpu2, used2, total2) = display_stream::parse_proc_stats("unit_proc_dev", sample2).unwrap();
    assert_eq!(cpu2, Some(50.0));
    assert_eq!(total2, 4000);
    assert_eq!(used2, 2000);

    // 2. keycombo validator accepts valid Ctrl shortcuts and rejects malformed/injected inputs.
    assert!(display_stream::validate_input_command("keycombo KEYCODE_A 4096").is_ok());
    assert!(display_stream::validate_input_command("keycombo KEYCODE_C 4096").is_ok());
    assert!(display_stream::validate_input_command("keycombo KEYCODE_Z 4096").is_ok());
    assert!(display_stream::validate_input_command("keycombo bad;cmd 4096").is_err());
    assert!(display_stream::validate_input_command("keycombo KEYCODE_A notanint").is_err());

    // 3. scrcpy key encoder carries AMETA_CTRL_ON (0x1000 = 4096) in both down and up packets.
    let pkt = display_stream::encode_scrcpy_key_press_with_meta(29, 4096);
    assert_eq!(pkt.len(), 28);
    assert_eq!(pkt[0], 0); // SC_CONTROL_MSG_TYPE_INJECT_KEYCODE
    assert_eq!(pkt[1], 0); // ACTION_DOWN
    assert_eq!(i32::from_be_bytes(pkt[2..6].try_into().unwrap()), 29); // KEYCODE_A
    assert_eq!(i32::from_be_bytes(pkt[10..14].try_into().unwrap()), 4096);
    assert_eq!(pkt[14], 0);
    assert_eq!(pkt[15], 1); // ACTION_UP
    assert_eq!(i32::from_be_bytes(pkt[16..20].try_into().unwrap()), 29);
    assert_eq!(i32::from_be_bytes(pkt[24..28].try_into().unwrap()), 4096);
}

#[test]
fn quickboot_fingerprint_validation_monitor_wake_and_error_filter() {
    let tmp = tempfile::tempdir().unwrap();
    let avd = tmp.path();
    fs::write(
        avd.join("config.ini"),
        "hw.ramSize=3072M\nhw.cpu.ncore=4\nhw.lcd.width=1080\nhw.lcd.height=2400\nimage.sysdir.1=system-images/android-35/google_apis/x86_64/\n",
    )
    .unwrap();

    // 1. Snapshot validation requires snapshot.pb + ram.bin + matching launch fingerprint.
    let fp_host = emulator::quickboot_fingerprint(avd, Some("host"), false);
    let fp_sw = emulator::quickboot_fingerprint(avd, Some("swiftshader_indirect"), false);
    assert_ne!(fp_host, fp_sw);
    assert!(!emulator::has_valid_quickboot_snapshot(avd, &fp_host));

    let snap_dir = avd.join("snapshots").join("default_boot");
    fs::create_dir_all(&snap_dir).unwrap();
    fs::write(snap_dir.join("snapshot.pb"), b"pb").unwrap();
    fs::write(snap_dir.join("ram.bin"), b"ram").unwrap();
    // Missing .soalth_quickboot_fp => treated as unverified/stale.
    assert!(!emulator::has_valid_quickboot_snapshot(avd, &fp_host));

    fs::write(snap_dir.join(".soalth_quickboot_fp"), &fp_host).unwrap();
    assert!(emulator::has_valid_quickboot_snapshot(avd, &fp_host));
    assert!(!emulator::has_valid_quickboot_snapshot(avd, &fp_sw));

    emulator::invalidate_quickboot_snapshot(avd);
    assert!(!snap_dir.exists());

    // 2. extract_emulator_error ignores non-fatal `WARNING | Failed to load snapshot 'default_boot'`
    //    so real fatal errors surface instead of misleading snapshot fallback notices.
    fs::write(
        avd.join(emulator::EMULATOR_LOG_FILE),
        "INFO | Starting emulator\nERROR | Vulkan driver failed to initialize\nWARNING | Failed to load snapshot 'default_boot'\n",
    )
    .unwrap();
    assert!(emulator::log_has_snapshot_load_failure(avd));
    let err = emulator::extract_emulator_error(avd).unwrap();
    assert!(
        err.contains("Vulkan driver failed"),
        "expected real error instead of snapshot warning, got: {err}"
    );

    // 3. wake_monitor interrupts an 8s idle monitor wait immediately (<250ms).
    let store = Arc::new(emulator::EmulatorStore::default());
    let store_bg = store.clone();
    let t0 = std::time::Instant::now();
    let h = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(25));
        store_bg.wake_monitor();
    });
    store.wait_monitor(std::time::Duration::from_secs(8));
    h.join().unwrap();
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(500),
        "monitor wakeup took too long: {:?}",
        t0.elapsed()
    );
}
