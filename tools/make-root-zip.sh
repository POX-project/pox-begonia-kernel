#!/usr/bin/env bash
# Combine the three finished root zips into the single Pox-<device>-root.zip.
# Usage: tools/make-root-zip.sh <directory holding the three zips> [device]
set -euo pipefail
dir="$(cd "${1:?directory with the built zips}" && pwd)"
device="${2:-begonia}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/flavors" "$stage/META-INF/com/google/android"
for flavor in apatch folkpatch ksu; do
    zip="Pox-$device-$flavor.zip"
    (cd "$dir" && sha256sum -c --quiet "$zip.sha256")
    cp "$dir/$zip" "$stage/flavors/$flavor.zip"
done
cp "$here/root-zip/update-binary" "$stage/META-INF/com/google/android/"
echo "# dispatched by update-binary" > "$stage/META-INF/com/google/android/updater-script"

out="Pox-$device-root.zip"
rm -f "$dir/$out"
# The inner zips are already compressed.
(cd "$stage" && zip -qr -n .zip "$dir/$out" META-INF flavors)
(cd "$dir" && sha256sum "$out" > "$out.sha256")
echo "$dir/$out"
