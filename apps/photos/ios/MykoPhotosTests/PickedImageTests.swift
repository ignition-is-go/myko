import UIKit
import XCTest
@testable import MykoPhotos

final class PickedImageTests: XCTestCase {
    func testHEICBecomesJPEGOfTheSameSize() throws {
        let heic = try HEICFixture.make()
        let brand = try XCTUnwrap(HEICFixture.brand(heic), "the fixture should be an ftyp container")
        XCTAssertTrue(["heic", "heix", "mif1"].contains(brand), "the fixture's brand is \(brand), not HEIC")

        let (out, ext) = try XCTUnwrap(PickedImage.decodable(heic))
        XCTAssertEqual(ext, "jpg")
        XCTAssertEqual([UInt8](out.prefix(3)), [0xFF, 0xD8, 0xFF], "the output should start with the JPEG magic")
        let decoded = try XCTUnwrap(UIImage(data: out))
        XCTAssertEqual(decoded.size.width * decoded.scale, HEICFixture.size.width)
        XCTAssertEqual(decoded.size.height * decoded.scale, HEICFixture.size.height)
    }

    func testPNGAndJPEGPassThroughUnchanged() throws {
        let image = try XCTUnwrap(UIImage(data: HEICFixture.make()))
        let png = try XCTUnwrap(image.pngData())
        let jpeg = try XCTUnwrap(image.jpegData(compressionQuality: 0.8))
        XCTAssertEqual(PickedImage.decodable(png)?.0, png)
        XCTAssertEqual(PickedImage.decodable(png)?.1, "png")
        XCTAssertEqual(PickedImage.decodable(jpeg)?.0, jpeg)
        XCTAssertEqual(PickedImage.decodable(jpeg)?.1, "jpg")
        XCTAssertNil(PickedImage.decodable(Data("not an image".utf8)))
    }
}
