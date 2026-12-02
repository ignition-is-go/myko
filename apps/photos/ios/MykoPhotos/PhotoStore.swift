import Foundation
import SwiftUI

/// Where the node keeps its data and where "Add photo" takes photos from.
struct NodePaths {
    let meshDir: URL
    let photosDir: URL
    let network: NetworkMode
    /// The name other nodes see for this device: the platform's default unless PHOTOS_LABEL overrides it.
    let label: String

    /// NOTE(ts): the simulator shares the Mac's filesystem, so PHOTOS_MESH_DIR can name the same mesh dir a
    /// Mac-native `photos` node uses; otherwise it falls back to Application Support, which on the Mac is inside the
    /// app's sandbox container.
    static func fromEnvironment() -> NodePaths {
        let env = ProcessInfo.processInfo.environment
        let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        let meshDir = env["PHOTOS_MESH_DIR"].map { URL(fileURLWithPath: $0) } ?? support.appendingPathComponent("mesh")
        let bundled = Bundle.main.resourceURL?.appendingPathComponent("Samples") ?? support
        let photosDir = env["PHOTOS_DIR"].map { URL(fileURLWithPath: $0) } ?? bundled
        return NodePaths(
            meshDir: meshDir, photosDir: photosDir, network: network(env["PHOTOS_NETWORK"]),
            label: env["PHOTOS_LABEL"] ?? Platform.defaultLabel)
    }

    /// NOTE(ts): the simulator sits beside Mac-native loopback nodes, so it defaults to loopback; a real phone has
    /// no such neighbours and defaults to lan, as does the Mac app. PHOTOS_NETWORK=lan|loopback overrides either.
    static func network(_ value: String?) -> NetworkMode {
        switch value?.lowercased() {
        case "lan": return .lan
        case "loopback": return .loopback
        default:
            #if targetEnvironment(simulator) && os(iOS)
            return .loopback
            #else
            return .lan
            #endif
        }
    }
}

enum NodeState {
    case opening
    case open(PhoneNode)
    case failed(String)
}

/// How a device with a `.peer` file relates to this phone.
enum PeerLink {
    case notLinked
    case linked(PeerView)
}

/// The image formats the Rust side decodes.
enum PickedImage {
    /// Picked bytes as PNG or JPEG, with the file extension to name them by: PNG and JPEG pass through untouched,
    /// anything the platform can read (HEIC, ...) is re-encoded as JPEG, and anything else is `nil`.
    static func decodable(_ data: Data) -> (Data, String)? {
        let head = [UInt8](data.prefix(4))
        if head.starts(with: [0x89, 0x50, 0x4E, 0x47]) { return (data, "png") }
        if head.starts(with: [0xFF, 0xD8, 0xFF]) { return (data, "jpg") }
        guard let jpeg = Platform.jpeg(data) else { return nil }
        return (jpeg, "jpg")
    }
}

@MainActor
final class PhotoStore: ObservableObject {
    @Published private(set) var state: NodeState = .opening
    @Published private(set) var snapshot: PhoneSnapshot?
    @Published var status = ""
    /// This node's address line for another node's `link`; empty until the node has opened.
    @Published private(set) var address = ""
    @Published private(set) var nearby: [NearbyView] = []
    @Published var selection: Selection?
    /// Photos opened above the selected album's grid, by id.
    @Published var photoPath: [String] = []
    @Published var welcome: WelcomePresentation = .whenNeeded
    @Published var sharing = false
    /// Set by the New Album command or button; the screen that shows the name field clears it.
    @Published var namingAlbum = false
    /// Set by the Add Photos command; the open album shows its file dialog and clears it.
    @Published var choosingFiles = false

    let paths = NodePaths.fromEnvironment()
    private var polling: Task<Void, Never>?

    init() {
        let paths = paths
        Task {
            let opened = await Task.detached { () -> NodeState in
                do {
                    try FileManager.default.createDirectory(at: paths.meshDir, withIntermediateDirectories: true)
                    return .open(try PhoneNode.open(
                        cast: Platform.cast, meshDir: paths.meshDir.path, photosDir: paths.photosDir.path,
                        network: paths.network, label: paths.label, model: Platform.model))
                } catch {
                    return .failed(String(describing: error))
                }
            }.value
            state = opened
            if case .open(let node) = opened {
                startPolling(node)
                refreshAddress()
            }
        }
    }

