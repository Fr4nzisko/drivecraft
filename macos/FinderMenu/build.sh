#!/usr/bin/env bash
# Builds the Finder menu extension (DriveCraftMenu.appex). It needs only the
# Xcode Command Line Tools. The caller signs it with menu.entitlements.
#
#   macos/FinderMenu/build.sh <arm64|x86_64> <folder> <app bundle ID> <shared folder> <version>
set -euo pipefail

arch=$1
out="$2/DriveCraftMenu.appex"
app_id=$3
folder=$4
version=$5
here=$(cd "$(dirname "$0")" && pwd)

mkdir -p "$out/Contents/MacOS"
xcrun swiftc -O -swift-version 5 -warnings-as-errors \
    -application-extension -parse-as-library -module-name DriveCraftMenu \
    -target "$arch-apple-macos11.0" \
    -framework Cocoa -framework FinderSync -Xlinker -e -Xlinker _NSExtensionMain \
    "$here/Menu.swift" "$here"/../Share/*.swift -o "$out/Contents/MacOS/DriveCraftMenu"

cat >"$out/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>DriveCraftMenu</string>
    <key>CFBundleDisplayName</key><string>DriveCraft</string>
    <key>CFBundleIdentifier</key><string>$app_id.menu</string>
    <key>CFBundleExecutable</key><string>DriveCraftMenu</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>CFBundleSupportedPlatforms</key><array><string>MacOSX</string></array>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSUIElement</key><true/>
    <key>DriveCraftFinderFolder</key><string>$folder</string>
    <key>NSExtension</key>
    <dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.FinderSync</string>
        <key>NSExtensionPrincipalClass</key><string>DriveCraftMenu</string>
        <key>NSExtensionAttributes</key><dict/>
    </dict>
</dict>
</plist>
EOF
plutil -lint -s "$out/Contents/Info.plist"
