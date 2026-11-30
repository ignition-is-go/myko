import PhotosUI
import SwiftUI
import UniformTypeIdentifiers

struct NodeBanner: View {
    @EnvironmentObject private var store: PhotoStore

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("This is the \(Platform.nodeKind) node")
                .font(.headline)
                .accessibilityIdentifier("node-banner")
            if let me = store.snapshot?.me {
                let nodes = store.snapshot?.nodes ?? []
                let count = nodes.filter { $0.membership == .joined && $0.standing == .acting }.count
                let waiting = nodes.filter { $0.membership == .waitingToAccept && $0.standing == .acting }.count
                Text("\(me.name) · \(count) \(count == 1 ? "device" : "devices")"
                     + (waiting > 0 ? " · \(waiting) waiting to accept" : ""))
                    .font(.subheadline)
                    .accessibilityIdentifier("me-name")
            }
            Text("mesh dir: \(store.paths.meshDir.path)")
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(2)
            if !store.status.isEmpty {
                Text(store.status)
                    .font(.caption)
                    .accessibilityIdentifier("status")
                    .lineLimit(3)
            }
        }
    }
}

/// Shown until the device is someone's: say whose, by picking one of their devices, or start fresh.
struct WhoSection: View {
    @EnvironmentObject private var store: PhotoStore
    @Binding var naming: Bool

    private var device: String { Platform.deviceWord }

