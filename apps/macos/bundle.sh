#!/bin/sh
# Builds Ferrite.app: the desktop app with its icon, the file and link
# associations of Info.plist, and ferrite-cli beside it for AI agents.
#
#     apps/macos/bundle.sh [output folder]        default: target/release
#
# The app is built for the Mac that builds it and signed ad hoc, which is
# enough to run it there. To hand it to others, build it for both kinds of
# Mac (UNIVERSAL=1), sign with a Developer ID and notarize it:
#
#     rustup target add aarch64-apple-darwin x86_64-apple-darwin
#     UNIVERSAL=1 SIGN_IDENTITY="Developer ID Application: …" apps/macos/bundle.sh
#     ditto -c -k --keepParent target/release/Ferrite.app Ferrite.zip
#     xcrun notarytool submit Ferrite.zip --keychain-profile … --wait
#     xcrun stapler staple target/release/Ferrite.app
set -eu

cd "$(dirname "$0")/../.."
out="${1:-target/release}"
app="$out/Ferrite.app"
identity="${SIGN_IDENTITY:--}"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# The programs are built for the system Info.plist says the app needs.
MACOSX_DEPLOYMENT_TARGET="$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' apps/macos/Info.plist)"
export MACOSX_DEPLOYMENT_TARGET

if [ -n "${UNIVERSAL:-}" ]; then
    # One program for Apple silicon and Intel: each is built by itself, and
    # lipo joins the two.
    built="$work/universal"
    mkdir "$built"
    for target in aarch64-apple-darwin x86_64-apple-darwin; do
        cargo build --release --locked --target "$target" -p ferrite-macos -p ferrite-cli
    done
    for program in ferrite-macos ferrite-cli; do
        lipo -create -output "$built/$program" \
            "target/aarch64-apple-darwin/release/$program" \
            "target/x86_64-apple-darwin/release/$program"
    done
else
    built=target/release
    cargo build --release --locked -p ferrite-macos -p ferrite-cli
fi
version="$(cargo pkgid -p ferrite-macos | sed 's/.*[#@]//')"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$built/ferrite-macos" "$app/Contents/MacOS/Ferrite"
# Settings > Agents offers `claude mcp add` with the CLI next to the app.
cp "$built/ferrite-cli" "$app/Contents/MacOS/ferrite-cli"

cp apps/macos/Info.plist "$app/Contents/Info.plist"
plist() { /usr/libexec/PlistBuddy -c "$1" "$app/Contents/Info.plist"; }
plist "Set :CFBundleShortVersionString $version"
plist "Set :CFBundleVersion $version"

# The icon is drawn from ferrite.svg by the app itself.
"$built/ferrite-macos" --write-iconset "$work/Ferrite.iconset"
iconutil --convert icns --output "$app/Contents/Resources/Ferrite.icns" "$work/Ferrite.iconset"

# Inside out: a signature covers what is in the bundle when it is made.
if [ "$identity" = "-" ]; then
    codesign --force --sign - "$app/Contents/MacOS/ferrite-cli"
    codesign --force --sign - "$app"
else
    codesign --force --options runtime --timestamp --sign "$identity" "$app/Contents/MacOS/ferrite-cli"
    codesign --force --options runtime --timestamp --sign "$identity" "$app"
fi

echo "$app"