    /// Stops the node so its journal is closed and its data is not left locked; the app is quitting.
    func shutdown() {
        polling?.cancel()
        guard let node else { return }
        try? node.close()
    }

    private var node: PhoneNode? {
        if case .open(let node) = state { return node }
        return nil
    }

    /// Re-reads the node's local copy a few times a second, as the terminal UI does.
    private func startPolling(_ node: PhoneNode) {
        polling = Task { [weak self] in
            while !Task.isCancelled {
                let (next, near) = await Task.detached { (try? node.snapshot(), try? node.nearby()) }.value
                if let next { self?.snapshot = next }
                if let near { self?.nearby = near }
                try? await Task.sleep(nanoseconds: 300_000_000)
            }
        }
    }

    /// A photo's original bytes, or nil until this device holds all of them; read off the main thread.
    func original(_ photoID: String) async -> Data? {
        guard let node else { return nil }
        return await Task.detached { (try? node.original(photoId: photoID)).flatMap { $0 }.map { Data($0) } }.value
    }

    /// Runs desktop command lines in order, stopping at the first error; the last reply becomes the status.
    func run(_ lines: [String]) {
        guard let node else { return }
        Task {
            let reply = await Task.detached { () -> String in
                var last = ""
                for line in lines {
                    do {
                        last = try node.run(line: line)
                    } catch {
                        return "error: \(error)"
                    }
                }
                return last
            }.value
            status = reply
        }
    }

    /// Adds image files chosen in a file dialog or dropped on an album, in order.
    func addFiles(_ urls: [URL], album: String) {
        for url in urls {
            let scoped = url.startAccessingSecurityScopedResource()
            defer { if scoped { url.stopAccessingSecurityScopedResource() } }
            guard let data = try? Data(contentsOf: url) else {
                status = "error: cannot read \(url.lastPathComponent)"
                continue
            }
            addPicked(data, album: album, name: url.deletingPathExtension().lastPathComponent)
        }
    }

    /// Adds picked image bytes to `album`. The Rust side decodes JPEG and PNG only, so anything else (HEIC, ...)
    /// is re-encoded as JPEG first.
    func addPicked(_ data: Data, album: String, name base: String? = nil) {
        guard let node else { return }
        guard let (bytes, ext) = PickedImage.decodable(data) else {
            status = "error: the picked image could not be read"
            return
        }
        let name = "\(base ?? "picked-\(Int(Date().timeIntervalSince1970))").\(ext)"
        Task {
            let reply = await Task.detached { () -> String in
                do {
                    _ = try node.run(line: "album use \(album)")
                    return try node.addPhoto(name: name, bytes: bytes)
                } catch {
                    return "error: \(error)"
                }
            }.value
            status = reply
        }
    }

    /// Re-reads the address; it can gain a relay or new interface addresses a moment after opening.
    func refreshAddress() {
        guard let node else { return }
        Task {
            let line = await Task.detached { try? node.address() }.value
            if let line { address = line }
        }
    }

    /// Runs one call on the node off the main actor; its reply, or the error, becomes the status.
    private func perform(_ call: @escaping @Sendable (PhoneNode) throws -> String) {
        guard let node else { return }
        Task {
            let reply = await Task.detached { () -> String in
                do { return try call(node) } catch { return "error: \(error)" }
            }.value
            status = reply
        }
    }

    /// Links a device with a `.peer` file, a pasted `myko1:` address, or a nearby number.
    func link(_ place: String) { perform { try $0.link(place: place) } }

    func unlink(_ peer: String) { perform { try $0.unlink(peer: peer) } }

    func watch(_ albumID: String) { perform { try $0.watch(albumId: albumID) } }

    func unwatch(_ albumID: String) { perform { try $0.unwatch(albumId: albumID) } }

    /// Shares an album with the principal `peer` acts for; every node of that principal is told.
    func share(_ albumID: String, with peer: PeerView, _ mode: ShareMode) {
        let id = peer.shortId
        perform { try $0.share(albumId: albumID, peer: id, mode: mode) }
    }

