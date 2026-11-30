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

    /// The phone becomes another device of the person the laptop acts for. Nothing is shared in this test.
    func testPhoneJoinsLaptopAndTheyReachEachOthersAlbumsWithNothingShared() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let mesh = URL(fileURLWithPath: meshDir)
        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launch()

        XCTAssertTrue(app.staticTexts["node-banner"].firstMatch.waitForExistence(timeout: 20))
        XCTAssertTrue(
            app.staticTexts["me-explainer"].firstMatch.waitForExistence(timeout: 20),
            "a new phone acts for nobody and says so"
        )
        let joinLaptop = app.buttons["me-join-laptop"].firstMatch
        XCTAssertTrue(joinLaptop.waitForExistence(timeout: 20), "the laptop that started here is offered unlinked")
        shoot(app, "01-launched")

        app.buttons["peers"].firstMatch.tap()
        let linkTV = app.buttons["link-tv"].firstMatch
        XCTAssertTrue(linkTV.waitForExistence(timeout: 20), "tv.peer names a node that is gone")
        linkTV.tap()
        // NOTE(ts): the list builds rows only as they scroll into view, and the tv's row sits below the fold.
        app.swipeUp()
        let neverReached = app.staticTexts["contact-tv"].firstMatch
        XCTAssertTrue(neverReached.waitForExistence(timeout: 20), "a linked node that never answered says so")
        XCTAssertEqual(neverReached.label, "never reached")
        XCTAssertEqual(app.staticTexts["reach-tv"].firstMatch.label, "away")
        shoot(app, "02a-stale-peer-never-reached")
        let link = app.buttons["link-laptop"].firstMatch
        XCTAssertTrue(link.waitForExistence(timeout: 20), "laptop.peer should be listed")
        shoot(app, "02-peers-before-link")
        link.tap()
        XCTAssertTrue(app.buttons["unlink-laptop"].firstMatch.waitForExistence(timeout: 20))
        let whose = app.staticTexts["whose-laptop"].firstMatch
        expectation(for: NSPredicate(format: "label CONTAINS 'Ada'"), evaluatedWith: whose)
        waitForExpectations(timeout: 30)
        XCTAssertFalse(
            app.staticTexts["machine-laptop"].exists,
            "a node of another principal is not told what the laptop runs on"
        )
        shoot(app, "03-linked-laptop")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        XCTAssertFalse(app.buttons["album-Holiday"].exists, "a link alone lists nothing")
        let join = app.buttons["me-join-laptop"].firstMatch
        XCTAssertTrue(join.waitForExistence(timeout: 20), "the phone offers the linked laptop")
        expectation(for: NSPredicate(format: "label == 'The same person as laptop'"), evaluatedWith: join)
        waitForExpectations(timeout: 20)
        XCTAssertFalse(app.buttons["me-join-tv"].exists, "a linked node that is away is not offered")
        shoot(app, "03a-whose-offers")
        join.tap()
        let question = app.staticTexts["picked-question"].firstMatch
        XCTAssertTrue(question.waitForExistence(timeout: 20), "picking a device asks before anything is sent")
        expectation(for: NSPredicate(format: "label BEGINSWITH 'laptop belongs to Ada. Is this '"), evaluatedWith: question)
        waitForExpectations(timeout: 20)
        shoot(app, "03b-picked-confirm")
        app.buttons["picked-no"].firstMatch.tap()
        XCTAssertTrue(join.waitForExistence(timeout: 20), "no goes back to the choice")
        // NOTE(ts): the script has the laptop say the phone is Ada's once this file exists; the phone has asked nothing.
        try Data().write(to: mesh.appendingPathComponent("phone-asked"))
        let word = app.staticTexts["vouched-laptop"].firstMatch
        XCTAssertTrue(word.waitForExistence(timeout: 60), "the laptop's word shows on the phone")
        XCTAssertTrue(word.label.hasPrefix("laptop says this ") && word.label.hasSuffix(" belongs to Ada. Is that right?"),
                      word.label)
        shoot(app, "03c-incoming-prompt")
        app.buttons["vouched-yes-laptop"].firstMatch.tap()
        let me = app.staticTexts["me-name"].firstMatch
        XCTAssertTrue(me.waitForExistence(timeout: 60), "saying yes makes the phone Ada's")
        XCTAssertTrue(me.label.hasPrefix("Ada"), "the phone acts for the laptop's person: \(me.label)")
        XCTAssertFalse(app.staticTexts["me-explainer"].exists)
        XCTAssertFalse(app.staticTexts["join-state"].exists, "nothing still says the phone is waiting")
        XCTAssertFalse(
            app.staticTexts.matching(NSPredicate(format: "label CONTAINS[c] 'asked'")).firstMatch.exists,
            "no stale asked status stays after joining"
        )

        let holiday = app.buttons["album-Holiday"].firstMatch
        XCTAssertTrue(holiday.waitForExistence(timeout: 60), "the laptop's album is listed with nothing shared")
        let watch = app.buttons["watch-Holiday"].firstMatch
        XCTAssertTrue(watch.waitForExistence(timeout: 20), "a listed album is kept only when the phone chooses")
        XCTAssertTrue(
            holiday.label.contains("Yours · not kept on this device yet"),
            "a listed album says whose it is and that its photos are not here: \(holiday.label)"
        )
        shoot(app, "04-joined-album-listed")

        app.buttons["peers"].firstMatch.tap()
        let machine = app.staticTexts["machine-laptop"].firstMatch
        XCTAssertTrue(machine.waitForExistence(timeout: 30), "a device of the same person describes itself")
        XCTAssertTrue(machine.label.hasSuffix("cached"), "the laptop says how much it keeps: \(machine.label)")
        XCTAssertEqual(app.staticTexts["whose-laptop"].firstMatch.label, "yours")
        shoot(app, "04b-laptop-is-mine")
        app.swipeUp()
        app.buttons["unlink-tv"].firstMatch.tap()
        XCTAssertTrue(app.buttons["link-tv"].firstMatch.waitForExistence(timeout: 20), "one tap unlinks a stale peer")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        watch.tap()
        expectation(for: NSPredicate(format: "label CONTAINS 'Yours · 1 photo on this device'"), evaluatedWith: holiday)
        waitForExpectations(timeout: 60)
        shoot(app, "04c-joined-album-kept")
        holiday.tap()
        let laptopPhoto = app.buttons["photo-sample-3-forest"].firstMatch
        XCTAssertTrue(laptopPhoto.waitForExistence(timeout: 60), "the laptop's photo should copy to the phone")
        waitForThumbnail(laptopPhoto, timeout: 60)
        XCTAssertEqual(
            app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'share-'")).count, 0,
            "a person's own devices are never offered for sharing"
        )
        shoot(app, "05-laptop-album-on-phone")
        laptopPhoto.tap()
        let caption = app.textFields["caption-field"].firstMatch
        XCTAssertTrue(caption.waitForExistence(timeout: 10))
        shoot(app, "06-laptop-photo-on-phone")
        // NOTE(ts): both act for one person and both watch the album, so this change must reach the laptop.
        caption.tap()
        caption.typeText(" edited on phone")
        app.buttons["save-caption"].firstMatch.tap()
        try Data().write(to: mesh.appendingPathComponent("phone-captioned"))
        XCTAssertTrue(
            waitForFile(mesh.appendingPathComponent("laptop-has-phone-caption"), timeout: 120),
            "the laptop should receive the phone's caption with nothing shared"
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

        XCTAssertEqual(
            app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'share-'")).count, 0,
            "the phone's own album needs no sharing to reach the laptop"
        )
        shoot(app, "08-phone-album-not-shared")

        // NOTE(ts): the app must stay up while the laptop, which already lists the album, watches and pulls it.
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

    /// Lan mode with no shared folder: the phone links a friend's Mac-native `--network lan` node by its pasted
    /// address. Each acts for a different person, so each album crosses by a share that names the other person.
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

        // NOTE(ts): a share names a person, so the phone says who it is for before anyone shares with it.
        app.buttons["me-new"].firstMatch.tap()
        let name = app.alerts.textFields.firstMatch
        XCTAssertTrue(name.waitForExistence(timeout: 10))
        name.tap()
        name.typeText("Ada")
        app.alerts.buttons["Start"].firstMatch.tap()
        let me = app.staticTexts["me-name"].firstMatch
        XCTAssertTrue(me.waitForExistence(timeout: 20), "the phone acts for the person it started")
        XCTAssertTrue(me.label.hasPrefix("Ada"), "\(me.label)")
        shoot(app, "12b-phone-started-a-person")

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
        XCTAssertTrue(
            app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'unlink-'")).firstMatch
                .waitForExistence(timeout: 20),
            "the pasted node is listed as linked"
        )
        // NOTE(ts): the build host also runs a real node called home-box, so Nearby may rightly list one by that
        // name; the phone crate's test proves a linked node leaves Nearby.
        shoot(app, "13a-linked-not-nearby")
        // NOTE(ts): the script reads the phone's address from this file and shares Far with it.
        try phoneAddress.write(to: lan.appendingPathComponent("phone-address"), atomically: true, encoding: .utf8)
        app.navigationBars.buttons.element(boundBy: 0).tap()

        let watch = app.buttons["watch-Far"].firstMatch
        XCTAssertTrue(watch.waitForExistence(timeout: 90), "the lan node's shared album should be offered")
        XCTAssertTrue(
            app.staticTexts["from Grace"].firstMatch.exists,
            "the offer names the person who shared, not a node"
        )
        shoot(app, "13b-offered-by-a-friend")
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
