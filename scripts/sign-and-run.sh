#!/bin/sh
# Cargo runner: ad-hoc sign the freshly built binary with the virtualization and
# hypervisor entitlements (required by Virtualization.framework and Hypervisor.framework),
# then run it. Like ad hoc app bundles (scripts/bundle.sh), it's left off the hardened
# runtime: its library validation needs a Team ID, and the Ferro engine loads the
# libslirp that comes with Ferro's QEMU.
set -e
bin="$1"; shift
codesign --force --sign - --entitlements "$(dirname "$0")/../ferro.entitlements" "$bin" 2>/dev/null
exec "$bin" "$@"
