#!/usr/bin/env bash
# Builds DriveCraft for one target and packages it with the bundled rclone.
#
#   scripts/package.sh <target> <name> <version>
#   scripts/package.sh aarch64-apple-darwin macos-arm64 0.1.0
#
# The result goes to dist/:
#   macOS:   DriveCraft-<version>-<name>.zip (DriveCraft.app)
#   Windows: DriveCraft-<version>-<name>.zip
#   Linux:   DriveCraft-<version>-<name>.tar.gz (with share/ for the
#            desktop file, the AppStream metadata, and the icons), and
#            DriveCraft-<version>-<arch>.AppImage (x86_64 or aarch64:
#            the AppImage catalog wants no "linux" in the name)
#
# macOS signature: with MACOS_SIGN_IDENTITY (a certificate SHA-1 hash or
# name) and optional MACOS_KEYCHAIN, the app gets a Developer ID signature
# with the hardened runtime and a secure timestamp, ready for notarization
# (scripts/notarize.sh). Without them, it gets an ad-hoc signature.
#
# For a test copy next to an installed DriveCraft, set MACOS_BUNDLE_ID.
set -euo pipefail

target=$1
name=$2
version=$3
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

cargo build --release --locked -p drivecraft --target "$target"

exe=""
case "$target" in *windows*) exe=".exe" ;; esac
bin="target/$target/release/drivecraft$exe"

# build.rs downloads rclone into its OUT_DIR, in a folder named after the
# rclone version.
rclone_version=$(sed -n 's/^const RCLONE_VERSION: &str = "\(.*\)";/\1/p' crates/app/build.rs)
rclone=$(find "target/$target/release/build" -type f -path "*/out/$rclone_version/rclone$exe" | head -n 1)
if [ -z "$rclone" ]; then
    echo "The rclone binary from build.rs is missing." >&2
    exit 1
fi

# Spotlight skips a folder whose name ends in .noindex, so it does not
# offer this build copy of DriveCraft.app next to the installed one.
stage="target/package.noindex/$name"
rm -rf "$stage"
mkdir -p "$stage" dist
package="DriveCraft-$version-$name"

copy_licenses() {
    mkdir -p "$1"
    cp LICENSE-MIT LICENSE-APACHE ATTRIBUTION.md "$1/"
    cp licenses/rclone.txt "$1/rclone-LICENSE.txt"
    cp crates/app/assets/fonts/OFL-Inter.txt "$1/Inter-OFL.txt"
    cp crates/app/assets/icons/LICENSE-lucide.txt "$1/Lucide-LICENSE.txt"
}

# The pinned appimagetool and AppImage runtime, with their SHA-256. Without
# --runtime-file, appimagetool downloads the latest runtime.
appimagetool_version=1.9.1
appimage_runtime_version=20251108
appimage_tool_sha256() {
    case "$1" in
    x86_64) echo ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 ;;
    aarch64) echo f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158 ;;
    esac
}
appimage_runtime_sha256() {
    case "$1" in
    x86_64) echo 2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d ;;
    aarch64) echo 00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444 ;;
    esac
}

# Downloads $1 to $2 once, and verifies the SHA-256 $3.
fetch() {
    if [ ! -f "$2" ]; then
        curl -sSfL -o "$2.part" "$1"
        mv "$2.part" "$2"
    fi
    if ! echo "$3  $2" | sha256sum -c --quiet -; then
        rm -f "$2"
        echo "The SHA-256 of $1 is wrong." >&2
        exit 1
    fi
}

