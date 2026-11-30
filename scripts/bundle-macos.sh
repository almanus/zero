#!/usr/bin/env bash
# Build dist/Zero.app from the release binary and ad-hoc codesign it.
#
#   scripts/bundle-macos.sh              bundle target/release/Zero (run `cargo build --release` first)
#   scripts/bundle-macos.sh --build      build the release binary first (host architecture)
#   scripts/bundle-macos.sh --universal  build arm64 + x86_64 and lipo them into one binary
#
# Env: ZERO_SIGN_IDENTITY="Developer ID Application: ..." signs with that identity and the
# hardened runtime (entitlements below) instead of ad-hoc.
#
# Info.plist: bundle id app.zero.viewer, LSUIElement (menu-bar agent, no Dock icon until the
# viewer opens), camera + microphone usage strings (required by TCC), macOS 12+.
set -euo pipefail
cd "$(dirname "$0")/.."

BUILD=0
UNIVERSAL=0
for a in "$@"; do
    case "$a" in
        --build) BUILD=1 ;;
        --universal) UNIVERSAL=1; BUILD=1 ;;
        -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
        *) echo "unknown option: $a" >&2; exit 2 ;;
    esac
done

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-12.0}"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"
APP="dist/Zero.app"
BIN="target/release/Zero"

if [ "$UNIVERSAL" = 1 ]; then
    rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
    cargo build --release --target aarch64-apple-darwin
    cargo build --release --target x86_64-apple-darwin
    mkdir -p target/universal
    lipo -create -output target/universal/Zero \
        target/aarch64-apple-darwin/release/Zero \
        target/x86_64-apple-darwin/release/Zero
    BIN="target/universal/Zero"
elif [ "$BUILD" = 1 ]; then
    cargo build --release
fi

if [ ! -f "$BIN" ]; then
    echo "missing $BIN - run 'cargo build --release' or pass --build" >&2
    exit 1
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/Zero"
chmod +x "$APP/Contents/MacOS/Zero"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>Zero</string>
    <key>CFBundleIdentifier</key>
    <string>app.zero.viewer</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Zero</string>
    <key>CFBundleDisplayName</key>
    <string>Zero</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.games</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <false/>
    <key>NSCameraUsageDescription</key>
    <string>Zero shows the picture from your HDMI capture card.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>Zero plays the console audio coming from your HDMI capture card.</string>
</dict>
</plist>
PLIST

printf 'APPL????' > "$APP/Contents/PkgInfo"

ENT_DIR="$(mktemp -d)"
ENT="$ENT_DIR/entitlements.plist"
cat > "$ENT" <<'ENTITLEMENTS'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.device.camera</key>
    <true/>
    <key>com.apple.security.device.audio-input</key>
    <true/>
</dict>
</plist>
ENTITLEMENTS

if [ -n "${ZERO_SIGN_IDENTITY:-}" ]; then
    codesign --force --options runtime --entitlements "$ENT" --sign "$ZERO_SIGN_IDENTITY" "$APP"
else
    # Ad-hoc signature: enough for TCC to remember the camera/microphone grant for this build.
    codesign --force --entitlements "$ENT" --sign - "$APP"
fi
rm -rf "$ENT_DIR"
codesign --verify --verbose=1 "$APP"

echo "Built $APP (version $VERSION, $(lipo -archs "$APP/Contents/MacOS/Zero" 2>/dev/null || uname -m))"
echo "Run:   open $APP            (viewer + menu-bar item)"
echo "       open $APP --args --background"
