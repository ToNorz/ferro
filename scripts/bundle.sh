#!/bin/sh
# Build a release Ferro.app (double-clickable) signed with
# the virtualization entitlement. Output: target/release/Ferro.app
# See scripts/package.sh for making release archives from it.
#
# The app includes the QEMU that scripts/build-qemu.sh builds into target/qemu, if it's
# there. Set FERRO_REQUIRE_QEMU=1 to fail without it, as releases do.
set -e
cd "$(dirname "$0")/.."
# FERRO_SIGN_IDENTITY picks the signing identity, e.g. "Developer ID Application: Name (TEAMID)".
# The default "-" signs ad hoc, which runs locally but can't be notarized.
identity=${FERRO_SIGN_IDENTITY:--}
# Sign from the inside out: QEMU's libraries, then QEMU, then the app around them. Ad hoc
# builds leave QEMU and the app off the hardened runtime, whose library validation needs a
# Team ID (the app's Ferro engine loads QEMU's libslirp); Developer ID builds need it for
# notarization, and qemu.entitlements allows QEMU's JIT.
sign_code() {
    if [ "$identity" = "-" ]; then
        codesign --force --sign - "$@"
    else
        codesign --force --sign "$identity" --options runtime --timestamp "$@"
    fi
}

# Pin the hash of the final signed helper in Ferro itself. Setup checks the
# staged copy against that value before launchd may execute it as root.
scripts/build-vmnet.sh
sign_code target/vmnet/socket_vmnet
helper_sha=$(shasum -a 256 target/vmnet/socket_vmnet | awk '{print $1}')
FERRO_VMNET_SHA256="$helper_sha" cargo build --release
app=target/release/Ferro.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers" "$app/Contents/Resources/socket_vmnet"
cp target/vmnet/socket_vmnet "$app/Contents/Helpers/"
cp target/vmnet/LICENSE target/vmnet/SOURCE.txt "$app/Contents/Resources/socket_vmnet/"
cp target/release/ferro "$app/Contents/MacOS/ferro"
cp assets/icon/Ferro.icns "$app/Contents/Resources/Ferro.icns"
if [ -x target/qemu/bin/qemu-system-aarch64 ] && [ -x target/qemu/bin/qemu-system-x86_64 ]; then
    ditto target/qemu "$app/Contents/Resources/qemu"
    rm -f "$app/Contents/Resources/qemu/.stamp"
elif [ "${FERRO_REQUIRE_QEMU:-0}" = 1 ]; then
    echo "error: target/qemu is missing; run scripts/build-qemu.sh first" >&2
    exit 1
else
    echo "note: building without QEMU; run scripts/build-qemu.sh to include it" >&2
fi
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Ferro</string>
	<key>CFBundleDisplayName</key><string>Ferro</string>
	<key>CFBundleIdentifier</key><string>local.ferro.Ferro</string>
	<key>CFBundleExecutable</key><string>ferro</string>
	<key>CFBundleIconFile</key><string>Ferro</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSMinimumSystemVersion</key><string>14.0</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
	<key>NSHumanReadableCopyright</key><string>Copyright © 2026 the Ferro contributors. MIT or Apache-2.0.</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSMicrophoneUsageDescription</key><string>Lets virtual machines with a microphone enabled hear your Mac's microphone.</string>
</dict>
</plist>
PLIST
qemu_dir="$app/Contents/Resources/qemu"
if [ -d "$qemu_dir" ]; then
    for lib in "$qemu_dir"/lib/*.dylib; do
        sign_code "$lib"
    done
    for bin in "$qemu_dir"/bin/*; do
        sign_code --entitlements qemu.entitlements "$bin"
    done
fi
if [ "$identity" = "-" ]; then
    codesign --force --sign - --entitlements ferro.entitlements "$app"
else
    codesign --force --sign "$identity" --options runtime --timestamp --entitlements ferro.entitlements "$app"
fi
codesign --verify --strict "$app"
codesign --verify --strict "$app/Contents/Helpers/socket_vmnet"
echo "$helper_sha  $app/Contents/Helpers/socket_vmnet" | shasum -a 256 -c --status
echo "Built $app"
echo "Open it with: open $app"
