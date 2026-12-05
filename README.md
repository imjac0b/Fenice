# Fenice

A macOS and Windows app that installs and updates Discord Phoenix. It's written in Rust with [gpui](https://www.gpui.rs).

Fenice downloads the latest Phoenix desktop build from Discord's own update server, patches out the account access gate, and moves it into place. The Phoenix build is otherwise unchanged.

| | macOS | Windows |
|---|---|---|
| Installs to | `/Applications` | `%LOCALAPPDATA%\Programs\Discord Phoenix`, plus a Start Menu shortcut |
| Host patched | Mach-O (arm64, x86_64) | PE (x64, ARM64) |

## How it works

1. Reads Discord's Phoenix manifest for this computer's OS and CPU (the real CPU, even under Rosetta or x64 emulation) and checks the package URL.
2. Downloads `full.distro`, refusing redirects or a size mismatch, and checks its SHA-256 while unpacking it (Brotli, then tar).
3. Patches the host executable so the function that checks the `2026-11-phoenix-app-access` experiment returns true.
4. macOS only: ad-hoc re-signs the outer `.app`, keeping only the entitlements that work without Discord's team ID and adding `disable-library-validation`. Without this, macOS kills the app with "Invalid Page" as soon as the patched code loads.
5. Quits a running copy and replaces it.

The patch and the signing step are ports of [Vendicated/DiscordPhoenixPatcher](https://github.com/Vendicated/DiscordPhoenixPatcher) and its [PR #5](https://github.com/Vendicated/DiscordPhoenixPatcher/pull/5).

## Build

Requires a recent stable Rust (edition 2024). On macOS you also need Xcode for gpui's Metal shaders; on Windows, the MSVC build tools.

```sh
cargo run                       # run from source
scripts/bundle-macos.sh         # macOS: target/release/Fenice.app (ad-hoc signed)
cargo build --release           # Windows: target/release/fenice.exe, icon embedded
```

Set `FENICE_SIGN_IDENTITY` to a Developer ID to sign the macOS bundle for distribution. Pushing a version tag (`git tag v1.0.1 && git push origin v1.0.1`) makes GitHub Actions build all four targets and attach them to a GitHub release (`.github/workflows/build.yml`). Keep the tag in step with `version` in `Cargo.toml`.

The release signs the macOS app with a Developer ID and notarizes it when these repository secrets are set; without them it is only ad-hoc signed and Gatekeeper blocks it after download:

| Secret | Value |
|---|---|
| `MACOS_CERTIFICATE` | Your "Developer ID Application" certificate and key exported as `.p12`, base64-encoded (`base64 -i cert.p12 \| pbcopy`) |
| `MACOS_CERTIFICATE_PASSWORD` | The password you set when exporting the `.p12` |
| `APPLE_API_KEY` | The contents of an App Store Connect API key file (`AuthKey_XXXXXX.p8`) |
| `APPLE_API_KEY_ID` | That key's ID |
| `APPLE_API_ISSUER_ID` | The issuer ID shown above the keys list in App Store Connect |

The icons come from `assets/icon.svg`. After changing it, run `cargo run --example make_icons` on a Mac to regenerate `Fenice.icns`, `Fenice.ico` and `icon.png`.

Two online tests are skipped by default. They download real Phoenix builds:

```sh
FENICE_TEST_DIR=/tmp/fenice cargo test --release -- --ignored --nocapture
```

`real_packages` patches all four builds; `extract_and_sign` unpacks (and on macOS re-signs) this machine's build into the test folder.

Fenice isn't sandboxed: it writes to `/Applications` and runs `/usr/bin/codesign`.

Not affiliated with Discord.
