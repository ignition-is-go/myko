import UIKit
import XCTest

/// A real HEIC image drawn in-process, shared by the unit and UI tests.
enum HEICFixture {
    static let size = CGSize(width: 48, height: 32)

    static func make() throws -> Data {
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let image = UIGraphicsImageRenderer(size: size, format: format).image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(origin: .zero, size: size))
            UIColor.systemOrange.setFill()
            context.fill(CGRect(x: 8, y: 8, width: 16, height: 16))
        }
        return try XCTUnwrap(image.heicData(), "HEIC encoding is unavailable here")
    }

    /// The ISO-BMFF `ftyp` box's major brand, e.g. "heic"; nil when the bytes are not that container.
    static func brand(_ data: Data) -> String? {
        let bytes = [UInt8](data.prefix(12))
        guard bytes.count == 12, String(bytes: bytes[4..<8], encoding: .ascii) == "ftyp" else { return nil }
        return String(bytes: bytes[8..<12], encoding: .ascii)
    }
}
