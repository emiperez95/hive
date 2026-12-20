import XCTest
@testable import Hive

final class SpeechCleaningTests: XCTestCase {
    func testMarksAreRemovedAndWordsKept() {
        XCTAssertEqual(
            SpeechText.clean("This is **bold**, *soft*, ~~gone~~ and `inline_code` with snake_case."),
            "This is bold, soft, gone and inline_code with snake_case.")
        XCTAssertEqual(SpeechText.clean("__Done__ and _fine_."), "Done and fine.")
        XCTAssertEqual(SpeechText.clean("2 * 3 * 4 stays"), "2 * 3 * 4 stays")
    }

    func testHeadingsAndListItemsAreSentencesOfTheirOwn() {
        let text = """
        ## What changed
        - first thing
        - [x] second thing.
        1. third: a list
        > quoted words
        """
        XCTAssertEqual(
            SpeechText.clean(text),
            "What changed.\n\nfirst thing.\n\nsecond thing.\n\nthird: a list.\n\nquoted words")
    }

    func testLinesOfOneParagraphAreJoinedAndRulesDropped() {
        XCTAssertEqual(SpeechText.clean("one\ntwo\n\n---\n\nthree"), "one two\n\nthree")
    }

    func testACodeBlockIsOnlyAnnounced() {
        let text = "Run this:\n```bash\ncargo test --all\nrm -rf /\n```\nThen look."
        XCTAssertEqual(SpeechText.clean(text), "Run this:\n\nCode block.\n\nThen look.")
        XCTAssertEqual(
            SpeechText.clean("Corré esto:\n```\nls\n```", tongue: .spanish),
            "Corré esto:\n\nBloque de código.")
        XCTAssertEqual(SpeechText.clean("```\nnever closed\nmore"), "Code block.", "an open block reads nothing")
    }

    func testLinksAndUrls() {
        XCTAssertEqual(
            SpeechText.clean("See [the PR](https://github.com/a/b/pull/3) and ![a chart](x.png)."),
            "See the PR and a chart.")
        XCTAssertEqual(
            SpeechText.clean("Open https://www.github.com/a/b/pull/3?x=1, then (http://my-mac.local:8375/board)."),
            "Open link to github.com, then (link to my-mac.local).")
        XCTAssertEqual(SpeechText.clean("Abrí https://example.org/x", tongue: .spanish), "Abrí enlace a example.org")
    }

    func testLongPathsKeepTheirLastPart() {
        XCTAssertEqual(
            SpeechText.clean("Edit `/Users/me/Projects/hive/src/serve/web.html` and src/serve/web.rs:120."),
            "Edit web.html and web.rs:120.")
        XCTAssertEqual(SpeechText.clean("and/or docs/web.md stay"), "and/or docs/web.md stay")
        XCTAssertEqual(SpeechText.clean("the folder src/common/ too"), "the folder common too")
    }

    func testASmallTableIsReadWithItsHeader() {
        let text = """
        | File | Lines |
        |------|:-----:|
        | `a.rs` | 10 |
        | b.rs | |
        """
        XCTAssertEqual(SpeechText.clean(text), "File: a.rs, Lines: 10.\n\nFile: b.rs.")
    }

    func testABigTableIsOnlyAnnounced() {
        let rows = (1...9).map { "| \($0) | x |" }.joined(separator: "\n")
        XCTAssertEqual(SpeechText.clean("| n | v |\n|---|---|\n\(rows)\n\nAfter."), "Table with 9 rows.\n\nAfter.")
        XCTAssertEqual(
            SpeechText.clean("| n | v |\n|---|---|\n\(rows)", tongue: .spanish), "Tabla con 9 filas.")
    }

    func testEmojiAndTagsAreNotRead() {
        XCTAssertEqual(SpeechText.clean("✅ Done<br>now 🚀 — 3 of 4, 100%"), "Done now — 3 of 4, 100%")
    }

    func testNothingToReadIsEmpty() {
        XCTAssertEqual(SpeechText.clean("  \n\n---\n"), "")
        XCTAssertEqual(SpeechText.parts(of: "🚀"), [])
    }
}

final class SpeechChunkTests: XCTestCase {
    /// A stand-in for the recogniser: Spanish when it sees "ñ" or "el ", none when short.
    private func fake(_ text: String) -> Tongue? {
        if text.count < 8 { return nil }
        return text.contains("ñ") || text.contains("el ") ? .spanish : .english
    }

    func testSentencesInARowInOneLanguageAreOnePart() {
        let parts = SpeechText.chunks("The build passed. All tests are green.", fallback: .spanish, detect: fake)
        XCTAssertEqual(parts, [.init(text: "The build passed. All tests are green.", tongue: .english)])
    }

    func testAParagraphThatMixesIsCutWhereTheLanguageChanges() {
        let parts = SpeechText.chunks(
            "The build passed. Mañana reviso el resto. Luego cierro el ticket. Back to English now.",
            fallback: .english, detect: fake)
        XCTAssertEqual(parts, [
            .init(text: "The build passed.", tongue: .english),
            .init(text: "Mañana reviso el resto. Luego cierro el ticket.", tongue: .spanish),
            .init(text: "Back to English now.", tongue: .english),
        ])
    }

    func testAShortSentenceTakesTheLanguageBeforeIt() {
        let parts = SpeechText.chunks("Listo.\n\nMañana sigo con el resto.\n\nOK.", fallback: .english, detect: fake)
        XCTAssertEqual(parts.map(\.tongue), [.english, .spanish, .spanish])
        XCTAssertEqual(parts.map(\.text), ["Listo.", "Mañana sigo con el resto.", "OK."])
    }

