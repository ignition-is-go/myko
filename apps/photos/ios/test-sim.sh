#!/usr/bin/env bash
# The phone node's proof: a Mac-native headless laptop node and the app in the simulator share one fresh mesh dir.
# The laptop makes an album with a thumbnailed photo; the UI test follows the laptop, sees it, makes its own album
# and photo; then the laptop follows the phone and must receive that photo. A second Mac-native node runs with
# `--network lan` in its own directory (no shared .peer files): the Lan UI test pastes its address into the app,
# and the script follows the phone back by the address the app shows. Screenshots land in
# apps/photos/.mesh-ios-test/screenshots/.
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
photos_dir="$(cd "$script_dir/.." && pwd)"
repo_dir="$(cd "$photos_dir/../.." && pwd)"
test_root="$photos_dir/.mesh-ios-test"
mesh_dir="$test_root/mesh"
shots_dir="$test_root/screenshots"
device_name="${PHOTOS_SIM_DEVICE:-iPhone 17 Pro}"
log="$test_root/laptop.log"

rm -rf "$test_root"
mkdir -p "$mesh_dir" "$shots_dir" "$test_root/pick"

"$script_dir/build-rust.sh"
cd "$repo_dir"
cargo build -p myko-photos --bin photos
target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
photos_bin="$target_dir/debug/photos"

fifo="$test_root/laptop.in"
mkfifo "$fifo"
"$photos_bin" run --device laptop --mesh-dir "$mesh_dir" --photos-dir "$script_dir/MykoPhotos/Samples" --headless \
    <"$fifo" >"$log" 2>"$test_root/laptop.err" &
laptop_pid=$!
exec 3>"$fifo"

lan_dir="$test_root/lan"
lan_log="$lan_dir/node.log"
mkdir -p "$lan_dir"
mkfifo "$lan_dir/node.in"
"$photos_bin" run --device home-box --mesh-dir "$lan_dir/node" --network lan --headless \
    <"$lan_dir/node.in" >"$lan_log" 2>"$lan_dir/node.err" &
lan_pid=$!
exec 4>"$lan_dir/node.in"
udid=""
responder_pid=""

cleanup() {
    [[ -n "$responder_pid" ]] && kill "$responder_pid" 2>/dev/null || true
    echo quit >&3 2>/dev/null || true
    echo quit >&4 2>/dev/null || true
    exec 3>&- 4>&- 2>/dev/null || true
    sleep 1
    kill "$laptop_pid" "$lan_pid" 2>/dev/null || true
    wait "$laptop_pid" "$lan_pid" 2>/dev/null || true
    if [[ -n "$udid" ]]; then
        xcrun simctl shutdown "$udid" 2>/dev/null || true
    fi
}
trap cleanup EXIT

# Sends one command to a node (name, fd, log) and waits for its one reply line; fails on `err`.
send() {
    local name="$1" fd="$2" out="$3" before
    shift 3
    before="$(wc -l <"$out")"
    echo "$name> $*"
    echo "$*" >&"$fd"
    for _ in $(seq 1 1200); do
        if (($(wc -l <"$out") > before)); then
            reply="$(tail -n 1 "$out")"
            echo "$name< $reply"
            [[ "$reply" == ok* ]] || { echo "$name command failed: $*" >&2; exit 1; }
            return 0
        fi
        sleep 0.1
    done
    echo "$name did not answer: $*" >&2
    exit 1
}
laptop() { send laptop 3 "$log" "$@"; }
lan() { send lan 4 "$lan_log" "$@"; }

laptop album new Holiday
laptop add "$script_dir/MykoPhotos/Samples/sample-3-forest.png"
laptop thumbs
laptop ls

lan album new Far
lan add "$script_dir/MykoPhotos/Samples/sample-2-lake.png"
lan thumbs
lan whoami
lan_address="${reply#ok }"

udid="$(xcrun simctl list devices available -j | python3 -c '
import json, sys
name = sys.argv[1]
for runtime, devices in json.load(sys.stdin)["devices"].items():
    for d in devices:
        if d["name"] == name and "iOS" in runtime:
            print(d["udid"]); sys.exit(0)
sys.exit("no available simulator named " + name)' "$device_name")"

result="$test_root/UITest.xcresult"
TEST_RUNNER_PHOTOS_MESH_DIR="$mesh_dir" TEST_RUNNER_PHOTOS_SCREENSHOT_DIR="$shots_dir" \
    TEST_RUNNER_PHOTOS_PICK_DIR="$test_root/pick" \
    TEST_RUNNER_PHOTOS_LAN_DIR="$lan_dir" TEST_RUNNER_PHOTOS_LAN_ADDRESS="$lan_address" \
    xcodebuild test -project "$script_dir/MykoPhotos.xcodeproj" -scheme MykoPhotos \
    -destination "platform=iOS Simulator,id=$udid" -derivedDataPath "$script_dir/build" \
    -resultBundlePath "$result" >"$test_root/xcodebuild.log" 2>&1 &
test_pid=$!

# NOTE(ts): the Lan test runs first (alphabetical) and writes the phone's address once its own photo is in.
(
    for _ in $(seq 1 3000); do
        [[ -s "$lan_dir/phone-address" ]] && break
        sleep 0.1
    done
    [[ -s "$lan_dir/phone-address" ]] || exit 1
    lan follow-address "$(cat "$lan_dir/phone-address")"
    lan wait photos 2
    lan wait complete 2
    lan ls
    touch "$lan_dir/lan-has-phone-photo"
) &
responder_pid=$!

# NOTE(ts): the test signals through files in the mesh dir so the app stays running while the laptop pulls from it.
for _ in $(seq 1 3000); do
    [[ -e "$mesh_dir/phone-added" ]] && break
    kill -0 "$test_pid" 2>/dev/null || break
    sleep 0.1
done
if [[ ! -e "$mesh_dir/phone-added" ]]; then
    wait "$test_pid" || true
    tail -n 60 "$test_root/xcodebuild.log" >&2
    echo "UI test ended before the phone added its photo" >&2
    exit 1
fi

laptop follow phone
laptop wait photos 2
laptop wait complete 2
laptop ls
touch "$mesh_dir/laptop-has-phone-photo"

status=0
wait "$test_pid" || status=$?
grep -E "Test (Case|Suite).*(passed|failed)|error:|\*\* TEST" "$test_root/xcodebuild.log" || true
echo "screenshots: $(ls "$shots_dir" | tr '\n' ' ')"
exit "$status"
