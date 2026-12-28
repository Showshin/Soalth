<div align="center">

<img src="src-tauri/icons/128x128@2x.png" alt="Soalth" width="84" height="84" />

# Soalth

**High-performance, minimalist Android Emulator Studio for desktop.**  
Built with **Rust**, **Tauri 2**, and **React** — engineered for 60 FPS GPU display streaming, 1-click native Android SDK & 8-thread ROM downloads, instant AVD provisioning, and reliable Windows process management.

<p>
  <a href="https://github.com/Showshin/Soalth/releases/latest"><img src="https://img.shields.io/github/v/release/Showshin/Soalth?style=for-the-badge&label=Release&labelColor=18181b&color=e85d3a" alt="Latest Release" /></a>
  <a href="https://github.com/Showshin/Soalth/releases"><img src="https://img.shields.io/github/downloads/Showshin/Soalth/total?style=for-the-badge&label=Total%20Downloads&labelColor=18181b&color=27272a" alt="Total Downloads" /></a>
  <a href="https://github.com/Showshin/Soalth/releases/latest"><img src="https://img.shields.io/github/downloads/Showshin/Soalth/latest/total?style=for-the-badge&label=Latest%20Downloads&labelColor=18181b&color=27272a" alt="Latest Release Downloads" /></a>
  <a href="https://github.com/Showshin/Soalth/actions/workflows/build.yml"><img src="https://img.shields.io/github/actions/workflow/status/Showshin/Soalth/build.yml?style=for-the-badge&label=CI%2FCD&labelColor=18181b" alt="CI/CD Build Status" /></a>
</p>

<p>
  <a href="https://github.com/Showshin/Soalth/stargazers"><img src="https://img.shields.io/github/stars/Showshin/Soalth?style=for-the-badge&label=Stars&labelColor=18181b&color=27272a" alt="GitHub Stars" /></a>
  <a href="https://github.com/Showshin/Soalth/network/members"><img src="https://img.shields.io/github/forks/Showshin/Soalth?style=for-the-badge&label=Forks&labelColor=18181b&color=27272a" alt="GitHub Forks" /></a>
  <a href="https://github.com/Showshin/Soalth/issues"><img src="https://img.shields.io/github/issues/Showshin/Soalth?style=for-the-badge&label=Issues&labelColor=18181b&color=27272a" alt="Open Issues" /></a>
  <a href="https://github.com/Showshin/Soalth/commits/main"><img src="https://img.shields.io/github/last-commit/Showshin/Soalth?style=for-the-badge&label=Updated&labelColor=18181b&color=27272a" alt="Last Commit" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0-27272a?style=for-the-badge&labelColor=18181b" alt="GPL-3.0 License" /></a>
</p>

<p>
  <strong>Download:</strong>&nbsp;
  <a href="https://github.com/Showshin/Soalth/releases/latest/download/Soalth_x64_en-US.msi">Windows (x64 .msi)</a>
  &nbsp;&middot;&nbsp;
  <a href="https://github.com/Showshin/Soalth/releases/latest/download/Soalth_aarch64.dmg">macOS (Apple Silicon .dmg)</a>
  &nbsp;&middot;&nbsp;
  <a href="https://github.com/Showshin/Soalth/releases/latest/download/soalth_amd64.deb">Linux (.deb)</a>
  &nbsp;/&nbsp;
  <a href="https://github.com/Showshin/Soalth/releases/latest/download/soalth_amd64.AppImage">.AppImage</a>
</p>

<p>
  <a href="#preview">Preview</a>
  &nbsp;&middot;&nbsp;
  <a href="#key-features">Features</a>
  &nbsp;&middot;&nbsp;
  <a href="#installation">Install</a>
  &nbsp;&middot;&nbsp;
  <a href="#development">Build from Source</a>
  &nbsp;&middot;&nbsp;
  <a href="CHANGELOG.md">Changelog</a>
</p>

<br />

<img src="screenshots/workspace-dark.png" alt="Soalth Studio — Main Workspace (Dark Theme)" width="100%" />

</div>

---

## Preview

### Main Studio — Dark & Light Themes

The primary workspace pairs a slim navigation rail (`Devices`, `Grid`, `Workspace`) and searchable device list with an asymmetric two-column **Overview Studio** — placing **Device Identity**, **Command Deck**, **Network & Proxy**, and live **CPU / RAM** telemetry side by side without clutter.

<table>
  <tr>
    <td align="center" width="50%">
      <img src="screenshots/workspace-dark.png" alt="Soalth Main Workspace — Dark Theme" />
      <br />
      <sub><strong>Carbon &amp; Warm Bone (Dark)</strong> — Active device telemetry, identity presets, and one-click ADB actions</sub>
    </td>
    <td align="center" width="50%">
      <img src="screenshots/workspace-light.png" alt="Soalth Main Workspace — Light Theme" />
      <br />
      <sub><strong>Warm Stone &amp; Charcoal (Light)</strong> — High-contrast daylight studio mode with instant theme switching</sub>
    </td>
  </tr>
