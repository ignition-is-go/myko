#!/usr/bin/env bash
# Proves the built Mac app works with a second device, from a scratch data directory so the owner's own first run is
# untouched. The app is driven through its PHOTOS_DRIVE hook, which makes the same store calls its buttons make, and
# draws its window to PNGs at each stage: first run, a principal started, an album with a photo from a file and its
# thumbnail, a terminal node on this Mac that the app says is Trevor's first, shown as waiting until that node
# accepts the app's word, both listing the album, and the terminal node's photo arriving in the app. Screenshots land in
# apps/photos/.mesh-mac-rehearsal/shots/.
# It builds its own copy of the app into mac/build-rehearsal and runs that, so a copy opened by run.sh keeps running
# on its own data, untouched: the same bundle id, so the same Local Network answer, but its own data directory and
# its own build output.
#   rehearse.sh [lan|loopback]   the network both nodes use; lan (the default) needs the app's Local Network permission
set -euo pipefail

network="${1:-lan}"
case "$network" in
    lan | loopback) ;;
    *) echo "usage: rehearse.sh [lan|loopback]" >&2; exit 2 ;;
esac

script_dir="$(cd "$(dirname "$0")" && pwd)"
photos_dir="$(cd "$script_dir/.." && pwd)"
repo_dir="$(cd "$photos_dir/../.." && pwd)"
app="$script_dir/build-rehearsal/Build/Products/Debug/Myko Photos.app"
samples="$photos_dir/ios/MykoPhotos/Samples"
# NOTE(ts): the app is sandboxed, so everything it reads or writes here lives in its container.
container="$HOME/Library/Containers/dev.myko.photos.mac/Data"
scratch="$container/rehearse"
root="$photos_dir/.mesh-mac-rehearsal"
drive="$scratch/drive"

cd "$repo_dir"
"$photos_dir/ios/build-rust.sh"
xcodebuild -project "$photos_dir/ios/MykoPhotos.xcodeproj" -scheme MykoPhotosMac -configuration Debug \
    -destination 'platform=macOS,arch=arm64' -derivedDataPath "$script_dir/build-rehearsal" -quiet build
cargo build --release -p myko-photos --bin photos
target_dir="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
photos_bin="$target_dir/release/photos"

rm -rf "$root"
mkdir -p "$root/shots" "$root/node"
app_pid=""
laptop_pid=""
grace_pid=""
cleanup() {
    [[ -n "$grace_pid" ]] && kill "$grace_pid" 2>/dev/null || true
    if [[ -n "$laptop_pid" ]]; then
        echo quit >&3 || true
        exec 3>&-
    fi
    [[ -n "$app_pid" ]] && kill -TERM "$app_pid" 2>/dev/null || true
    sleep 2
    [[ -n "$laptop_pid" ]] && kill "$laptop_pid" 2>/dev/null || true
    [[ -n "$app_pid" ]] && kill -9 "$app_pid" 2>/dev/null || true
    wait 2>/dev/null || true
    rm -rf "$scratch"
}
trap cleanup EXIT

# The first launch makes the container; the scratch dir is made inside it after.
if [[ ! -d "$container" ]]; then
    PHOTOS_MESH_DIR=/nonexistent "$app/Contents/MacOS/Myko Photos" >/dev/null 2>&1 &
    first=$!
    sleep 5
    kill -TERM "$first" 2>/dev/null || true
    wait "$first" || true
fi
rm -rf "$scratch"
mkdir -p "$scratch/mesh" "$scratch/shots"
: >"$drive"
cp "$samples/sample-3-forest.png" "$scratch/forest.png"
# NOTE(ts): the samples are 120 x 90; a camera-sized photo shows whether the grid and the detail view are sharp.
sips -z 3024 4032 "$photos_dir/photos/picsum-10.jpg" --out "$scratch/camera.jpg" >/dev/null

