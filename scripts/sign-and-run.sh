#!/bin/sh
# Cargo runner: ad-hoc sign the freshly built binary with the virtualization
# entitlement (required by Virtualization.framework), then run it.
set -e
bin="$1"; shift
codesign --force --sign - --options runtime --entitlements "$(dirname "$0")/../ferro.entitlements" "$bin" 2>/dev/null
exec "$bin" "$@"
