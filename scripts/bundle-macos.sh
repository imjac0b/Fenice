#!/bin/sh
# Builds Fenice.app in target/<profile>/. Usage: scripts/bundle-macos.sh [debug|release] [--no-build]
set -eu
cd "$(dirname "$0")/.."
profile="${1:-release}"
export TOOLCHAINS="${TOOLCHAINS:-default,metal}"
if [ "${2:-}" != --no-build ]; then
  if [ "$profile" = release ]; then cargo build --workspace --release; else cargo build --workspace; fi
fi

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
app="target/$profile/Fenice.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/plugins"
cp "target/$profile/fenice" "$app/Contents/MacOS/Fenice"
[ -f "target/$profile/libfenice_mod.dylib" ] && cp "target/$profile/libfenice_mod.dylib" "$app/Contents/Resources/libfenice_mod.dylib"
for plugin in libwindow_tweaks.dylib libevent_logger.dylib libmessage_logger.dylib libmessage_latency.dylib libsplit_large_messages.dylib libfix_vg.dylib; do
  [ -f "target/$profile/$plugin" ] && cp "target/$profile/$plugin" "$app/Contents/Resources/plugins/$plugin"
done
[ -f assets/Fenice.icns ] && cp assets/Fenice.icns "$app/Contents/Resources/Fenice.icns"

bundle_id="${FENICE_BUNDLE_ID:-io.github.imjac0b.Fenice}"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key><string>en</string>
	<key>CFBundleDisplayName</key><string>Fenice</string>
	<key>CFBundleExecutable</key><string>Fenice</string>
	<key>CFBundleIconFile</key><string>Fenice</string>
	<key>CFBundleIdentifier</key><string>$bundle_id</string>
	<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
	<key>CFBundleName</key><string>Fenice</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
	<key>LSMinimumSystemVersion</key><string>11.0</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSHumanReadableCopyright</key><string>Installs Discord Phoenix. Not affiliated with Discord.</string>
</dict>
</plist>
PLIST

# Ad-hoc signed by default, which only runs on the Mac that built it. Set FENICE_SIGN_IDENTITY to a
# "Developer ID Application" identity to sign for distribution and notarization.
identity="${FENICE_SIGN_IDENTITY:--}"
if [ "$identity" = - ]; then
  codesign --force --sign - --options runtime "$app"
else
  # Notarization needs the hardened runtime and a secure timestamp.
  codesign --force --sign "$identity" --options runtime --timestamp "$app"
fi
codesign --verify --strict --verbose=1 "$app"
echo "$app"
