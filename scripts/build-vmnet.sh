#!/bin/sh
# Build only the daemon. Ferro speaks its socket protocol directly.
set -eu
cd "$(dirname "$0")/.."
version=1.2.2
sha=7341cab86654a171a427799f9e472696dad17215641c39c4b26de8d2181933a0
url="https://codeload.github.com/lima-vm/socket_vmnet/tar.gz/refs/tags/v$version"
out=target/vmnet
archive="$out/socket_vmnet-$version.tar.gz"
mkdir -p "$out"
if [ ! -f "$archive" ]; then
    curl -fL --proto '=https' --retry 3 -o "$archive.part" "$url"
    mv "$archive.part" "$archive"
fi
if ! echo "$sha  $archive" | shasum -a 256 -c --status; then
    echo "error: $archive failed checksum verification. Delete it and rebuild." >&2
    exit 1
fi

src=$(mktemp -d "$out/src.XXXXXXXX")
trap 'rm -rf "$src"' EXIT
tar -xzf "$archive" -C "$src" --strip-components=1
xcrun clang -arch arm64 -mmacosx-version-min=14.0 -O2 -Wall -Wextra -DVERSION="\"v$version\"" \
    "$src/main.c" "$src/cli.c" -framework vmnet -o "$out/socket_vmnet"
cp "$src/LICENSE" "$out/LICENSE"
printf 'socket_vmnet v%s\n%s\nSHA-256 %s\n' "$version" "$url" "$sha" > "$out/SOURCE.txt"
"$out/socket_vmnet" --version
