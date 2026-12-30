# Changelog

All notable changes to **Soalth** are documented in this file.

## [1.2.5] — 2026-12-30

### Highlights
- **UI Responsiveness & Streaming Efficiency**: Enabled SQLite WAL mode, offloaded blocking Tauri IPC commands off the UI thread, replaced `dumpsys cpuinfo` fallback with lightweight `/proc/stat` + `/proc/meminfo` reads, pooled zero-copy gRPC frame buffers, auto-suspended streaming when hidden/minimized, and added cooperative macrotask yielding to eliminate UI freezes and cut streaming CPU usage.
- **Strict FIFO Input & Faster Phone Controls**: Unified keyboard text and control events into a strict FIFO queue with printable-character coalescing, scroll-burst coalescing that cancels immediately on tap, `Ctrl+A/C/X/Z` shortcut forwarding, horizontal/vertical gRPC scrolling, and fast MCP input routing.
- **Faster Startup & Reliable Offline Detection**: Added instant `Condvar` monitor wakeups, verified Quick Boot snapshot fingerprinting (eliminating false `Failed to load snapshot 'default_boot'` warnings), reliable ADB socket error propagation with CLI fallback, and immediate cleanup of dead device states.
- **Lean Memory Footprint & WebGL2 Black-Screen Fix**: Lowered default AVD RAM/CPU budgets (`2048 MB / 2 CPU` for API 33–35, `2560 MB` for API 36+, `1536 MB` for API ≤32) with post-boot guest cache trimming and Windows working-set release, preserved WebGL2 drawing buffers on Windows WebView2, and added automatic fallback if Host GPU gRPC emits black frames.

## [1.2.4] — 2026-12-29

### Highlights
- **Layout-Safe Keyboard Input**: Removed the QEMU gRPC `sendKey(text)` route, which translated typed characters through a US keymap and produced wrong symbols on non-US Android layouts (for example `@`/`#` on en-GB devices). Text now uses guest-side scrcpy `KeyCharacterMap` injection or direct ADB `input text` fallback, and Studio forwards Unicode code points beyond the BMP (emoji).
- **MCP Automation & Diagnostics**: Added compact/filterable `ui_tree` JSON nodes (with bounds, center, clickable, checkable, checked, selected state), `tap_text`, `tap_resource_id`, `wait_for_text`, and `long_press` helpers; screenshot now returns image/device dimensions, scale factors, and optional `save_path` file output; `adb_shell` accepts `timeout_ms`, retries transient failures once, and reports device status/boot state/command; `get_logcat` returns structured `{count, lines, cleared, filter, lines_requested}` JSON; `install_apk` exposes `replace` (data-preserving `-r`), supports `.apkm`/`.xapk` split archives, and returns package/version metadata.

## [1.2.3] — 2026-12-28

### Highlights
- **Resilient Windows MSI Upgrades**: Pinned the WiX `UpgradeCode` and added a custom WiX template with `IgnoreRemoveFailure="yes"` so future MSI installers can still install over a broken or orphaned previous registration (for example, leftover Windows Installer keys after a forced third-party uninstall) instead of failing with Error 1714 / 1612.

## [1.2.2] — 2026-12-28

### Highlights
- **Bundled Profiles for Android 16, 17 & 18**: Added 12 preloaded device profiles covering API 36 (Android 16), API 37 (Android 17), and API 38 (Android 18 Beta 2) with full hardware, fingerprint, identity, and SIM defaults. Fingerprint release mapping now resolves Android 17/18 to API 37/38 so new profiles automatically select matching system images, bringing the bundled library to 78 profiles.
- **Default WiX Installer UI**: Restored the stock WiX wizard for Windows MSI installers (removed custom banner/dialog artwork) so all installer pages remain readable and properly aligned.

## [1.2.1] — 2026-12-28

### Highlights
- **First-Class Identity & Profile Application in MCP `create_device`**: Added `imei`, `imei2`, `meid`, `phone_number`, `iccid`, `imsi`, `sim_operator_alpha`, `sim_operator_numeric`, `carrier_name`, `mcc`, `mnc`, `iso_country`, `android_id`, `wifi_mac`, `bluetooth_mac`, `bluetooth_name`, `serial`, `model`, `brand`, `manufacturer`, `device`, `fingerprint`, `timezone`, `locale`, `latitude`, and `longitude` parameters. Values are seeded once per AVD, persisted in the library, and surfaced by `get_device`. Display names (`Pixel 9 Pro`) and brand-prefixed names (`Google Pixel 9 Pro`) resolve automatically; unknown profiles return the full valid list.
- **Automatic Profile, Build Fingerprint & SIM Provisioning**: Selecting a profile now sets `hw.device.name`/manufacturer and the persisted `fingerprint_profile`; on first boot Soalth enables writable-system overlay, patches partition `build.prop` files (model/brand/manufacturer/device/name/fingerprint/release/carrier/locale), updates `content://telephony/siminfo` (number, carrier, ICCID, IMSI, MCC/MNC, ISO country), seeds Android ID/Wi-Fi MAC/Bluetooth MAC/serial/IMEI, sets non-empty device/Bluetooth names and `persist.sys.locale`/`system_locales`, and applies initial GPS (mock `gps` provider + `geo fix`) so `dumpsys location` has a real last location. Defaults stay coherent with the profile/locale country (e.g. US carrier + `America/New_York` + `en-US`).
- **MCP Tooling Fixes & Additions**: Fixed `ui_tree` on API 34+ by dumping to a temp file and returning raw `uiautomator` diagnostics when parsing/dumping fails. Added `list_system_images` and `install_system_image` (8-thread native downloader, headless fallback), `wait_until_ready` + `timeout_secs` on `start_device`, `clear` and `|` alternation filtering on `get_logcat`, and alias support for `adb_shell` (`cmd`/`command`) and `install_apk` (`apk_path`/`path`) with explicit descriptions.
- **Identity State Persistence**: `set_device_identity` and `set_device_extras` now update the persisted device identity, and `apply_profile` accepts display names and re-applies runtime identity.

