import SwiftUI

@main
struct MykoPhotosApp: App {
    @StateObject private var store = PhotoStore()
    #if os(macOS)
    @NSApplicationDelegateAdaptor(QuitDelegate.self) private var quit
    #endif

    var body: some Scene {
        WindowGroup {
            AlbumsView()
                .environmentObject(store)
                #if os(macOS)
                .frame(minWidth: 560, minHeight: 480)
                .onAppear {
                    quit.store = store
                    Rehearsal.start(store)
                }
                #endif
        }
        #if os(macOS)
        .defaultSize(width: 900, height: 720)
        #endif
    }
}

#if os(macOS)
import AppKit

/// Closing the window quits the app, and quitting stops the node so its journal is closed and its data unlocked.
final class QuitDelegate: NSObject, NSApplicationDelegate {
    weak var store: PhotoStore?
    private var terminate: DispatchSourceSignal?

    /// `pkill` from the run script quits the app the way Cmd-Q does.
    func applicationDidFinishLaunching(_ notification: Notification) {
        signal(SIGTERM, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
        source.setEventHandler { NSApp.terminate(nil) }
        source.resume()
        terminate = source
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }

    func applicationWillTerminate(_ notification: Notification) {
        MainActor.assumeIsolated { store?.shutdown() }
    }
}
#endif
