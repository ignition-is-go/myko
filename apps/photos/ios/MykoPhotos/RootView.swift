import SwiftUI

/// The window: a sidebar of albums and devices beside the selected one; on iPhone the same as a stack.
struct RootView: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var albumTitle = ""
    @State private var columns = NavigationSplitViewVisibility.all

    var body: some View {
        NavigationSplitView(columnVisibility: $columns) {
            Sidebar()
                .navigationSplitViewColumnWidth(min: 220, ideal: 260, max: 340)
        } detail: {
            NavigationStack(path: $store.photoPath) {
                Detail()
                    .navigationDestination(for: String.self) { PhotoScreen(photoID: $0) }
            }
        }
        .navigationSplitViewStyle(.balanced)
        .safeAreaInset(edge: .top, spacing: 0) { Prompts() }
        .welcome(isPresented: welcomeBinding, store: store)
        .alert("New Album", isPresented: $store.namingAlbum) {
            TextField("Title", text: $albumTitle).accessibilityIdentifier("album-title")
            Button("Create") {
                let name = albumTitle.trimmingCharacters(in: .whitespaces)
                albumTitle = ""
                if !name.isEmpty { store.run(["album new \(name)"]) }
            }
            .accessibilityIdentifier("create-album")
            Button("Cancel", role: .cancel) { albumTitle = "" }
        }
        .alert("Something went wrong", isPresented: errorBinding) {
            Button("OK") { store.status = "" }
        } message: {
            Text(store.status.dropFirst("error: ".count))
        }
    }

    private var welcomeBinding: Binding<Bool> {
        Binding(get: { store.showsWelcome }, set: { if !$0 { store.welcome = .closed } })
    }

    private var errorBinding: Binding<Bool> {
        Binding(get: { store.status.hasPrefix("error: ") && !store.showsWelcome }, set: { if !$0 { store.status = "" } })
    }
}

private struct Detail: View {
    @EnvironmentObject private var store: PhotoStore

    var body: some View {
        switch (store.state, store.selection) {
        case (.opening, _):
            ProgressView("Opening your library…")
        case (.failed(let reason), _):
            ContentUnavailableView {
                Label("Myko Photos couldn't open its library", systemImage: "exclamationmark.triangle")
            } description: {
                Text(reason)
            }
        case (.open, .album(let id)?):
            AlbumScreen(albumID: id).id(id)
        case (.open, .devices?):
            DevicesScreen()
        case (.open, nil):
            ContentUnavailableView("No Album Selected", systemImage: "photo.on.rectangle",
                                   description: Text("Choose an album, or make a new one."))
        }
    }
}

extension View {
    /// The first-run screen covers the whole iPhone or iPad, and is a sheet on the Mac.
    @ViewBuilder
    func welcome(isPresented: Binding<Bool>, store: PhotoStore) -> some View {
        #if os(macOS)
        sheet(isPresented: isPresented) { WelcomeScreen().frame(width: 540, height: 600).environmentObject(store) }
        #else
        fullScreenCover(isPresented: isPresented) { WelcomeScreen().environmentObject(store) }
        #endif
    }
}
