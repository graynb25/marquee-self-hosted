#!/bin/sh
# Regenerates the favicon, PWA and touch icons in public/ from the SVG masters
# in this folder. Needs rsvg-convert (librsvg) and ImageMagick 7 (magick).
set -eu

here=$(cd "$(dirname "$0")" && pwd)
public="$here/../../public"
icons="$public/icons"
master="$here/marquee-icon.svg"
full_bleed="$here/marquee-icon-full-bleed.svg"
mono="$here/marquee-icon-monochrome.svg"

for tool in rsvg-convert magick; do
  command -v "$tool" >/dev/null 2>&1 || { echo "missing $tool" >&2; exit 1; }
done

mkdir -p "$icons"

# Strip timestamps and metadata so reruns produce identical files.
png() {
  rsvg-convert -w "$2" -h "$2" "$1" |
    magick png:- -strip -define png:exclude-chunks=date,time "$3"
}

# Opaque output for iOS, which fills any transparency with black.
png_opaque() {
  rsvg-convert -w "$2" -h "$2" "$1" |
    magick png:- -background '#0c0906' -alpha remove -alpha off -strip \
      -define png:exclude-chunks=date,time "$3"
}

# The browser-tab SVG adds a faint light edge in dark mode so the dark tile
# keeps its outline on dark browser chrome.
sed 's#</svg>#  <style>.edge{display:none}@media (prefers-color-scheme:dark){.edge{display:inline}}</style>\
  <rect class="edge" x="5" y="5" width="246" height="246" rx="50" fill="none" stroke="\#f7efe3" stroke-opacity="0.3" stroke-width="10"/>\
</svg>#' "$master" >"$public/favicon.svg"

for size in 16 32 48; do
  png "$master" "$size" "$icons/favicon-$size.png"
done
magick "$icons/favicon-16.png" "$icons/favicon-32.png" "$icons/favicon-48.png" \
  "$public/favicon.ico"

png_opaque "$full_bleed" 180 "$public/apple-touch-icon.png"

for size in 192 512; do
  png "$master" "$size" "$icons/icon-$size.png"
  png "$full_bleed" "$size" "$icons/icon-maskable-$size.png"
  png "$mono" "$size" "$icons/icon-monochrome-$size.png"
done
png "$master" 1024 "$icons/icon-1024.png"

echo "icons written to $public"
