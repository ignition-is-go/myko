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

    func testPhoneFollowsLaptopAndLaptopReceivesPhonePhoto() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launch()

        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))
        shoot(app, "01-launched")

        app.buttons["peers"].firstMatch.tap()
        let follow = app.buttons["follow-laptop"].firstMatch
        XCTAssertTrue(follow.waitForExistence(timeout: 20), "laptop.peer should be listed")
        shoot(app, "02-peers-before-follow")
        follow.tap()
        XCTAssertTrue(app.buttons["unfollow-laptop"].firstMatch.waitForExistence(timeout: 20))
        XCTAssertTrue(app.switches["copying-laptop"].firstMatch.waitForExistence(timeout: 5))
        shoot(app, "03-following-laptop")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        let holiday = app.buttons["album-Holiday"].firstMatch
        XCTAssertTrue(holiday.waitForExistence(timeout: 60), "the laptop's album should replicate to the phone")
        holiday.tap()
        let laptopPhoto = app.buttons["photo-sample-3-forest"].firstMatch
        XCTAssertTrue(laptopPhoto.waitForExistence(timeout: 60), "the laptop's photo should replicate to the phone")
        let thumbArrived = NSPredicate(format: "NOT (label CONTAINS 'no thumbnail')")
        expectation(for: thumbArrived, evaluatedWith: laptopPhoto)
        waitForExpectations(timeout: 60)
        shoot(app, "04-laptop-album-on-phone")
        laptopPhoto.tap()
        XCTAssertTrue(app.textFields["caption-field"].firstMatch.waitForExistence(timeout: 10))
        shoot(app, "05-laptop-photo-on-phone")
        app.navigationBars.buttons.element(boundBy: 0).tap()
        app.navigationBars.buttons.element(boundBy: 0).tap()

        app.buttons["new-album"].firstMatch.tap()
        // NOTE(ts): SwiftUI does not carry identifiers into alert fields, so the alert is queried by its parts.
        let title = app.alerts.textFields.firstMatch
        XCTAssertTrue(title.waitForExistence(timeout: 10))
        title.tap()
        title.typeText("Phone shots")
        app.alerts.buttons["Create"].firstMatch.tap()
        let phoneAlbum = app.buttons["album-Phone shots"].firstMatch
        XCTAssertTrue(phoneAlbum.waitForExistence(timeout: 20))
        phoneAlbum.tap()
        XCTAssertTrue(app.buttons["pick-photo"].firstMatch.waitForExistence(timeout: 10), "the photo picker button")
        app.buttons["add-sample"].firstMatch.tap()
        let phonePhoto = app.buttons["photo-sample-1-dunes"].firstMatch
        XCTAssertTrue(phonePhoto.waitForExistence(timeout: 20))
        XCTAssertTrue(phonePhoto.label.contains("no thumbnail"), "the phone's own photo starts without a thumbnail")
        shoot(app, "06-phone-album-with-photo")

        app.buttons["make-thumbnails"].firstMatch.tap()
        let made = app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'thumbs made'")).firstMatch
        XCTAssertTrue(made.waitForExistence(timeout: 30), "the thumbs reply should show")
        expectation(for: NSPredicate(format: "NOT (label CONTAINS 'no thumbnail')"), evaluatedWith: phonePhoto)
        waitForExpectations(timeout: 30)
        shoot(app, "07-phone-made-thumbnail")

        // NOTE(ts): the script follows the phone from the laptop now; the app must stay up while the laptop pulls.
        let mesh = URL(fileURLWithPath: meshDir)
        try Data().write(to: mesh.appendingPathComponent("phone-added"))
        XCTAssertTrue(
            waitForFile(mesh.appendingPathComponent("laptop-has-phone-photo"), timeout: 180),
            "the laptop should receive the phone's photo"
        )
        shoot(app, "08-after-laptop-received")
    }

    /// Separate from the federation test so a flake in the system picker cannot fail it.
    func testPickPhotoFromLibrary() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launch()
        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))

        app.buttons["new-album"].firstMatch.tap()
        let title = app.alerts.textFields.firstMatch
        XCTAssertTrue(title.waitForExistence(timeout: 10))
        title.tap()
        title.typeText("Picked")
        app.alerts.buttons["Create"].firstMatch.tap()
        let album = app.buttons["album-Picked"].firstMatch
        XCTAssertTrue(album.waitForExistence(timeout: 20))
        album.tap()

        app.buttons["pick-photo"].firstMatch.tap()
        // NOTE(ts): the picker is out of process; its grid cells surface as images in the app's tree.
        let first = app.images.matching(NSPredicate(format: "label BEGINSWITH 'Photo'")).firstMatch
        XCTAssertTrue(first.waitForExistence(timeout: 20), "the picker should list the simulator's sample photos")
        shoot(app, "09-photo-picker")
        // NOTE(ts): the remote picker's cells report not hittable, so the tap goes to the cell's centre.
        first.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 30), "the picked photo should join the album")
        shoot(app, "10-picked-photo-in-album")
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

        app.buttons["new-album"].firstMatch.tap()
        let title = app.alerts.textFields.firstMatch
        XCTAssertTrue(title.waitForExistence(timeout: 10))
        title.tap()
        title.typeText("HEIC")
        app.alerts.buttons["Create"].firstMatch.tap()
        let album = app.buttons["album-HEIC"].firstMatch
        XCTAssertTrue(album.waitForExistence(timeout: 20))
        album.tap()

        app.buttons["pick-file"].firstMatch.tap()
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 30), "the converted HEIC should join the album")
        app.buttons["make-thumbnails"].firstMatch.tap()
        expectation(for: NSPredicate(format: "NOT (label CONTAINS 'no thumbnail')"), evaluatedWith: picked)
        waitForExpectations(timeout: 30)
        shoot(app, "11-heic-photo-with-thumbnail")
    }

    /// Lan mode with no shared folder: the phone follows a Mac-native `--network lan` node by its pasted address,
    /// and that node follows the phone back by the address the Peers screen shows.
    func testPhoneFollowsLanNodeByPastedAddress() throws {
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
        app.buttons["follow-address"].firstMatch.tap()
        let reply = app.staticTexts["peer-status"].firstMatch
        XCTAssertTrue(reply.waitForExistence(timeout: 30), "follow-address should reply")
        expectation(for: NSPredicate(format: "label BEGINSWITH 'following '"), evaluatedWith: reply)
        waitForExpectations(timeout: 30)
        XCTAssertTrue(reply.label.hasPrefix("following "), "follow-address replied: \(reply.label)")
        shoot(app, "12-lan-followed-by-address")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        let far = app.buttons["album-Far"].firstMatch
        XCTAssertTrue(far.waitForExistence(timeout: 90), "the lan node's album should replicate to the phone")
        far.tap()
        let farPhoto = app.buttons["photo-sample-2-lake"].firstMatch
        XCTAssertTrue(farPhoto.waitForExistence(timeout: 60))
        expectation(for: NSPredicate(format: "NOT (label CONTAINS 'no thumbnail')"), evaluatedWith: farPhoto)
        waitForExpectations(timeout: 60)
        shoot(app, "13-lan-album-on-phone")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        app.buttons["new-album"].firstMatch.tap()
        let title = app.alerts.textFields.firstMatch
        XCTAssertTrue(title.waitForExistence(timeout: 10))
        title.tap()
        title.typeText("Near")
        app.alerts.buttons["Create"].firstMatch.tap()
        let near = app.buttons["album-Near"].firstMatch
        XCTAssertTrue(near.waitForExistence(timeout: 20))
        near.tap()
        app.buttons["add-sample"].firstMatch.tap()
        XCTAssertTrue(app.buttons["photo-sample-1-dunes"].firstMatch.waitForExistence(timeout: 20))

        // NOTE(ts): the script reads the phone's address from this file and follows it from the lan node.
        try phoneAddress.write(to: lan.appendingPathComponent("phone-address"), atomically: true, encoding: .utf8)
        XCTAssertTrue(
            waitForFile(lan.appendingPathComponent("lan-has-phone-photo"), timeout: 180),
            "the lan node should receive the phone's photo"
        )
        shoot(app, "14-after-lan-node-received")
    }
}