# Makes dist/DriveCraft-$version-$arch.AppImage from the Linux folder $1. The AppImage runs
# usr/bin/drivecraft, with rclone in the same folder.
appimage() {
    local arch
    arch=${target%%-*}
    local tools="target/appimage-tools"
    mkdir -p "$tools"
    local tool="$tools/appimagetool-$appimagetool_version-$arch.AppImage"
    local runtime="$tools/runtime-$appimage_runtime_version-$arch"
    fetch "https://github.com/AppImage/appimagetool/releases/download/$appimagetool_version/appimagetool-$arch.AppImage" \
        "$tool" "$(appimage_tool_sha256 "$arch")"
    fetch "https://github.com/AppImage/type2-runtime/releases/download/$appimage_runtime_version/runtime-$arch" \
        "$runtime" "$(appimage_runtime_sha256 "$arch")"
    chmod +x "$tool"

    local appdir="$stage/DriveCraft.AppDir"
    local id=io.github.fballiano.drivecraft
    mkdir -p "$appdir/usr/bin" "$appdir/usr/share/licenses"
    cp "$1/drivecraft" "$1/rclone" "$appdir/usr/bin/"
    cp -R "$1/share/." "$appdir/usr/share/"
    cp -R "$1/licenses" "$appdir/usr/share/licenses/drivecraft"
    # Copies of the libraries that winit loads at run time, for systems
    # without them (crates/app/src/bundled.rs keeps the same list). They come
    # from the build system, so build on the oldest supported Ubuntu LTS.
    mkdir -p "$appdir/usr/lib"
    local lib path
    for lib in libxcb-xkb.so.1 libxkbcommon.so.0 libxkbcommon-x11.so.0; do
        path=$(/sbin/ldconfig -p | awk -v lib="$lib" '$1 == lib { print $NF; exit }')
        if [ -z "$path" ]; then
            echo "$lib is missing on the build system." >&2
            exit 1
        fi
        cp -L "$path" "$appdir/usr/lib/$lib"
    done
    cp /usr/share/doc/libxkbcommon0/copyright "$appdir/usr/share/licenses/drivecraft/libxkbcommon.txt"
    cp /usr/share/doc/libxcb-xkb1/copyright "$appdir/usr/share/licenses/drivecraft/libxcb.txt"
    cp "$1/share/applications/$id.desktop" "$appdir/"
    cp "$1/share/icons/hicolor/256x256/apps/$id.png" "$appdir/$id.png"
    ln -s "$id.png" "$appdir/.DirIcon"
    ln -s usr/bin/drivecraft "$appdir/AppRun"
    # The tool is an AppImage too: extract-and-run needs no FUSE.
    ARCH=$arch APPIMAGE_EXTRACT_AND_RUN=1 "$tool" --no-appstream \
        --runtime-file "$runtime" "$appdir" "dist/DriveCraft-$version-$arch.AppImage" >/dev/null
}

