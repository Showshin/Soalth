# Changelog

All notable changes to **Soalth** are documented in this file.

## [1.0.0] — 2026-12-26

### Highlights
- **Soalth Brand & Signature Studio UI**: Custom geometric `S` monogram icon set, Left Navigation Rail (`Devices`, `Live Wall`, `Workspace`), hairline device list, sticky command header, segmented pill tabs, asymmetric 2-column Overview Studio (`Device Identity` + `Command Deck` + `Network & Proxy`), right slide-over Settings drawer, and **Carbon & Warm Bone** (dark) / **Warm Stone & Charcoal** (light) themes.
- **8-Thread Native Rust ROM Downloader**: Parallel HTTP/1.1 Range downloads directly from Google's Android SDK repository with live speed (`MB/s`), ETA, chunk retry/resume, disk-space safety checks, streaming SHA-1 verification, native ZIP extraction, and automatic `sdkmanager` fallback.
- **Instant Native AVD Creation**: Creates AVD directories, `config.ini`, and `.ini` pointers directly in Rust (`<20ms`, zero JVM overhead) when the target system image is already installed.
- **Fast Parallel XML Image Listing**: Loads available Android system images in ~0.3s via Rust HTTP instead of slow JVM `sdkmanager --list`.
- **Windows Reliability Fixes**: OS-level lock probing (`fs2`) with automatic cleanup of stale `multiinstance.lock` files, multi-stage **Stop** and **Force Stop** with Windows process-tree termination and orphaned QEMU cleanup, smart hardware defaults (`3–4 GB RAM`, GPU acceleration, Quick Boot), one-click **Optimize Config** for legacy AVDs, non-blocking per-device locking, 1 MB streaming clone copy, and adaptive low-CPU background monitoring.
- **Windows x64 MSI Packaging**: Clean per-user `Soalth_1.0.0_x64_en-US.msi` installer with full WixUI wizard installing to `%LOCALAPPDATA%\Programs\Soalth`.
