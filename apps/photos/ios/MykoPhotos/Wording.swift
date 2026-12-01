import SwiftUI

/// The words a person reads for the snapshot's facts, in one place so every screen says the same thing.
extension AlbumView {
    var cover: PhotoView? { photos.first { $0.thumbnail != nil } }

    var personName: String? {
        if case .other(let name) = whose { return name }
        return nil
    }

    /// One short line under the title: how many photos are here, or that none are.
    var summary: String {
        let device = Platform.deviceWord
        switch keeping {
        case .kept(let photos): return photos.photoCount
        case .notKeptUpToDate(let photos): return "\(photos.photoCount) · Not updating"
        case .listedOnly: return "Not on this \(device)"
        }
    }

    var summarySymbol: String? {
        switch keeping {
        case .kept: return nil
        case .notKeptUpToDate: return "pause.circle"
        case .listedOnly: return "icloud.and.arrow.down"
        }
    }

    /// Why an album reads differently from the rest, when it does.
    var note: String? {
        let device = Platform.deviceWord
        switch whose {
        case .mine, .other: return nil
        case .madeHere:
            return "Made on this \(device) before it was anyone's. It becomes yours when you say whose this \(device) is."
        case .noOwner:
            return "Copied from a device that made it before it was anyone's. It won't update or reach your other devices."
        }
    }
}

extension Int {
    var photoCount: String { self == 1 ? "1 photo" : "\(self) photos" }
}

extension UInt32 {
    var photoCount: String { Int(self).photoCount }
}

extension NodeKeeping {
    var plainWords: String {
        switch self {
        case .archive: return "Keeps everything"
        case .cached: return "Keeps what you download"
        case .screen: return "Shows only"
        }
    }
}

extension PeerReach {
    var plainWords: String {
        switch self {
        case .connected: return "Connected"
        case .away: return "Away"
        }
    }
}

extension PeerView {
    /// A device goes by its own name; another person's by whose it is, and one that said nothing by "Unnamed device".
    var title: String {
        switch whose {
        case .other(let person): return model.map { "\(person)'s \($0)" } ?? "\(person)'s device"
        case .unknown where name == shortId: return "Unnamed device"
        case .unknown, .mine, .waitingToAccept: return name
        }
    }

    /// Whom it is for, as far as this device was told.
    var whoseLabel: String {
        switch whose {
        case .unknown: return "Not set up yet"
        case .mine: return "Yours"
        case .waitingToAccept: return "Yours once it accepts"
        case .other(let name): return "\(name)'s"
        }
    }

    /// What it runs on and keeps, such as "iPad · Keeps what you download".
    var machine: String? {
        let parts = [model, keeping?.plainWords].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    var symbol: String { Platform.symbol(model: model) }
}

extension OwnNodeView {
    var title: String { name == shortId || name.hasPrefix("myko-") ? "Unnamed device" : name }
}

extension NearbyView {
    var subtitle: String {
        [model, keeping.plainWords].compactMap { $0 }.joined(separator: " · ")
    }
}

extension JoinWaitingOn {
    /// What the device waits for after the person said yes, in plain words.
    var waitingText: String {
        let device = Platform.deviceWord
        switch self {
        case .anyLinkedNode:
            return "Waiting for one of your devices to confirm. It will ask there whether this \(device) is yours."
        case .node(let name, .connected, _):
            return "Waiting for \(name) to confirm. On \(name), choose This is mine too."
        case .node(let name, .away, _):
            return "Waiting for \(name) to confirm. \(name) is not connected right now; it can confirm once it is back."
        }
    }
}

extension JoinOfferView {
    /// "Trev's · Mac mini", what the row says under the device's name.
    var subtitle: String {
        [principal.map { "\($0)'s" }, model ?? hostname].compactMap { $0 }.joined(separator: " · ")
    }

    var symbol: String { Platform.symbol(model: model) }
}