    var body: some View {
        Section("Whose \(device) is this?") {
            ForEach(store.snapshot?.vouchedForMe ?? [], id: \.peer) { word in
                VStack(alignment: .leading, spacing: 6) {
                    Text("\(word.name) says this \(device) belongs to \(word.principal ?? "its owner"). Is that right?")
                        .accessibilityIdentifier("vouched-\(word.name)")
                    HStack {
                        Button("Yes, it's mine") { store.accept(word) }
                            .accessibilityIdentifier("vouched-yes-\(word.name)")
                        Spacer()
                        Button("No") { store.decline(word) }
                            .accessibilityIdentifier("vouched-no-\(word.name)")
                    }
                    .buttonStyle(.borderless)
                }
            }
            switch store.snapshot?.joining {
            case .considering(let node)?:
                PickedPrompt(node: node)
            case .waiting(let on)?:
                Text(on.waitingText)
                    .font(.callout)
                    .accessibilityIdentifier("join-state")
            case .notAsked?, .joined?, nil:
                ForEach(store.snapshot?.joinOffers ?? [], id: \.peer) { offer in
                    Button { store.pick(offer) } label: {
                        Text(offer.title)
                    }
                    .accessibilityIdentifier("me-join-\(offer.name)")
                }
                if store.snapshot?.joinOffers.isEmpty ?? true {
                    Text("No device of yours is in reach. Open Myko Photos on one on this network, or link it under Peers.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("join-none")
                }
            }
            VStack(alignment: .leading, spacing: 2) {
                Button("I'm new here") { naming = true }
                    .accessibilityIdentifier("me-new")
                Text("Start fresh on this device. You can add your other devices afterwards.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("me-explainer")
            }
        }
    }
}

/// The confirmation after picking a device: it names the device's person before anything is asked.
struct PickedPrompt: View {
    @EnvironmentObject private var store: PhotoStore
    let node: PickedNode

    var body: some View {
        let device = Platform.deviceWord
        VStack(alignment: .leading, spacing: 6) {
            switch (node.principal, node.reach) {
            case (let person?, _):
                Text("\(node.name) belongs to \(person). Is this \(device) \(person)'s too?")
                    .accessibilityIdentifier("picked-question")
                HStack {
                    Button("Yes, it's mine") { store.confirmPicked() }
                        .accessibilityIdentifier("picked-yes")
                    Spacer()
                    Button("No") { store.unpick() }
                        .accessibilityIdentifier("picked-no")
                }
            case (nil, .connected):
                Text("\(node.name) isn't set up for anyone yet. Set it up first, or choose 'I'm new here' on this \(device).")
                    .accessibilityIdentifier("picked-question")
                Button("Back") { store.unpick() }
                    .accessibilityIdentifier("picked-no")
            case (nil, .away):
                Text("Looking for \(node.name)…")
                    .accessibilityIdentifier("picked-question")
                Button("Back") { store.unpick() }
                    .accessibilityIdentifier("picked-no")
            }
        }
        .buttonStyle(.borderless)
    }
}

extension JoinWaitingOn {
    /// What the device waits for after the person said yes, in plain words.
    var waitingText: String {
        let device = Platform.deviceWord
        switch self {
        case .anyLinkedNode:
            return "Waiting for one of your devices to confirm. On it, open Peers and choose This is mine too next to this \(device)."
        case .node(let name, .connected, _):
            return "Waiting for \(name) to confirm. On \(name), open Peers and choose This is mine too next to this \(device)."
        case .node(let name, .away, _):
            return "Waiting for \(name) to confirm. \(name) is not connected right now; it can confirm once it is back."
        }
    }
}

extension JoinOfferView {
    /// "The same person as mason (Mac mini)".
    var title: String {
        let what = model ?? hostname
        return "The same person as \(name)" + (what.map { " (\($0))" } ?? "")
    }
}

struct AlbumsView: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var naming = false
    @State private var title = ""
    @State private var namingMe = false
    @State private var myName = ""

    var body: some View {
        NavigationStack(path: $store.path) {
            List {
                Section { NodeBanner() }
                switch store.state {
                case .opening:
                    Text("Opening the \(Platform.nodeKind) node…")
                case .failed(let reason):
                    Text("The \(Platform.nodeKind) node failed to open: \(reason)").foregroundStyle(.red)
                case .open:
                    if let snapshot = store.snapshot, snapshot.me == nil {
                        WhoSection(naming: $namingMe)
                    }
                    Section("Albums") {
                        if store.snapshot?.albums.isEmpty ?? true {
                            Text("No albums yet. Make one, or link a peer that shares one.")
                                .foregroundStyle(.secondary)
                        }
                        ForEach(store.snapshot?.albums ?? [], id: \.id) { album in
                            HStack {
                                NavigationLink(value: Route.album(album.id)) {
                                    VStack(alignment: .leading) {
                                        Text(album.title)
                                        Text(album.detail).font(.caption).foregroundStyle(.secondary)
                                    }
                                }
                                .accessibilityIdentifier("album-\(album.title)")
                                // NOTE(ts): an album this phone's principal owns is listed before the phone
                                // keeps any of it; watching is how the phone chooses to keep it. The button
                                // sits beside the link because an identifier on the link would replace its own.
                                if album.watch == .notWatching {
                                    Button("Watch") { store.watch(album.id) }
                                        .buttonStyle(.borderless)
                                        .accessibilityIdentifier("watch-\(album.title)")
                                }
                            }
                        }
                    }
                    if !store.offeredNotHeld.isEmpty {
                        Section("Shared with you") {
                            ForEach(store.offeredNotHeld, id: \.albumId) { offer in
                                HStack {
                                    VStack(alignment: .leading) {
                                        Text(offer.title)
                                        Text("from \(offer.from)").font(.caption).foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    Button("Watch") { store.watch(offer.albumId) }
                                        .buttonStyle(.borderless)
                                        .accessibilityIdentifier("watch-\(offer.title)")
                                }
                            }
                        }
                    }
                }
            }
            .navigationTitle("Myko Photos")
            .navigationDestination(for: Route.self) { route in
                switch route {
                case .album(let id): AlbumScreen(albumID: id)
                case .peers: PeersScreen()
                }
            }
            .toolbar {
                ToolbarItem(placement: .navigation) {
                    NavigationLink("Peers", value: Route.peers).accessibilityIdentifier("peers")
                }
                ToolbarItem(placement: .primaryAction) {
                    Button("New album") { naming = true }.accessibilityIdentifier("new-album")
                }
            }
            .alert("New album", isPresented: $naming) {
                TextField("Title", text: $title).accessibilityIdentifier("album-title")
                Button("Create") {
                    let name = title.trimmingCharacters(in: .whitespaces)
                    title = ""
                    if !name.isEmpty { store.run(["album new \(name)"]) }
                }
                .accessibilityIdentifier("create-album")
                Button("Cancel", role: .cancel) { title = "" }
            }
            .alert("Your name", isPresented: $namingMe) {
                TextField("Name", text: $myName).accessibilityIdentifier("me-name-field")
                Button("Start") {
                    let name = myName.trimmingCharacters(in: .whitespaces)
                    myName = ""
                    if !name.isEmpty { store.startPrincipal(name) }
                }
                .accessibilityIdentifier("me-start")
                Button("Cancel", role: .cancel) { myName = "" }
            }
        }
    }
}

struct Thumb: View {
    let photo: PhotoView

    var body: some View {
        ZStack {
            Rectangle().fill(Color.gray.opacity(0.2))
            if let bytes = photo.thumbnail, let image = PlatformImage(data: Data(bytes)) {
                Image(platformImage: image).resizable().scaledToFill()
            } else {
                Text("no thumbnail").font(.caption2).foregroundStyle(.secondary)
            }
        }
        .aspectRatio(1, contentMode: .fit)
        .clipped()
    }
}

struct AlbumScreen: View {
    @EnvironmentObject private var store: PhotoStore
    let albumID: String
    @State private var picked: PhotosPickerItem?
    @State private var choosingFiles = false
    @State private var dropTargeted = false

    var body: some View {
        let album = store.album(albumID)
        ScrollView {
            NodeBanner().padding(.horizontal)
            HStack {
                Button("Add sample") {
                    store.run(["album use \(albumID)", "add next"])
                }
                .accessibilityIdentifier("add-sample")
                PhotosPicker("Pick photo", selection: $picked, matching: .images)
                    .accessibilityIdentifier("pick-photo")
                Button("Add files…") { choosingFiles = true }
                    .accessibilityIdentifier("add-files")
                // NOTE(ts): a test hook; the UI test names an image file to push through the picker's path.
                if let path = ProcessInfo.processInfo.environment["PHOTOS_PICK_FILE"] {
                    Button("Pick file") {
                        guard let data = FileManager.default.contents(atPath: path) else {
                            store.status = "error: cannot read \(path)"
                            return
                        }
                        store.addPicked(data, album: albumID)
                    }
                    .accessibilityIdentifier("pick-file")
                }
            }
            .buttonStyle(.bordered)
            .font(.footnote)
            .padding(.horizontal)
            // NOTE(ts): a share names the principal a linked peer acts for, so only peers of another principal
            // are offered: this principal's own devices already list the album.
            if !store.otherPrincipals.isEmpty, album != nil, !store.isSharedWithPhone(albumID) {
                HStack {
                    Text("Share with").font(.footnote).foregroundStyle(.secondary)
                    ForEach(store.otherPrincipals, id: \.shortId) { peer in
                        Button(peer.name) { store.share(albumID, with: peer, .change) }
                            .accessibilityIdentifier("share-\(peer.name)")
                    }
                }
                .buttonStyle(.bordered)
                .font(.footnote)
                .padding(.horizontal)
            }
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 100), spacing: 8)], spacing: 8) {
                ForEach(album?.photos ?? [], id: \.id) { photo in
                    NavigationLink {
                        PhotoScreen(photoID: photo.id)
                    } label: {
                        VStack(spacing: 2) {
                            Thumb(photo: photo)
                            Text(photo.caption).font(.caption).lineLimit(1)
                            Text("chunks \(photo.chunksHeld)/\(photo.chunksTotal)")
                                .font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                    .accessibilityIdentifier("photo-\(photo.caption)")
                }
            }
            .padding()
        }
        .overlay {
            if dropTargeted {
                RoundedRectangle(cornerRadius: 8).stroke(Color.accentColor, lineWidth: 3).padding(4)
            }
        }
        // NOTE(ts): dropping image files is how photos reach a desktop; the iPad takes them from Files too.
        .dropDestination(for: URL.self) { urls, _ in
            store.addFiles(urls, album: albumID)
            return !urls.isEmpty
        } isTargeted: { dropTargeted = $0 }
        .fileImporter(isPresented: $choosingFiles, allowedContentTypes: [.image], allowsMultipleSelection: true) {
            switch $0 {
            case .success(let urls): store.addFiles(urls, album: albumID)
            case .failure(let error): store.status = "error: \(error.localizedDescription)"
            }
        }
        .navigationTitle(album?.title ?? "Album")
        .onAppear { store.run(["album use \(albumID)"]) }
        .onChange(of: picked) { _, item in
            guard let item else { return }
            picked = nil
            Task {
                do {
                    guard let data = try await item.loadTransferable(type: Data.self) else {
                        store.status = "error: the picker returned no image data"
                        return
                    }
                    store.addPicked(data, album: albumID)
                } catch {
                    store.status = "error: \(error)"
                }
            }
        }
    }
}

