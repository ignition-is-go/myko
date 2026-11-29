# photos

A shared photo library used to exercise Myko federation by hand. Each device (phone, laptop, home-box,
gpu-box) is a real `myko_node::Node` with its own Redb journal and Iroh identity, talking Iroh over
loopback. The design it exercises is on the docs site (`apps/docs-site/content/guide.html`); most of that is not built yet, and this
app does not pretend otherwise (see the table below).

## Try it

```bash
apps/photos/fetch-photos.sh      # 24 Unsplash photos into apps/photos/photos/ (skips ones already there)
apps/photos/mesh.sh              # build once, then a tmux session with every node visible at once
apps/photos/mesh.sh --windows    # the same, with one full-size window per node instead
apps/photos/mesh.sh --stop       # stop the session and its nodes
apps/photos/mesh.sh --reset      # delete apps/photos/.mesh/ (refused while the session is running)
```

The session shows five nodes: laptop, phone and home-box across the top, gpu-box (with `--auto-thumbs`)
and tv below. Move between them with `Ctrl-b` then an arrow key; `Ctrl-b z` zooms one node to full size
and back. The screen drops the preview and narrows its side panels when a pane is small. Without tmux,
`mesh.sh` prints the five `photos run ...` commands to paste into separate terminals. `PHOTOS_MESH_DIR` and
`PHOTOS_TMUX_SESSION` point the script at a second, separate mesh.
Each node keeps its data in `.mesh/<device>/` and writes `.mesh/<device>.peer` so the others can follow it
by name. Quit a node with `q` and start it again: its albums, photos, and peers are still there.

A first session: in the laptop pane press `n`, type a title, Enter; press `a` a few times. In the home-box
pane press `f`, pick `laptop`, Enter: the photos arrive. Press `t` there to make thumbnails. In the laptop
pane follow `home-box` to see them come back. The gpu-box runs with `--auto-thumbs`: once it follows the
laptop it makes the thumbnails on its own.

| key     | does                                                        |
| ------- | ----------------------------------------------------------- |
| `n`     | new album                                                   |
| `a`     | add the next photo from `photos/` to the selected album      |
| `c`     | edit the selected photo's caption                           |
| `t`     | make thumbnails for every photo this node holds all chunks of |
| `f`     | follow a peer (pick from the `.peer` files present)         |
| `space` | toggle copying for the selected peer                        |
| `u`     | unfollow the selected peer                                  |
| `tab`   | move focus: albums, photos, peers; arrows select            |
| `q`     | quit                                                        |

## Headless

`photos run --device <name> --mesh-dir <dir> --headless` reads one command per line and prints one
`ok ...` or `err ...` line per command (auto-thumbs and peer-refresh notes go to stderr). The TUI keys run
the same commands.

```
album new <title>            album use <album-id>
add <path>                   add next
caption <photo-id> <text>    thumbs
follow <device>              unfollow <peer>
copying <peer> on|off        peers
whoami                       follow-address <text>
nearby                       follow-nearby <n>
ls                           wait albums|photos|complete|thumbs <n>
quit
```

`wait complete <n>` waits until `n` photos have all their original chunks on this node. `<peer>` is a device
name with a `.peer` file, or the short endpoint id `peers` prints for a peer followed by address or from `nearby`.

## What is real and what is a stand-in

| design (docs site)                          | as built here                                                                 |
| ------------------------------------------- | ----------------------------------------------------------------------------- |
| storage follows watching, by role           | stand-in: copying is a per-peer switch (`AddPeer` / `SetPeerReplication`)      |
| any copy-holder may do the work, by claims  | stand-in: `--auto-thumbs` on the gpu-box makes thumbnails for its work list   |
| roles (screen, cached, archive)             | labels only; every node keeps everything it copies                            |
| screen role (tv)                            | stand-in: the tv starts empty, shows what it follows, refuses saves, and deletes its copy on quit |
| grants and sharing                          | not exposed in the UI; every node allows all access                           |
| thumbnail work list                         | real: computed from each node's own copy (`photos_missing_thumbnails`)         |
| content-addressed originals                 | real: 64 KiB chunks, reassembled and decoded before a thumbnail is made        |
| durable nodes, restart                      | real: identity, journal, and remembered peers survive restart                  |

A loopback node binds a new port each start, so a remembered peer's address goes stale when that peer
restarts. Each node re-reads the `.peer` files every couple of seconds and re-adds a peer whose address
changed, keeping its copying switch as it was.

## iPhone (simulator)

`ios/` is a SwiftUI app whose phone node is the same `App` the desktop runs, linked through the UniFFI crate
`mobile/` (`myko-photos-mobile`). Every button in the app sends one of the headless commands above. On a Mac
with Xcode, the iOS Rust targets and `xcodegen` (`brew install xcodegen`):

```bash
apps/photos/ios/build-rust.sh          # both iOS targets, Swift bindings, XCFramework into ios/Generated/
apps/photos/ios/run-sim.sh [mesh-dir]  # build, boot "iPhone 17 Pro", install, launch (default mesh: .mesh-ios/)
cargo run -p myko-photos --bin photos -- run --device laptop --mesh-dir apps/photos/.mesh-ios   # beside it
apps/photos/ios/test-sim.sh            # unit and UI tests, with a headless laptop node; output in .mesh-ios-test/
```

The simulator shares the Mac's filesystem and loopback, so `PHOTOS_MESH_DIR` (set by the scripts) points the
app at the same mesh dir as Mac-native nodes; without it the app uses its Application Support directory.
On an album, "Add sample" runs `add next` over `PHOTOS_DIR` when set, otherwise over three tiny PNGs bundled
with the app; "Pick photo" opens the system photo picker (one image) and hands its bytes to `add_photo`, with
anything other than JPEG or PNG (HEIC, for example) re-encoded as JPEG in Swift first; "Make thumbnails" runs
`thumbs` and shows its reply.

