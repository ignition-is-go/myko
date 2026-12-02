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

    private var isPhone: Bool { UIDevice.current.userInterfaceIdiom == .phone }

    /// Back to the album list: on iPhone a stack pops; on iPad the list stays beside what is open.
    private func backToList(_ app: XCUIApplication, levels: Int = 1) {
        let pops = isPhone ? levels : levels - 1
        for _ in 0..<max(pops, 0) { app.navigationBars.buttons.element(boundBy: 0).tap() }
    }

    private func closeWelcome(_ app: XCUIApplication) {
        let later = app.buttons["welcome-later"].firstMatch
        XCTAssertTrue(later.waitForExistence(timeout: 20))
        later.tap()
    }

    private func openAdvanced(_ app: XCUIApplication) {
        guard !app.textFields["address-field"].exists else { return }
        let advanced = app.buttons["advanced"].firstMatch
        if !advanced.waitForExistence(timeout: 5) { app.swipeUp() }
        advanced.tap()
        XCTAssertTrue(app.textFields["address-field"].firstMatch.waitForExistence(timeout: 10))
    }

    private func addMenu(_ app: XCUIApplication, _ item: String) {
        app.buttons["add-menu"].firstMatch.tap()
        let button = app.buttons[item].firstMatch
        XCTAssertTrue(button.waitForExistence(timeout: 10), "the add menu offers \(item)")
        button.tap()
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
            app.buttons["me-new"].firstMatch.waitForExistence(timeout: 20),
            "a new phone acts for nobody and asks whose it is"
        )
        let joinLaptop = app.buttons["me-join-laptop"].firstMatch
        XCTAssertTrue(joinLaptop.waitForExistence(timeout: 20), "the laptop that started here is offered unlinked")
        shoot(app, "01-welcome-choices")

        closeWelcome(app)
        shoot(app, "01b-empty-library")
        app.buttons["peers"].firstMatch.tap()
        openAdvanced(app)
        let linkTV = app.buttons["link-tv"].firstMatch
        XCTAssertTrue(linkTV.waitForExistence(timeout: 20), "tv.peer names a node that is gone")
        linkTV.tap()
        // NOTE(ts): the list builds rows only as they scroll into view, and the tv's row sits below the fold.
        let neverReached = app.staticTexts["contact-tv"].firstMatch
        XCTAssertTrue(neverReached.waitForExistence(timeout: 20), "a linked node that never answered says so")
        XCTAssertEqual(neverReached.label, "Never connected")
        XCTAssertEqual(app.staticTexts["reach-tv"].firstMatch.label, "Away")
        shoot(app, "02a-stale-peer-never-reached")
        let link = app.buttons["link-laptop"].firstMatch
        XCTAssertTrue(link.waitForExistence(timeout: 20), "laptop.peer should be listed")
        shoot(app, "02-peers-before-link")
        link.tap()
        let whose = app.staticTexts["whose-laptop"].firstMatch
        XCTAssertTrue(whose.waitForExistence(timeout: 20))
        expectation(for: NSPredicate(format: "label CONTAINS 'Ada'"), evaluatedWith: whose)
        waitForExpectations(timeout: 30)
        XCTAssertFalse(
            app.staticTexts["machine-laptop"].exists,
            "a node of another principal is not told what the laptop runs on"
        )
        shoot(app, "03-linked-laptop")
        backToList(app)

        XCTAssertFalse(app.buttons["album-Holiday"].exists, "a link alone lists nothing")
        app.buttons["open-welcome"].firstMatch.tap()
        let join = app.buttons["me-join-laptop"].firstMatch
        XCTAssertTrue(join.waitForExistence(timeout: 20), "the phone offers the linked laptop")
        expectation(for: NSPredicate(format: "label CONTAINS 'laptop' AND label CONTAINS \"Ada's\""), evaluatedWith: join)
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
        XCTAssertFalse(app.buttons["me-new"].exists, "the welcome screen closes once the phone is someone's")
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
            holiday.label.contains("Not on this"),
            "a listed album says its photos are not here: \(holiday.label)"
        )
        shoot(app, "04-joined-album-listed")

        app.buttons["peers"].firstMatch.tap()
        let machine = app.staticTexts["machine-laptop"].firstMatch
        XCTAssertTrue(machine.waitForExistence(timeout: 30), "a device of the same person describes itself")
        XCTAssertTrue(machine.label.hasSuffix("Keeps what you download"),
                      "the laptop says how much it keeps: \(machine.label)")
        XCTAssertEqual(app.staticTexts["whose-laptop"].firstMatch.label, "Yours")
        shoot(app, "04b-devices-laptop-is-mine")
        app.buttons["unlink-tv"].firstMatch.tap()
        openAdvanced(app)
        XCTAssertTrue(app.buttons["link-tv"].firstMatch.waitForExistence(timeout: 20), "one tap unlinks a stale peer")
        shoot(app, "04d-devices-advanced")
        app.buttons["developer"].firstMatch.tap()
        app.swipeUp()
        shoot(app, "04e-devices-developer")
        backToList(app)

        watch.tap()
        expectation(for: NSPredicate(format: "label CONTAINS '1 photo'"), evaluatedWith: holiday)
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
        backToList(app, levels: 2)

        newAlbum(app, "Phone shots").tap()
        shoot(app, "07a-empty-album")
        addMenu(app, "add-sample")
        addMenu(app, "add-sample")
        addMenu(app, "add-sample")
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
        // NOTE(ts): an earlier test may already have made this phone someone's, so the welcome is optional here.
        if app.buttons["welcome-later"].firstMatch.waitForExistence(timeout: 20) { closeWelcome(app) }
        XCTAssertTrue(app.buttons["new-album"].firstMatch.waitForExistence(timeout: 20))

        newAlbum(app, "Picked").tap()

        addMenu(app, "pick-photo")
        // NOTE(ts): the picker is out of process; its grid cells surface as images in the app's tree.
        let first = app.images.matching(NSPredicate(format: "label BEGINSWITH 'Photo'")).firstMatch
        XCTAssertTrue(first.waitForExistence(timeout: 20), "the picker should list the simulator's sample photos")
        shoot(app, "10-photo-picker")
        // NOTE(ts): the remote picker's cells report not hittable, so the tap goes to the cell's centre.
        first.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 90), "the picked photo should join the album")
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
        // NOTE(ts): an earlier test may already have made this phone someone's, so the welcome is optional here.
        if app.buttons["welcome-later"].firstMatch.waitForExistence(timeout: 20) { closeWelcome(app) }
        XCTAssertTrue(app.buttons["new-album"].firstMatch.waitForExistence(timeout: 20))

        newAlbum(app, "HEIC").tap()

        addMenu(app, "pick-file")
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 90), "the converted HEIC should join the album")
        waitForThumbnail(picked, timeout: 60)
        shoot(app, "12-heic-photo-with-thumbnail")
    }

    /// A camera-sized photo shows sharp in the grid and at full size in the detail view.
    /// NOTE(ts): named to run after the federation test, which needs a phone that has made nothing yet.
    func testSharpPhotoInGridAndAtFullSizeInDetail() throws {
        let meshDir = try XCTUnwrap(env["PHOTOS_MESH_DIR"], "run through test-sim.sh, which sets PHOTOS_MESH_DIR")
        let pickDir = try XCTUnwrap(env["PHOTOS_PICK_DIR"], "run through test-sim.sh, which sets PHOTOS_PICK_DIR")
        let file = URL(fileURLWithPath: pickDir).appendingPathComponent("camera.jpg")
        try cameraSizedJPEG().write(to: file)

        let app = XCUIApplication()
        app.launchEnvironment["PHOTOS_MESH_DIR"] = meshDir
        app.launchEnvironment["PHOTOS_PICK_FILE"] = file.path
        app.launch()
        if app.buttons["welcome-later"].firstMatch.waitForExistence(timeout: 20) { closeWelcome(app) }
        XCTAssertTrue(app.buttons["new-album"].firstMatch.waitForExistence(timeout: 20))

        newAlbum(app, "Sharp").tap()
        addMenu(app, "pick-file")
        let picked = app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH 'photo-picked-'")).firstMatch
        XCTAssertTrue(picked.waitForExistence(timeout: 90), "the camera-sized photo should join the album")
        waitForThumbnail(picked, timeout: 120)
        shoot(app, "13-sharp-grid")
        picked.tap()
        XCTAssertTrue(app.images["photo-full-size"].firstMatch.waitForExistence(timeout: 60),
                      "the detail view shows the original once it is decoded")
        shoot(app, "14-sharp-detail")
    }

    /// A 4032 x 3024 JPEG, as a 12 MP camera takes, with detail fine enough that upscaling shows as blur.
    private func cameraSizedJPEG() throws -> Data {
        let size = CGSize(width: 4032, height: 3024)
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let image = UIGraphicsImageRenderer(size: size, format: format).image { context in
            let colors = [UIColor.systemTeal.cgColor, UIColor.systemIndigo.cgColor] as CFArray
            let gradient = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors, locations: nil)!
            context.cgContext.drawLinearGradient(gradient, start: .zero, end: CGPoint(x: size.width, y: size.height),
                                                 options: [])
            UIColor.white.setStroke()
            for x in stride(from: 0, to: size.width, by: 24) {
                context.cgContext.stroke(CGRect(x: x, y: 0, width: 2, height: size.height / 3))
            }
            let attributes: [NSAttributedString.Key: Any] = [
                .font: UIFont.systemFont(ofSize: 56, weight: .semibold), .foregroundColor: UIColor.white,
            ]
            for row in 0..<16 {
                ("Myko Photos full size 4032 x 3024, line \(row)" as NSString)
                    .draw(at: CGPoint(x: 120, y: size.height / 3 + 40 + CGFloat(row) * 80), withAttributes: attributes)
            }
        }
        return try XCTUnwrap(image.jpegData(compressionQuality: 0.9))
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
        let new = app.buttons["me-new"].firstMatch
        XCTAssertTrue(new.waitForExistence(timeout: 20))
        new.tap()
        let name = app.textFields["me-name-field"].firstMatch
        XCTAssertTrue(name.waitForExistence(timeout: 10))
        name.tap()
        name.typeText("Ada")
        shoot(app, "12a-welcome-new-name")
        app.buttons["me-start"].firstMatch.tap()
        let me = app.staticTexts["me-name"].firstMatch
        XCTAssertTrue(me.waitForExistence(timeout: 20), "the phone acts for the person it started")
        XCTAssertTrue(me.label.hasPrefix("Ada"), "\(me.label)")
        shoot(app, "12b-phone-started-a-person")

        app.buttons["peers"].firstMatch.tap()
        openAdvanced(app)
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
        // NOTE(ts): rows are made only on screen, and nearby devices on the build host's network (a running Mac
        // app, an iPad) can push the linked row above the open Advanced section, so scroll back to the top.
        let whose = app.staticTexts.matching(NSPredicate(format: "identifier BEGINSWITH 'whose-'")).firstMatch
        let deadline = Date().addingTimeInterval(20)
        while !whose.exists && Date() < deadline {
            app.swipeDown()
            _ = whose.waitForExistence(timeout: 1)
        }
        XCTAssertTrue(whose.exists, "the pasted node is listed as connected")
        // NOTE(ts): the build host also runs a real node called home-box, so Nearby may rightly list one by that
        // name; the phone crate's test proves a linked node leaves Nearby.
        shoot(app, "13a-linked-not-nearby")
        // NOTE(ts): the script reads the phone's address from this file and shares Far with it.
        try phoneAddress.write(to: lan.appendingPathComponent("phone-address"), atomically: true, encoding: .utf8)
        backToList(app)

        let watch = app.buttons["watch-Far"].firstMatch
        XCTAssertTrue(watch.waitForExistence(timeout: 90), "the lan node's shared album should be offered")
        XCTAssertTrue(
            app.staticTexts.matching(NSPredicate(format: "label CONTAINS[c] 'Shared by Grace'")).firstMatch.exists,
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
        backToList(app)
        shoot(app, "14b-list-shared-and-mine")

        newAlbum(app, "Near").tap()
        addMenu(app, "add-sample")
        XCTAssertTrue(app.buttons["photo-sample-1-dunes"].firstMatch.waitForExistence(timeout: 20))
        let shareButton = app.buttons["album-share-button"].firstMatch
        XCTAssertTrue(shareButton.waitForExistence(timeout: 20), "the album offers to share with Grace")
        shareButton.tap()
        let share = app.buttons["share-Grace"].firstMatch
        XCTAssertTrue(share.waitForExistence(timeout: 10), "the share sheet lists the person, not a device")
        shoot(app, "14c-share-sheet")
        share.tap()
        XCTAssertTrue(
            app.descendants(matching: .any)["shared-Grace"].firstMatch.waitForExistence(timeout: 20),
            "the sheet says the album is shared"
        )
        shoot(app, "14d-shared-with-grace")
        app.buttons["Done"].firstMatch.tap()
        try Data().write(to: lan.appendingPathComponent("phone-shared"))
        XCTAssertTrue(
            waitForFile(lan.appendingPathComponent("lan-has-phone-photo"), timeout: 180),
            "the lan node should receive the phone's photo"
        )
        shoot(app, "15-after-lan-node-received")
    }
}