struct PhotoScreen: View {
    @EnvironmentObject private var store: PhotoStore
    let photoID: String
    @State private var caption = ""

    var body: some View {
        let photo = store.photo(photoID)
        Form {
            if let photo {
                Thumb(photo: photo).frame(maxWidth: 240)
                LabeledContent("Size", value: "\(photo.width)×\(photo.height)")
                LabeledContent("Chunks on this \(Platform.nodeKind)", value: "\(photo.chunksHeld) of \(photo.chunksTotal)")
                Section("Caption") {
                    TextField("Caption", text: $caption).accessibilityIdentifier("caption-field")
                    Button("Save caption") { store.run(["caption \(photoID) \(caption)"]) }
                        .accessibilityIdentifier("save-caption")
                }
            } else {
                Text("This photo is not on this \(Platform.nodeKind).")
            }
        }
        .navigationTitle(photo?.caption ?? "Photo")
        .onAppear { caption = photo?.caption ?? "" }
    }
}

struct PeersScreen: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var pasted = ""

    /// Linked peers that no `.peer` file names: the ones linked by address or from the nearby list.
    private var linkedElsewhere: [PeerView] {
        (store.snapshot?.peers ?? []).filter { $0.device == nil }
    }

    var body: some View {
        List {
            Section {
                NodeBanner()
                Text("Linking a peer copies nothing. A device of yours lists what you own once you say it is yours and it accepts; anyone else's shows what was shared with you. Watch an album to keep a copy.")
                    .font(.footnote)
                    .accessibilityIdentifier("link-explainer")
            }
            Section("This \(Platform.nodeKind)'s address (\(store.paths.network == .lan ? "lan" : "loopback"))") {
                Text(store.address.isEmpty ? "…" : store.address)
                    .font(.caption2.monospaced())
                    .textSelection(.enabled)
                    .lineLimit(4)
                    .accessibilityIdentifier("own-address")
                HStack {
                    Button("Copy") { Platform.clipboard = store.address }
                        .accessibilityIdentifier("copy-address")
                        .disabled(store.address.isEmpty)
                    Spacer()
                    Button("Refresh") { store.refreshAddress() }
                }
                .buttonStyle(.borderless)
            }
            Section("Link by address") {
                TextField("myko1:… from `whoami` on the other node", text: $pasted, axis: .vertical)
                    .font(.caption2.monospaced())
                    .addressEntry()
                    .lineLimit(1...4)
                    .accessibilityIdentifier("address-field")
                HStack {
                    Button("Paste") { pasted = Platform.clipboard ?? "" }
                    Spacer()
                    Button("Link address") {
                        let text = pasted.trimmingCharacters(in: .whitespacesAndNewlines)
                        pasted = ""
                        if !text.isEmpty { store.link(text) }
                    }
                    .accessibilityIdentifier("link-address")
                }
                .buttonStyle(.borderless)
                // NOTE(ts): the banner's status scrolls away above the paste field, so the reply shows here too.
                if !store.status.isEmpty {
                    Text(store.status).font(.caption).accessibilityIdentifier("peer-status")
                }
            }
            if let me = store.snapshot?.me, !(store.snapshot?.asking.isEmpty ?? true) {
                Section("Asking") {
                    ForEach(store.snapshot?.asking ?? [], id: \.peer) { asker in
                        HStack {
                            Text("\(asker.name) wants to be one of \(me.name)'s devices")
                                .accessibilityIdentifier("asking-\(asker.name)")
                            Spacer()
                            Button("This is mine too") { store.vouch(asker: asker) }
                                .buttonStyle(.borderless)
                                .accessibilityIdentifier("vouch-asker-\(asker.name)")
                        }
                    }
                }
            }
            if !linkedElsewhere.isEmpty {
                Section("Linked") {
                    ForEach(linkedElsewhere, id: \.shortId) { peer in
                        PeerRow(device: peer.name, link: .linked(peer))
                    }
                }
            }
            if store.paths.network == .lan {
                // NOTE(ts): a node already linked is listed once, under Linked, so Nearby offers only new ones.
                Section("Nearby (LAN discovery)") {
                    if store.nearby.isEmpty {
                        // NOTE(ts): macOS and iOS do not tell an app that Local Network access was refused, so an empty
                        // list says where to allow it.
                        Text(Platform.nothingNearby)
                            .foregroundStyle(.secondary)
                            .accessibilityIdentifier("nearby-none")
                    }
                    ForEach(store.nearby, id: \.number) { node in
                        HStack {
                            Text(node.hostname.map { $0 == "localhost" ? node.name : "\(node.name)@\($0)" } ?? node.name)
                            Spacer()
                            Button("Link") { store.link(String(node.number)) }
                                .buttonStyle(.borderless)
                                .accessibilityIdentifier("link-nearby-\(node.name)")
                        }
                    }
                }
            }
            Section("Peers with a .peer file") {
                if store.snapshot?.published.isEmpty ?? true {
                    Text("No other node has started in this mesh dir.").foregroundStyle(.secondary)
                }
                ForEach(store.snapshot?.published ?? [], id: \.self) { device in
                    PeerRow(device: device, link: store.link(for: device))
                }
            }
        }
        .navigationTitle("Peers")
    }
}

