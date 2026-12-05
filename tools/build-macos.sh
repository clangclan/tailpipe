#!/bin/sh
# Build a Finder-launchable app and include the CLI in the same bundle.
set -eu

cd "$(dirname "$0")/.."
minimum_macos=13.0
case "${1:-}" in
    "")
        export MACOSX_DEPLOYMENT_TARGET="$minimum_macos"
        cargo build --locked --release --bins --target-dir target
        binaries=target/release
        ;;
    --debug)
        cargo build --locked --bins --target-dir target
        binaries=target/debug
        ;;
    *)
        echo "Usage: sh tools/build-macos.sh [--debug]" >&2
        exit 2
        ;;
esac

app=target/macos/Tailpipe.app
contents="$app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources"
install -m 755 "$binaries/tailpipe" "$binaries/tailpipe-cli" "$contents/MacOS"
version=$("$contents/MacOS/tailpipe-cli" --version)
version=${version##* }

icons=$(mktemp -d)
iconset="$icons/Tailpipe.iconset"
mkdir "$iconset"
cleanup_icons() {
    for png in "$iconset"/*.png; do
        if [ -f "$png" ]; then unlink "$png"; fi
    done
    rmdir "$iconset" "$icons"
}
trap cleanup_icons EXIT
for size in 16 32 128 256; do
    sips -z "$size" "$size" assets/tailpipe-256.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z "$((size * 2))" "$((size * 2))" assets/tailpipe-256.png \
        --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$contents/Resources/Tailpipe.icns"

cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>tailpipe</string>
    <key>CFBundleIdentifier</key>
    <string>com.github.clangclan.tailpipe</string>
    <key>CFBundleName</key>
    <string>Tailpipe</string>
    <key>CFBundleIconFile</key>
    <string>Tailpipe.icns</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>LSMinimumSystemVersion</key>
    <string>$minimum_macos</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

codesign --force --sign - "$contents/MacOS/tailpipe-cli"
codesign --force --sign - "$app"
printf '%s/%s\n' "$PWD" "$app"
