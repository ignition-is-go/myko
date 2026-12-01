import SwiftUI

/// Albums that are yours, albums shared with you by person, and your devices.
struct Sidebar: View {
    @EnvironmentObject private var store: PhotoStore

    private var albums: [AlbumView] { store.snapshot?.albums ?? [] }
    private var mine: [AlbumView] { albums.filter { $0.personName == nil } }

    /// Shared albums by the person who shared them; those not on this device yet sit beside the kept ones.
    private var shared: [(person: String, kept: [AlbumView], offered: [OfferedView])] {
        let kept = Dictionary(grouping: albums.filter { $0.personName != nil }) { $0.personName ?? "" }
        let offered = Dictionary(grouping: store.offeredNotHeld, by: \.from)
        return Set(kept.keys).union(offered.keys)
            .sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
            .map { ($0, kept[$0] ?? [], offered[$0] ?? []) }
    }

    var body: some View {
        List(selection: $store.selection) {
            if store.snapshot?.me == nil, store.snapshot != nil {
                Section {
                    Button { store.welcome = .whenNeeded } label: {
                        Label("Whose \(Platform.deviceWord) is this?", systemImage: "person.crop.circle.badge.questionmark")
                    }
                    .accessibilityIdentifier("open-welcome")
                }
            }
            Section("Albums") {
                if mine.isEmpty {
                    Text("No albums yet")
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("albums-empty")
                }
                ForEach(mine, id: \.id) { AlbumRow(album: $0) }
            }
            ForEach(shared, id: \.person) { group in
                Section("Shared by \(group.person)") {
                    ForEach(group.kept, id: \.id) { AlbumRow(album: $0) }
                    ForEach(group.offered, id: \.albumId) { OfferedRow(offer: $0) }
                }
            }
            Section {
                NavigationLink(value: Selection.devices) {
                    Label("Devices", systemImage: "laptopcomputer.and.iphone")
                }
                .tag(Selection.devices)
                .accessibilityIdentifier("peers")
                if let me = store.snapshot?.me {
                    Text(devicesLine(me))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .selectionDisabled()
                        .accessibilityIdentifier("me-name")
                }
            }
        }
        .navigationTitle("Photos")
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button { store.namingAlbum = true } label: {
                    Label("New Album", systemImage: "rectangle.stack.badge.plus")
                }
                .accessibilityIdentifier("new-album")
            }
        }
    }

    private func devicesLine(_ me: MeView) -> String {
        let nodes = (store.snapshot?.nodes ?? []).filter { $0.standing == .acting }
        let count = nodes.filter { $0.membership == .joined }.count
        let waiting = nodes.filter { $0.membership == .waitingToAccept }.count
        return "\(me.name) · \(count == 1 ? "1 device" : "\(count) devices")"
            + (waiting > 0 ? " · \(waiting) waiting" : "")
    }
}

/// An album in the sidebar: a cover, the title, and how much of it is on this device.
struct AlbumRow: View {
    @EnvironmentObject private var store: PhotoStore
    let album: AlbumView
    @State private var explaining = false

    var body: some View {
        HStack(spacing: 10) {
            NavigationLink(value: Selection.album(album.id)) {
                HStack(spacing: 10) {
                    Cover(photo: album.cover)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(album.title).lineLimit(1)
                        HStack(spacing: 3) {
                            if let symbol = album.summarySymbol { Image(systemName: symbol) }
                            Text(album.summary)
                        }
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    }
                }
            }
            .accessibilityIdentifier("album-\(album.title)")
            if album.note != nil {
                Button { explaining = true } label: { Image(systemName: "info.circle") }
                    .buttonStyle(.borderless)
                    .accessibilityLabel("About this album")
                    .accessibilityIdentifier("album-note-\(album.title)")
                    .popover(isPresented: $explaining) {
                        Text(album.note ?? "")
                            .font(.callout)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(idealWidth: 280)
                            .padding()
                            .presentationCompactAdaptation(.popover)
                    }
            }
            if album.watch == .notWatching {
                Button("Download") { store.watch(album.id) }
                    .buttonStyle(.borderless)
                    .font(.callout)
                    .accessibilityIdentifier("watch-\(album.title)")
            }
        }
        .tag(Selection.album(album.id))
    }
}

/// An album shared with this person that this device has not downloaded.
private struct OfferedRow: View {
    @EnvironmentObject private var store: PhotoStore
    let offer: OfferedView

    var body: some View {
        HStack(spacing: 10) {
            Cover(photo: nil)
            VStack(alignment: .leading, spacing: 1) {
                Text(offer.title).lineLimit(1)
                Label("Not on this \(Platform.deviceWord)", systemImage: "icloud.and.arrow.down")
                    .labelStyle(.titleAndIcon)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            Button("Download") { store.watch(offer.albumId) }
                .buttonStyle(.borderless)
                .font(.callout)
                .accessibilityIdentifier("watch-\(offer.title)")
        }
    }
}

/// A small square cover: the album's first thumbnail on this device, or a placeholder.
struct Cover: View {
    let photo: PhotoView?

    var body: some View {
        Color.clear
            .frame(width: 36, height: 36)
            .overlay {
                if let bytes = photo?.thumbnail, let image = PlatformImage(data: Data(bytes)) {
                    Image(platformImage: image).resizable().scaledToFill()
                } else {
                    Image(systemName: "photo.on.rectangle")
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                        .background(.fill.tertiary)
                }
            }
            .clipShape(RoundedRectangle(cornerRadius: 6))
    }
}