    /// Starts a principal on this phone, which then acts for it.
    func startPrincipal(_ name: String) { perform { try $0.startPrincipal(name: name) } }

    /// Runs a call whose outcome the snapshot shows, so only a refusal becomes the status.
    private func quietly(_ call: @escaping @Sendable (PhoneNode) throws -> String) {
        guard let node else { return }
        Task {
            let refused = await Task.detached { () -> String? in
                do {
                    _ = try call(node)
                    return nil
                } catch {
                    return "error: \(error)"
                }
            }.value
            status = refused ?? ""
        }
    }

    /// Links a device found nearby and learns whose it is; the screen then asks the person to confirm.
    func pick(_ offer: JoinOfferView) {
        let peer = offer.peer
        quietly { try $0.pick(place: peer) }
    }

    func unpick() { quietly { try $0.unpick() } }

    /// Asks the picked device to confirm this one is its person's.
    func confirmPicked() { quietly { try $0.askPicked() } }

    /// Says yes to a device that says this one is its person's: the device's word arrives as soon as it is asked.
    func accept(_ notice: NoticeView) {
        let peer = notice.peer
        quietly { try $0.acceptVouch(peer: peer) }
    }

    func decline(_ notice: NoticeView) {
        let peer = notice.peer
        quietly { try $0.declineVouch(peer: peer) }
    }

    /// Says a device is another of this person's; it shows as waiting until someone accepts on that device.
    func vouch(for peer: PeerView) {
        let id = peer.shortId
        perform { try $0.vouch(peer: id) }
    }

    /// Says yes to a device that asked to be this person's.
    func vouch(asker: NoticeView) {
        let id = asker.peer
        perform { try $0.vouch(peer: id) }
    }

    func link(for device: String) -> PeerLink {
        guard let peer = snapshot?.peers.first(where: { $0.device == device }) else { return .notLinked }
        return .linked(peer)
    }

    /// Whether another principal shared this album with this phone's principal. What the phone changes in it
    /// already reaches that principal, so the phone offers to share only the albums its principal owns.
    func isSharedWithPhone(_ albumID: String) -> Bool {
        (snapshot?.offered ?? []).contains { $0.albumId == albumID }
    }

    /// Linked peers that act for another principal: the only ones an album can be shared with.
    var otherPrincipals: [PeerView] {
        (snapshot?.peers ?? []).filter {
            if case .other = $0.whose { return true }
            return false
        }
    }

    /// One linked device per other person, by that person's name: sharing names a person, not a device.
    var people: [(name: String, peer: PeerView)] {
        var seen = Set<String>()
        return otherPrincipals.compactMap { peer in
            guard case .other(let name) = peer.whose, seen.insert(name).inserted else { return nil }
            return (name, peer)
        }
        .sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
    }

    /// The welcome screen shows while the device is nobody's, until the person closes it.
    var showsWelcome: Bool {
        guard let snapshot, snapshot.me == nil else { return false }
        return welcome == .whenNeeded
    }

    var albumIsOpen: Bool {
        if case .album = selection { return true }
        return false
    }

    func albumNamed(_ title: String) -> AlbumView? {
        snapshot?.albums.first { $0.title == title }
    }

    /// Albums other principals shared with this phone's principal that it does not hold yet.
    var offeredNotHeld: [OfferedView] {
        let held = Set(snapshot?.albums.map(\.id) ?? [])
        return (snapshot?.offered ?? []).filter { !held.contains($0.albumId) }
    }

    func album(_ id: String) -> AlbumView? {
        snapshot?.albums.first { $0.id == id }
    }

    func photo(_ id: String) -> PhotoView? {
        snapshot?.albums.lazy.flatMap(\.photos).first { $0.id == id }
    }
}

/// What the sidebar has selected: an album, by id, or the devices screen.
enum Selection: Hashable {
    case album(String)
    case devices
}

/// Whether the welcome screen shows while the device is nobody's; the person may close it and come back.
enum WelcomePresentation {
    case whenNeeded
    case closed
}