## [1.2.0] — 2026-12-28

### Highlights
- **Pixel-Accurate Touch & `<1 ms` Native gRPC Input**: Added exact `object-fit: contain` coordinate mapping (`src/lib/touchMap.ts`) with letterbox black-bar rejection and chassis-centered touch ripples across Display Tab and Detached Popup. Added instant `config.ini` physical LCD scaling across all input engines (`gRPC`, `scrcpy`, `monkey`, `adb`), multiplexed HTTP/2 QEMU gRPC `EmulatorController.sendTouch` / `sendKey` (`<1 ms`, zero ADB/Java overhead), zero-SQLite HTTP/1.1 keep-alive `POST /input/{id}` + `POST /text/{id}` loopback endpoints, strict FIFO input queueing with latest-`move` coalescing, and honest round-trip input latency telemetry (`Touch X ms` with active engine tooltip).
- **Startup Orphan AVD Recovery & Pointer Self-Healing**: `reconcile_on_startup()` now automatically re-imports valid orphaned AVDs into `library.sqlite` (preventing empty `0/0` device lists after external cleanup), removes broken/incomplete unlocked leftover folders, and cleans dangling `soalth_*.ini` pointers while preserving pointers to other active libraries. `library::available()` and `recover` also auto-clean dangling pointers before rejecting names with `"Already exists"`.

## [1.1.0] — 2026-12-27

### Highlights
- **60 FPS Native GPU Display Streaming**: Built a native Rust HTTP/2 gRPC (`EmulatorController.streamScreenshot`) streaming hub paired with a zero-copy WebGL2 `<canvas>` renderer (`SLGR` framing, O(1) watch slot shared across Display tab, Detached Popup, and Grid). Launches interactive AVDs with host GPU acceleration (`-gpu host -qt-hide-window -grpc`), routes `<2 ms` touch/scroll/keyboard/Unicode input over an on-demand SHA-1-verified `scrcpy-server v5.2` control channel, and automatically falls back to WebCodecs H.264 (`SLH2`) or raw frames when needed.
- **DPI-Safe Detached Display Popup**: Clamps detached Display windows inside the active monitor work area across multi-monitor DPI setups, supports smooth titlebar dragging, and displays a compact live `GPU · 60 FPS · ms` telemetry pill.
- **1-Click Native Android SDK Installer**: Pure-Rust, 8-thread, zero-Java installer pulling `cmdline-tools;latest`, `platform-tools`, and `emulator` directly from Google's `repository2-3.xml` with streaming SHA-1 verification, live speed/progress, and Cancel support from both **Workspace** and **Settings → Android SDK**.
- **Delete All Data Wizard & Clean Lifecycle**: Replaced OS uninstall hooks with a safe **Delete All Data** modal (5 selectable data categories with space estimate and confirmation dialog) that stops active emulators without locking Soalth into shutdown state; permanent AVD deletion and native Rust system-image removal; Windows Job Object (`KILL_ON_JOB_CLOSE`) auto-reaping on exit or crash, startup orphan reconciliation, zero-crash Stop (`-no-snapshot-save`), and simplified tray `"Quit"`.
- **Zero-Spawn Live Telemetry**: Replaced `dumpsys cpuinfo` polling with direct ADB `/proc/stat` and `/proc/meminfo` reads.

## [1.0.0] — 2026-12-26

### Highlights
- **Soalth Brand & Signature Studio UI**: Custom geometric `S` monogram icon set, Left Navigation Rail (`Devices`, `Live Wall`, `Workspace`), hairline device list, sticky command header, segmented pill tabs, asymmetric 2-column Overview Studio (`Device Identity` + `Command Deck` + `Network & Proxy`), right slide-over Settings drawer, and **Carbon & Warm Bone** (dark) / **Warm Stone & Charcoal** (light) themes.
- **8-Thread Native Rust ROM Downloader**: Parallel HTTP/1.1 Range downloads directly from Google's Android SDK repository with live speed (`MB/s`), ETA, chunk retry/resume, disk-space safety checks, streaming SHA-1 verification, native ZIP extraction, and automatic `sdkmanager` fallback.
- **Instant Native AVD Creation**: Creates AVD directories, `config.ini`, and `.ini` pointers directly in Rust (`<20ms`, zero JVM overhead) when the target system image is already installed.
- **Fast Parallel XML Image Listing**: Loads available Android system images in ~0.3s via Rust HTTP instead of slow JVM `sdkmanager --list`.
- **Windows Reliability Fixes**: OS-level lock probing (`fs2`) with automatic cleanup of stale `multiinstance.lock` files, multi-stage **Stop** and **Force Stop** with Windows process-tree termination and orphaned QEMU cleanup, smart hardware defaults (`3–4 GB RAM`, GPU acceleration, Quick Boot), one-click **Optimize Config** for legacy AVDs, non-blocking per-device locking, 1 MB streaming clone copy, and adaptive low-CPU background monitoring.
- **Windows x64 MSI Packaging**: Clean per-user `Soalth_1.0.0_x64_en-US.msi` installer with full WixUI wizard installing to `%LOCALAPPDATA%\Programs\Soalth`.
