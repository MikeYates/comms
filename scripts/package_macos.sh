#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)
APP_DIR=${APP_DIR:-"$ROOT_DIR/comms/target/release/Comms.app"}
CONTENTS="$APP_DIR/Contents"

cargo build --release --manifest-path "$ROOT_DIR/comms/Cargo.toml"
mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"
cp "$ROOT_DIR/comms/target/release/comms" "$CONTENTS/MacOS/Comms"
cp "$ROOT_DIR/comms/assets/feather/LICENSE" "$CONTENTS/Resources/Feather-LICENSE"
chmod 755 "$CONTENTS/MacOS/Comms"

ICON_SOURCE="$ROOT_DIR/comms/assets/brand/comms-app-icon.png"
ICONSET_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/comms-app-icon.XXXXXX")
ICONSET_DIR="$ICONSET_ROOT/Comms.iconset"
mkdir "$ICONSET_DIR"
trap 'rm -rf "$ICONSET_ROOT"' EXIT HUP INT TERM

make_icon_size() {
  filename=$1
  pixels=$2
  sips -z "$pixels" "$pixels" "$ICON_SOURCE" \
    --out "$ICONSET_DIR/$filename" >/dev/null
}

make_icon_size icon_16x16.png 16
make_icon_size icon_16x16@2x.png 32
make_icon_size icon_32x32.png 32
make_icon_size icon_32x32@2x.png 64
make_icon_size icon_128x128.png 128
make_icon_size icon_128x128@2x.png 256
make_icon_size icon_256x256.png 256
make_icon_size icon_256x256@2x.png 512
make_icon_size icon_512x512.png 512
make_icon_size icon_512x512@2x.png 1024
rustc --edition=2021 "$ROOT_DIR/comms/scripts/write_icns.rs" \
  -o "$ICONSET_ROOT/write_icns"
"$ICONSET_ROOT/write_icns" "$ICONSET_DIR" "$CONTENTS/Resources/Comms.icns"

cat > "$CONTENTS/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>Comms</string>
  <key>CFBundleIdentifier</key><string>com.openbot.comms</string>
  <key>CFBundleName</key><string>Comms</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>Comms</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
PLIST

# The Rust linker signs the executable before it is copied into the app bundle.
# Re-sign the finished bundle so LaunchServices accepts the final Info.plist and
# resources as one local development app. This is an ad-hoc signature, not a
# Developer ID distribution signature.
codesign --force --deep --sign - --identifier com.openbot.comms "$APP_DIR"

printf 'Packaged %s\n' "$APP_DIR"
