<h1><img src="assets/icon.png" alt="Fenice" width="36" align="absmiddle" /> Fenice</h1>

A macOS, Windows, and Linux app that installs and updates Discord Phoenix. It's written in Rust with [gpui](https://www.gpui.rs).

Fenice downloads the latest Phoenix desktop build from Discord's own update server, patches out the account access gate, and moves it into place. The Phoenix build is otherwise unchanged.

It can also leave Phoenix to Discord: the **Stable Client** tab patches the stable Discord client so it switches *itself* to Phoenix (see [Switching the stable client](#switching-the-stable-client)), without Fenice downloading anything.

On iOS there's no update server to lean on, so the **IPA** tab takes a different route: point it at a decrypted stable Discord `.ipa` and it patches the app to boot its bundled Phoenix past the access experiment and Nitro gate (see [Patching an iOS IPA](#patching-an-ios-ipa)).

| | macOS | Windows | Linux |
|---|---|---|---|
| Installs to | `/Applications` | `%LOCALAPPDATA%\Programs\Discord Phoenix`, plus a Start Menu shortcut | `~/.local/share/discord-phoenix`, plus a `.desktop` entry |
| Host patched | Mach-O (arm64, x86_64) | PE (x64, ARM64) | ELF (x64, ARM64) |

## How it works

1. Reads Discord's Phoenix manifest for this computer's OS and CPU (the real CPU, even under Rosetta or x64 emulation) and checks the package URL.
2. Downloads `full.distro`, refusing redirects or a size mismatch, and checks its SHA-256 while unpacking it (Brotli, then tar).
3. Patches the host executable so the function that checks the `2026-11-phoenix-app-access` experiment returns true.
4. macOS only: ad-hoc re-signs the outer `.app`, keeping only the entitlements that work without Discord's team ID and adding `disable-library-validation`. Without this, macOS kills the app with "Invalid Page" as soon as the patched code loads.
5. Quits a running copy and replaces it.
6. Runs in the menu bar / system tray when you close the window, checks for Discord Phoenix and Fenice updates every 30 minutes, sends a native notification when a new version is found, and can self-update Fenice from GitHub Releases.

The patch and the signing step are ports of [Vendicated/DiscordPhoenixPatcher](https://github.com/Vendicated/DiscordPhoenixPatcher) and its [PR #5](https://github.com/Vendicated/DiscordPhoenixPatcher/pull/5).

## Client mod

Fenice can inject a native client mod (`libfenice_mod`) into the Phoenix build, adding a **FENICE** section inside Discord's own Settings and a hot-loadable plugin system. Inject or re-inject it from the **Phoenix** tab (it applies to Phoenix only).

- A **FENICE** section (Plugins, Console & Logs) appears in Discord Settings. Open it any time with `⌘⇧F` (`Ctrl+Shift+F` on Windows/Linux), or reload all plugins with `⌘⇧R`.
- Plugins live in `~/Library/Application Support/Fenice/plugins` (macOS), `~/.local/share/Fenice/plugins` (Linux), or `%LOCALAPPDATA%\Fenice\plugins` (Windows). Drop a compiled `.dylib` / `.so` / `.dll` in and Fenice hot-loads it within ~1.5 s — no Discord restart. A few starter plugins ship with Fenice.

See [PLUGINS.md](PLUGINS.md) for the plugin API and how to write one.

## Switching the stable client

The stable Discord desktop client now ships with a built-in switch to Phoenix, but it's gated behind a server-side rollout and a Nitro requirement. The **Stable Client** tab unlocks it on your machine, so Discord fetches and runs Phoenix through its own updater — Fenice never downloads Phoenix itself.

- **Switch to Phoenix** patches the stable client's `discord_desktop_core` module (`core.asar`, in Discord's own data folder, so no re-signing is needed). An injected driver uses Discord's own updater to install Phoenix and points the launcher at it.
- To get past the "Get Nitro" screen, Fenice also runs its access-gate patch on the Phoenix host the client downloads (Mach-O plus an ad-hoc re-sign on macOS, PE on Windows, ELF on Linux) — the same patch it applies when it installs Phoenix itself.
- **Switch back to stable** points the launcher back at the stable app, and **Remove** restores the original `core.asar`.

Discord replaces these files when it updates the module or Phoenix, so re-run the switch if it stops working.

| | macOS | Windows | Linux |
|---|---|---|---|
| `core.asar` patched in | `~/Library/Application Support/discord` | `%LOCALAPPDATA%\Discord` (user data and switch flag in `%APPDATA%\discord`) | `~/.config/discord`, or the Flatpak (`~/.var/app/com.discordapp.Discord`) or snap equivalent |
| Quitting Discord | AppleScript quit | Ends its processes (closing the window only hides it in the tray) | SIGTERM, then a kill after 12 seconds |
| Reopening Discord | `open -a Discord` | `Update.exe --processStart Discord.exe` | `discord` on `PATH` (or the usual install folders), `flatpak run`, or the snap |

## Patching an iOS IPA

Recent stable Discord iOS builds bundle the Phoenix host (`PhoenixFatClient.framework`, the same Rust client as desktop) but only boot it once you pass a server-side rollout and a Nitro check — otherwise the native launcher stays on React Native and shows the "Get Nitro" screen. The **IPA** tab patches a decrypted `.ipa` so it always boots Phoenix, with the access gate already open.

Pick a decrypted `.ipa` (from a tool like a decrypter — App Store IPAs are FairPlay-encrypted and won't work) and Fenice repackages it with two Mach-Os patched:

- **`PhoenixFatClient`** gets the same access-gate patch Fenice applies everywhere else, so the function that checks the dated `…-phoenix-app-access` experiments returns true and Phoenix itself drops the Nitro gate.
- **`DiscordExtensionShared`** has its `phoenixLaunchClient` getter overwritten to return `"phoenix"`, so `DCDPhoenixLaunchManager` takes its normal launch path into the bundled Phoenix instead of falling back to React Native. (`"phoenix"` is a 7-byte Swift *small string*, returned inline in registers — no allocation, so the patch is just a short `movz`/`movk` stub ending in `ret`.)

The main `Discord` executable is left untouched; every other entry in the archive is copied across without recompressing.

Patching invalidates the bundle's code signature, so the output `.ipa` is **unsigned**. Install it with a sideloading tool that re-signs for your device — TrollStore, Sideloadly, or AltStore.

## Running on macOS

Release builds on GitHub are ad-hoc signed (not notarized with an Apple Developer ID), so macOS Gatekeeper will warn that `Fenice.app` is damaged or from an unidentified developer after download.

To open it:

1. Unzip `Fenice-*.zip` and move `Fenice.app` into `/Applications`.
2. Clear the quarantine attribute in Terminal:

```sh
xattr -cr /Applications/Fenice.app
```

3. Open `Fenice.app` normally.

## Build

Requires a recent stable Rust (edition 2024). On macOS you also need Xcode for gpui's Metal shaders; on Windows, the MSVC build tools; on Linux, X11/Wayland, Vulkan, `xkbcommon`, and `fontconfig` development headers.

```sh
cargo run                       # run from source
scripts/bundle-macos.sh         # macOS: target/release/Fenice.app (ad-hoc signed)
cargo build --release           # Windows / Linux: target/release/fenice(.exe)
```

Pushing a version tag (`git tag v1.0.1 && git push origin v1.0.1`) makes GitHub Actions build macOS (Apple Silicon and Intel), Windows (x64 and ARM64), and Linux (x64 and ARM64) and attach them to a GitHub release (`.github/workflows/build.yml`). Keep the tag in step with `version` in `Cargo.toml`.

To sign a local macOS bundle with your own Developer ID, set `FENICE_SIGN_IDENTITY` (and optionally `FENICE_BUNDLE_ID`) before running `scripts/bundle-macos.sh`.

The icons come from `assets/icon.svg`. After changing it, run `cargo run --example make_icons` on a Mac to regenerate `Fenice.icns`, `Fenice.ico` and `icon.png`.

Two online tests are skipped by default. They download real Phoenix builds:

```sh
FENICE_TEST_DIR=/tmp/fenice cargo test --release -- --ignored --nocapture
```

`real_packages` patches all four builds; `extract_and_sign` unpacks (and on macOS re-signs) this machine's build into the test folder.

Fenice isn't sandboxed: it writes to `/Applications` and runs `/usr/bin/codesign`.

Not affiliated with Discord.