struct PeerRow: View {
    @EnvironmentObject private var store: PhotoStore
    let device: String
    let link: PeerLink

    var body: some View {
        HStack {
            Text(device).font(.body.bold())
            if case .linked(let peer) = link {
                Text(peer.reach == .connected ? "connected" : "away")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("reach-\(device)")
                if let machine = peer.machine {
                    Text(machine)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("machine-\(device)")
                }
                Text(peer.whoseLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("whose-\(device)")
                if peer.contact == .neverReached {
                    Text("never reached")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .accessibilityIdentifier("contact-\(device)")
                }
            }
            Spacer()
            switch link {
            case .notLinked:
                Button("Link") { store.link(device) }
                    .accessibilityIdentifier("link-\(device)")
            case .linked(let peer):
                // NOTE(ts): a peer that has not said whom it acts for may be a new device of this person,
                // which takes the slip once it asks to join.
                if store.snapshot?.me != nil, case .unknown = peer.whose {
                    Button("This is mine too") { store.vouch(for: peer) }
                        .accessibilityIdentifier("vouch-\(device)")
                }
                Button("Unlink", role: .destructive) { store.unlink(peer.shortId) }
                    .accessibilityIdentifier("unlink-\(device)")
            }
        }
        .buttonStyle(.borderless)
    }
}

extension AlbumView {
    /// Whose the album is and where its photos are, so two albums of one title read differently.
    var detail: String {
        "\(whoseLabel) · \(keepingLabel)"
    }

