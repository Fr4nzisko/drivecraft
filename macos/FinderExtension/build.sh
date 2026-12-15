#!/usr/bin/env bash
# Builds the Finder extension (DriveCraftFinder.appex). It needs only the
# Xcode Command Line Tools.
#
#   macos/FinderExtension/build.sh <arm64|x86_64> <folder> <app bundle ID> <shared folder> <version>
set -euo pipefail

arch=$1
out="$2/DriveCraftFinder.appex"
app_id=$3
folder=$4
version=$5
here=$(cd "$(dirname "$0")" && pwd)

mkdir -p "$out/Contents/MacOS"
xcrun swiftc -O -swift-version 5 -warnings-as-errors \
    -application-extension -parse-as-library -module-name DriveCraftFinder \
    -target "$arch-apple-macos13.0" \
    -framework FileProvider -Xlinker -e -Xlinker _NSExtensionMain \
    "$here"/*.swift -o "$out/Contents/MacOS/DriveCraftFinder"

# The context menu. "demand" and the other modes are in crates/core/src/finder.rs.
# A mode shows when one of the selected items does not have it.
actions=""
action() { # <identifier> <name> <rule>
    actions+="<dict><key>NSExtensionFileProviderActionIdentifier</key><string>$app_id.$1</string>"
    actions+="<key>NSExtensionFileProviderActionName</key><string>$2</string>"
    actions+="<key>NSExtensionFileProviderActionActivationRule</key><string>$3</string></dict>"
}
# The sections ("Recent" and the others) hold links, and no files with a mode.
files="SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.nav == YES).@count == 0"
other_mode() {
    echo "SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.mode != \"$1\" AND \$fileproviderItem.userInfo.mode != \"none\").@count &gt; 0 AND $files"
}
one="fileproviderItems.@count == 1"
# The folder "Shared with me" has the mode "none": it does not exist online.
real="$one AND SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.mode IN {\"none\", \"bin\"}).@count == 0"
action page "Open in DriveCraft" "$one AND SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.section == YES).@count == 1"
# "Share Link" has a window: macos/FinderShare.
action view "View Online" "$real"
action path "Get Local Path" "$one AND SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.mode == \"bin\").@count == 0"
action restore "Restore" "SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.mode != \"bin\").@count == 0"
action keep "Always Keep on This Device" "$(other_mode keep)"
# The photos in the section "Photos" are files with a local copy.
action free "Free Up Space" "SUBQUERY (fileproviderItems, \$fileproviderItem, \$fileproviderItem.userInfo.nav == YES AND \$fileproviderItem.userInfo.mode != \"photo\").@count == 0"
action demand "Download on Demand" "$(other_mode demand)"
action online "Online Only" "$(other_mode online)"
action select "Selective Sync…" "$files"
for lang in en es; do
    mkdir -p "$out/Contents/Resources/$lang.lproj"
    cp "$here/$lang.strings" "$out/Contents/Resources/$lang.lproj/InfoPlist.strings"
done

cat >"$out/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleName</key><string>DriveCraftFinder</string>
    <key>CFBundleDisplayName</key><string>DriveCraft</string>
    <key>CFBundleIdentifier</key><string>$app_id.finder</string>
    <key>CFBundleExecutable</key><string>DriveCraftFinder</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>CFBundleSupportedPlatforms</key><array><string>MacOSX</string></array>
    <!-- The icon of the location in the sidebar of Finder. -->
    <key>CFBundleIcons</key>
    <dict><key>CFBundlePrimaryIcon</key>
        <dict><key>CFBundleSymbolName</key><string>cloud</string></dict>
    </dict>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>DriveCraftFinderFolder</key><string>$folder</string>
    <key>NSExtension</key>
    <dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.fileprovider-nonui</string>
        <key>NSExtensionPrincipalClass</key><string>DriveCraftFinder</string>
        <key>NSExtensionFileProviderSupportsEnumeration</key><true/>
        <!-- "Free Up Space" replaces "Remove Download" of macOS. -->
        <key>NSExtensionFileProviderAllowsUserControlledEviction</key><false/>
        <key>NSFileProviderDecorations</key>
        <array><dict>
            <key>Identifier</key><string>$app_id.finder.keep</string>
            <key>BadgeImageType</key><string>com.apple.icon-decoration.badge.pinned</string>
            <key>Category</key><string>Badge</string>
            <key>Label</key><string>Always Keep on This Device</string>
        </dict></array>
        <!-- The folders of other people: Finder adds nothing to them. -->
        <key>NSFileProviderUserInteractions</key>
        <array><dict>
            <key>ActivationRule</key><string>destinationItem.userInfo.nav == YES</string>
            <key>Alert</key>
            <dict>
                <key>LocalizedTitle</key>
                <dict><key>NSStringFormat</key><string>DriveCraft makes this folder.</string></dict>
                <key>LocalizedSubTitle</key>
                <dict><key>NSStringFormat</key><string>It shows links to your files. Add your files to a different folder.</string></dict>
                <key>RecoveryOptions</key>
                <dict><key>Continue</key><false/></dict>
            </dict>
        </dict><dict>
            <key>ActivationRule</key><string>destinationItem.userInfo.shared == YES AND destinationItem.userInfo.access == "edit"</string>
            <key>Alert</key>
            <dict>
                <key>LocalizedTitle</key>
                <dict><key>NSStringFormat</key><string>You can edit this folder online, but not here.</string></dict>
                <key>LocalizedSubTitle</key>
                <dict><key>NSStringFormat</key><string>DriveCraft does not add or change items in the folders of other people. To change a file for all people, right-click it and select View Online.</string></dict>
                <key>RecoveryOptions</key>
                <dict><key>Continue</key><false/></dict>
            </dict>
        </dict><dict>
            <key>ActivationRule</key><string>destinationItem.userInfo.shared == YES AND destinationItem.userInfo.access == "view"</string>
            <key>Alert</key>
            <dict>
                <key>LocalizedTitle</key>
                <dict><key>NSStringFormat</key><string>You can only view this folder.</string></dict>
                <key>LocalizedSubTitle</key>
                <dict><key>NSStringFormat</key><string>The owner did not give you permission to edit. To add or change items, ask the owner for this permission.</string></dict>
                <key>RecoveryOptions</key>
                <dict><key>Continue</key><false/></dict>
            </dict>
        </dict><dict>
            <key>ActivationRule</key><string>destinationItem.userInfo.shared == YES AND destinationItem.userInfo.access != "edit" AND destinationItem.userInfo.access != "view"</string>
            <key>Alert</key>
            <dict>
                <key>LocalizedTitle</key>
                <dict><key>NSStringFormat</key><string>This folder belongs to other people.</string></dict>
                <key>LocalizedSubTitle</key>
                <dict><key>NSStringFormat</key><string>DriveCraft does not add or change items in it. To change a file, right-click it and select View Online. If OneDrive does not let you, ask the owner for permission to edit.</string></dict>
                <key>RecoveryOptions</key>
                <dict><key>Continue</key><false/></dict>
            </dict>
        </dict></array>
        <key>NSExtensionFileProviderActions</key><array>$actions</array>
    </dict>
</dict>
</plist>
EOF
plutil -lint -s "$out/Contents/Info.plist"
