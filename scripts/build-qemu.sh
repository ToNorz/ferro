#!/bin/sh
# Build the QEMU that ships inside Ferro.app, from source, for macOS 14 and later.
#
# Homebrew's QEMU only runs on the newest macOS, so Ferro builds its own: just the
# aarch64 and x86_64 system emulators, with just what Ferro uses (Hypervisor.framework,
# TCG, the Cocoa display, CoreAudio, user-mode networking and 9p shared folders), and the
# libraries they need (glib, pixman, libslirp; libfdt is linked in). The result is a
# self-contained folder that scripts/bundle.sh copies into Ferro.app/Contents/Resources/qemu:
#
#   target/qemu/bin/qemu-system-{aarch64,x86_64}
#   target/qemu/lib/*.dylib        install names point at @loader_path, never this machine
#   target/qemu/share/qemu/        UEFI firmware and option ROMs for the machines Ferro builds
#   target/qemu/LICENSES/          licenses of everything in the folder
#   target/qemu/SOURCES.txt        where each source came from
#
# Sources are pinned by SHA-256 (or by git commit, for the subprojects QEMU and glib fetch
# themselves), and target/qemu-sources.tar collects all of them, for releases to publish
# beside the app as QEMU's GPL requires.
#
# Needs Xcode's command line tools, pkg-config, and Python 3.11 or newer. meson and ninja
# are installed into a private virtualenv. A finished build is reused until this script
# changes; delete target/qemu to force a rebuild.
set -eu
cd "$(dirname "$0")/.."

MIN_MACOS=14.0
QEMU_VERSION=11.1.4
QEMU_SHA256=2ec793f6eb71425797906837e05f7539df2ba580810d5bcfcbb06f2dc9b07458
GLIB_VERSION=2.90.2
GLIB_SHA256=edf473b4f5ee70a31d2410622ee605dc4a2c8c46dbc0ec53c9abbaf3960232fd
PIXMAN_VERSION=0.46.4
PIXMAN_SHA256=d09c44ebc3bd5bee7021c79f922fe8fb2fb57f7320f55e97ff9914d2346a591c
SLIRP_VERSION=4.9.8
SLIRP_SHA256=8e6419aba575d9b35a188ae3c1f2c4ba5140469100823561122bd890e5b94bae
MESON_VERSION=1.12.1
NINJA_VERSION=1.13.2

out=target/qemu
src=target/qemu-src
work="$PWD/target/qemu-build"
prefix="$work/prefix"

stamp=$(shasum -a 256 "$0" | cut -c1-16)
if [ -f "$out/.stamp" ] && [ "$(cat "$out/.stamp")" = "$stamp" ]; then
    echo "QEMU $QEMU_VERSION is already built in $out"
    exit 0
fi

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }

case "$PWD" in
    *" "*)
        echo "error: build QEMU from a folder whose path has no spaces (not $PWD)" >&2
        exit 1
        ;;
esac

# --- Tools ----------------------------------------------------------------------------

py=""
for candidate in python3.14 python3.13 python3.12 python3.11 python3; do
    if command -v "$candidate" >/dev/null 2>&1 &&
        "$candidate" -c 'import sys; sys.exit(sys.version_info < (3, 11))' 2>/dev/null; then
        py=$(command -v "$candidate")
        break
    fi
done
if [ -z "$py" ]; then
    echo "error: building QEMU needs Python 3.11 or newer (brew install python)" >&2
    exit 1
fi
if ! command -v pkg-config >/dev/null 2>&1; then
    echo "error: building QEMU needs pkg-config (brew install pkgconf)" >&2
    exit 1
fi

rm -rf "$work"
mkdir -p "$work" "$src"
say "Installing meson $MESON_VERSION and ninja $NINJA_VERSION"
"$py" -m venv "$work/venv"
"$work/venv/bin/pip" install --quiet --disable-pip-version-check "meson==$MESON_VERSION" "ninja==$NINJA_VERSION"
PATH="$work/venv/bin:$PATH"

# Build for the oldest macOS Ferro supports, and only against what this script builds:
# pkg-config sees only our prefix, so nothing from Homebrew can sneak in.
export MACOSX_DEPLOYMENT_TARGET="$MIN_MACOS"
export CFLAGS="-mmacosx-version-min=$MIN_MACOS" CXXFLAGS="-mmacosx-version-min=$MIN_MACOS"
export LDFLAGS="-mmacosx-version-min=$MIN_MACOS"
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
unset PKG_CONFIG_PATH CPATH C_INCLUDE_PATH LIBRARY_PATH

# --- Sources --------------------------------------------------------------------------

