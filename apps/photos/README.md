# photos

A shared photo library used to exercise Myko federation by hand. Each device (phone, laptop, home-box,
gpu-box) is a real `myko_node::NodeRuntime` with its own Redb journal and Iroh identity, talking Iroh over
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

The session shows five nodes: laptop, phone and home-box across the top, gpu-box and tv below. Move between
them with `Ctrl-b` then an arrow key; `Ctrl-b z` zooms one node to full size and back. The screen drops the
preview and narrows its side panels when a pane is small. Without tmux, `mesh.sh` prints the five
`photos run ...` commands to paste into separate terminals. `PHOTOS_MESH_DIR` and `PHOTOS_TMUX_SESSION` point
the script at a second, separate mesh. Each node keeps its data in `.mesh/<device>/` and writes
`.mesh/<device>.peer` so the others can link it by name. Quit a node with `q` and start it again: its albums,
photos, links and watches are still there.

A node receives only what it watches, from places it links to, that those places shared with it:

- **Link** remembers a place that may hold albums. It copies nothing by itself.
- **Share** lets one peer watch (or change) one of this node's albums. The grant is saved inside the album and
  names the sharer too, so it travels with every copy: whoever holds the album serves it to everyone the
  grants name. Sharing also links the peer if it is not linked yet, and puts the album on a small list, the
  *shelf*, that only that peer can read. A node that links the owner reads its shelf, so a shared album shows
  up as offered without its id travelling by hand.
- **Watch** keeps a copy of an album, and everything in it, from every linked place.

Share once, watch once: after the owner shares to change and the other side watches, changes on either side
reach the other. Nothing is shared back. A peer shared with to watch keeps a copy and serves it to nobody, so
what it changes stays on it. `unshare` stops this node serving that peer at once; each other holder stops when
it hears, and the peer itself then keeps its copy and serves it to nobody.

A first session: in the laptop pane press `n`, type a title, Enter, and press `a` a few times. Press `l`
and pick `home-box` to link it; with the album still selected, `tab` to the linked peers, select home-box and
press `s` to share. In the home-box pane press `l` and pick `laptop`: the album appears, dimmed, as
"from laptop (w)". Select it and press `w`: the photos arrive, thumbnails included.

Thumbnails are work: each node that watches an album offers to make its thumbnails at a cost for its device
(gpu-box 1, home-box 2, laptop 4, phone 16; the tv offers nothing), and the cheapest node it knows of claims
each photo. A node offers on every album it creates or watches, and starts its thumbnailer when it opens.

| key   | does                                                               |
| ----- | ------------------------------------------------------------------ |
| `n`   | new album                                                          |
| `a`   | add the next photo from `photos/` to the selected album            |
| `c`   | edit the selected photo's caption                                  |
| `v`   | mark or unmark the selected photo as a favourite                   |
| `w`   | watch the selected offered album, or stop watching a watched one   |
| `s`   | share the selected album with the selected linked peer (change)    |
| `l`   | link a peer (pick from the `.peer` files present)                  |
| `p`   | link a peer by pasting its `myko1:` address                        |
| `i`   | show this node's address (also saved to `<mesh>/<device>.address`) |
| `u`   | unlink the selected peer                                           |
| `tab` | move focus: albums, photos, linked peers; arrows select            |
| `q`   | quit                                                               |

## Headless

`photos run --device <name> --mesh-dir <dir> --headless` reads one command per line and prints one
`ok ...` or `err ...` line per command (peer-refresh notes go to stderr). The TUI keys run the same commands.

```
album new <title>                  album use <album-id>
add <path>                         add next
caption <photo-id> <text>          favorite <photo-id> on|off
link <device|address|n>            unlink <peer>
watch <album-id>                   unwatch <album-id>
share <album-id> <peer> watch|change
unshare <album-id> <peer>
offered                            ls
whoami                             nearby
peers                              wait albums|photos|complete|thumbs|offered <n>
quit
```

`<peer>` is a device name with a `.peer` file, a pasted `myko1:` address, a number from `nearby`, or the short
endpoint id `peers` prints. `ls` prints every album this node holds with its id; `offered` prints the albums
linked peers shared with this node, with their ids. `wait complete <n>` waits until `n` photos have all their
original chunks on this node. Adding a file that is already a photo on this node, to another album, places that
one photo in both.

## What is real and what is a stand-in

| design (docs site)                         | as built here                                                                          |
| ------------------------------------------ | -------------------------------------------------------------------------------------- |
| a node receives what it watches            | real: `link`, `watch` and `share` (a grant saved in the album); serving is default-deny |
| any copy-holder may do the work, by claims | real: thumbnail work with offers, a ranked line and claims; not durable across restart |
| roles (screen, cached, archive)            | labels only; every node keeps everything it copies                                     |
| screen role (tv)                           | stand-in: the tv starts empty, shows what it watches, refuses saves, deletes its copy  |
| finding what was shared with you           | app-level: the owner's per-peer shelf entity, granted to that peer to watch           |
| content-addressed originals                | real: 64 KiB chunks, reassembled from views before a thumbnail is made                 |
| durable nodes, restart                     | real: identity, journal, links and watches survive restart                             |