On the phone, real: the durable node (identity and journal in files under the mesh dir, no Keychain), Iroh
over loopback to Mac-native nodes, follow / unfollow, the per-peer copying switch, captions, chunk counts,
thumbnails made on the phone or elsewhere, and the photo picker. `test-sim.sh` checks that the phone makes a
thumbnail for its own photo and that the laptop then sees it with `thumb yes`; a second test method picks a
simulator sample photo through the picker. HEIC is tested separately: a unit test (`MykoPhotosTests`, hosted
by the app) draws a 48x32 image, encodes it as HEIC, checks its `ftyp` brand is `heic`, and checks that
`PickedImage.decodable` returns JPEG bytes that decode to 48x32. A third UI test method writes such a HEIC file,
launches the app with `PHOTOS_PICK_FILE` naming it (which shows a "Pick file" button), sends it through
`addPicked` into an album, and checks the photo appears and gets a thumbnail made by the Rust side. The system
picker itself is still not fed a HEIC. Stand-ins, as on the desktop: copying is a per-peer switch
rather than storage by role, and peers are found through `.peer` files rather than discovery. Not built or
not verified: background running.

## Across machines and on a real iPhone

`--network lan` (`Network::Lan`) opens the node with the framework's network endpoint instead of loopback: it
listens on every interface, keeps a connection to an n0 Iroh relay, and hole-punches. Peers are found without a
shared folder in two ways:

- **Pasted address (always works).** `whoami` prints one line, `myko1:` followed by unpadded base64url of the node
  descriptor JSON (history id, endpoint id, relay URL and direct addresses). `follow-address <line>` on another node
  follows it. Whitespace and line breaks inside the pasted line are ignored.
- **LAN discovery.** In Lan mode each node advertises itself over Bonjour/mDNS (`_myko-node._udp`) under its device
  name. `nearby` lists what it sees, numbered; `follow-nearby <n>` follows one. Advertisements are unverified
  until followed.

The `.peer` files are still written and still work in Loopback mode (the default), so `mesh.sh` and the tests are
unchanged.

### Two desktop nodes on two machines

On each machine, from the repo root (each uses its own local mesh dir; nothing is shared):

```bash
cargo run -p myko-photos --bin photos -- run --device laptop   --mesh-dir apps/photos/.mesh-lan --network lan   # machine A
cargo run -p myko-photos --bin photos -- run --device home-box --mesh-dir apps/photos/.mesh-lan --network lan   # machine B
```

Use `--headless` to type the commands below; in the terminal UI they are not bound to keys yet.

1. On each node run `whoami` and copy the `myko1:...` line.
2. On A run `follow-address <B's line>`; on B run `follow-address <A's line>`. Or run `nearby` and
   `follow-nearby 1` if both machines are on one LAN.
3. Make an album and add a photo on either side (`album new Trip`, `add <path>`); the other side sees it
   (`wait photos 1`, `ls`). `thumbs` on the follower makes thumbnails that flow back to the owner.

### The app on an iPhone

On the Mac (Xcode, `xcodegen`, Rust targets `aarch64-apple-ios` and `aarch64-apple-ios-sim`):

1. Put your team in `apps/photos/ios/Local.xcconfig` (git-ignored; `build-rust.sh` creates an empty one):
   `DEVELOPMENT_TEAM = <your team id>`. `project.yml` reads it, so `xcodegen` keeps it.
2. Make an Apple Development certificate: Xcode > Settings > Accounts > your Apple ID > Manage Certificates > +.
3. Connect the iPhone, unlock it, tap Trust, and turn on Settings > Privacy & Security > Developer Mode.
4. In Terminal on the Mac itself (not over SSH: codesign cannot reach the keychain there), run
   `apps/photos/ios/run-device.sh`. It stops with a specific message if the team, certificate, unlocked keychain,
   trusted device, or Developer Mode is missing. The first launch may need Settings > General > VPN & Device
   Management > trust your developer certificate.
5. Start a desktop node with `--network lan --headless` and run `whoami`. On the phone open Peers, paste the line
   into "Follow by address", and tap "Follow address". Copy the phone's own line under "This phone's address" and
   run `follow-address <it>` on the desktop. Or follow each other from the "Nearby" list and `nearby`. Allow Local
   Network access when iOS asks.

On hardware the app defaults to Lan and stores its node under Application Support. In the simulator it defaults to
Loopback. `PHOTOS_NETWORK=lan|loopback` overrides either. Photos come from "Add sample" (three PNGs bundled with the
app) or "Pick photo" (the photo library), so no host folder is needed.

`test-sim.sh` also runs a Mac-native `--network lan` node in its own directory. The UI test
`testPhoneFollowsLanNodeByPastedAddress` types that node's address into the paste field, sees its album and
thumbnail arrive, and adds a photo. The script then follows the phone back by the address the app shows, and must
receive that photo.

Not built or not verified yet:

- The terminal UI has no keys for `whoami` / `follow-address` / `nearby`; use headless mode.
- Pairing (`libs/myko/node/src/pairing.rs`) is not used. Following by address trusts whatever the line names, and
  every node still allows all access.
- Relay connections have not been run on hardware. The app has been installed and run on a real iPhone and a real
  iPad (which uses the phone layout): each found other nodes by local-network discovery and exchanged albums, a
  full-size photo and thumbnails with a desktop node.
- A peer followed by address shows its short endpoint id, not a device name.