</table>

### Device Provisioning & Smart Hardware Defaults

Create configured Android Virtual Devices in two focused steps: search across **66 preloaded hardware profiles**, select an Android system image, and launch with safe, high-performance defaults (`4 GB RAM`, hardware GPU acceleration, Quick Boot enabled).

<table>
  <tr>
    <td align="center" width="50%">
      <img src="screenshots/create-device.png" alt="Soalth New Device — Profile Selection" />
      <br />
      <sub><strong>Step 1 — Device Profile</strong> — Filter 66 preloaded device fingerprints or define a custom profile</sub>
    </td>
    <td align="center" width="50%">
      <img src="screenshots/hardware-config.png" alt="Soalth New Device — System and Hardware" />
      <br />
      <sub><strong>Step 2 — System &amp; Hardware</strong> — Local image detection with optimal RAM, CPU, and GPU defaults</sub>
    </td>
  </tr>
</table>

### Live Display Studio & SDK / MCP Control Center

Interact with running Android devices at **60 FPS** through a WebGL2-accelerated hardware viewport — docked or popped out into a DPI-aware standalone window — with `<2 ms` touch/keyboard control and a vertical side button rail, while installing the Android SDK, managing system images, backups, and the built-in **MCP Server** from one panoramic workspace.

<table>
  <tr>
    <td align="center" width="50%">
      <img src="screenshots/display-studio.png" alt="Soalth Live Android Display Studio" />
      <br />
      <sub><strong>Live Display Studio</strong> — 60 FPS GPU viewport, detached popup mode, live telemetry, and vertical side control rail</sub>
    </td>
    <td align="center" width="50%">
      <img src="screenshots/sdk-workspace.png" alt="Soalth Workspace — SDK and Built-in MCP Server" />
      <br />
      <sub><strong>Workspace &amp; MCP Hub</strong> — 1-click native SDK installer, storage recovery, and MCP client configs</sub>
    </td>
  </tr>
</table>

---

## Key Features

### Built-in MCP Server (AI Agent Ready)
- **Native Rust Model Context Protocol (`2025-03-26` / `2024-11-05`)**: Dual transport — **Streamable HTTP** (`http://127.0.0.1:<port>/mcp` with Bearer token auth) and **native stdio bridge** (`soalth.exe --mcp-stdio`) with zero Node.js or Python dependencies.
- **25 Structured Tools, 4 Resources & 2 Prompts**: Let Cursor, Claude Code, VS Code, Claude Desktop, or Antigravity list/create/start/stop AVDs, list and install SDK system images, capture native PNG screenshots, dump file-based `uiautomator` UI trees, tap/swipe/type, open Deep Links, inspect Logcat (line limit, alternation filter, clear), install APKs, wait for device readiness, and configure GPS/Proxy/Identity.
- **First-Class Device Identity in `create_device`**: Supply IMEI/IMEI2, MEID, phone number, ICCID, IMSI, SIM operator/MCC/MNC/ISO country, Android ID, Wi-Fi/Bluetooth MAC, serial, model/brand/manufacturer/device, build fingerprint, timezone, locale, and initial GPS coordinates. Profile names (display or brand-prefixed) are resolved automatically, defaults stay coherent per profile/locale, and per-AVD values are seeded once and persisted (surfaced by `get_device`). On first boot Soalth patches partition `build.prop` files for non-Play-Store images, applies runtime settings/SIM DB/MAC/GPS, and reports `uiautomator` diagnostics clearly when a hierarchy dump fails.
- **1-Click Client Config**: Copy ready-to-paste MCP configs directly from **Workspace**.

### Speed & Native Rust Core
- **1-Click Native Android SDK Installer**: Installs `cmdline-tools;latest`, `platform-tools`, and `emulator` directly from Google's `repository2-3.xml` in pure Rust over 8 parallel threads (zero Java required) with SHA-1 verification, live progress, and Cancel support right from **Workspace** or **Settings**.
- **8-Thread Native ROM Downloader**: Downloads official Android system images directly from Google's repository XML over 8 concurrent HTTP/1.1 Range streams (4x–8x faster than single-thread `sdkmanager`) with live `MB/s` throughput, ETA, chunk resume/retry, disk-space checks, streaming **SHA-1** verification, native ZIP extraction, and automatic `sdkmanager` fallback.
- **Instant Native AVD Provisioning**: Generates AVD directories, `config.ini`, and `.ini` pointers directly in Rust (`<20 ms`, zero JVM startup) when the target system image is already installed.
- **Fast XML Image Catalog & Native Uninstall**: Fetches available Android system images in ~0.3s via native Rust HTTP and removes unused system images directly without JVM overhead.
- **Thermal-Safe Hardware Defaults**: Automatically configures optimal RAM (`2–4 GB` by API/resolution), host GPU acceleration, Quick Boot, and capped CPU core counts, with a one-click **Optimize Config** action for legacy low-RAM / GPU-off AVDs.

