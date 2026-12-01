#!/usr/bin/env bash
# The phone node's proof: a Mac-native headless laptop node and the app in the simulator share one fresh mesh dir.
# The laptop acts for a person, Ada, and makes an album. The UI test links the laptop and picks it, sees whose it is,
# and backs out; the script then has the laptop say the phone is Ada's, the phone accepts that from its prompt, and
# then lists the laptop's album with nothing shared,
# watches it, sees its photo and thumbnail, and captions that photo, which must reach the laptop. The phone then
# makes its own album and photo, which the laptop lists, watches and must receive, again with nothing shared.
# A second Mac-native node runs with `--network lan` in its own directory (no shared .peer files) and acts for
# another person, Grace: the Lan UI test starts a person on the phone, pastes the node's address into the app,
# and each side shares an album with the other person. Screenshots land in apps/photos/.mesh-ios-test/screenshots/.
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

# NOTE(ts): the tv deletes its copy when it quits, so its tv.peer names a node that never answers again: the stale
# peer the join screen must not offer once the phone has linked it.
echo quit | "$photos_bin" run --device tv --mesh-dir "$mesh_dir" --photos-dir "$script_dir/MykoPhotos/Samples" \
    --headless >/dev/null 2>"$test_root/tv.err"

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
sharer_pid=""

cleanup() {
    [[ -n "$responder_pid" ]] && kill "$responder_pid" 2>/dev/null || true
    [[ -n "$sharer_pid" ]] && kill "$sharer_pid" 2>/dev/null || true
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

# The id of the offered album titled $2 in node $1's `offered` reply.
offered_id() {
    "$1" offered >&2
    sed -E "s/.*offered ([0-9a-f]+) \"$2\".*/\1/" <<<"$reply"
}

laptop me new Ada
laptop album new Holiday
holiday="$(awk '{print $3}' <<<"$reply")"
laptop add "$script_dir/MykoPhotos/Samples/sample-3-forest.png"
laptop wait thumbs 1
laptop ls

lan me new Grace
lan album new Far
far="$(awk '{print $3}' <<<"$reply")"
lan add "$script_dir/MykoPhotos/Samples/sample-2-lake.png"
lan wait thumbs 1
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

# NOTE(ts): PHOTOS_SIM_APPEARANCE=dark captures every screen in dark mode.
xcrun simctl boot "$udid" 2>/dev/null || true
xcrun simctl ui "$udid" appearance "${PHOTOS_SIM_APPEARANCE:-light}"

result="$test_root/UITest.xcresult"
TEST_RUNNER_PHOTOS_MESH_DIR="$mesh_dir" TEST_RUNNER_PHOTOS_SCREENSHOT_DIR="$shots_dir" \
    TEST_RUNNER_PHOTOS_PICK_DIR="$test_root/pick" \
    TEST_RUNNER_PHOTOS_LAN_DIR="$lan_dir" TEST_RUNNER_PHOTOS_LAN_ADDRESS="$lan_address" \
    xcodebuild test -project "$script_dir/MykoPhotos.xcodeproj" -scheme MykoPhotos \
    -destination "platform=iOS Simulator,id=$udid" -derivedDataPath "$script_dir/build" \
    -resultBundlePath "$result" >"$test_root/xcodebuild.log" 2>&1 &
test_pid=$!

# Waits up to twenty minutes for a file the UI test writes; the first test alone runs for several minutes.
await_file() {
    for _ in $(seq 1 12000); do
        [[ -e "$1" ]] && return 0
        kill -0 "$test_pid" 2>/dev/null || return 1
        sleep 0.1
    done
    return 1
}

# NOTE(ts): the Lan test runs first (alphabetical). It writes the phone's address once it has linked the lan node,
# and `phone-shared` once it has shared an album of its own.
(
    await_file "$lan_dir/phone-address" || exit 1
    phone_address="$(cat "$lan_dir/phone-address")"
    lan share "$far" "$phone_address" change
    await_file "$lan_dir/phone-shared" || exit 1
    lan wait offered 1
    near="$(offered_id lan Near)"
    lan watch "$near"
    lan wait photos 2
    lan wait complete 2
    lan ls
    touch "$lan_dir/lan-has-phone-photo"
) &
responder_pid=$!

# NOTE(ts): the laptop says the phone is Ada's once the phone has published phone.peer and backed out of asking, so
# the phone shows the laptop's word and accepts it. Vouching links the phone too, and that is all the laptop does
# before the phone's caption reaches it.
(
    await_file "$mesh_dir/phone-asked" || exit 1
    laptop vouch phone
    laptop wait nodes 2
    laptop who
    await_file "$mesh_dir/phone-captioned" || exit 1
    for _ in $(seq 1 600); do
        laptop ls
        [[ "$reply" == *"edited on phone"* ]] && break
        sleep 0.1
    done
    [[ "$reply" == *"edited on phone"* ]] || { echo "the phone's caption did not reach the laptop" >&2; exit 1; }
    touch "$mesh_dir/laptop-has-phone-caption"
) &
sharer_pid=$!

# NOTE(ts): the test signals through files in the mesh dir so the app stays running while the laptop pulls from it.
if ! await_file "$mesh_dir/phone-added"; then
    wait "$test_pid" || true
    tail -n 60 "$test_root/xcodebuild.log" >&2
    echo "UI test ended before the phone added its photo" >&2
    exit 1
fi
wait "$sharer_pid"

laptop wait albums 2
laptop ls
shots="$(sed -E 's/.*album ([0-9a-f]+) "Phone shots".*/\1/' <<<"$reply")"
laptop watch "$shots"
laptop wait photos 2
laptop wait complete 2
laptop ls
touch "$mesh_dir/laptop-has-phone-photo"

status=0
wait "$test_pid" || status=$?
grep -E "Test (Case|Suite).*(passed|failed)|error:|\*\* TEST" "$test_root/xcodebuild.log" || true
echo "screenshots: $(ls "$shots_dir" | tr '\n' ' ')"
exit "$status"
