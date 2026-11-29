#!/usr/bin/env bash
# Downloads a fixed set of Unsplash photos (served by picsum.photos with stable ids) into photos/.
# Idempotent: files already present are skipped.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dest="$here/photos"
ids=(10 11 12 13 14 15 16 17 18 19 20 22 24 25 26 27 28 29 37 39 40 42 43 44)

mkdir -p "$dest"
fetched=0
for id in "${ids[@]}"; do
  file="$dest/picsum-$id.jpg"
  [[ -s "$file" ]] && continue
  # NOTE(ts): download to a temp name and rename, so an interrupted run never leaves a half file that looks done.
  curl -fsSL --retry 3 -A "fetch-photos" -o "$file.part" "https://picsum.photos/id/$id/1600/1067.jpg"
  mv "$file.part" "$file"
  fetched=$((fetched + 1))
done

count=$(find "$dest" -maxdepth 1 -name 'picsum-*.jpg' | wc -l)
size=$(du -sm "$dest" | cut -f1)
echo "fetched $fetched new; $count photos (${size} MB) in $dest"
