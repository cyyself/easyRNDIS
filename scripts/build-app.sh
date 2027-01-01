#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="$ROOT_DIR/EasyRNDIS.app"
LOGO_SVG="$ROOT_DIR/assets/logo.svg"

UNIVERSAL=0
for arg in "$@"; do
    case "$arg" in
        --universal) UNIVERSAL=1 ;;
        *) echo "Unknown argument: $arg" >&2; exit 2 ;;
    esac
done

# Auto-enable universal build when both macOS Rust targets are installed.
if [[ "$UNIVERSAL" -eq 0 ]] && command -v rustup >/dev/null 2>&1; then
    INSTALLED_TARGETS="$(rustup target list --installed)"
    if grep -qx "aarch64-apple-darwin" <<<"$INSTALLED_TARGETS" \
        && grep -qx "x86_64-apple-darwin" <<<"$INSTALLED_TARGETS"; then
        UNIVERSAL=1
    fi
fi

rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

if [[ "$UNIVERSAL" -eq 1 ]]; then
    echo "==> Building Rust daemon (universal: arm64 + x86_64)..."
    cargo build --release --target aarch64-apple-darwin --manifest-path "$ROOT_DIR/Cargo.toml"
    cargo build --release --target x86_64-apple-darwin --manifest-path "$ROOT_DIR/Cargo.toml"
    lipo -create \
        "$ROOT_DIR/target/aarch64-apple-darwin/release/easy-rndis" \
        "$ROOT_DIR/target/x86_64-apple-darwin/release/easy-rndis" \
        -output "$APP_DIR/Contents/MacOS/easy-rndis"

    echo "==> Building SwiftUI GUI (universal: arm64 + x86_64)..."
    swift build -c release --arch arm64 --arch x86_64 --package-path "$ROOT_DIR/gui"
    SWIFT_BIN_DIR="$(swift build --show-bin-path -c release --arch arm64 --arch x86_64 --package-path "$ROOT_DIR/gui")"
    cp "$SWIFT_BIN_DIR/EasyRNDIS" "$APP_DIR/Contents/MacOS/EasyRNDIS"
else
    echo "==> Building Rust daemon (native host arch)..."
    cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml"
    cp "$ROOT_DIR/target/release/easy-rndis" "$APP_DIR/Contents/MacOS/easy-rndis"

    echo "==> Building SwiftUI GUI (native host arch)..."
    swift build -c release --package-path "$ROOT_DIR/gui"
    SWIFT_BIN_DIR="$(swift build --show-bin-path -c release --package-path "$ROOT_DIR/gui")"
    cp "$SWIFT_BIN_DIR/EasyRNDIS" "$APP_DIR/Contents/MacOS/EasyRNDIS"
fi

# Generate AppIcon.icns from assets/logo.svg using built-in macOS tools (qlmanage + sips + iconutil).
if [[ -f "$LOGO_SVG" ]]; then
    echo "==> Generating AppIcon.icns from assets/logo.svg..."
    TMP_ICON_DIR="$(mktemp -d)"
    trap 'rm -rf "$TMP_ICON_DIR"' EXIT
    qlmanage -t -s 1024 -o "$TMP_ICON_DIR" "$LOGO_SVG" >/dev/null 2>&1
    MASTER_PNG="$TMP_ICON_DIR/$(basename "$LOGO_SVG").png"
    ICONSET_DIR="$TMP_ICON_DIR/AppIcon.iconset"
    mkdir -p "$ICONSET_DIR"
    for sz in 16 32 128 256 512; do
        sips -z "$sz" "$sz" "$MASTER_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null
        sz2=$((sz * 2))
        sips -z "$sz2" "$sz2" "$MASTER_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null
    done
    iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/AppIcon.icns"
fi

GIT_COMMIT="$(git -C "$ROOT_DIR" rev-parse --short HEAD 2>/dev/null || echo unknown)"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>EasyRNDIS</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.easyrndis.app</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>EasyRNDIS</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>EasyRNDISGitCommit</key>
    <string>${GIT_COMMIT}</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing EasyRNDIS.app..."
codesign --force --deep --sign - "$APP_DIR"
codesign --verify --deep --strict "$APP_DIR"

echo "==> Architectures:"
lipo -info "$APP_DIR/Contents/MacOS/easy-rndis"
lipo -info "$APP_DIR/Contents/MacOS/EasyRNDIS"

echo "==> Done! App bundle created at: $APP_DIR"
