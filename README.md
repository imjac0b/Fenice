# Fenice

A macOS app that installs and updates Discord Phoenix in `/Applications`.

Fenice downloads the latest Phoenix desktop build from Discord's own update server, patches out the account access gate, re-signs the app so macOS will run it, and moves it into place. The Phoenix build is otherwise unchanged.

## How it works

1. Reads Discord's Phoenix manifest for this Mac's CPU (Apple silicon or Intel) and checks the package URL.
2. Downloads `full.distro`, refusing redirects or a size mismatch, and checks its SHA-256 while unpacking it (Brotli, then tar).
3. Patches the host executable so the function that checks the `2026-11-phoenix-app-access` experiment returns true.
4. Ad-hoc re-signs the outer `.app`, keeping only the entitlements that work without Discord's team ID and adding `disable-library-validation`. Without this, macOS kills the app with "Invalid Page" as soon as the patched code loads.
5. Quits a running copy and replaces it in `/Applications`.

The patch and the signing step are ports of [Vendicated/DiscordPhoenixPatcher](https://github.com/Vendicated/DiscordPhoenixPatcher) and its [PR #5](https://github.com/Vendicated/DiscordPhoenixPatcher/pull/5).

## Build

Requires Xcode 26 or later and [XcodeGen](https://github.com/yonaskolb/XcodeGen).

```sh
xcodegen generate
open Fenice.xcodeproj
```

The Xcode project is generated from `project.yml` and isn't checked in.

Fenice isn't sandboxed: it writes to `/Applications` and runs `/usr/bin/codesign`.

Not affiliated with Discord.