    var whoseLabel: String {
        switch whose {
        case .mine: return "Yours"
        case .other(let name): return "\(name)'s, shared with you"
        case .madeHere: return "Made here; yours once this device acts for someone"
        case .noOwner: return "No owner: copied from a device that made it before it had one. It will not update or reach your other devices"
        }
    }

    var keepingLabel: String {
        switch keeping {
        case .kept(let photos): return photos == 1 ? "1 photo on this device" : "\(photos) photos on this device"
        case .notKeptUpToDate(let photos):
            return "\(photos == 1 ? "1 photo" : "\(photos) photos") on this device, no longer kept up to date"
        case .listedOnly: return "not kept on this device yet: watch to copy its photos"
        }
    }
}

extension PeerView {
    /// Whom the peer acts for, as far as this device was told.
    var whoseLabel: String {
        switch whose {
        case .unknown: return "not set up for anyone yet"
        case .mine: return "yours"
        case .waitingToAccept: return "yours once accepted on that device"
        case .other(let name): return "\(name)'s"
        }
    }

    /// What the peer's own record says it runs on and keeps, such as "iPad · cached".
    var machine: String? {
        let keeps: String? = keeping.map {
            switch $0 {
            case .screen: return "screen"
            case .cached: return "cached"
            case .archive: return "archive"
            }
        }
        let parts = [model, hostname, keeps].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}
