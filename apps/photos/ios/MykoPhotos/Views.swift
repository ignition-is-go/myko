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
                let count = store.snapshot?.nodes.count ?? 0
                Text("\(me.name) · \(count) \(count == 1 ? "device" : "devices")")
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

/// Shown until the device acts for someone: start as a new person, or join a device that is already yours.
struct WhoSection: View {
    @EnvironmentObject private var store: PhotoStore
    @Binding var naming: Bool

    var body: some View {
        Section("Who is this \(Platform.nodeKind) for?") {
            Text("This \(Platform.nodeKind) acts for nobody yet. Your own devices show each other everything you own with nothing shared.")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("me-explainer")
            Button("I'm new here") { naming = true }
                .accessibilityIdentifier("me-new")
            if let waiting = store.snapshot?.joining.waitingText {
                Text(waiting)
                    .font(.callout)
                    .accessibilityIdentifier("join-state")
            }
            ForEach(store.snapshot?.joinOffers ?? [], id: \.peer) { offer in
                Button {
                    store.join(through: offer)
                } label: {
                    VStack(alignment: .leading) {
                        Text(offer.title)
                        if let machine = offer.machine {
                            Text(machine).font(.caption).foregroundStyle(.secondary)
                        }
                    }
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
    }
}

extension JoinState {
    /// What the phone is waiting for after asking to join, in plain words; nil before it asks and once it joins.
    var waitingText: String? {
        switch self {
        case .notAsked, .joined:
            return nil
        case .waiting(on: .anyLinkedNode):
            return "Asked your linked devices. Waiting for one of them to confirm this device; tap one below to ask it."
        case .waiting(on: .node(let name, .away, _)):
            return "Asked \(name), but it is not connected. It confirms once it is back, or ask another device below."
        case .waiting(on: .node(let name, .connected, let principal?)):
            return "Asked \(name). Waiting for it to confirm this is one of \(principal)'s devices."
        case .waiting(on: .node(let name, .connected, nil)):
            return "Asked \(name). Waiting for it to vouch for this device."
        }
    }
}

extension JoinOfferView {
    var title: String {
        principal.map { "Join \($0), through \(name)" } ?? "Join through \(name)"
    }

    var machine: String? {
        let parts = [model, hostname].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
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
                Text("Linking a peer copies nothing. A device of yours lists what you own once it is vouched for; anyone else's shows what was shared with you. Watch an album to keep a copy.")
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
                        Text("Nothing nearby that is not linked already.")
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
                    Button("Mine") { store.vouch(for: peer) }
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
        case .unknown: return "acts for nobody yet"
        case .mine: return "yours"
        case .other(let name): return "acts for \(name)"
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