A loopback node binds a new port each start, so a linked peer's address goes stale when that peer restarts.
Each node re-reads the `.peer` files every couple of seconds and links again a peer whose address changed.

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
anything other than JPEG or PNG (HEIC, for example) re-encoded as JPEG in Swift first; "Share with" shares the
album with a linked peer, and shows only on albums no peer shared with the phone, because those already flow
both ways. The phone makes thumbnails by work, as the desktop does, at the highest cost.

On the phone, real: the durable node (identity and journal in files under the mesh dir, no Keychain), Iroh
over loopback to Mac-native nodes, link / unlink, watching an offered album, sharing an album, captions, chunk
counts, thumbnails made on the phone or elsewhere, and the photo picker. `test-sim.sh` checks that the phone
watches the laptop's shared album and receives its photo and thumbnail, captions that photo and the laptop
receives the caption with nothing shared back, makes a thumbnail for its own photo, and
shares that album so the laptop receives it; a second test method picks a
simulator sample photo through the picker. HEIC is tested separately: a unit test (`MykoPhotosTests`, hosted
by the app) draws a 48x32 image, encodes it as HEIC, checks its `ftyp` brand is `heic`, and checks that
`PickedImage.decodable` returns JPEG bytes that decode to 48x32. A third UI test method writes such a HEIC file,
launches the app with `PHOTOS_PICK_FILE` naming it (which shows a "Pick file" button), sends it through
`addPicked` into an album, and checks the photo appears and gets a thumbnail made by the Rust side. The system
picker itself is still not fed a HEIC. Stand-ins, as on the desktop: in the simulator peers are found through
`.peer` files rather than discovery. Not built or not verified: background running.

## Across machines and on a real iPhone

`--network lan` (`Network::Lan`) opens the node with the framework's network endpoint instead of loopback: it
listens on every interface, keeps a connection to an n0 Iroh relay, and hole-punches. Peers are found without a
shared folder in two ways:

- **Pasted address (always works).** `whoami` prints one line, `myko1:` followed by unpadded base64url of the node
  descriptor JSON (history id, endpoint id, relay URL and direct addresses). `link <line>` on another node
  links it. Whitespace and line breaks inside the pasted line are ignored.
- **LAN discovery.** In Lan mode each node advertises itself over Bonjour/mDNS (`_myko-node._udp`) under its device
  name. `nearby` lists what it sees, numbered; `link <n>` links one. Advertisements are unverified
  until linked.

The `.peer` files are still written and still work in Loopback mode (the default), so `mesh.sh` and the tests are
unchanged.

### Two desktop nodes on two machines

On each machine, from the repo root (each uses its own local mesh dir; nothing is shared):

```bash
cargo run -p myko-photos --bin photos -- run --device laptop   --mesh-dir apps/photos/.mesh-lan --network lan   # machine A
cargo run -p myko-photos --bin photos -- run --device home-box --mesh-dir apps/photos/.mesh-lan --network lan   # machine B
```

Use `--headless` to type the commands below, or the keys `i`, `p` and `s` in the terminal UI.

1. On each node run `whoami` and copy the `myko1:...` line (or use `nearby` and its numbers below).
2. On A: `album new Trip`, `add <path>`, then `share <album-id> <B's line> change`, which links B too.
3. On B: `link <A's line>`, then `offered` lists Trip with its id; `watch <album-id>`. The photo and the
   thumbnail A made arrive (`wait complete 1`, `ls`).
4. B's changes now reach A, and A's reach B: A watches its own album, and B serves it to A by the grant that
   came with the album.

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
   into "Link by address", and tap "Link address". Copy the phone's own line under "This phone's address" and run
   `share <album-id> <it> change` on the desktop; the album shows on the phone under "Shared with this phone":
   tap Watch. From then on changes on either device reach the other. To send an album the phone made to the
   desktop, open it on the phone, tap the desktop under "Share with", then run `offered` and `watch <album-id>`
   on the desktop. Allow Local Network access when iOS asks.

On hardware the app defaults to Lan and stores its node under Application Support. In the simulator it defaults to
Loopback. `PHOTOS_NETWORK=lan|loopback` overrides either. Photos come from "Add sample" (three PNGs bundled with the
app) or "Pick photo" (the photo library), so no host folder is needed.

`test-sim.sh` also runs a Mac-native `--network lan` node in its own directory. The UI test
`testPhoneLinksLanNodeByPastedAddress` types that node's address into the paste field; the script shares its
album with the phone by the address the app shows; the test watches it, sees its photo and thumbnail arrive,
makes an album of its own with a photo and shares that, and the script watches it and must receive the photo.

Not built or not verified yet:

- Pairing (`libs/myko/node/src/pairing.rs`) is not used. Linking by address trusts whatever the line names, and
  no node checks who wrote an entry it is sent. So nothing checks who wrote a grant, and only a peer's own
  honest node keeps it to `watch`. A holder that has not heard of an `unshare` keeps serving.
- Relay connections have not been run on hardware with this command set.
- A peer linked by address shows its LAN name if discovery sees it, otherwise its short endpoint id.
- To share with a peer, the owner needs that peer's address, device name or nearby number: the shelf lets the
  receiver find albums, but not the owner find the receiver.