PHOTOS_MESH_DIR="$scratch/mesh" PHOTOS_DRIVE="$drive" PHOTOS_SHOT_DIR="$scratch/shots" PHOTOS_LABEL="Rehearsal Mac" PHOTOS_NETWORK="$network" \
    "$app/Contents/MacOS/Myko Photos" >"$root/app.log" 2>&1 &
app_pid=$!

# Sends one line to the app and waits for its reply; fails on `err`.
app() {
    local before
    before="$(wc -l <"$drive.out" 2>/dev/null || echo 0)"
    echo "app> $*"
    echo "$*" >>"$drive"
    for _ in $(seq 1 600); do
        if [[ -f "$drive.out" ]] && (($(wc -l <"$drive.out") > before)); then
            reply="$(tail -n 1 "$drive.out")"
            echo "app< $reply"
            [[ "$reply" == ok* ]] || { echo "app command failed: $*" >&2; exit 1; }
            return 0
        fi
        sleep 0.1
    done
    echo "app did not answer: $*" >&2
    exit 1
}

# Polls the app's state until it matches the pattern $1.
app_until() {
    for _ in $(seq 1 120); do
        app state >/dev/null
        grep -Eq "$1" <<<"$reply" && { echo "app state matches $1"; return 0; }
        sleep 1
    done
    echo "app state never matched $1: $reply" >&2
    exit 1
}

# NOTE(ts): screencapture draws the sidebar's material and sheets as the screen shows them, which the app's own
# drawing cannot; it needs Screen Recording for the terminal, so the app's own drawing is the fallback.
shot() {
    app frame
    sleep 1
    local rect="${reply##* }"
    if ! screencapture -x -o -R"$rect" "$root/shots/$1.png" 2>/dev/null; then
        app shot "$1"
        cp "$scratch/shots/$1.png" "$root/shots/"
    fi
}

for _ in $(seq 1 1200); do [[ -f "$drive.out" ]] && break; sleep 0.1; done
app_until 'address=myko1'
shot 01-first-run
app start Trevor
app_until 'me=Trevor'
shot 02-principal
app album Holiday
app_until 'Holiday#'
app open Holiday
app files "$scratch/forest.png"
app_until 'Holiday#[^]]+\] photos=1 thumbs=1'
holiday="$(sed -E 's/.*Holiday#([^[]+)\[.*/\1/' <<<"$reply")"
mac_address="$(sed -E 's/.*address=(myko1[^ ]+) .*/\1/' <<<"$reply")"
shot 03-photo-and-thumbnail
app home

mkfifo "$root/node.in"
"$photos_bin" run --device laptop --mesh-dir "$root/node" --photos-dir "$samples" --network "$network" --headless \
    <"$root/node.in" >"$root/node.log" 2>"$root/node.err" &
laptop_pid=$!
exec 3>"$root/node.in"
laptop() {
    local before
    before="$(wc -l <"$root/node.log")"
    echo "laptop> $*"
    echo "$*" >&3
    for _ in $(seq 1 1200); do
        if (($(wc -l <"$root/node.log") > before)); then
            reply="$(tail -n 1 "$root/node.log")"
            echo "laptop< $reply"
            [[ "$reply" == ok* ]] || { echo "laptop command failed: $*" >&2; exit 1; }
            return 0
        fi
        sleep 0.1
    done
    echo "laptop did not answer: $*" >&2
    exit 1
}

laptop whoami
laptop_address="${reply#ok }"
app peers
# NOTE(ts): the Mac goes first: it links the new device and says it is Trevor's before that device has linked
# anything, so it lists it as waiting to accept and does not count it.
app link "$laptop_address"
app_until 'Not set up yet'
peer="$(sed -E 's/.*\(Not set up yet, ([^)]+)\).*/\1/' <<<"$reply")"
app vouch "$peer"
app_until 'nodes=1 waiting=\[".+"\]'
app_until 'Yours once it accepts'
shot 04-mac-vouched-waiting
for _ in $(seq 1 120); do
    laptop who
    grep -q "says this device belongs to Trevor" <<<"$reply" && break
    sleep 1
