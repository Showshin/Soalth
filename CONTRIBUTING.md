# Contributing to Soalth

Thanks for contributing to **Soalth**.

## Development Setup

Requirements:
- Node.js 20+
- Rust stable toolchain
- Android SDK (for live emulator testing)

```bash
npm install
npm run tauri dev
```

## Verification Before Opening a PR

1. Format and lint Rust code:
   ```bash
   cd src-tauri
   cargo fmt --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   ```
2. Build frontend and run UI tests:
   ```bash
   npm run build
   npm test
   ```

## License

All contributions are licensed under **GPLv3** — see [LICENSE](LICENSE).
