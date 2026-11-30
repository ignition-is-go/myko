import XCTest

/// Driven by test-sim.sh, which starts a Mac-native headless laptop node in the same mesh dir first.
final class PhoneNodeUITests: XCTestCase {
    private var env: [String: String] { ProcessInfo.processInfo.environment }

    override func setUpWithError() throws {
        continueAfterFailure = false
    }

    private func shoot(_ app: XCUIApplication, _ name: String) {
        let shot = app.screenshot()
        let attachment = XCTAttachment(screenshot: shot)
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
        if let dir = env["PHOTOS_SCREENSHOT_DIR"] {
            try? shot.pngRepresentation.write(to: URL(fileURLWithPath: dir).appendingPathComponent("\(name).png"))
        }
    }

    private func waitForFile(_ url: URL, timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if FileManager.default.fileExists(atPath: url.path) { return true }
            Thread.sleep(forTimeInterval: 0.25)
        }
        return false
    }

    private func waitForThumbnail(_ photo: XCUIElement, timeout: TimeInterval) {
        expectation(for: NSPredicate(format: "NOT (label CONTAINS 'no thumbnail')"), evaluatedWith: photo)
        waitForExpectations(timeout: timeout)
    }

    private func waitForStatus(_ app: XCUIApplication, containing text: String, timeout: TimeInterval) {
        let status = app.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
        XCTAssertTrue(status.waitForExistence(timeout: timeout), "the status should say \(text)")
    }

    private func newAlbum(_ app: XCUIApplication, _ name: String) -> XCUIElement {
        app.buttons["new-album"].firstMatch.tap()
        // NOTE(ts): SwiftUI does not carry identifiers into alert fields, so the alert is queried by its parts.
        let title = app.alerts.textFields.firstMatch
        XCTAssertTrue(title.waitForExistence(timeout: 10))
        title.tap()
        title.typeText(name)
        app.alerts.buttons["Create"].firstMatch.tap()
        let album = app.buttons["album-\(name)"].firstMatch
        XCTAssertTrue(album.waitForExistence(timeout: 20))
        return album
    }

    func testPhoneLinksLaptopAndLaptopReceivesPhonePhoto() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launch()

        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))
        shoot(app, "01-launched")

        app.buttons["peers"].firstMatch.tap()
        let link = app.buttons["link-laptop"].firstMatch
        XCTAssertTrue(link.waitForExistence(timeout: 20), "laptop.peer should be listed")
        shoot(app, "02-peers-before-link")
        link.tap()
        XCTAssertTrue(app.buttons["unlink-laptop"].firstMatch.waitForExistence(timeout: 20))
        let machine = app.staticTexts["machine-laptop"].firstMatch
        XCTAssertTrue(machine.waitForExistence(timeout: 20), "the laptop's own record should reach the phone")
        XCTAssertTrue(machine.label.hasSuffix("cached"), "the laptop says how much it keeps: \(machine.label)")
        shoot(app, "03-linked-laptop")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        // NOTE(ts): the script shares Holiday with the phone once phone.peer exists; a link alone copies nothing.
        let watch = app.buttons["watch-Holiday"].firstMatch
        XCTAssertTrue(watch.waitForExistence(timeout: 60), "the laptop's shared album should be offered")
        XCTAssertFalse(app.buttons["album-Holiday"].exists, "an offered album is not copied before it is watched")
        shoot(app, "04-laptop-album-offered")
        watch.tap()
        let holiday = app.buttons["album-Holiday"].firstMatch
        XCTAssertTrue(holiday.waitForExistence(timeout: 60), "the watched album should copy to the phone")
        holiday.tap()
        let laptopPhoto = app.buttons["photo-sample-3-forest"].firstMatch
        XCTAssertTrue(laptopPhoto.waitForExistence(timeout: 60), "the laptop's photo should copy to the phone")
        waitForThumbnail(laptopPhoto, timeout: 60)
        XCTAssertFalse(
            app.buttons["share-laptop"].exists,
            "an album the laptop shared is not offered for sharing back"
        )
        shoot(app, "05-laptop-album-on-phone")
        laptopPhoto.tap()
        let caption = app.textFields["caption-field"].firstMatch
        XCTAssertTrue(caption.waitForExistence(timeout: 10))
        shoot(app, "06-laptop-photo-on-phone")
        // NOTE(ts): the laptop shared once and the phone watched once, so this change must reach the laptop.
        caption.tap()
        caption.typeText(" edited on phone")
        app.buttons["save-caption"].firstMatch.tap()
        let mesh = URL(fileURLWithPath: meshDir)
        try Data().write(to: mesh.appendingPathComponent("phone-captioned"))
        XCTAssertTrue(
            waitForFile(mesh.appendingPathComponent("laptop-has-phone-caption"), timeout: 120),
            "the laptop should receive the phone's caption with nothing shared back"
        )
        shoot(app, "06b-laptop-received-phone-caption")
        app.navigationBars.buttons.element(boundBy: 0).tap()
        app.navigationBars.buttons.element(boundBy: 0).tap()

        newAlbum(app, "Phone shots").tap()
        XCTAssertTrue(app.buttons["pick-photo"].firstMatch.waitForExistence(timeout: 10), "the photo picker button")
        app.buttons["add-sample"].firstMatch.tap()
        let phonePhoto = app.buttons["photo-sample-1-dunes"].firstMatch
        XCTAssertTrue(phonePhoto.waitForExistence(timeout: 20))
        // NOTE(ts): the phone is the only node offering work on its own album, so it makes the thumbnail itself.
        waitForThumbnail(phonePhoto, timeout: 60)
        shoot(app, "07-phone-made-thumbnail")

        let share = app.buttons["share-laptop"].firstMatch
        XCTAssertTrue(share.waitForExistence(timeout: 10), "the album offers to share with the linked laptop")
        share.tap()
        waitForStatus(app, containing: "shared", timeout: 20)
        shoot(app, "08-phone-album-shared")

        // NOTE(ts): the app must stay up while the laptop watches the phone's album and pulls it.
        try Data().write(to: mesh.appendingPathComponent("phone-added"))
        XCTAssertTrue(
            waitForFile(mesh.appendingPathComponent("laptop-has-phone-photo"), timeout: 180),
            "the laptop should receive the phone's photo"
        )
        shoot(app, "09-after-laptop-received")
    }

    /// Separate from the federation test so a flake in the system picker cannot fail it.
    func testPickPhotoFromLibrary() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launch()
        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))

        newAlbum(app, "Picked").tap()

        app.buttons["pick-photo"].firstMatch.tap()
        // NOTE(ts): the picker is out of process; its grid cells surface as images in the app's tree.
        let first = app.images.matching(NSPredicate(format: "label BEGINSWITH 'Photo'")).firstMatch
        XCTAssertTrue(first.waitForExistence(timeout: 20), "the picker should list the simulator's sample photos")
        shoot(app, "10-photo-picker")
        // NOTE(ts): the remote picker's cells report not hittable, so the tap goes to the cell's centre.
        first.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 30), "the picked photo should join the album")
        shoot(app, "11-picked-photo-in-album")
    }

    /// A real HEIC file goes through `addPicked` into an album; the Rust side must take it and make its thumbnail.
    func testPickedHEICFileJoinsAlbumAndGetsThumbnail() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let pickDir = try XCTUnwrap(env["PHOTOS_PICK_DIR"], "run through test-sim.sh, which sets PHOTOS_PICK_DIR")
        let heic = try HEICFixture.make()
        XCTAssertEqual(HEICFixture.brand(heic), "heic")
        let file = URL(fileURLWithPath: pickDir).appendingPathComponent("fixture.heic")
        try heic.write(to: file)

        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launchEnvironment["PHOTOS_PICK_FILE"] = file.path
        app.launch()
        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))

        newAlbum(app, "HEIC").tap()

        app.buttons["pick-file"].firstMatch.tap()
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 30), "the converted HEIC should join the album")
        waitForThumbnail(picked, timeout: 60)
        shoot(app, "12-heic-photo-with-thumbnail")
    }

    /// Lan mode with no shared folder: the phone links a Mac-native `--network lan` node by its pasted address,
    /// and that node shares with the phone by the address the Peers screen shows.
    func testPhoneLinksLanNodeByPastedAddress() throws {
        guard let address = env["PHOTOS_LAN_ADDRESS"], let lanDir = env["PHOTOS_LAN_DIR"] else {
            throw XCTSkip("test-sim.sh sets PHOTOS_LAN_ADDRESS and PHOTOS_LAN_DIR for the lan node")
        }
        let lan = URL(fileURLWithPath: lanDir)
        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = lan.appendingPathComponent("phone").path
        app.launchEnvironment["PHOTOS_NETWORK"] = "lan"
        app.launch()
        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))

        app.buttons["peers"].firstMatch.tap()
        let own = app.staticTexts["own-address"].firstMatch
        expectation(for: NSPredicate(format: "label BEGINSWITH 'myko1:'"), evaluatedWith: own)
        waitForExpectations(timeout: 20)
        let phoneAddress = own.label
        let field = app.textFields["address-field"].firstMatch
        XCTAssertTrue(field.waitForExistence(timeout: 10))
        field.tap()
        field.typeText(address)
        app.buttons["link-address"].firstMatch.tap()
        let reply = app.staticTexts["peer-status"].firstMatch
        XCTAssertTrue(reply.waitForExistence(timeout: 30), "link should reply")
        expectation(for: NSPredicate(format: "label BEGINSWITH 'linked '"), evaluatedWith: reply)
        waitForExpectations(timeout: 30)
        XCTAssertTrue(reply.label.hasPrefix("linked "), "link replied: \(reply.label)")
        shoot(app, "13-lan-linked-by-address")
        // NOTE(ts): the script reads the phone's address from this file and shares Far with it.
        try phoneAddress.write(to: lan.appendingPathComponent("phone-address"), atomically: true, encoding: .utf8)
        app.navigationBars.buttons.element(boundBy: 0).tap()

        let watch = app.buttons["watch-Far"].firstMatch
        XCTAssertTrue(watch.waitForExistence(timeout: 90), "the lan node's shared album should be offered")
        watch.tap()
        let far = app.buttons["album-Far"].firstMatch
        XCTAssertTrue(far.waitForExistence(timeout: 90), "the watched album should copy to the phone")
        far.tap()
        let farPhoto = app.buttons["photo-sample-2-lake"].firstMatch
        XCTAssertTrue(farPhoto.waitForExistence(timeout: 60))
        waitForThumbnail(farPhoto, timeout: 60)
        shoot(app, "14-lan-album-on-phone")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        newAlbum(app, "Near").tap()
        app.buttons["add-sample"].firstMatch.tap()
        XCTAssertTrue(app.buttons["photo-sample-1-dunes"].firstMatch.waitForExistence(timeout: 20))
        let share = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'share-'")).firstMatch
        XCTAssertTrue(share.waitForExistence(timeout: 10), "the album offers to share with the linked lan node")
        share.tap()
        waitForStatus(app, containing: "shared", timeout: 20)
        try Data().write(to: lan.appendingPathComponent("phone-shared"))
        XCTAssertTrue(
            waitForFile(lan.appendingPathComponent("lan-has-phone-photo"), timeout: 180),
            "the lan node should receive the phone's photo"
        )
        shoot(app, "15-after-lan-node-received")
    }
}
