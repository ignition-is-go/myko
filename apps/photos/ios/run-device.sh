#!/usr/bin/env bash
# Builds the phone node for a connected iPhone, signs it with your Apple Development identity, installs, and launches.
#   run-device.sh              first connected, paired iPhone
#   PHOTOS_DEVICE=<name|udid>  pick one when several are connected
# Needs: Local.xcconfig with DEVELOPMENT_TEAM, an Apple Development certificate in the login keychain, an iPhone
# connected (USB or same network), trusted, and with Developer Mode on. Safe to rerun.
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd)"
derived="$script_dir/build/device"
bundle_id=dev.myko.photos
log="$derived/xcodebuild.log"

fail() {
    echo "run-device.sh: $*" >&2
    exit 1
}

keychain_hint="code signing needs the login keychain unlocked, and over SSH macOS refuses it (\"User interaction is
not allowed\"). Run this script in Terminal on the Mac itself, or unlock first with:
    security unlock-keychain ~/Library/Keychains/login.keychain-db"

# 1. team
team="$(sed -n 's/^[[:space:]]*DEVELOPMENT_TEAM[[:space:]]*=[[:space:]]*\([A-Z0-9]*\).*/\1/p' \
    "$script_dir/Local.xcconfig" 2>/dev/null | head -n 1)"
[[ -n "$team" ]] || fail "no DEVELOPMENT_TEAM in $script_dir/Local.xcconfig. Add a line like
    DEVELOPMENT_TEAM = ABCDE12345
(your team id is under Xcode > Settings > Accounts, or in the Signing & Capabilities tab)."

# 2. signing certificate
if ! security find-identity -v -p codesigning | grep -q "Apple Development"; then
    fail "no valid \"Apple Development\" signing certificate in your keychain. In Xcode open Settings > Accounts,
select your Apple ID, Manage Certificates..., + > Apple Development. Check with:
    security find-identity -v -p codesigning"
fi

# 3. keychain locked
if ! security show-keychain-info ~/Library/Keychains/login.keychain-db >/dev/null 2>&1; then
    fail "the login keychain is locked; $keychain_hint"
fi

# 4. device: connected, paired (trusted), Developer Mode on
devices_json="$(mktemp)"
trap 'rm -f "$devices_json"' EXIT
xcrun devicectl list devices --json-output "$devices_json" >/dev/null 2>&1 \
    || fail "xcrun devicectl could not list devices (is Xcode 15 or newer selected? xcode-select -p)"
device_line="$(python3 - "$devices_json" "${PHOTOS_DEVICE:-}" <<'PY'
import json, sys
path, want = sys.argv[1], sys.argv[2]
devices = json.load(open(path)).get("result", {}).get("devices", [])
phones = []
for d in devices:
    hw, dp, cp = d.get("hardwareProperties", {}), d.get("deviceProperties", {}), d.get("connectionProperties", {})
    if hw.get("platform") != "iOS" or hw.get("reality") == "virtual":
        continue
    name, udid = dp.get("name", "?"), hw.get("udid", "")
    if want and want not in (name, udid, d.get("identifier")):
        continue
    phones.append((d.get("identifier", udid), name, cp.get("pairingState", ""), cp.get("tunnelState", ""),
                   dp.get("developerModeStatus", ""), udid))
if not phones:
    print("none"); sys.exit()
# Prefer one that is reachable right now.
phones.sort(key=lambda p: p[3] != "connected")
print("\t".join(phones[0]))
PY
)"
[[ "$device_line" != none ]] || fail "no iPhone found${PHOTOS_DEVICE:+ matching \"$PHOTOS_DEVICE\"}. Connect it
with a cable, unlock it, and accept \"Trust This Computer\". Check with: xcrun devicectl list devices"
IFS=$'\t' read -r device_id device_name pairing tunnel devmode device_udid <<<"$device_line"
[[ "$pairing" == paired ]] || fail "\"$device_name\" is not trusted by this Mac (pairing: ${pairing:-unknown}). Unlock
the phone, reconnect the cable, and tap Trust on the phone."
[[ "$devmode" != disabled ]] || fail "Developer Mode is off on \"$device_name\". On the phone open Settings > Privacy &
Security > Developer Mode, turn it on, and restart the phone. (The switch appears after Xcode has seen the phone once.)"
[[ "$tunnel" != unavailable ]] || fail "\"$device_name\" is known but not reachable now (tunnel: $tunnel). Connect it
by cable or put it on the same network as this Mac, and unlock it."
echo "device: $device_name ($device_id), team $team"

# 5. build
"$script_dir/build-rust.sh"
mkdir -p "$derived"
if ! xcodebuild -project "$script_dir/MykoPhotos.xcodeproj" -scheme MykoPhotos -configuration Debug \
    -destination "platform=iOS,id=$device_udid" \
    -derivedDataPath "$derived" -allowProvisioningUpdates -allowProvisioningDeviceRegistration \
    build >"$log" 2>&1; then
    if grep -qE "User interaction is not allowed|errSecInternalComponent" "$log"; then
        fail "codesign could not use your key; $keychain_hint"
    fi
    grep -E "error:|requires a provisioning profile|No Accounts|No profiles" "$log" | sort -u | head -n 20 >&2 || true
    fail "xcodebuild failed; full log: $log"
fi
app="$derived/Build/Products/Debug-iphoneos/MykoPhotos.app"
[[ -d "$app" ]] || fail "build finished but $app is missing; see $log"

# 6. install and launch
xcrun devicectl device install app --device "$device_id" "$app" \
    || fail "install on \"$device_name\" failed (output above)."
if ! xcrun devicectl device process launch --terminate-existing --device "$device_id" "$bundle_id"; then
    fail "installed, but launch failed. Unlock the phone. The first time, also trust the developer: Settings > General >
VPN & Device Management > Apple Development: <you> > Trust."
fi

cat <<MSG

Myko Photos is running on "$device_name" in lan mode. To connect it to a desktop node:
  desktop:  photos run --device laptop --mesh-dir <dir> --network lan --headless     then type: whoami
  phone:    Peers > paste that line into "Link by address" > Link address
  desktop:  share <album-id from ls> <the line under "This phone's address" on the phone> change
            (the phone then lists it: tap Watch; changes on either side then reach the other)
  phone:    open an album it made > Share with <desktop>; desktop: offered, then watch <album-id>
Allow "Local Network" when the phone asks; without it only the relay path works.
MSG
