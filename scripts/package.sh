#!/bin/sh
# Build Ferro.app and package it for release in target/dist:
#   Ferro-<version>-arm64.zip, Ferro-<version>-arm64.dmg, SHA256SUMS, and
#   Ferro-<version>-qemu-sources.tar: the source of the QEMU inside the app, which its
#   GPL license requires publishing alongside it.
#
# Signing and notarization are optional and controlled by environment variables:
#   FERRO_SIGN_IDENTITY   codesign identity ("Developer ID Application: …"); default "-" (ad hoc)
#   NOTARY_APPLE_ID, NOTARY_TEAM_ID, NOTARY_PASSWORD
#                         Apple ID, team ID and app-specific password for notarytool.
#                         When all three are set (and the identity isn't ad hoc), the app
#                         and the DMG are notarized and stapled.
set -e
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
identity=${FERRO_SIGN_IDENTITY:--}
name="Ferro-$version-arm64"
dist=target/dist
app=target/release/Ferro.app

notarize=false
if [ "$identity" != "-" ] && [ -n "$NOTARY_APPLE_ID" ] && [ -n "$NOTARY_TEAM_ID" ] && [ -n "$NOTARY_PASSWORD" ]; then
    notarize=true
fi
submit() {
    xcrun notarytool submit "$1" --apple-id "$NOTARY_APPLE_ID" --team-id "$NOTARY_TEAM_ID" \
        --password "$NOTARY_PASSWORD" --wait
}

scripts/build-qemu.sh
FERRO_REQUIRE_QEMU=1 scripts/bundle.sh
rm -rf "$dist"
mkdir -p "$dist"
cp target/qemu-sources.tar "$dist/Ferro-$version-qemu-sources.tar"

if $notarize; then
    echo "Notarizing Ferro.app…"
    ditto -c -k --keepParent "$app" "$dist/notarize.zip"
    submit "$dist/notarize.zip"
    rm "$dist/notarize.zip"
    xcrun stapler staple "$app"
fi

ditto -c -k --keepParent "$app" "$dist/$name.zip"

# A DMG with the app and a shortcut to Applications, so users can drag to install.
stage=$(mktemp -d)
ditto "$app" "$stage/Ferro.app"
ln -s /Applications "$stage/Applications"
hdiutil create -volname "Ferro $version" -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$dist/$name.dmg" >/dev/null
rm -rf "$stage"
if [ "$identity" != "-" ]; then
    codesign --force --sign "$identity" --timestamp "$dist/$name.dmg"
fi
if $notarize; then
    echo "Notarizing the DMG…"
    submit "$dist/$name.dmg"
    xcrun stapler staple "$dist/$name.dmg"
fi

(cd "$dist" && shasum -a 256 "$name.zip" "$name.dmg" "Ferro-$version-qemu-sources.tar" > SHA256SUMS)
echo "Packaged Ferro $version in $dist (signed: $identity, notarized: $notarize):"
ls -lh "$dist"
