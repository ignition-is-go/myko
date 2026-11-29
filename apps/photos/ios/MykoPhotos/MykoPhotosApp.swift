import SwiftUI

@main
struct MykoPhotosApp: App {
    @StateObject private var store = PhotoStore()

    var body: some Scene {
        WindowGroup {
            AlbumsView()
                .environmentObject(store)
        }
    }
}
