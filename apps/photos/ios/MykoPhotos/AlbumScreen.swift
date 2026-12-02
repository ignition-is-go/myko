import PhotosUI
import SwiftUI
import UniformTypeIdentifiers

/// One album as a grid of square thumbnails that fills the width.
struct AlbumScreen: View {
    @EnvironmentObject private var store: PhotoStore
    let albumID: String
    @State private var picked: PhotosPickerItem?
    @State private var choosingPhotos = false
    @State private var dropTargeted = false

    var body: some View {
        let album = store.album(albumID)
        Group {
            if let album, !album.photos.isEmpty {
                PhotoGrid(photos: album.photos)
            } else {
                empty(album)
            }
        }
        .overlay {
            if dropTargeted {
                RoundedRectangle(cornerRadius: 12).stroke(Color.accentColor, lineWidth: 3).padding(6)
            }
        }
        // NOTE(ts): dropping image files is how photos reach a desktop; the iPad takes them from Files too.
        .dropDestination(for: URL.self) { urls, _ in
            store.addFiles(urls, album: albumID)
            return !urls.isEmpty
        } isTargeted: { dropTargeted = $0 }
        .fileImporter(isPresented: $store.choosingFiles, allowedContentTypes: [.image], allowsMultipleSelection: true) {
            switch $0 {
            case .success(let urls): store.addFiles(urls, album: albumID)
            case .failure(let error): store.status = "error: \(error.localizedDescription)"
            }
        }
        .photosPicker(isPresented: $choosingPhotos, selection: $picked, matching: .images)
        .navigationTitle(album?.title ?? "Album")
        .toolbar { AlbumToolbar(albumID: albumID, choosingPhotos: $choosingPhotos) }
        .sheet(isPresented: $store.sharing) {
            ShareSheet(albumID: albumID).environmentObject(store)
        }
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

    @ViewBuilder
    private func empty(_ album: AlbumView?) -> some View {
        switch album?.keeping {
        case .listedOnly?:
            ContentUnavailableView {
                Label("Not on this \(Platform.deviceWord)", systemImage: "icloud.and.arrow.down")
            } description: {
                Text("Download this album to see its photos here and keep them up to date.")
            } actions: {
                Button("Download") { store.watch(albumID) }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("download-album")
            }
        default:
            ContentUnavailableView {
                Label("No Photos", systemImage: "photo")
            } description: {
                #if os(macOS)
                Text("Drag photos here, or choose Add Photos.")
                #else
                Text("Add photos from your library or from Files.")
                #endif
            }
        }
    }
}

private struct AlbumToolbar: ToolbarContent {
    @EnvironmentObject private var store: PhotoStore
    let albumID: String
    @Binding var choosingPhotos: Bool

    /// Only the album's owner shares it, and only with someone whose device is connected here.
    private var canShare: Bool {
        guard let album = store.album(albumID), album.personName == nil else { return false }
        return !store.people.isEmpty && !store.isSharedWithPhone(albumID)
    }

    var body: some ToolbarContent {
        ToolbarItemGroup(placement: .primaryAction) {
            Menu {
                #if os(iOS)
                Button { choosingPhotos = true } label: { Label("From Photos", systemImage: "photo.on.rectangle") }
                    .accessibilityIdentifier("pick-photo")
                #endif
                Button { store.choosingFiles = true } label: { Label("From Files…", systemImage: "folder") }
                    .accessibilityIdentifier("add-files")
                Button { store.run(["album use \(albumID)", "add next"]) } label: {
                    Label("Sample Photo", systemImage: "sparkles")
                }
                .accessibilityIdentifier("add-sample")
                // NOTE(ts): a test hook; the UI test names an image file to push through the picker's path.
                if let path = ProcessInfo.processInfo.environment["PHOTOS_PICK_FILE"] {
                    Button("Test File") {
                        guard let data = FileManager.default.contents(atPath: path) else {
                            store.status = "error: cannot read \(path)"
                            return
                        }
                        store.addPicked(data, album: albumID)
                    }
                    .accessibilityIdentifier("pick-file")
                }
            } label: {
                Label("Add Photos", systemImage: "plus")
            }
            .accessibilityIdentifier("add-menu")
            if canShare {
                Button { store.sharing = true } label: { Label("Share", systemImage: "person.crop.circle.badge.plus") }
                    .accessibilityIdentifier("album-share-button")
            }
        }
    }
}

struct PhotoGrid: View {
    let photos: [PhotoView]

    var body: some View {
        ScrollView {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: Platform.thumbnailMinimum), spacing: 4)], spacing: 4) {
                ForEach(photos, id: \.id) { photo in
                    NavigationLink(value: photo.id) { PhotoCell(photo: photo) }
                        .buttonStyle(.plain)
                        .accessibilityLabel(photo.accessibilityText)
                        .accessibilityIdentifier("photo-\(photo.caption)")
                }
            }
            .padding(16)
        }
    }
}

/// A square thumbnail, a placeholder until one exists, and the original's progress while it arrives.
struct PhotoCell: View {
    let photo: PhotoView

    var body: some View {
        Color.clear
            .aspectRatio(1, contentMode: .fit)
            .overlay { Thumbnail(photo: photo, contentMode: .fill) }
            .overlay(alignment: .bottom) {
                if photo.arriving {
                    ProgressView(value: photo.progress)
                        .progressViewStyle(.linear)
                        .padding(8)
                        .background(.ultraThinMaterial)
                }
            }
            .clipShape(RoundedRectangle(cornerRadius: 4))
            .contentShape(Rectangle())
    }
}

struct Thumbnail: View {
    let photo: PhotoView
    let contentMode: ContentMode

    var body: some View {
        if let bytes = photo.thumbnail, let image = PlatformImage(data: Data(bytes)) {
            Image(platformImage: image).resizable().aspectRatio(contentMode: contentMode)
        } else {
            Image(systemName: "photo")
                .font(.title)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(.fill.tertiary)
        }
    }
}

extension PhotoView {
    var arriving: Bool { originalHeld < originalSize }

    var progress: Double { originalSize == 0 ? 0 : Double(originalHeld) / Double(originalSize) }

    var accessibilityText: String {
        var parts = [caption]
        if thumbnail == nil { parts.append("no thumbnail yet") }
        if arriving { parts.append("arriving, \(Int(progress * 100)) percent") }
        return parts.joined(separator: ", ")
    }
}

/// Who an album can be shared with: the people whose devices are connected here.
private struct ShareSheet: View {
    @EnvironmentObject private var store: PhotoStore
    @Environment(\.dismiss) private var dismiss
    let albumID: String

    var body: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(store.people, id: \.name) { person in
                        HStack {
                            Label(person.name, systemImage: "person.crop.circle")
                            Spacer()
                            if store.status.hasPrefix("shared "), store.status.contains(" with \(person.name) ") {
                                Label("Shared", systemImage: "checkmark")
                                    .foregroundStyle(.secondary)
                                    .accessibilityIdentifier("shared-\(person.name)")
                            } else {
                                Button("Share") { store.share(albumID, with: person.peer, .change) }
                                    .buttonStyle(.bordered)
                                    .accessibilityIdentifier("share-\(person.name)")
                            }
                        }
                    }
                } footer: {
                    Text("They can see and add photos. Only people whose devices are connected to yours are listed.")
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .navigationTitle("Share \(store.album(albumID)?.title ?? "Album")")
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        #if os(macOS)
        .frame(minWidth: 380, minHeight: 280)
        #endif
    }
}
