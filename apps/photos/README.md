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

A node acts for a person, a family or anyone else who can own things: a *principal*. Nodes of one principal
are the same actor. Each lists everything that principal owns with nothing shared, and the only choice on a node
is what it keeps. A node of another principal reaches only what was shared with that principal.

- **Me** (`me new <name>`) starts a principal on a node that acts for nobody. That node then acts for it, and
  what it made before is given to it.
- **Join and vouch** make another node yours. On the new node, link a node that already acts for you and run
  `me join`; on that node run `vouch <the new node>`. The new node takes the slip, and from then on each of
  your nodes lists the others, every album you own, and what was shared with you. A node takes a slip only
  after it asked, and never a second one. Nothing is signed yet: see below.
- **Link** remembers a place that may hold albums. It copies nothing by itself. A linked node says whom it acts
  for; only a node of the same principal is told its name and where it is.
- **Share** lets another principal watch (or change) an album. It names the principal a linked node acts for,
  never the node, so every node of that principal sees the offer, and none of them has to hold the album to
  see it. The grant is saved inside the album and travels with every copy: whoever holds the album serves it
  to the nodes of everyone the grants name. Sharing with one of your own nodes is refused.
- **Watch** keeps a copy of an album, and everything in it, from every linked place.

Between two of your own nodes nothing is shared: an album made on either is listed on both, and a node that
watches it keeps it and sees the other's changes. Between two principals, share once and watch once: after the
owner shares to change and the other side watches, changes on either side reach the other. A principal shared
with to watch keeps a copy and serves it to nobody, so what it changes stays on it. `unshare` stops this node
serving that principal at once; each other holder stops when it hears.

A first session with two of your own nodes: in the laptop pane press `m`, type your name, Enter. Press `n`,
type a title, Enter, and press `a` a few times. In the phone pane press `l` and pick `laptop`, then `j`. Back
on the laptop press `l` and pick `phone`, `tab` to the linked peers, select phone and press `y`. The album
appears on the phone, not watched; select it and press `w` and the photos arrive, thumbnails included.

With a friend: in the home-box pane press `m` and type another name. On the laptop link home-box (`l`), select
the album, `tab` to the linked peers, select home-box and press `s`. In the home-box pane press `l` and pick
`laptop`: the album appears, dimmed, as "from <your name> (w)". Select it and press `w`.

Thumbnails are work: each node that watches an album offers to make its thumbnails at a cost for its device
(gpu-box 1, home-box 2, laptop 4, phone 16; the tv offers nothing), and the cheapest node it knows of claims
each photo. A node offers on every album it creates or watches, and starts its thumbnailer when it opens.

