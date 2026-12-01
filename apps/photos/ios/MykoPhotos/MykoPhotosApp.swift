import SwiftUI

@main
struct MykoPhotosApp: App {
    @StateObject private var store = PhotoStore()
    #if os(macOS)
    @NSApplicationDelegateAdaptor(QuitDelegate.self) private var quit
    #endif

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(store)
                #if os(macOS)
                .frame(minWidth: 720, minHeight: 480)
                .onAppear {
                    quit.store = store
                    Rehearsal.start(store)
                }
                #endif
        }
        #if os(macOS)
        .defaultSize(width: 1100, height: 760)
        #endif
        .commands {
            CommandGroup(replacing: .newItem) {
                Button("New Album") { store.namingAlbum = true }
                    .keyboardShortcut("n")
                Button("Add Photos…") { store.choosingFiles = true }
                    .keyboardShortcut("o")
                    .disabled(!store.albumIsOpen)
            }
        }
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
