import XCTest

/// Drives the app in the simulator against a real `hive web` (docs/ios-app.md says how to
/// start one). The microphone is replaced by a stand-in that "hears" a fixed sentence, so
/// this checks the page and the bridge, not the recogniser.
///
///   TEST_RUNNER_HIVE_BASE=http://127.0.0.1:<port> xcodebuild test …
final class HiveUITests: XCTestCase {
    private let heard = "hello from the app"

    private func launch(base: String, hearing: String? = nil) -> XCUIApplication {
        let app = XCUIApplication()
        app.launchEnvironment["HIVE_BASE"] = base
        app.launchEnvironment["HIVE_FAKE_DICTATION"] = hearing ?? heard
        app.launch()
        return app
    }

    private func shot(_ name: String) {
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    func testDictationFillsTheBoxAfterWhatIsThere() throws {
        guard let base = ProcessInfo.processInfo.environment["HIVE_BASE"] else {
            throw XCTSkip("set TEST_RUNNER_HIVE_BASE to a running hive web")
        }
        let app = launch(base: base)
        let web = app.webViews.firstMatch
        XCTAssertTrue(web.waitForExistence(timeout: 20), "the dashboard loads")

        // The app's own button in the page's header: the bridge was found.
        XCTAssertTrue(web.buttons["App settings"].waitForExistence(timeout: 20))
        shot("1-list")

        // Open the first conversation.
        let row = web.staticTexts.matching(NSPredicate(format: "label CONTAINS 'uitest'")).firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 20), "the test's conversation is listed")
        row.tap()

        // A button with aria-pressed is a switch to the accessibility tree.
        let mic = web.switches["Dictate"]
        XCTAssertTrue(mic.waitForExistence(timeout: 10), "the mic button is shown inside the app")
        let box = web.textViews.firstMatch
        box.tap()
        // On a simulator that has just booted, keys typed before the keyboard is up are lost.
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 20))
        box.typeText("already here")
        shot("2-before")

        mic.tap()
        let half = String(heard.prefix(heard.count / 2))
        expectation(for: NSPredicate(format: "value == %@", "already here " + half), evaluatedWith: box)
        expectation(for: NSPredicate(format: "value == '1'"), evaluatedWith: mic)
        waitForExpectations(timeout: 10)
        shot("3-listening")

        mic.tap()
        expectation(for: NSPredicate(format: "value == %@", "already here " + heard), evaluatedWith: box)
        expectation(for: NSPredicate(format: "value == '0'"), evaluatedWith: mic)
        waitForExpectations(timeout: 10)
        shot("4-after")

        // A second recording goes after the first one's text, and typing ends it.
        mic.tap()
        expectation(for: NSPredicate(format: "value == '1'"), evaluatedWith: mic)
        expectation(
            for: NSPredicate(format: "value == %@", "already here " + heard + " " + half), evaluatedWith: box)
        waitForExpectations(timeout: 10)
        box.tap()
        box.typeText("!")
        expectation(for: NSPredicate(format: "value == '0'"), evaluatedWith: mic)
        // The tap puts the caret somewhere in the text, so only look for the character.
        expectation(for: NSPredicate(format: "value CONTAINS '!'"), evaluatedWith: box)
        waitForExpectations(timeout: 10)
    }

    /// Dictated text is written by the page's script, which fires no `input` event: the box
    /// must grow all the same, or what was heard can't be read before it is sent.
    func testLongDictationGrowsTheBox() throws {
        guard let base = ProcessInfo.processInfo.environment["HIVE_BASE"] else {
            throw XCTSkip("set TEST_RUNNER_HIVE_BASE to a running hive web")
        }
        let long = String(repeating: "please check the failing deploy and tell me what broke ", count: 6)
            + "the end"
        let app = launch(base: base, hearing: long)
        let web = app.webViews.firstMatch
        let row = web.staticTexts.matching(NSPredicate(format: "label CONTAINS 'uitest'")).firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 30), "the test's conversation is listed")
        row.tap()
        let mic = web.switches["Dictate"]
        XCTAssertTrue(mic.waitForExistence(timeout: 10))
        let box = web.textViews.firstMatch
        let oneLine = box.frame.height

        mic.tap()
        expectation(for: NSPredicate(format: "value == '1'"), evaluatedWith: mic)
        waitForExpectations(timeout: 10)
        mic.tap()
        expectation(for: NSPredicate(format: "value == %@", long), evaluatedWith: box)
        waitForExpectations(timeout: 10)
        shot("7-long")
        XCTAssertGreaterThan(box.frame.height, oneLine * 2)
        XCTAssertLessThan(box.frame.height, oneLine * 3.3, "it stops at five lines")
        XCTAssertTrue(mic.isHittable)
    }

    func testNoHiveShowsTheRetryScreen() {
        let app = launch(base: "http://127.0.0.1:9") // nothing listens there
        XCTAssertTrue(app.staticTexts["Can't reach hive"].waitForExistence(timeout: 20))
        XCTAssertTrue(app.buttons["Try again"].exists)
        shot("5-unreachable")
        app.buttons["Addresses"].tap()
        XCTAssertTrue(app.buttons["Reload the page"].waitForExistence(timeout: 10))
        shot("6-settings")
    }
}
