import XCTest

/// Reading aloud with the iPhone's voice, in the simulator, against a real `hive web` that
/// has NO TTS host (docs/ios-app.md says how to start one). The voice really reads, with
/// its real timing, but at no volume: this checks the page, the bridge and the settings,
/// not how a voice sounds.
///
///   TEST_RUNNER_HIVE_BASE=http://127.0.0.1:<port> xcodebuild test …
final class VoiceUITests: XCTestCase {
    private func launch(base: String, arguments: [String] = []) -> XCUIApplication {
        let app = XCUIApplication()
        app.launchEnvironment["HIVE_BASE"] = base
        app.launchEnvironment["HIVE_FAKE_DICTATION"] = "hello from the app"
        app.launchEnvironment["HIVE_MUTE_VOICE"] = "1"
        app.launchArguments = arguments
        app.launch()
        return app
    }

    private func shot(_ name: String) {
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    /// The conversation's page, with the app's settings as given.
    private func openConversation(arguments: [String] = []) throws -> (XCUIApplication, XCUIElement) {
        guard let base = ProcessInfo.processInfo.environment["HIVE_BASE"] else {
            throw XCTSkip("set TEST_RUNNER_HIVE_BASE to a running hive web")
        }
        let app = launch(base: base, arguments: arguments)
        let web = app.webViews.firstMatch
        enter(web)
        return (app, web)
    }

    /// From the list into the test's conversation.
    private func enter(_ web: XCUIElement) {
        let row = web.staticTexts.matching(NSPredicate(format: "label CONTAINS 'uitest'")).firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 40), "the test's conversation is listed")
        // The list is drawn anew every second, and a tap that lands during that is lost.
        let open = web.switches["Dictate"]
        for _ in 0..<6 where !open.exists {
            if row.exists { row.tap() }
            _ = open.waitForExistence(timeout: 5)
        }
        XCTAssertTrue(open.exists, "the conversation is open")
    }

    /// A button of the page by a part of its label. The page's CSS writes some in capitals.
    private func button(_ web: XCUIElement, _ label: String) -> XCUIElement {
        web.buttons.matching(NSPredicate(format: "label CONTAINS[c] %@", label)).firstMatch
    }

    /// The hive web of this test has no TTS host, and its conversation's last reply mixes
    /// Spanish, English, a code block and a table. "Read Last" must be there all the same,
    /// read with the phone's voice, stop on a second tap, stop when the conversation is
    /// left, and come back by itself when the reply was read to its end.
    func testReadLastWithTheIPhoneVoiceNeedsNoServer() throws {
        // Launch arguments win over what an earlier run saved.
        let (_, web) = try openConversation(arguments: ["-readAloudOnPhone", "YES"])
        let read = button(web, "Read Last")
        let stop = button(web, "Stop")
        XCTAssertTrue(read.waitForExistence(timeout: 20), "the bar shows without the server's TTS")
        XCTAssertFalse(button(web, "TLDR").exists, "TLDR needs the server's summary")
        shot("7-read-last")

        read.tap()
        XCTAssertTrue(stop.waitForExistence(timeout: 5), "speaking")
        shot("8-speaking")
        stop.tap()
        XCTAssertTrue(read.waitForExistence(timeout: 5), "a second tap stops")

        // Leaving the conversation stops it: back in, the button is at rest.
        read.tap()
        XCTAssertTrue(stop.waitForExistence(timeout: 5))
        button(web, "arrow_back").tap()
        enter(web)
        XCTAssertTrue(read.waitForExistence(timeout: 10))
        XCTAssertFalse(stop.exists)

        // Read to the end: the app says when, after the last of several voices.
        read.tap()
        XCTAssertTrue(stop.waitForExistence(timeout: 5))
        sleep(3)
        XCTAssertTrue(stop.exists, "still reading after three seconds: it is a long reply")
        XCTAssertTrue(read.waitForExistence(timeout: 90), "the end of the reading puts the button back")

        // Dictation starting stops the voice; the voice never starts dictation.
        let mic = web.switches["Dictate"]
        XCTAssertEqual(mic.value as? String, "0", "reading aloud did not switch the microphone on")
        read.tap()
        XCTAssertTrue(stop.waitForExistence(timeout: 5))
        mic.tap()
        XCTAssertTrue(read.waitForExistence(timeout: 5), "a recording ends the reading")
        expectation(for: NSPredicate(format: "value == '1'"), evaluatedWith: mic)
        waitForExpectations(timeout: 10)
        // While it records, the voice refuses and says why.
        read.tap()
        XCTAssertTrue(web.staticTexts["Stop dictating first."].waitForExistence(timeout: 5))
        XCTAssertEqual(mic.value as? String, "1", "the recording goes on")
        mic.tap()
    }

    /// With the setting on "hive's server" and no TTS host, nothing can read: no bar.
    func testTheServerSettingLeavesThePageAsInSafari() throws {
        let (_, web) = try openConversation(arguments: ["-readAloudOnPhone", "NO"])
        sleep(2) // the page has asked the app for its setting by now
        XCTAssertFalse(button(web, "Read Last").exists)
        XCTAssertFalse(button(web, "TLDR").exists)
    }

    /// The settings sheet: switching who reads reaches the page at once, each language has
    /// a voice picker and a sample.
    func testTheVoiceSettings() throws {
        guard let base = ProcessInfo.processInfo.environment["HIVE_BASE"] else {
            throw XCTSkip("set TEST_RUNNER_HIVE_BASE to a running hive web")
        }
        let app = launch(base: base)
        let web = app.webViews.firstMatch
        let who = app.buttons.matching(NSPredicate(format: "label BEGINSWITH 'Read aloud with'")).firstMatch
        let samples = app.buttons.matching(NSPredicate(format: "label == 'Play sample'"))
        // The gear is in the header of the list.
        func choose(_ option: String) {
            XCTAssertTrue(web.buttons["App settings"].waitForExistence(timeout: 40))
            web.buttons["App settings"].tap()
            XCTAssertTrue(who.waitForExistence(timeout: 10))
            who.tap()
            app.buttons[option].firstMatch.tap()
        }
        // Whatever an earlier run left: start from the iPhone's voice.
        choose("iPhone voice")
        XCTAssertTrue(samples.firstMatch.waitForExistence(timeout: 5))
        XCTAssertEqual(samples.count, 2, "one per language")
        shot("9-voice-settings")
        samples.element(boundBy: 1).tap()
        app.buttons.matching(NSPredicate(format: "label BEGINSWITH 'Voice'")).firstMatch.tap()
        XCTAssertTrue(app.buttons.matching(
            NSPredicate(format: "label BEGINSWITH 'Best installed'")).firstMatch.waitForExistence(timeout: 10))
        XCTAssertGreaterThan(app.buttons.count, 2, "the installed voices are listed under it")
        shot("10-voices")
        app.navigationBars.buttons.firstMatch.tap()
        app.swipeUp()
        XCTAssertTrue(app.sliders["Speed"].waitForExistence(timeout: 5))
        XCTAssertTrue(app.staticTexts.matching(
            NSPredicate(format: "label CONTAINS 'Spoken Content > Voices'")).firstMatch.exists)
        shot("11-speed")
        app.buttons["Done"].tap()
        enter(web)
        XCTAssertTrue(button(web, "Read Last").waitForExistence(timeout: 10))

        button(web, "arrow_back").tap()
        choose("hive's server")
        XCTAssertFalse(samples.firstMatch.exists)
        app.buttons["Done"].tap()
        enter(web)
        sleep(1)
        XCTAssertFalse(button(web, "Read Last").exists, "the page was told, with no reload")

        button(web, "arrow_back").tap()
        choose("iPhone voice")
        app.buttons["Done"].tap()
        enter(web)
        XCTAssertTrue(button(web, "Read Last").waitForExistence(timeout: 10))
    }
}
