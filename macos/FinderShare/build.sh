#!/usr/bin/env bash
# Builds the window "Share" of Finder (DriveCraftShare.appex). It needs only the
# Xcode Command Line Tools.
#
#   macos/FinderShare/build.sh <arm64|x86_64> <folder> <app bundle ID> <shared folder> <version>
set -euo pipefail

arch=$1
out="$2/DriveCraftShare.appex"
app_id=$3
folder=$4
version=$5
here=$(cd "$(dirname "$0")" && pwd)

mkdir -p "$out/Contents/MacOS"
xcrun swiftc -O -swift-version 5 -warnings-as-errors \
    -application-extension -parse-as-library -module-name DriveCraftShare \
    -target "$arch-apple-macos13.0" \
    -framework FileProviderUI -Xlinker -e -Xlinker _NSExtensionMain \
    "$here"/*.swift "$here"/../Share/*.swift -o "$out/Contents/MacOS/DriveCraftShare"

for lang in en es; do
    mkdir -p "$out/Contents/Resources/$lang.lproj"
    cp "$here/$lang.strings" "$out/Contents/Resources/$lang.lproj/InfoPlist.strings"
done

# The same rule as "View Online" in macos/FinderExtension/build.sh: one item
# that exists online.
rule="fileproviderItems.@count == 1 AND SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.mode IN {\"none\", \"bin\"}).@count == 0"
cat >"$out/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleName</key><string>DriveCraftShare</string>
    <key>CFBundleDisplayName</key><string>DriveCraft</string>
    <key>CFBundleIdentifier</key><string>$app_id.share</string>
    <key>CFBundleExecutable</key><string>DriveCraftShare</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>CFBundleSupportedPlatforms</key><array><string>MacOSX</string></array>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>DriveCraftFinderFolder</key><string>$folder</string>
    <key>NSExtension</key>
    <dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.fileprovider-actionsui</string>
        <key>NSExtensionPrincipalClass</key><string>DriveCraftShare</string>
        <key>NSExtensionFileProviderActions</key>
        <array><dict>
            <key>NSExtensionFileProviderActionIdentifier</key><string>$app_id.share</string>
            <key>NSExtensionFileProviderActionName</key><string>Share Link</string>
            <key>NSExtensionFileProviderActionActivationRule</key><string>$rule</string>
        </dict></array>
    </dict>
</dict>
</plist>
PLIST
plutil -lint -s "$out/Contents/Info.plist"