case "$target" in
*apple-darwin)
    app="$stage/DriveCraft.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    cp "$bin" "$app/Contents/MacOS/DriveCraft"
    # Apple wants executables in Contents/MacOS, not in Resources.
    cp "$rclone" "$app/Contents/MacOS/rclone"
    cp crates/app/assets/DriveCraft.icns "$app/Contents/Resources/DriveCraft.icns"
    copy_licenses "$app/Contents/Resources/licenses"
    # CFBundleShortVersionString takes only digits and dots.
    plain_version=$(echo "$version" | sed 's/[^0-9.].*//')
    # macOS shows its own panels (the folder picker) in the languages of i18n/*.tsv.
    localizations="<string>en</string>"
    for catalog in i18n/*.tsv; do
        code=$(basename "$catalog" .tsv)
        lang=${code%%-*}
        # Apple writes the region in capitals: pt-BR.
        region=$(echo "${code#"$lang"}" | tr '[:lower:]' '[:upper:]')
        localizations+="<string>$lang$region</string>"
    done
    bundle_id="${MACOS_BUNDLE_ID:-io.github.fballiano.drivecraft}"
    cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>DriveCraft</string>
    <key>CFBundleDisplayName</key><string>DriveCraft</string>
    <key>CFBundleIdentifier</key><string>$bundle_id</string>
    <key>CFBundleExecutable</key><string>DriveCraft</string>
    <key>CFBundleIconFile</key><string>DriveCraft</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>${plain_version:-0.0.0}</string>
    <key>CFBundleVersion</key><string>${plain_version:-0.0.0}</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSUIElement</key><true/>
    <key>NSHighResolutionCapable</key><true/>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleLocalizations</key>
    <array>$localizations</array>
</dict>
</plist>
EOF
    identity="${MACOS_SIGN_IDENTITY:-}"
    if [ -n "$identity" ]; then
        sign=(codesign --force --options runtime --timestamp --sign "$identity")
        if [ -n "${MACOS_KEYCHAIN:-}" ]; then
            sign+=(--keychain "$MACOS_KEYCHAIN")
        fi
    else
        # Ad-hoc: Apple Silicon needs a signed bundle. Gatekeeper still
        # asks on the first start.
        sign=(codesign --force --sign -)
    fi
    # The inner executable first, then the bundle with its main executable.
    "${sign[@]}" "$app/Contents/MacOS/rclone"
    # The context menu of the synced folders in Finder. The extension writes its
    # requests to a private folder (finder_menu.rs).
    case "$target" in x86_64*) arch=x86_64 ;; *) arch=arm64 ;; esac
    mkdir -p "$app/Contents/PlugIns"
    # The app and the extensions share this folder in the home folder.
    folder="Library/Application Support/$bundle_id.finder"
    macos/FinderMenu/build.sh "$arch" "$app/Contents/PlugIns" \
        "$bundle_id" "$folder" "${plain_version:-0.0.0}"
    menu_entitlements="$stage/menu.entitlements"
    cp macos/FinderMenu/menu.entitlements "$menu_entitlements"
    plutil -insert \
        'com\.apple\.security\.temporary-exception\.files\.home-relative-path\.read-write' \
        -json "[\"/Library/Application Support/$bundle_id.menu/\"]" "$menu_entitlements"
    # The window "Share" asks the engine.
    plutil -insert 'com\.apple\.security\.network\.client' -bool true "$menu_entitlements"
    plutil -insert \
        'com\.apple\.security\.temporary-exception\.files\.home-relative-path\.read-only' \
        -json "[\"/$folder/\"]" "$menu_entitlements"
    "${sign[@]}" --entitlements "$menu_entitlements" \
        "$app/Contents/PlugIns/DriveCraftMenu.appex"
    # All files in Finder. finder.rs offers the function only with the key.
    macos/FinderExtension/build.sh "$arch" "$app/Contents/PlugIns" "$bundle_id" "$folder" \
        "${plain_version:-0.0.0}"
    plutil -insert DriveCraftFinderFolder -string "$folder" "$app/Contents/Info.plist"
    entitlements="$stage/finder.entitlements"
    plutil -create xml1 "$entitlements"
    plutil -insert 'com\.apple\.security\.app-sandbox' -bool true "$entitlements"
    plutil -insert 'com\.apple\.security\.network\.client' -bool true "$entitlements"
    plutil -insert \
        'com\.apple\.security\.temporary-exception\.files\.home-relative-path\.read-write' \
        -json "[\"/$folder/\"]" "$entitlements"
    "${sign[@]}" --entitlements "$entitlements" "$app/Contents/PlugIns/DriveCraftFinder.appex"
    # The window "Share" of Finder. It only reads the port of the engine.
    macos/FinderShare/build.sh "$arch" "$app/Contents/PlugIns" "$bundle_id" "$folder" \
        "${plain_version:-0.0.0}"
    share_entitlements="$stage/share.entitlements"
    plutil -create xml1 "$share_entitlements"
    plutil -insert 'com\.apple\.security\.app-sandbox' -bool true "$share_entitlements"
    plutil -insert 'com\.apple\.security\.network\.client' -bool true "$share_entitlements"
    plutil -insert \
        'com\.apple\.security\.temporary-exception\.files\.home-relative-path\.read-only' \
        -json "[\"/$folder/\"]" "$share_entitlements"
    "${sign[@]}" --entitlements "$share_entitlements" \
        "$app/Contents/PlugIns/DriveCraftShare.appex"
    "${sign[@]}" "$app"
    codesign --verify --deep --strict "$app"
    ditto -c -k --norsrc --noextattr --keepParent "$app" "dist/$package.zip"
    ;;
*windows*)
    dir="$stage/DriveCraft"
    mkdir -p "$dir"
    cp "$bin" "$dir/DriveCraft.exe"
    cp "$rclone" "$dir/rclone.exe"
    copy_licenses "$dir/licenses"
    (cd "$stage" && 7z a -tzip "$root/dist/$package.zip" DriveCraft >/dev/null)
    ;;
*linux*)
    dir="$stage/DriveCraft"
    mkdir -p "$dir"
    cp "$bin" "$dir/drivecraft"
    cp "$rclone" "$dir/rclone"
    copy_licenses "$dir/licenses"
    # The desktop file, the AppStream metadata, and the icons, in the
    # layout of /usr/share. The AUR package and the Flatpak use them.
    mkdir -p "$dir/share/applications" "$dir/share/metainfo"
    cp packaging/linux/io.github.fballiano.drivecraft.desktop "$dir/share/applications/"
    cp packaging/linux/io.github.fballiano.drivecraft.metainfo.xml "$dir/share/metainfo/"
    cp -R packaging/linux/icons "$dir/share/icons"
    tar -C "$stage" -czf "dist/$package.tar.gz" DriveCraft
    appimage "$dir"
    ;;
*)
    echo "No package format for $target." >&2
    exit 1
    ;;
esac

for f in dist/"$package".*; do echo "$f"; done