fetch() { # url file sha256
    if [ ! -f "$src/$2" ]; then
        say "Downloading $2"
        curl -fL --retry 3 -o "$src/$2.part" "$1"
        mv "$src/$2.part" "$src/$2"
    fi
    if ! echo "$3  $src/$2" | shasum -a 256 -c --status; then
        rm -f "$src/$2"
        echo "error: $2 doesn't match its pinned SHA-256" >&2
        exit 1
    fi
    tar -xf "$src/$2" -C "$work"
}
fetch "https://download.qemu.org/qemu-$QEMU_VERSION.tar.xz" "qemu-$QEMU_VERSION.tar.xz" "$QEMU_SHA256"
fetch "https://download.gnome.org/sources/glib/${GLIB_VERSION%.*}/glib-$GLIB_VERSION.tar.xz" \
    "glib-$GLIB_VERSION.tar.xz" "$GLIB_SHA256"
fetch "https://cairographics.org/releases/pixman-$PIXMAN_VERSION.tar.gz" "pixman-$PIXMAN_VERSION.tar.gz" "$PIXMAN_SHA256"
fetch "https://gitlab.freedesktop.org/slirp/libslirp/-/archive/v$SLIRP_VERSION/libslirp-v$SLIRP_VERSION.tar.gz" \
    "libslirp-v$SLIRP_VERSION.tar.gz" "$SLIRP_SHA256"

# --- Libraries ------------------------------------------------------------------------

meson_install() { # name source-dir [options…]
    name=$1 dir=$2
    shift 2
    say "Building $name"
    meson setup "$work/build-$name" "$dir" --prefix="$prefix" --libdir=lib --buildtype=release \
        --default-library=shared "$@"
    meson install -C "$work/build-$name" --quiet
}
# glib builds pcre2, libffi and a minimal libintl from its own pinned subprojects.
meson_install glib "$work/glib-$GLIB_VERSION" -Dtests=false -Dintrospection=disabled -Dnls=disabled \
    -Dman-pages=disabled -Ddocumentation=false -Dlibmount=disabled -Dselinux=disabled -Dsysprof=disabled \
    -Ddtrace=disabled -Dsystemtap=disabled -Dlibelf=disabled -Dglib_debug=disabled
meson_install pixman "$work/pixman-$PIXMAN_VERSION" -Dtests=disabled -Ddemos=disabled -Dgtk=disabled \
    -Dlibpng=disabled -Dopenmp=disabled
meson_install libslirp "$work/libslirp-v$SLIRP_VERSION"

# --- QEMU -----------------------------------------------------------------------------

say "Building QEMU $QEMU_VERSION"
qemu_src="$work/qemu-$QEMU_VERSION"
(
    cd "$qemu_src"
    # Everything optional starts off; turn on what Ferro's command lines use (see qemu.rs).
    ./configure --prefix="$prefix" --python="$py" \
        --target-list=aarch64-softmmu,x86_64-softmmu \
        --without-default-features \
        --enable-hvf --enable-cocoa --enable-coreaudio --enable-pixman --enable-slirp \
        --enable-virtfs --enable-fdt=internal \
        --disable-docs --disable-tools --disable-guest-agent
    make -j"$(sysctl -n hw.ncpu)"
    make install
)

# --- Relocatable folder ---------------------------------------------------------------

say "Making $out self-contained"
stage="$out.tmp"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/lib" "$stage/share/qemu" "$stage/LICENSES"
cp "$prefix/bin/qemu-system-aarch64" "$prefix/bin/qemu-system-x86_64" "$stage/bin/"

# Firmware for the machines Ferro builds (UEFI for ARM64 and x86_64), and the option ROMs
# and BIOS pieces those machines' devices load. Firmware for QEMU's other CPUs stays out.
(
    cd "$prefix/share/qemu"
    for f in edk2-aarch64-code.fd edk2-arm-vars.fd edk2-x86_64-code.fd edk2-i386-vars.fd; do
        cp "$f" "$OLDPWD/$stage/share/qemu/"
    done
    for f in *.rom vgabios*.bin bios*.bin kvmvapic.bin linuxboot*.bin multiboot*.bin pvh.bin; do
        if [ -f "$f" ]; then cp "$f" "$OLDPWD/$stage/share/qemu/"; fi
    done
    cp -R keymaps "$OLDPWD/$stage/share/qemu/"
)

# Copy every library the emulators load from our prefix, and point each reference at the
# copy beside it. Anything outside the prefix must be part of macOS.
pending="$stage/bin/qemu-system-aarch64 $stage/bin/qemu-system-x86_64"
while [ -n "$pending" ]; do
    next=""
    for file in $pending; do
        case "$file" in
            "$stage/bin/"*) here="@loader_path/../lib" ;;
            *) here="@loader_path" ;;
        esac
        chmod u+w "$file"
        for dep in $(otool -L "$file" | tail -n +2 | awk '{print $1}'); do
            leaf=${dep##*/}
            case "$dep" in
                /usr/lib/* | /System/*) continue ;;
                "$prefix"/*) real=$dep ;;
                @rpath/*) real="$prefix/lib/$leaf" ;;
                @loader_path/*) continue ;;
                *)
                    echo "error: $file links $dep, which isn't part of macOS or this build" >&2
                    exit 1
                    ;;
            esac
            if [ "$leaf" = "${file##*/}" ]; then
                continue # a library's own install name
            fi
            if [ ! -f "$stage/lib/$leaf" ]; then
                cp -L "$real" "$stage/lib/$leaf"
                next="$next $stage/lib/$leaf"
            fi
            install_name_tool -change "$dep" "$here/$leaf" "$file" 2>/dev/null
        done
        case "$file" in
            "$stage/lib/"*) install_name_tool -id "@rpath/${file##*/}" "$file" 2>/dev/null ;;
        esac
        for rpath in $(otool -l "$file" | awk '/LC_RPATH/{getline; getline; print $2}'); do
            install_name_tool -delete_rpath "$rpath" "$file" 2>/dev/null
        done
    done
    pending=$next
