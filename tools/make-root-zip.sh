#!/usr/bin/env bash
# Combine the three finished root zips into the single Pox-<device>-root.zip.
# Usage: tools/make-root-zip.sh <directory holding the three zips> [device]
set -euo pipefail
dir="$(cd "${1:?directory with the built zips}" && pwd)"
device="${2:-begonia}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/flavors" "$stage/kernels" "$stage/META-INF/com/google/android"
for flavor in apatch folkpatch ksu; do
    zip="Pox-$device-$flavor.zip"
    (cd "$dir" && sha256sum -c --quiet "$zip.sha256")
    cp "$dir/$zip" "$stage/flavors/$flavor.zip"
    unzip -p "$stage/flavors/$flavor.zip" pox-kernel.xz | xz -dc > "$stage/kernels/$flavor"
    zip -qd "$stage/flavors/$flavor.zip" pox-kernel.xz
done
# The three kernels are mostly the same code, so they are compressed as one stream.
tar -C "$stage/kernels" -cf - apatch folkpatch ksu | xz -T1 --check=crc32 --lzma2=preset=9e,dict=64MiB > "$stage/kernels.tar.xz"
rm -rf "$stage/kernels"
cp "$here/root-zip/update-binary" "$stage/META-INF/com/google/android/"
echo "# dispatched by update-binary" > "$stage/META-INF/com/google/android/updater-script"

out="Pox-$device-root.zip"
rm -f "$dir/$out"
# The inner zips and the kernels are already compressed.
(cd "$stage" && zip -qr -n .zip:.xz "$dir/$out" META-INF flavors kernels.tar.xz)
(cd "$dir" && sha256sum "$out" > "$out.sha256")
echo "$dir/$out"
