#!/bin/sh
# Builds Fenice.app in target/<profile>/. Usage: scripts/bundle-macos.sh [debug|release] [--no-build]
set -eu
cd "$(dirname "$0")/.."
profile="${1:-release}"
if [ "${2:-}" != --no-build ]; then
  if [ "$profile" = release ]; then cargo build --release; else cargo build; fi
fi

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
app="target/$profile/Fenice.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "target/$profile/fenice" "$app/Contents/MacOS/Fenice"
[ -f assets/Fenice.icns ] && cp assets/Fenice.icns "$app/Contents/Resources/Fenice.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key><string>en</string>
	<key>CFBundleDisplayName</key><string>Fenice</string>
	<key>CFBundleExecutable</key><string>Fenice</string>
	<key>CFBundleIconFile</key><string>Fenice</string>
	<key>CFBundleIdentifier</key><string>hk.com.jacob.Fenice</string>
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

# Ad-hoc sign so Gatekeeper on this Mac accepts the bundle; use a Developer ID to distribute.
codesign --force --sign "${FENICE_SIGN_IDENTITY:--}" --options runtime "$app"
echo "$app"