| key   | does                                                               |
| ----- | ------------------------------------------------------------------ |
| `m`   | say who this node is for: start a principal                        |
| `j`   | ask to join: a linked node that acts for you vouches with `y`      |
| `y`   | vouch for the selected linked peer: it is another node of yours    |
| `n`   | new album                                                          |
| `a`   | add the next photo from `photos/` to the selected album            |
| `c`   | edit the selected photo's caption                                  |
| `v`   | mark or unmark the selected photo as a favourite                   |
| `w`   | watch the selected album, or stop watching a watched one           |
| `s`   | share the selected album with the selected peer's principal        |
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
me new <name>                      me join [<peer>]
vouch <peer>                       unvouch <peer>
who
album new <title>                  album use <album-id>
add <path>                         add next
caption <photo-id> <text>          favorite <photo-id> on|off
link <device|address|n>            unlink <peer>
watch <album-id>                   unwatch <album-id>
share <album-id> <peer|principal> watch|change
unshare <album-id> <peer|principal>
offered                            ls
whoami                             nearby
peers                              wait albums|photos|complete|thumbs|offered|nodes <n>
quit
```

`<peer>` is a device name with a `.peer` file, a pasted `myko1:` address, a number from `nearby`, or the short
endpoint id `peers` prints. `share` and `unshare` name the principal that peer acts for, and also take that
principal's name. `who` prints the principal this node acts for and its nodes. `ls` prints every album this
node lists with its id, kept here or not; `offered` prints the albums other principals shared with this node's
principal, with their ids. `unvouch` removes a node from your principal: it is told, and served nothing more.
`wait complete <n>` waits until `n` photos have their whole
original on this node. Adding a file that is already a photo on this node, to another album, places that
one photo in both.

## What is real and what is a stand-in

| design (docs site)                         | as built here                                                                          |
| ------------------------------------------ | -------------------------------------------------------------------------------------- |
| a node receives what it watches            | real: `link`, `watch` and `share` (a grant saved in the album); serving is default-deny |
| principals own things, nodes act for them  | real: `me new`, `me join` and `vouch`; a slip is unsigned and taken on trust            |
| nodes of one principal never share         | real: each lists what the principal owns and its nodes; a node keeps what it watches    |
| any copy-holder may do the work, by claims | real: thumbnail work with offers, a ranked line and claims; not durable across restart |
| roles (screen, cached, archive)            | blobs only: a screen fetches what it shows; the others fetch every blob they watch     |
| screen role (tv)                           | stand-in: the tv starts empty, shows what it watches, refuses saves, deletes its copy  |
| finding what was shared with you           | real: a grant names a principal, and its notice reaches every node of that principal   |
| content-addressed originals                | real: blobs named by an entity field, fetched verified from a node that may serve them |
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
album with the principal a linked peer acts for. It lists only peers of another principal, and shows only on
albums nobody shared with the phone's principal, because those already flow both ways. Until the phone acts
for someone, the first screen asks who it is for: "I'm new here" starts a principal, and "This is my phone:
join <peer>" asks a linked device that is already yours to vouch for it. Under Peers, "Mine" vouches for a
linked device from the phone. The phone makes thumbnails by work, as the desktop does, at the highest cost.

On the phone, real: the durable node (identity and journal in files under the mesh dir, no Keychain), Iroh
over loopback to Mac-native nodes, link / unlink, watching an offered album, sharing an album, captions, original
progress, thumbnails made on the phone or elsewhere, and the photo picker. `test-sim.sh` checks that the phone
joins the laptop's principal, lists the laptop's album with nothing shared, watches it and receives its photo
and thumbnail, captions that photo and the laptop receives the caption, makes a thumbnail for its own photo,
and that the laptop lists and receives that album, still with nothing shared; a second test method picks a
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
2. Two machines of one person: on A `me new <name>`; on B `me join <A's line>`; on A `vouch <B's line>`. On A
   `album new Trip` and `add <path>`: B lists Trip (`ls`), and `watch <album-id>` on B keeps it.
3. Two people: on each `me new <name>`. On A: `album new Trip`, `add <path>`, then
   `share <album-id> <B's line> change`, which links B too. On B: `link <A's line>`, then `offered` lists Trip
   with its id; `watch <album-id>`. The photo and the thumbnail A made arrive (`wait complete 1`, `ls`).
4. B's changes now reach A, and A's reach B: A watches its own album, and B serves it to A by the grants that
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
5. Start a desktop node with `--network lan --headless`, run `me new <your name>` if it acts for nobody yet,
   and run `whoami`. On the phone open Peers, paste the line into "Link by address", and tap "Link address".
   Back on the first screen tap "This is my phone: join ...". Copy the phone's own line under "This phone's
   address" and run `vouch <it>` on the desktop. The phone's banner then shows your name, and every album the
   desktop made is listed on the phone: tap Watch on one to keep it. Albums the phone makes are listed on the
   desktop (`ls`); `watch <album-id>` keeps one there. Allow Local Network access when iOS asks.
6. A friend's phone or desktop does `me new <their name>` instead of joining. Link each other, then
   `share <album-id> <their line> change` on the desktop, or "Share with" on the phone; the album shows on
   every device of theirs under "Shared with you".

A node directory made before principals existed opens as a node that acts for nobody. Its albums and photos
have no owner, and no other node is served them, until the node starts a principal or joins one: the first
principal it acts for is given everything that node made. Shares written before name a node's key, which no
principal matches, so they no longer serve anyone and are given again.

On hardware the app defaults to Lan and stores its node under Application Support. In the simulator it defaults to
Loopback. `PHOTOS_NETWORK=lan|loopback` overrides either. Photos come from "Add sample" (three PNGs bundled with the
app) or "Pick photo" (the photo library), so no host folder is needed.

`test-sim.sh` also runs a Mac-native `--network lan` node in its own directory. The UI test
`testPhoneLinksLanNodeByPastedAddress` starts a person on the phone and types that node's address into the paste
field; the script, whose node acts for another person, shares its album with the phone's person by the address
the app shows; the test sees who offered it, watches it, sees its photo and thumbnail arrive, makes an album
of its own with a photo and shares that, and the script watches it and must receive the photo.

Not built or not verified yet:

- Pairing (`libs/myko/node/src/pairing.rs`) is not used. Linking by address trusts whatever the line names, and
  no node checks who wrote an entry it is sent. So nothing checks who wrote a grant or a slip, and only a
  principal's own honest nodes keep it to `watch`. A holder that has not heard of an `unshare` or an `unvouch`
  keeps serving.
- A slip is not signed. A node that knows a principal's id and can reach one of its nodes can say it acts for
  that principal and is believed, unless that node holds a record that its slip was removed.
- A node that made a principal cannot move to another one, and nothing merges two principals: a device that
  ran `me new` by mistake starts again from an empty directory.
- Relay connections have not been run on hardware with this command set.
- A linked node of another principal shows as "<name>'s node", and one that acts for nobody by its short id.
- To share with a principal, the owner links one of its nodes by address, device name or nearby number: the
  offer lets the receiver find albums, but not the owner find the receiver.
