#!/usr/bin/env bash
# Builds the Mac app (the desktop node) from the same SwiftUI sources as the iPad app and opens it.
# Safe to rerun: a running copy is quit cleanly first, so its node closes its data before the new build opens.
#   run.sh          build and open, keeping the node's data
#   run.sh --fresh  also remove the node's data, so the app opens to its first run
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
ios_dir="$(cd "$script_dir/../ios" && pwd)"
app="$script_dir/build/Build/Products/Debug/Myko Photos.app"
data_dir="$HOME/Library/Containers/dev.myko.photos.mac/Data/Library/Application Support/mesh"

case "${1:-}" in
    "") start=keep ;;
    --fresh) start=fresh ;;
    *) echo "usage: run.sh [--fresh]" >&2; exit 2 ;;
esac

"$ios_dir/build-rust.sh"
xcodebuild -project "$ios_dir/MykoPhotos.xcodeproj" -scheme MykoPhotosMac -configuration Debug \
    -destination 'platform=macOS,arch=arm64' -derivedDataPath "$script_dir/build" -quiet build

# NOTE(ts): the app treats SIGTERM as Quit, so the node shuts down and unlocks its data.
if pkill -TERM -x "Myko Photos"; then
    for _ in $(seq 1 100); do pgrep -x "Myko Photos" >/dev/null || break; sleep 0.1; done
fi
if [[ "$start" == fresh ]]; then
    rm -rf "$data_dir"
    echo "removed $data_dir"
fi
open "$app"
echo "opened $app"
