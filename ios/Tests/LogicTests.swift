import XCTest
@testable import Hive

final class LanguageChoiceTests: XCTestCase {
    /// Live words carry no confidence, so they never change the language.
    func testLiveTextNeverSwitches() {
        var choice = LanguageChoice(languages: 2, first: 0)
        choice.heard(0, text: "What if I", isFinal: false)
        choice.heard(1, text: "Por favor, abre el proyecto", isFinal: false)
        XCTAssertEqual(choice.shown, 0)
        XCTAssertEqual(choice.text, "What if I")
    }

    /// The numbers measured with a Spanish voice: Spanish 0.93, English 0.15.
    func testFirstSettledTextSwitchesOnce() {
        var choice = LanguageChoice(languages: 2, first: 0)
        choice.heard(1, text: "Hola, necesito que revises el proyecto", sure: [(38, 0.93)], isFinal: true)
        XCTAssertEqual(choice.shown, 1, "the shown one has no confidence yet and the other is good")
        choice.heard(0, text: "Hola Necesito", sure: [(13, 0.15)], isFinal: true)
        choice.heard(0, text: " this was", isFinal: false)
        XCTAssertEqual(choice.shown, 1)
        XCTAssertEqual(choice.text, "Hola, necesito que revises el proyecto")
    }

    func testAWeakOtherLanguageDoesNotTakeOverAlone() {
        var choice = LanguageChoice(languages: 2, first: 0)
        choice.heard(1, text: "Please Open The Begin", sure: [(21, 0.39)], isFinal: true)
        XCTAssertEqual(choice.shown, 0)
        choice.heard(0, text: "Please open the project", sure: [(23, 0.85)], isFinal: true)
        XCTAssertEqual(choice.shown, 0)
    }

    func testCloseScoresKeepTheShownLanguageUntilTheEnd() {
        var choice = LanguageChoice(languages: 2, first: 0)
        choice.heard(0, text: "ok", sure: [(2, 0.70)], isFinal: true)
        choice.heard(1, text: "ok", sure: [(2, 0.80)], isFinal: true)
        XCTAssertEqual(choice.shown, 0, "0.10 ahead is inside the margin")
        choice.finish()
        XCTAssertEqual(choice.shown, 1, "at the end the higher average wins")
    }

    func testSettledTextIsKeptAndLiveTextReplaced() {
        var choice = LanguageChoice(languages: 1, first: 0)
        choice.heard(0, text: "one", isFinal: false)
        choice.heard(0, text: "one two.", sure: [(8, 0.9)], isFinal: true)
        choice.heard(0, text: " three", isFinal: false)
        choice.heard(0, text: " three four", isFinal: false)
        XCTAssertEqual(choice.text, "one two. three four")
    }

    func testAverageIsWeightedByLength() {
        var choice = LanguageChoice(languages: 1, first: 0)
        choice.heard(0, text: "aaaaaaaaab", sure: [(9, 1.0), (1, 0.0)], isFinal: true)
        XCTAssertEqual(choice.readings[0].confidence ?? 0, 0.9, accuracy: 0.0001)
    }
}

final class AddressTests: XCTestCase {
    func testANameGetsHttpAndThePort() {
        XCTAssertEqual(Addresses.normal("my-mac.local", port: "8375"), "http://my-mac.local:8375")
        XCTAssertEqual(Addresses.normal(" 10.0.0.2 ", port: "8375"), "http://10.0.0.2:8375")
    }

    func testAWholeAddressIsKept() {
        XCTAssertEqual(Addresses.normal("http://my-mac.local:9000/", port: "8375"), "http://my-mac.local:9000")
        XCTAssertEqual(Addresses.normal("https://hive.example", port: "8375"), "https://hive.example")
        XCTAssertEqual(Addresses.normal("http://my-mac.local:9000/board?x=1", port: "8375"), "http://my-mac.local:9000")
    }

    func testWhatIsNotAnAddressIsDropped() {
        XCTAssertEqual(Addresses.normal("", port: "8375"), "")
        XCTAssertEqual(Addresses.normal("ftp://my-mac.local", port: "8375"), "")
        XCTAssertEqual(Addresses.normal("two words", port: "8375"), "")
    }
}

final class HintTests: XCTestCase {
    func testOnlyProjectsThatAreNotArchived() {
        let json = """
        [{"key":"hive","display_name":"Hive","archived":false,"emoji":"x","worktrees":[]},
         {"key":"old","display_name":"Old One","archived":true},
         {"key":"plain","display_name":"plain"}]
        """
        XCTAssertEqual(Hive.projectNames(from: Data(json.utf8)), ["Hive", "hive", "plain"])
    }

    func testAnAnswerThatIsNotTheListGivesNoHints() {
        XCTAssertEqual(Hive.projectNames(from: Data("<html>".utf8)), [])
    }
}

final class PageColourTests: XCTestCase {
    @MainActor func testCssColour() {
        XCTAssertEqual(HivePage.rgb("rgb(255, 0, 51)"), [1, 0, 0.2])
        XCTAssertNil(HivePage.rgb("rgba(0, 0, 0, 0)"))
        XCTAssertNil(HivePage.rgb("transparent"))
    }
}
