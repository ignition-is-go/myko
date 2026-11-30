#!/usr/bin/env bash
# Builds the app for the simulator, boots one, installs, and launches it pointed at a mesh dir on this Mac.
#   run-sim.sh [mesh-dir]      default mesh dir: apps/photos/.mesh-ios
# Env: PHOTOS_SIM_DEVICE (default "iPhone 17 Pro"), PHOTOS_DIR (optional photos folder for "Add photo").
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
photos_dir="$(cd "$script_dir/.." && pwd)"
repo_dir="$(cd "$photos_dir/../.." && pwd)"
mesh_dir="${1:-$photos_dir/.mesh-ios}"
device_name="${PHOTOS_SIM_DEVICE:-iPhone 17 Pro}"
bundle_id=dev.myko.photos
derived="$script_dir/build"

mkdir -p "$mesh_dir"
mesh_dir="$(cd "$mesh_dir" && pwd)"

"$script_dir/build-rust.sh"
xcodebuild -project "$script_dir/MykoPhotos.xcodeproj" -scheme MykoPhotos -configuration Debug \
    -sdk iphonesimulator -destination "platform=iOS Simulator,name=$device_name" \
    -derivedDataPath "$derived" build -quiet

udid="$(xcrun simctl list devices available -j | python3 -c '
import json, sys
name = sys.argv[1]
for runtime, devices in json.load(sys.stdin)["devices"].items():
    for d in devices:
        if d["name"] == name and "iOS" in runtime:
            print(d["udid"]); sys.exit(0)
sys.exit("no available simulator named " + name)' "$device_name")"

xcrun simctl boot "$udid" 2>/dev/null || true
xcrun simctl bootstatus "$udid" -b >/dev/null
xcrun simctl install "$udid" "$derived/Build/Products/Debug-iphonesimulator/MykoPhotos.app"
xcrun simctl terminate "$udid" "$bundle_id" 2>/dev/null || true
launch_env=(SIMCTL_CHILD_PHOTOS_MESH_DIR="$mesh_dir")
if [[ -n "${PHOTOS_DIR:-}" ]]; then
    launch_env+=(SIMCTL_CHILD_PHOTOS_DIR="$PHOTOS_DIR")
fi
env "${launch_env[@]}" xcrun simctl launch "$udid" "$bundle_id"
open -a Simulator 2>/dev/null || true

cat <<MSG

The phone node is running in "$device_name" with mesh dir $mesh_dir.
Start a Mac-native node beside it (from $repo_dir):

    cargo run -p myko-photos --bin photos -- run --device laptop --mesh-dir "$mesh_dir"

Then link "phone" from the laptop (l) and "laptop" from the app's Peers screen. Share an album with the
other side (s on the laptop, "Share with" in an album the phone made), and watch it there (w, or "Watch").
Changes then reach both sides; nothing is shared back.
Stop the simulator with: xcrun simctl shutdown $udid
MSG