### Windows Reliability & Process Control
- **Clean Exit & Job Object Reaping**: Assigns spawned emulators to a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and cleanly stops all active instances when closing the window or choosing tray **Quit**, plus automatic startup orphan reconciliation that re-imports valid orphaned AVDs and clears dangling `.ini` pointers or broken leftover directories.
- **Stale Lock Recovery & Crash-Free Stop**: Probes `multiinstance.lock` with OS-level exclusive locking (`fs2`), cleans unlocked stale locks before boot, detaches active display streams prior to shutdown (`-no-snapshot-save`), and sweeps unresponsive QEMU process trees cleanly.
- **Non-Blocking Concurrency & Zero-Spawn Stats**: Per-device locking, adaptive background polling, and direct ADB `/proc/stat` + `/proc/meminfo` CPU/RAM telemetry.
- **Delete All Data Wizard**: Selectively clear Soalth data, AVDs, caches, or logs from **Settings → Delete All Data** with space preview and confirmation while keeping the app responsive.

### Full Device Toolkit
- **60 FPS GPU Display Studio & Pixel-Accurate `<1 ms` Input**: Native Rust HTTP/2 gRPC (`EmulatorController`) streaming hub feeding a zero-copy WebGL2 `<canvas>` shared across the Display tab, DPI-safe Detached Popup, and Grid. Uses exact `object-fit: contain` coordinate mapping with letterbox rejection, multiplexed HTTP/2 gRPC `sendTouch` / `sendKey` (`<1 ms`) over a zero-SQLite keep-alive loopback FIFO input queue (with `scrcpy-server v5.2` / `monkey` / `adb` fallbacks), honest round-trip input latency telemetry (`Touch X ms`), WebCodecs H.264 / RAW fallbacks, full host keyboard/Unicode input, vertical hardware button rail, and inline Text / Deep Link injection.
- **66 Preloaded Fingerprint Profiles**: Search, create, and delete hardware profiles plus live ADB spoofing for IMEI / IMEI2, MEID, phone number, ICCID, IMSI, SIM country/operator/MCC/MNC, Android ID, Wi-Fi / Bluetooth MAC, serial, timezone, locale, and initial GPS. Profiles created through MCP apply their fingerprint and identity automatically (coherent timezone/locale/phone defaults, non-empty device/Bluetooth names and `ro.carrier`).
- **Command Deck & Lifecycle**: Quick Boot, Cold Boot, Snapshots, Clone, `.tar.gz` Export/Import, File Explorer, Mock GPS, ADB Root / Magisk Root / Hide Root, CA cert & Proxy setup, Screen Captures, Logcat, and a local REST API ([`openapi.json`](openapi.json)).

---

## Installation

Download the installer for your platform from the [Latest Release](https://github.com/Showshin/Soalth/releases/latest):

| Platform | Package | Notes |
| :--- | :--- | :--- |
| **Windows (x64)** | [`Soalth_x64_en-US.msi`](https://github.com/Showshin/Soalth/releases/latest/download/Soalth_x64_en-US.msi) | Run the MSI installer, then launch **Soalth** and open **Workspace** to verify or install Android SDK tools. |
| **macOS (Apple Silicon)** | [`Soalth_aarch64.dmg`](https://github.com/Showshin/Soalth/releases/latest/download/Soalth_aarch64.dmg) | Open the `.dmg` and drag **Soalth** to Applications. |
| **Linux (x64)** | [`soalth_amd64.deb`](https://github.com/Showshin/Soalth/releases/latest/download/soalth_amd64.deb) / [`soalth_amd64.AppImage`](https://github.com/Showshin/Soalth/releases/latest/download/soalth_amd64.AppImage) | Install via `sudo apt install ./soalth_amd64.deb` or run the `.AppImage` directly. |

---

## Tech Stack

| Layer | Technologies |
| :--- | :--- |
| **Core Backend** | Rust, Tauri 2, `tokio`, `h2` (HTTP/2 gRPC), `reqwest` (`rustls`), `zip`, `sha1`, `quick-xml`, `rusqlite`, `actix-web`, `fs2` |
| **Desktop UI** | React 18, TypeScript, Vite, WebGL2, WebCodecs, Lucide Icons, Geist Variable |
| **Testing** | Rust unit & integration tests (`cargo test`), Playwright end-to-end UI suite |

---

## Development

```bash
# Install frontend dependencies
npm install

# Run desktop app in development mode
npm run tauri dev

# Verify Rust formatting, lints, and tests
cd src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test

# Build frontend & run Playwright UI tests
npm run build && npm test
```

### Building the Windows MSI Package

```bash
npm run tauri build -- --bundles msi
```

---

## Acknowledgments

Thanks to [engnzdl/enmulator](https://github.com/engnzdl/enmulator) for the original core foundation.

## License

Licensed under the **GNU General Public License v3.0** — see [LICENSE](LICENSE).
