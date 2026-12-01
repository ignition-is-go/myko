import Foundation
import SwiftUI

#if os(macOS)
import AppKit

typealias PlatformImage = NSImage

extension Image {
    init(platformImage: NSImage) { self.init(nsImage: platformImage) }
}
#else
import UIKit

typealias PlatformImage = UIImage

extension Image {
    init(platformImage: UIImage) { self.init(uiImage: platformImage) }
}
#endif

/// What differs between the phone and the desktop build of the one app; everything else is shared.
enum Platform {
    #if os(macOS)
    static let cast = NodeCast.desktop
    #else
    static let cast = NodeCast.phone
    #endif

    /// The Nearby list's empty state.
    static var nothingNearby: String {
        #if os(macOS)
        return "Nothing nearby. If this is the first launch, allow Local Network access for Myko Photos in System Settings > Privacy & Security."
        #else
        return "Nothing nearby. If this is the first launch, allow Local Network access for Myko Photos in Settings > Privacy & Security > Local Network."
        #endif
    }

    /// What a person calls this device: "Mac", "iPad" or "iPhone".
    static var deviceWord: String {
        #if os(macOS)
        return "Mac"
        #else
        return UIDevice.current.userInterfaceIdiom == .pad ? "iPad" : "iPhone"
        #endif
    }

    static var deviceSymbol: String { symbol(model: deviceWord) }

    /// An SF Symbol for what a device says it runs on, such as "iPad" or "Macmini9,1".
    static func symbol(model: String?) -> String {
        let model = model?.lowercased() ?? ""
        if model.contains("ipad") { return "ipad" }
        if model.contains("iphone") { return "iphone" }
        if model.contains("macmini") || model.contains("mac mini") { return "macmini" }
        if model.contains("macbook") { return "laptopcomputer" }
        if model.contains("mac") || model.contains("imac") { return "desktopcomputer" }
        return "display"
    }

    /// The grid's smallest thumbnail: larger where there is a pointer and room.
    static var thumbnailMinimum: CGFloat {
        #if os(macOS)
        return 150
        #else
        return UIDevice.current.userInterfaceIdiom == .pad ? 160 : 100
        #endif
    }

    /// What the node's record says it runs on: "iPhone" or "iPad", or a Mac's hardware model such as "Macmini9,1".
    static var model: String {
        #if os(macOS)
        var size = 0
        sysctlbyname("hw.model", nil, &size, nil, 0)
        var bytes = [CChar](repeating: 0, count: max(size, 1))
        sysctlbyname("hw.model", &bytes, &size, nil, 0)
        let model = String(cString: bytes)
        return model.isEmpty ? "Mac" : model
        #else
        return UIDevice.current.model
        #endif
    }

    /// The name other devices see for this one until PHOTOS_LABEL overrides it: the Mac's computer name, or the
    /// name the iPhone or iPad gives itself.
    static var defaultLabel: String {
        #if os(macOS)
        return Host.current().localizedName ?? model
        #else
        return UIDevice.current.name
        #endif
    }

    /// Re-encodes anything the platform can decode (HEIC, TIFF, ...) as JPEG.
    static func jpeg(_ data: Data) -> Data? {
        #if os(macOS)
        guard let image = NSImage(data: data), let tiff = image.tiffRepresentation,
              let bitmap = NSBitmapImageRep(data: tiff)
        else { return nil }
        return bitmap.representation(using: .jpeg, properties: [.compressionFactor: 0.9])
        #else
        return UIImage(data: data)?.jpegData(compressionQuality: 0.9)
        #endif
    }

    static var clipboard: String? {
        get {
            #if os(macOS)
            return NSPasteboard.general.string(forType: .string)
            #else
            return UIPasteboard.general.string
            #endif
        }
        set {
            #if os(macOS)
            NSPasteboard.general.clearContents()
            if let newValue { NSPasteboard.general.setString(newValue, forType: .string) }
            #else
            UIPasteboard.general.string = newValue
            #endif
        }
    }
}

extension View {
    /// Typing a pasted address: no automatic capitals where the platform has them.
    func addressEntry() -> some View {
        #if os(macOS)
        return self.autocorrectionDisabled()
        #else
        return self.textInputAutocapitalization(.never).autocorrectionDisabled()
        #endif
    }
}
