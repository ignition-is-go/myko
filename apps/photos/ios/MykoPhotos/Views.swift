import PhotosUI
import SwiftUI
import UIKit

struct NodeBanner: View {
    @EnvironmentObject private var store: PhotoStore

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("This is the phone node")
                .font(.headline)
                .accessibilityIdentifier("node-banner")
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

struct AlbumsView: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var naming = false
    @State private var title = ""

    var body: some View {
        NavigationStack {
            List {
                Section { NodeBanner() }
                switch store.state {
                case .opening:
                    Text("Opening the phone node…")
                case .failed(let reason):
                    Text("The phone node failed to open: \(reason)").foregroundStyle(.red)
                case .open:
                    Section("Albums") {
                        if store.snapshot?.albums.isEmpty ?? true {
                            Text("No albums yet. Make one, or link a peer that shares one.")
                                .foregroundStyle(.secondary)
                        }
                        ForEach(store.snapshot?.albums ?? [], id: \.id) { album in
                            NavigationLink(value: album.id) {
                                HStack {
                                    Text(album.title)
                                    Spacer()
                                    if album.watch == .notWatching {
                                        Text("not watched").font(.caption).foregroundStyle(.secondary)
                                    }
                                    Text("\(album.photos.count)").foregroundStyle(.secondary)
                                }
                            }
                            .accessibilityIdentifier("album-\(album.title)")
                        }
                    }
                    if !store.offeredNotHeld.isEmpty {
                        Section("Shared with this phone") {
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
            .navigationDestination(for: String.self) { AlbumScreen(albumID: $0) }
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    NavigationLink("Peers") { PeersScreen() }.accessibilityIdentifier("peers")
                }
                ToolbarItem(placement: .topBarTrailing) {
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
        }
    }
}

struct Thumb: View {
    let photo: PhotoView

    var body: some View {
        ZStack {
            Rectangle().fill(Color.gray.opacity(0.2))
            if let bytes = photo.thumbnail, let image = UIImage(data: Data(bytes)) {
                Image(uiImage: image).resizable().scaledToFill()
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
            // NOTE(ts): sharing puts the album on the peer's shelf, so the peer finds it after linking this phone.
            if let peers = store.snapshot?.peers, !peers.isEmpty, album != nil, !store.isSharedWithPhone(albumID) {
                HStack {
                    Text("Share with").font(.footnote).foregroundStyle(.secondary)
                    ForEach(peers, id: \.shortId) { peer in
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
                LabeledContent("Chunks on this phone", value: "\(photo.chunksHeld) of \(photo.chunksTotal)")
                Section("Caption") {
                    TextField("Caption", text: $caption).accessibilityIdentifier("caption-field")
                    Button("Save caption") { store.run(["caption \(photoID) \(caption)"]) }
                        .accessibilityIdentifier("save-caption")
                }
            } else {
                Text("This photo is not on the phone.")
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
        let published = Set(store.snapshot?.published ?? [])
        return (store.snapshot?.peers ?? []).filter { !published.contains($0.name) }
    }

    var body: some View {
        List {
            Section {
                NodeBanner()
                Text("Linking a peer copies nothing. It shows the albums that peer shares with this phone; watch one to keep a copy.")
                    .font(.footnote)
                    .accessibilityIdentifier("link-explainer")
            }
            Section("This phone's address (\(store.paths.network == .lan ? "lan" : "loopback"))") {
                Text(store.address.isEmpty ? "…" : store.address)
                    .font(.caption2.monospaced())
                    .textSelection(.enabled)
                    .lineLimit(4)
                    .accessibilityIdentifier("own-address")
                HStack {
                    Button("Copy") { UIPasteboard.general.string = store.address }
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
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .lineLimit(1...4)
                    .accessibilityIdentifier("address-field")
                HStack {
                    Button("Paste") { pasted = UIPasteboard.general.string ?? "" }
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
                ForEach(linkedElsewhere, id: \.shortId) { peer in
                    PeerRow(device: peer.name, link: .linked(peer))
                }
            }
            if store.paths.network == .lan {
                Section("Nearby (LAN discovery)") {
                    if store.nearby.isEmpty {
                        Text("No other node is advertising on this network yet.").foregroundStyle(.secondary)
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
            }
            Spacer()
            switch link {
            case .notLinked:
                Button("Link") { store.link(device) }
                    .accessibilityIdentifier("link-\(device)")
            case .linked(let peer):
                Button("Unlink", role: .destructive) { store.unlink(peer.shortId) }
                    .accessibilityIdentifier("unlink-\(device)")
            }
        }
        .buttonStyle(.borderless)
    }
}

extension PeerView {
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