done
grep -q "says this device belongs to Trevor" <<<"$reply" || { echo "the laptop never heard the Mac" >&2; exit 1; }
mac_short="$(sed -E 's/.*`me join ([^`]+)` says yes.*/\1/' <<<"$reply")"
laptop me join "$mac_short"
app_until 'nodes=2 waiting=\[\]'
laptop wait nodes 2
shot 05-peers-accepted
laptop watch "$holiday"
laptop wait photos 1
laptop ls
laptop album use "$holiday"
laptop add "$samples/sample-2-lake.png"
app home
app_until 'Holiday#[^]]+\] photos=2'
app open Holiday
cp "$samples/sample-1-dunes.png" "$scratch/dunes.png"
app files "$scratch/dunes.png"
sleep 4
shot 06-second-device-photo
app photo forest
shot 07-photo-detail
app back

# A listed album the Mac has not downloaded, from the laptop.
laptop album new Garden
app_until 'Garden#'
shot 08-album-not-downloaded

# Another person, Grace, on a second terminal node: she shares an album with the Mac, and the Mac shares one back.
mkfifo "$root/grace.in"
"$photos_bin" run --device gpu-box --mesh-dir "$root/grace" --photos-dir "$samples" --network "$network" --headless \
    <"$root/grace.in" >"$root/grace.log" 2>"$root/grace.err" &
grace_pid=$!
exec 5>"$root/grace.in"
grace() {
    local before
    before="$(wc -l <"$root/grace.log")"
    echo "grace> $*"
    echo "$*" >&5
    for _ in $(seq 1 1200); do
        if (($(wc -l <"$root/grace.log") > before)); then
            reply="$(tail -n 1 "$root/grace.log")"
            echo "grace< $reply"
            [[ "$reply" == ok* ]] || { echo "grace command failed: $*" >&2; exit 1; }
            return 0
        fi
        sleep 0.1
    done
    echo "grace did not answer: $*" >&2
    exit 1
}
grace me new Grace
grace album new Far
far="$(awk '{print $3}' <<<"$reply")"
grace add "$samples/sample-2-lake.png"
grace wait thumbs 1
grace whoami
grace_address="${reply#ok }"
app link "$grace_address"
app_until 'gpu-box\(Grace'
grace share "$far" "$mac_address" change
app home
app_until 'offered=\["Far"\]'
shot 09-shared-offered
app watch Far
app_until 'Far#[^]]+\] photos=1'
app open Far
sleep 3
shot 10-shared-album
app open Holiday
app share
shot 11-share-sheet
app share-with Grace
sleep 2
shot 12-shared-with-grace
app done
app devices
sleep 2
shot 13-devices
echo quit >&5 || true
exec 5>&-
wait "$grace_pid" 2>/dev/null || true
grace_pid=""
sleep 8
shot 14-devices-one-away

app open Holiday
app size 720 480
sleep 1
shot 15-min-size
app size 1400 860
sleep 1
shot 16-large-size
app album Sharp
app_until 'Sharp#'
app open Sharp
app files "$scratch/camera.jpg"
app_until 'Sharp#[^]]+\] photos=1 thumbs=1'
sleep 1
shot 16b-sharp-grid
app photo camera
sleep 4
shot 16c-sharp-detail
app back
app appearance light
sleep 1
shot 17-light-album
app devices
sleep 1
shot 18-light-devices
app open Holiday
app photo forest
sleep 1
shot 19-light-photo
app back
app appearance dark
sleep 1
shot 20-dark-album
app devices
sleep 1
shot 21-dark-devices
app open Holiday
app photo forest
sleep 1
shot 22-dark-photo
app back
app state
echo "rehearsal=ok"
