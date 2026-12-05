#!/usr/bin/env bash
# Builds Obs Lite for macOS, assembles Obs Lite.app (Info.plist + AppIcon.icns),
# ad-hoc signs it with `codesign -s -`, and packages a compressed .dmg installer.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if ! command -v cargo >/dev/null 2>&1 && [[ -f "$HOME/.cargo/env" ]]; then
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
fi

TARGET="${TARGET:-x86_64-apple-darwin}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
APP_NAME="Obs Lite"
BUNDLE_ID="io.github.25Dark25.ObsLite"
DIST_DIR="$ROOT/dist"
APP_DIR="$DIST_DIR/${APP_NAME}.app"
STAGE_DIR="$DIST_DIR/dmg-stage"
DMG_PATH="$DIST_DIR/ObsLite-${VERSION}-macos-${TARGET%%-*}.dmg"

echo "==> Building release binary (${TARGET}, v${VERSION})..."
cargo build --release --target "$TARGET"

BIN_PATH="$ROOT/target/${TARGET}/release/obs-lite"
if [[ ! -f "$BIN_PATH" ]]; then
    echo "error: expected binary at $BIN_PATH" >&2
    exit 1
fi

echo "==> Generating AppIcon.icns..."
ICON_PNG="$(find "$ROOT/target/${TARGET}/release/build" -name icon1024.png -print | head -n 1)"
if [[ -z "$ICON_PNG" || ! -f "$ICON_PNG" ]]; then
    echo "error: icon1024.png not found under target/${TARGET}/release/build" >&2
    exit 1
fi
ICONSET_DIR="$DIST_DIR/AppIcon.iconset"
rm -rf "$ICONSET_DIR" "$APP_DIR" "$STAGE_DIR" "$DMG_PATH"
mkdir -p "$ICONSET_DIR"

for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$ICON_PNG" --out "$ICONSET_DIR/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$ICON_PNG" --out "$ICONSET_DIR/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET_DIR" -o "$DIST_DIR/AppIcon.icns"
rm -rf "$ICONSET_DIR"

echo "==> Assembling ${APP_NAME}.app..."
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/obs-lite"
chmod +x "$APP_DIR/Contents/MacOS/obs-lite"
cp "$DIST_DIR/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
rm -f "$DIST_DIR/AppIcon.icns"
cp "$ROOT/LICENSE" "$APP_DIR/Contents/Resources/LICENSE"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleExecutable</key>
    <string>obs-lite</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSMicrophoneUsageDescription</key>
    <string>Obs Lite needs microphone access to record your voice alongside the screen.</string>
    <key>NSCameraUsageDescription</key>
    <string>Obs Lite needs camera access to show your webcam overlay in recordings.</string>
    <key>NSScreenCaptureUsageDescription</key>
    <string>Obs Lite needs Screen Recording access to capture your display, windows, and system audio.</string>
</dict>
</plist>
EOF

plutil -lint "$APP_DIR/Contents/Info.plist"

echo "==> Ad-hoc signing ${APP_NAME}.app..."
codesign --force --deep --sign - "$APP_DIR"
codesign --verify --deep --strict --verbose=2 "$APP_DIR"

echo "==> Creating DMG at ${DMG_PATH}..."
mkdir -p "$STAGE_DIR"
cp -R "$APP_DIR" "$STAGE_DIR/"
ln -s /Applications "$STAGE_DIR/Applications"
hdiutil create \
    -volname "$APP_NAME" \
    -srcfolder "$STAGE_DIR" \
    -ov -format UDZO \
    "$DMG_PATH"
rm -rf "$STAGE_DIR"

echo "==> Done!"
ls -lh "$DMG_PATH"
