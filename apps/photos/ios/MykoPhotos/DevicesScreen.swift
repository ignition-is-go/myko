import SwiftUI

/// Your devices, other people's devices connected to yours, and devices nearby. Connecting by address and the
/// details a developer needs sit at the bottom, closed.
struct DevicesScreen: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var advanced = false
    @State private var developer = false

    private var peers: [PeerView] { store.snapshot?.peers ?? [] }

    private var others: [PeerView] {
        peers.filter { if case .other = $0.whose { return true } else { return false } }
    }

    /// Connected devices that have not said whose they are: they may be a new device of this person.
    private var unclaimed: [PeerView] { peers.filter { if case .unknown = $0.whose { return true } else { return false } } }

    var body: some View {
        List {
            MyDevices()
            if !unclaimed.isEmpty {
                Section {
                    ForEach(unclaimed, id: \.shortId) { PeerRow(peer: $0) }
                } header: {
                    Text("Not Set Up Yet")
                } footer: {
                    if store.snapshot?.me != nil {
                        Text("If one of these is yours, choose This Is Mine Too. It shows as waiting until you accept on it.")
                    }
                }
            }
            if !others.isEmpty {
                Section("Other People's Devices") {
                    ForEach(others, id: \.shortId) { PeerRow(peer: $0) }
                }
            }
            if store.paths.network == .lan { NearbySection() }
            Section {
                DisclosureRow(title: "Advanced", isOpen: $advanced)
                    .accessibilityIdentifier("advanced")
                if advanced { AdvancedRows() }
            }
            Section {
                DisclosureRow(title: "Developer", isOpen: $developer)
                    .accessibilityIdentifier("developer")
                if developer { DeveloperRows() }
            }
        }
        .navigationTitle("Devices")
    }
}

/// A row that opens and closes what follows it.
private struct DisclosureRow: View {
    let title: String
    @Binding var isOpen: Bool

    var body: some View {
        Button { isOpen.toggle() } label: {
            HStack {
                Text(title).foregroundStyle(.primary)
                Spacer()
                Image(systemName: "chevron.right")
                    .rotationEffect(.degrees(isOpen ? 90 : 0))
                    .foregroundStyle(.secondary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

private struct MyDevices: View {
    @EnvironmentObject private var store: PhotoStore

    private var nodes: [OwnNodeView] {
        (store.snapshot?.nodes ?? []).filter { $0.standing == .acting && $0.which == .another }
    }

    var body: some View {
        Section(store.snapshot?.me.map { "\($0.name)'s Devices" } ?? "This Device") {
            DeviceLabel(symbol: Platform.deviceSymbol, title: store.paths.label,
                        detail: "This \(Platform.deviceWord) · \(Platform.cast == .desktop ? NodeKeeping.archive.plainWords : NodeKeeping.cached.plainWords)")
            ForEach(nodes, id: \.shortId) { node in
                let peer = store.snapshot?.peers.first { $0.shortId == node.shortId }
                if let peer {
                    PeerRow(peer: peer, waiting: node.membership == .waitingToAccept)
                } else {
                    DeviceLabel(symbol: "display", title: node.title,
                                detail: node.membership == .waitingToAccept ? "Waiting for it to accept" : "Not connected")
                }
            }
        }
    }
}

struct DeviceLabel: View {
    let symbol: String
    let title: String
    let detail: String

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: symbol).font(.title2).foregroundStyle(.tint).frame(width: 32)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(detail).font(.caption).foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 2)
    }
}

/// A device connected to this one: what it is, whether it answers, and the one thing to do with it.
struct PeerRow: View {
    @EnvironmentObject private var store: PhotoStore
    let peer: PeerView
    var waiting = false

    private var key: String { peer.device ?? peer.name }

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: peer.symbol).font(.title2).foregroundStyle(.tint).frame(width: 32)
            VStack(alignment: .leading, spacing: 2) {
                Text(peer.title)
                HStack(spacing: 6) {
                    Circle()
                        .fill(peer.reach == .connected ? Color.green : Color.secondary.opacity(0.5))
                        .frame(width: 7, height: 7)
                    Text(peer.reach.plainWords).accessibilityIdentifier("reach-\(key)")
                    Text("·")
                    Text(waiting ? "Waiting for it to accept" : peer.whoseLabel)
                        .accessibilityIdentifier("whose-\(key)")
                }
                .lineLimit(1)
                .font(.caption)
                .foregroundStyle(.secondary)
                if peer.contact == .neverReached {
                    Text("Never connected")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .accessibilityIdentifier("contact-\(key)")
                }
                if let machine = peer.machine {
                    Text(machine)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("machine-\(key)")
                }
            }
            Spacer(minLength: 0)
            // NOTE(ts): a device that has not said whom it is for may be a new device of this person.
            if store.snapshot?.me != nil, case .unknown = peer.whose, peer.contact == .heard {
                Button("This Is Mine Too") { store.vouch(for: peer) }
                    .accessibilityIdentifier("vouch-\(key)")
            }
            if peer.contact == .neverReached {
                Button("Disconnect", role: .destructive) { store.unlink(peer.shortId) }
                    .accessibilityIdentifier("unlink-\(key)")
            }
        }
        .buttonStyle(.borderless)
        .contextMenu {
            Button("Disconnect", role: .destructive) { store.unlink(peer.shortId) }
        }
    }
}

