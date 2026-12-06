#!/bin/sh
# Regenerate the app icon (assets/icon/Ferro.icns) and the PNG the app shows in the
# Dock when it isn't run from a bundle, from the SVGs in assets/icon. Needs only
# the Xcode Command Line Tools (swift, iconutil).
set -e
cd "$(dirname "$0")/.."
icons=assets/icon
set_dir=$(mktemp -d)/Ferro.iconset
mkdir -p "$set_dir"
render() { swift scripts/render-svg.swift "$1" "$2" "$3"; }
for size in 16 32 128 256 512; do
    # The dashed outline turns to mush at the smallest sizes; use the solid variant there.
    src=$icons/ferro-icon.svg
    [ "$size" -le 32 ] && src=$icons/ferro-icon-small.svg
    render "$src" "$set_dir/icon_${size}x${size}.png" "$size"
    src2=$icons/ferro-icon.svg
    [ "$size" -le 16 ] && src2=$icons/ferro-icon-small.svg
    render "$src2" "$set_dir/icon_${size}x${size}@2x.png" $((size * 2))
done
iconutil -c icns "$set_dir" -o "$icons/Ferro.icns"
render "$icons/ferro-icon.svg" "$icons/ferro-icon-512.png" 512
rm -rf "$(dirname "$set_dir")"
echo "Wrote $icons/Ferro.icns and $icons/ferro-icon-512.png"
