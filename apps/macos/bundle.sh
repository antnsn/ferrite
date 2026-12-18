#!/bin/sh
# Builds Ferrite.app: the desktop app with its icon, the file and link
# associations of Info.plist, and ferrite-cli beside it for AI agents.
#
#     apps/macos/bundle.sh [output folder]        default: target/release
#
# The app is signed ad hoc, which is enough to run it on the Mac that built
# it. To hand it to others, sign with a Developer ID and notarize it:
#
#     SIGN_IDENTITY="Developer ID Application: …" apps/macos/bundle.sh
#     ditto -c -k --keepParent target/release/Ferrite.app Ferrite.zip
#     xcrun notarytool submit Ferrite.zip --keychain-profile … --wait
#     xcrun stapler staple target/release/Ferrite.app
set -eu

cd "$(dirname "$0")/../.."
out="${1:-target/release}"
app="$out/Ferrite.app"
identity="${SIGN_IDENTITY:--}"

cargo build --release --locked -p ferrite-macos -p ferrite-cli
version="$(cargo pkgid -p ferrite-macos | sed 's/.*[#@]//')"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/ferrite-macos "$app/Contents/MacOS/Ferrite"
# Settings > Agents offers `claude mcp add` with the CLI next to the app.
cp target/release/ferrite-cli "$app/Contents/MacOS/ferrite-cli"

cp apps/macos/Info.plist "$app/Contents/Info.plist"
plist() { /usr/libexec/PlistBuddy -c "$1" "$app/Contents/Info.plist"; }
plist "Set :CFBundleShortVersionString $version"
plist "Set :CFBundleVersion $version"

# The icon is drawn from ferrite.svg by the app itself.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
target/release/ferrite-macos --write-iconset "$work/Ferrite.iconset"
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
