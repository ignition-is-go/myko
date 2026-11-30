#if os(macOS)
import AppKit
import SwiftUI

/// A test hook for the Mac app: with PHOTOS_DRIVE naming a file, each line appended to it runs the same store call a
/// button runs, and the reply is appended to `<file>.out`. `shot <name>` saves the window as it is drawn to
/// `<PHOTOS_SHOT_DIR>/<name>.png`. Without PHOTOS_DRIVE it does nothing.
@MainActor
enum Rehearsal {
    private static var started = false

    static func start(_ store: PhotoStore) {
        let env = ProcessInfo.processInfo.environment
        guard !started, let drive = env["PHOTOS_DRIVE"] else { return }
        started = true
        let shots = URL(fileURLWithPath: env["PHOTOS_SHOT_DIR"] ?? NSTemporaryDirectory())
        let input = URL(fileURLWithPath: drive)
        let output = URL(fileURLWithPath: drive + ".out")
        FileManager.default.createFile(atPath: output.path, contents: nil)
        Task {
            var done = 0
            while true {
                let lines = ((try? String(contentsOf: input, encoding: .utf8)) ?? "")
                    .split(separator: "\n", omittingEmptySubsequences: true)
                    .map(String.init)
                while done < lines.count {
                    let reply = await run(lines[done], store: store, shots: shots)
                    done += 1
                    append("\(reply)\n", to: output)
                }
                try? await Task.sleep(nanoseconds: 200_000_000)
            }
        }
    }

    private static func run(_ line: String, store: PhotoStore, shots: URL) async -> String {
        let (verb, rest) = split(line)
        // NOTE(ts): store calls answer through `status` once their detached work ends; a short settle lets the
        // reply and the next snapshot land before the line is acknowledged.
        func settle() async -> String {
            try? await Task.sleep(nanoseconds: 800_000_000)
            return "ok \(line) | \(store.status)"
        }
        switch verb {
        case "start":
            store.startPrincipal(rest)
            return await settle()
        case "album":
            store.run(["album new \(rest)"])
            return await settle()
        case "open":
            guard let album = store.snapshot?.albums.first(where: { $0.title == rest }) else {
                return "err no album \(rest)"
            }
            store.path = [.album(album.id)]
            return await settle()
        case "files":
            guard case .album(let id) = store.path.last else { return "err no album is open" }
            store.addFiles([URL(fileURLWithPath: rest)], album: id)
            return await settle()
        case "watch":
            guard let album = store.snapshot?.albums.first(where: { $0.title == rest }) else {
                return "err no album \(rest)"
            }
            store.watch(album.id)
            return await settle()
        case "peers":
            store.path = [.peers]
            return await settle()
        case "home":
            store.path = []
            return await settle()
        case "link":
            store.link(rest)
            return await settle()
        case "vouch":
            guard let peer = store.snapshot?.peers.first(where: { $0.name == rest || $0.shortId == rest }) else {
                return "err no peer \(rest)"
            }
            store.vouch(for: peer)
            return await settle()
        case "state":
            return "ok state | \(describe(store))"
        case "shot":
            return shot(rest, in: shots)
        default:
            return "err unknown \(line)"
        }
    }

    private static func describe(_ store: PhotoStore) -> String {
        let snapshot = store.snapshot
        let me = snapshot?.me?.name ?? "-"
        let albums = (snapshot?.albums ?? []).map { album in
            let thumbs = album.photos.filter { $0.thumbnail != nil }.count
            return "\(album.title)#\(album.id)[\(album.detail)] photos=\(album.photos.count) thumbs=\(thumbs)"
        }
        let peers = (snapshot?.peers ?? []).map { "\($0.name)(\($0.whoseLabel), \($0.shortId))" }
        let joined = (snapshot?.nodes ?? []).filter { $0.membership == .joined }.count
        let waiting = (snapshot?.nodes ?? []).filter { $0.membership == .waitingToAccept }.map(\.name)
        return "me=\(me) nodes=\(joined) waiting=\(waiting) address=\(store.address) albums=\(albums) "
            + "peers=\(peers) nearby=\(store.nearby.map(\.name))"
    }

    /// Draws the window's content into a PNG the way the window shows it; no screen capture permission is needed.
    private static func shot(_ name: String, in dir: URL) -> String {
        guard let view = NSApp.windows.first(where: \.isVisible)?.contentView?.superview else {
            return "err no window"
        }
        guard let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { return "err no bitmap" }
        view.cacheDisplay(in: view.bounds, to: rep)
        guard let png = rep.representation(using: .png, properties: [:]) else { return "err no png" }
        let file = dir.appendingPathComponent("\(name).png")
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try png.write(to: file)
        } catch {
            return "err \(error)"
        }
        return "ok shot \(file.path)"
    }

    private static func split(_ line: String) -> (String, String) {
        let parts = line.split(separator: " ", maxSplits: 1).map(String.init)
        return (parts.first ?? "", parts.count > 1 ? parts[1] : "")
    }

    private static func append(_ text: String, to file: URL) {
        guard let handle = try? FileHandle(forWritingTo: file) else { return }
        handle.seekToEndOfFile()
        handle.write(Data(text.utf8))
        try? handle.close()
    }
}
#endif