private struct NearbySection: View {
    @EnvironmentObject private var store: PhotoStore

    var body: some View {
        Section("Nearby") {
            if store.nearby.isEmpty {
                // NOTE(ts): macOS and iOS do not tell an app that Local Network access was refused, so an empty
                // list says where to allow it.
                Text(Platform.nothingNearby)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("nearby-none")
            }
            ForEach(store.nearby, id: \.number) { node in
                HStack {
                    DeviceLabel(symbol: Platform.symbol(model: node.model), title: node.name, detail: node.subtitle)
                    Spacer()
                    Button("Connect") { store.link(String(node.number)) }
                        .buttonStyle(.bordered)
                        .accessibilityIdentifier("link-nearby-\(node.name)")
                }
            }
        }
    }
}

/// Connecting by a pasted address, this device's own address, and devices that share this device's data folder.
private struct AdvancedRows: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var pasted = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("This \(Platform.deviceWord)'s address").font(.caption).foregroundStyle(.secondary)
            Text(store.address.isEmpty ? "…" : store.address)
                .font(.caption2.monospaced())
                .textSelection(.enabled)
                .lineLimit(3)
                .truncationMode(.middle)
                .accessibilityIdentifier("own-address")
            HStack {
                Button("Copy Address") { Platform.clipboard = store.address }
                    .accessibilityIdentifier("copy-address")
                    .disabled(store.address.isEmpty)
                Spacer()
                Button("Refresh") { store.refreshAddress() }
            }
            .buttonStyle(.borderless)
        }
        VStack(alignment: .leading, spacing: 6) {
            Text("Connect by address").font(.caption).foregroundStyle(.secondary)
            TextField("Paste another device's address", text: $pasted, axis: .vertical)
                .font(.caption2.monospaced())
                .addressEntry()
                .lineLimit(1...3)
                .accessibilityIdentifier("address-field")
            HStack {
                Button("Paste") { pasted = Platform.clipboard ?? "" }
                Spacer()
                Button("Connect") {
                    let text = pasted.trimmingCharacters(in: .whitespacesAndNewlines)
                    pasted = ""
                    if !text.isEmpty { store.link(text) }
                }
                .accessibilityIdentifier("link-address")
            }
            .buttonStyle(.borderless)
            if !store.status.isEmpty, !store.status.hasPrefix("error: ") {
                Text(store.status)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                    .accessibilityIdentifier("peer-status")
            }
        }
        ForEach(store.snapshot?.published ?? [], id: \.self) { device in
            if case .notLinked = store.link(for: device) {
                HStack {
                    DeviceLabel(symbol: "folder", title: device, detail: "In this \(Platform.deviceWord)'s data folder")
                    Spacer()
                    Button("Connect") { store.link(device) }
                        .buttonStyle(.borderless)
                        .accessibilityIdentifier("link-\(device)")
                }
            }
        }
    }
}

/// What the owner needs while rehearsing: where the data lives, how the device listens, and its ids.
private struct DeveloperRows: View {
    @EnvironmentObject private var store: PhotoStore

    var body: some View {
        LabeledContent("Data folder") {
            Text(store.paths.meshDir.path).font(.caption.monospaced()).textSelection(.enabled)
        }
        LabeledContent("Network", value: store.paths.network == .lan ? "Local network" : "This computer only")
        if let me = store.snapshot?.me {
            LabeledContent("Person id") { Text(me.principalId).font(.caption.monospaced()).textSelection(.enabled) }
        }
        ForEach(store.snapshot?.nodes ?? [], id: \.shortId) { node in
            LabeledContent(node.title, value: node.shortId)
        }
        ForEach(store.snapshot?.peers ?? [], id: \.shortId) { peer in
            LabeledContent(peer.title, value: peer.shortId)
        }
        if !store.status.isEmpty {
            LabeledContent("Last reply") { Text(store.status).font(.caption).textSelection(.enabled) }
                .accessibilityIdentifier("status")
        }
    }
}