done

# Check: no references to this machine, and nothing that needs a newer macOS.
for file in "$stage"/bin/* "$stage"/lib/*; do
    if otool -L "$file" | tail -n +2 | awk '{print $1}' | grep -vqE '^(/usr/lib/|/System/|@loader_path/|@rpath/)'; then
        echo "error: $file still links outside the folder:" >&2
        otool -L "$file" >&2
        exit 1
    fi
    minos=$(otool -l "$file" | awk '/LC_BUILD_VERSION/{f=1} f && $1 == "minos" {print $2; exit}')
    if [ -n "$minos" ] && [ "$(printf '%s\n%s\n' "$minos" "$MIN_MACOS" | sort -V | tail -1)" != "$MIN_MACOS" ]; then
        echo "error: $file needs macOS $minos, newer than $MIN_MACOS" >&2
        exit 1
    fi
    # Changing install names breaks the linker's signature. Sign ad hoc so the folder runs
    # as it is (FERRO_QEMU_DIR=target/qemu/bin); bundle.sh signs it for real.
    case "$file" in
        "$stage/bin/"*) codesign --force --sign - --entitlements qemu.entitlements "$file" 2>/dev/null ;;
        *) codesign --force --sign - "$file" 2>/dev/null ;;
    esac
done

# Licenses and sources.
cp "$qemu_src/COPYING" "$stage/LICENSES/qemu-COPYING"
cp "$qemu_src/COPYING.LIB" "$stage/LICENSES/qemu-COPYING.LIB"
cp "$work/glib-$GLIB_VERSION/COPYING" "$stage/LICENSES/glib-COPYING"
cp "$work/pixman-$PIXMAN_VERSION/COPYING" "$stage/LICENSES/pixman-COPYING"
cp "$work/libslirp-v$SLIRP_VERSION/COPYRIGHT" "$stage/LICENSES/libslirp-COPYRIGHT"
for dir in "$work/glib-$GLIB_VERSION/subprojects"/*/ "$qemu_src/subprojects/dtc/"; do
    for lic in "$dir"COPYING* "$dir"LICENSE* "$dir"LICENCE* "$dir"BSD-2-Clause; do
        if [ -f "$lic" ]; then cp "$lic" "$stage/LICENSES/$(basename "$dir")-$(basename "$lic")"; fi
    done
done

# Every source that went into the folder, for releases to publish: the pinned tarballs,
# plus the subprojects glib and QEMU fetched by pinned hash or commit.
sources="$work/sources"
mkdir -p "$sources"
cp "$src"/*.tar.* "$sources/"
for dir in "$work/glib-$GLIB_VERSION/subprojects"/*/ "$qemu_src/subprojects/dtc/"; do
    if [ -d "$dir" ]; then
        tar -czf "$sources/subproject-$(basename "$dir").tar.gz" -C "$(dirname "$dir")" "$(basename "$dir")"
    fi
done
tar -cf target/qemu-sources.tar -C "$sources" .

cat > "$stage/SOURCES.txt" <<EOF
QEMU $QEMU_VERSION, built by Ferro's scripts/build-qemu.sh for macOS $MIN_MACOS and later.

QEMU is free software under the GNU GPL, version 2 (LICENSES/qemu-COPYING). The libraries
beside it are under the licenses in LICENSES/. The complete source code of everything in
this folder is published with each Ferro release as Ferro-<version>-qemu-sources.tar, and
comes from:

  https://download.qemu.org/qemu-$QEMU_VERSION.tar.xz  sha256 $QEMU_SHA256
  https://download.gnome.org/sources/glib/${GLIB_VERSION%.*}/glib-$GLIB_VERSION.tar.xz  sha256 $GLIB_SHA256
  https://cairographics.org/releases/pixman-$PIXMAN_VERSION.tar.gz  sha256 $PIXMAN_SHA256
  https://gitlab.freedesktop.org/slirp/libslirp/-/archive/v$SLIRP_VERSION/libslirp-v$SLIRP_VERSION.tar.gz  sha256 $SLIRP_SHA256

plus the subprojects pinned by those sources (glib: pcre2, libffi, proxy-libintl; QEMU: dtc).
EOF

echo "$stamp" > "$stage/.stamp"
rm -rf "$out"
mv "$stage" "$out"
say "Built QEMU $QEMU_VERSION in $out ($(du -sh "$out" | cut -f1))"
