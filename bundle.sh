#!/usr/bin/env bash
# Build mTerm.app. Usage: ./bundle.sh [--install] [--universal] [--release] [--notarize]
#   (default)   ad-hoc signature: runs on this Mac only
#   --release   sign with the Developer ID certificate (hardened runtime + timestamp)
#   --notarize  implies --release: submit to Apple, staple the ticket, write mTerm.zip
# Overridable env: SIGN_IDENTITY (default: first "Developer ID Application" in the keychain),
#                  NOTARY_PROFILE (default: mterm-notary, created with `notarytool store-credentials`).
set -euo pipefail
cd "$(dirname "$0")"

NAME=mterm          # cargo binary name
DISPLAY=mTerm     # app name shown to the user
APP="$DISPLAY.app"
VERSION=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
# Build number = commit count, so every commit gets a distinct, increasing number (shown in About).
export MTERM_BUILD=$(git rev-list --count HEAD 2>/dev/null || echo 0)

if [[ " $* " == *" --universal "* ]]; then
    rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
    cargo build --release --target aarch64-apple-darwin
    cargo build --release --target x86_64-apple-darwin
    BIN=$(mktemp)
    lipo -create -output "$BIN" \
        target/aarch64-apple-darwin/release/$NAME target/x86_64-apple-darwin/release/$NAME
else
    cargo build --release
    BIN=target/release/$NAME
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/$NAME"

ICON_KEY=""
if [[ -f AppIcon.icns ]]; then
    cp AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
    ICON_KEY="<key>CFBundleIconFile</key><string>AppIcon</string>"
fi

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key><string>$NAME</string>
    <key>CFBundleIdentifier</key><string>me.kpping.mterm</string>
    <key>CFBundleName</key><string>$DISPLAY</string>
    <key>CFBundleDisplayName</key><string>$DISPLAY</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$MTERM_BUILD</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    $ICON_KEY
</dict>
</plist>
EOF

NOTARIZE=0; RELEASE=0
[[ " $* " == *" --notarize "* ]] && NOTARIZE=1 && RELEASE=1
[[ " $* " == *" --release "* ]] && RELEASE=1

if [[ $RELEASE == 1 ]]; then
    IDENTITY=${SIGN_IDENTITY:-$(security find-identity -v -p codesigning \
        | sed -n 's/.*"\(Developer ID Application:.*\)".*/\1/p' | head -1)}
    [[ -n "$IDENTITY" ]] || { echo "No Developer ID Application identity found" >&2; exit 1; }
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$APP"
    codesign --verify --strict --verbose=2 "$APP"
    echo "Signed with: $IDENTITY"
else
    # Ad-hoc signature: enough to run on this Mac (no Developer ID / notarization).
    codesign --force --sign - "$APP"
fi

if [[ $NOTARIZE == 1 ]]; then
    PROFILE=${NOTARY_PROFILE:-mterm-notary}
    ZIP="$DISPLAY.zip"
    ditto -c -k --keepParent "$APP" "$ZIP"
    xcrun notarytool submit "$ZIP" --keychain-profile "$PROFILE" --wait
    xcrun stapler staple "$APP"
    xcrun stapler validate "$APP"
    spctl --assess --type execute --verbose=2 "$APP"
    rm -f "$ZIP"; ditto -c -k --keepParent "$APP" "$ZIP"   # re-zip with the stapled ticket
    echo "Notarized: $ZIP"
fi
echo "Built $APP"

if [[ " $* " == *" --install "* ]]; then
    rm -rf "/Applications/$APP" /Applications/macTerm.app /Applications/mterm.app
    cp -R "$APP" /Applications/
    echo "Installed to /Applications/$APP"
fi