    func testParagraphsAreNeverJoinedAndEmptyOnesAreSkipped() {
        let parts = SpeechText.chunks("One is here.\n\n---\n\nTwo is here.", fallback: .english, detect: fake)
        XCTAssertEqual(parts.map(\.text), ["One is here.", "Two is here."])
    }

    /// The real recogniser, on sentences that leave no doubt.
    func testTheRecogniserTellsEnglishFromSpanish() {
        XCTAssertEqual(SpeechText.detect("The tests pass and the pull request is ready for review."), .english)
        XCTAssertEqual(SpeechText.detect("Las pruebas pasan y el pedido de cambios está listo para revisar."), .spanish)
        XCTAssertNil(SpeechText.detect("OK."))
    }

    func testAMixedReplyEndToEnd() {
        let reply = """
        ## Resumen
        Arreglé el error que rompía la compilación en el servidor.

        The second part of the work is written in English, because the reviewer asked for it.

        ```rust
        fn main() {}
        ```
        """
        let parts = SpeechText.parts(of: reply)
        XCTAssertEqual(parts.map(\.tongue), [.spanish, .spanish, .english, .spanish])
        XCTAssertEqual(parts.last?.text, "Bloque de código.", "the note is in the reply's main language")
    }
}

final class VoiceChoiceTests: XCTestCase {
    private func voice(
        _ name: String, _ language: String, _ quality: Voice.Quality = .standard, own: Bool = false
    ) -> Voice {
        Voice(id: "id." + name, name: name, language: language, quality: quality, isSystemDefault: own)
    }

    func testQualityComesFirst() {
        let voices = [
            voice("Monica", "es-ES", .enhanced), voice("Paulina", "es-MX"),
            voice("Samantha", "en-US"), voice("Ava", "en-US", .premium), voice("Daniel", "en-GB", .enhanced),
        ]
        XCTAssertEqual(VoiceChoice.best(.english, among: voices, phoneRegion: "GB")?.name, "Ava")
        XCTAssertEqual(
            VoiceChoice.best(.spanish, among: voices, phoneRegion: "AR")?.name, "Monica",
            "an Enhanced Castilian voice before a default Mexican one")
    }

    func testSpanishPrefersThePhonesRegionThenLatinAmerica() {
        let voices = [
            voice("Monica", "es-ES"), voice("Paulina", "es-MX"), voice("Diego", "es-AR"),
            voice("Soledad", "es-CL"), voice("Marisol", "es-US"), voice("Angelica", "es-419"),
        ]
        let order = VoiceChoice.ranked(.spanish, among: voices, phoneRegion: "AR").map(\.name)
        XCTAssertEqual(order, ["Diego", "Angelica", "Paulina", "Marisol", "Soledad", "Monica"])
        XCTAssertEqual(VoiceChoice.best(.spanish, among: voices, phoneRegion: "ES")?.name, "Monica")
        XCTAssertEqual(
            VoiceChoice.best(.spanish, among: voices, phoneRegion: nil)?.name, "Angelica",
            "no region known: still Latin America first")
        XCTAssertEqual(
            VoiceChoice.best(.spanish, among: [voices[0], voices[3]], phoneRegion: "AR")?.name, "Soledad",
            "any other Spanish before Castilian")
    }

    func testAmongEqualsTheSystemsOwnVoiceThenTheName() {
        let voices = [
            voice("Eddy", "en-US"), voice("Samantha", "en-US", own: true), voice("Albert", "en-US"),
        ]
        XCTAssertEqual(
            VoiceChoice.ranked(.english, among: voices, phoneRegion: "US").map(\.name),
            ["Samantha", "Albert", "Eddy"])
    }

    func testAChosenVoiceIsUsedWhileItIsInstalled() {
        let voices = [voice("Monica", "es-ES"), voice("Paulina", "es-MX", .premium), voice("Ava", "en-US")]
        XCTAssertEqual(
            VoiceChoice.voice(.spanish, chosen: "id.Monica", among: voices, phoneRegion: "AR")?.name, "Monica")
        XCTAssertEqual(
            VoiceChoice.voice(.spanish, chosen: "id.Deleted", among: voices, phoneRegion: "AR")?.name, "Paulina")
        XCTAssertEqual(
            VoiceChoice.voice(.spanish, chosen: "id.Ava", among: voices, phoneRegion: "AR")?.name, "Paulina",
            "a voice of the other language is not this language's choice")
        XCTAssertNil(VoiceChoice.voice(.spanish, chosen: nil, among: [voices[2]], phoneRegion: "AR"))
    }

    func testOtherLanguagesAreNotListed() {
        let voices = [voice("Amelie", "fr-CA", .premium), voice("Ava", "en-US")]
        XCTAssertEqual(VoiceChoice.ranked(.english, among: voices, phoneRegion: nil).map(\.name), ["Ava"])
        XCTAssertNil(voices[0].tongue)
    }
}

final class InstalledVoiceTests: XCTestCase {
    /// The system's list, as the settings sheet and the reading see it. Every iPhone and
    /// simulator has at least a default voice for both languages.
    @MainActor func testBothLanguagesHaveAVoiceAndNoJokeVoiceIsListed() {
        let voices = Speaker.installed()
        for tongue in Tongue.allCases {
            let best = VoiceChoice.best(tongue, among: voices, phoneRegion: Speaker.phoneRegion)
            XCTAssertNotNil(best, "no \(tongue.name) voice among \(voices.count)")
        }
        XCTAssertTrue(voices.allSatisfy { $0.tongue != nil })
        for joke in ["Zarvox", "Bells", "Boing"] {
            XCTAssertFalse(voices.contains { $0.name == joke }, joke)
        }
        print("installed voices:", voices.map(\.label).sorted().joined(separator: " | "))
    }
}
