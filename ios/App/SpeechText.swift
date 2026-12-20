import Foundation
import NaturalLanguage

/// The two languages the app reads and hears.
enum Tongue: String, CaseIterable, Identifiable {
    case english = "en"
    case spanish = "es"

    var id: String { rawValue }
    var name: String { self == .english ? "English" : "Spanish" }

    /// What is said in place of things that can't be read aloud.
    var codeBlock: String { self == .english ? "Code block." : "Bloque de código." }
    var link: String { self == .english ? "link to" : "enlace a" }
    func table(rows: Int) -> String {
        self == .english ? "Table with \(rows) rows." : "Tabla con \(rows) filas."
    }
    var sample: String {
        self == .english
            ? "This is how replies will sound in English."
            : "Así van a sonar las respuestas en español."
    }
}

/// A reply, made ready to be read aloud: markdown out, then cut in parts by language.
/// No audio in here, so all of it is unit-tested.
enum SpeechText {
    /// A part read with one voice.
    struct Chunk: Equatable {
        let text: String
        let tongue: Tongue
    }

    /// A table with more body rows than this is only announced, not read.
    static let tableRowsRead = 8

    // MARK: - Cleaning

    /// Markdown → plain sentences. Paragraphs come out separated by a blank line.
    /// `tongue` is the language of the spoken notes ("Code block."). With nil there are
    /// none: only the reply's own words, which is what the language is told from.
    static func clean(_ markdown: String, tongue: Tongue? = .english) -> String {
        var out: [String] = []          // paragraphs
        var paragraph: [String] = []    // lines of the one being built
        var table: [[String]] = []
        // The fence that opened the code block being skipped: its character and length.
        // Only the same character, at least as many times and alone on its line, closes it.
        var fence: (mark: Character, count: Int)?

        func endParagraph() {
            if !paragraph.isEmpty { out.append(paragraph.joined(separator: " ")) }
            paragraph = []
        }
        func endTable() {
            if !table.isEmpty { out.append(contentsOf: read(table: table, tongue: tongue)) }
            table = []
        }

        for raw in markdown.replacingOccurrences(of: "\r\n", with: "\n").components(separatedBy: "\n") {
            let line = raw.trimmingCharacters(in: .whitespaces)
            if let open = fence {
                let run = line.prefix { $0 == open.mark }.count
                if run >= open.count, run == line.count { fence = nil }
                continue
            }
            if let mark = line.first, mark == "`" || mark == "~" {
                let run = line.prefix { $0 == mark }.count
                // A backtick fence has no backtick after it: "```a```" is inline code.
                if run >= 3, !(mark == "`" && line.dropFirst(run).contains("`")) {
                    endParagraph()
                    endTable()
                    // One note per block, said when it opens.
                    if let tongue { out.append(tongue.codeBlock) }
                    fence = (mark, run)
                    continue
                }
            }
            if line.hasPrefix("|"), line.dropFirst().contains("|") {
                endParagraph()
                // One pipe at each end frames the row; an empty cell at an edge stays a cell.
                var row = line.dropFirst()
                if row.hasSuffix("|") { row = row.dropLast() }
                let cells = row.components(separatedBy: "|").map { inline($0, tongue: tongue) }
                // The row of dashes under the header.
                let isRule = cells.allSatisfy { !$0.isEmpty && $0.allSatisfy { "-: ".contains($0) } }
                if !isRule { table.append(cells) }
                continue
            }
            endTable()
            if line.isEmpty { endParagraph(); continue }
            let marks = Set(line.filter { $0 != " " })
            if line.count >= 3, marks.count == 1, let mark = marks.first, "-*_".contains(mark) {
                endParagraph() // a horizontal rule
                continue
            }
            var text = line
            var alone = false // a heading or a list item is a sentence of its own
            if let heading = text.firstMatch(of: /^#{1,6}\s+/) {
                text.removeSubrange(heading.range)
                alone = true
            }
            while let quote = text.firstMatch(of: /^>\s?/) { text.removeSubrange(quote.range) }
            if let bullet = text.firstMatch(of: /^(?:[-*+]|\d{1,3}[.)])\s+(?:\[[ xX]\]\s+)?/) {
                text.removeSubrange(bullet.range)
                alone = true
            }
            text = inline(text, tongue: tongue)
            if text.isEmpty { continue }
            if alone {
                endParagraph()
                if let last = text.last, !".!?:;…".contains(last) { text += "." }
                out.append(text)
            } else {
                paragraph.append(text)
            }
        }
        endParagraph()
        endTable()
        return out.joined(separator: "\n\n")
    }

    /// The marks inside one line: emphasis, code, links, URLs, long paths, emoji.
    static func inline(_ line: String, tongue: Tongue? = .english) -> String {
        // Inline code keeps its words exactly: `Vec<String>` is not a tag and `a_b_` not
        // emphasis. The line is cut at the backticks; every second piece is code.
        var pieces: [String] = []
        var rest = Substring(line)
        while let code = rest.firstMatch(of: /(`+)(.+?)\1/) {
            pieces.append(prose(String(rest[..<code.range.lowerBound])))
            pieces.append(String(code.2))
            rest = rest[code.range.upperBound...]
        }
        pieces.append(prose(String(rest)))
        var text = pieces.joined(separator: " ").split(separator: " ", omittingEmptySubsequences: true)
            .map { shorten(String($0), tongue: tongue) }.joined(separator: " ")
        text.unicodeScalars.removeAll { scalar in
            // Unicode also calls digits, # and * emoji. The pictographs all come after
            // U+238C; below it only the ones drawn as pictures by default go.
            scalar.properties.isEmojiPresentation
                || (scalar.properties.isEmoji && scalar.value > 0x238C)
                || scalar.value == 0xFE0F || scalar.value == 0x200D // what glues emoji together
        }
        text.replace(/\s{2,}/, with: " ")
        return text.trimmingCharacters(in: .whitespaces)
    }

    /// The tags Claude writes in a reply. Anything else in angle brackets is text:
    /// `<project>@<remote>`, `Result<String, Error>`.
    static let tags = /<\/?(?:br|p|div|span|b|i|u|s|em|strong|a|code|pre|kbd|sub|sup|small|mark|details|summary|img|hr|ul|ol|li|table|thead|tbody|tr|td|th|h[1-6]|blockquote)(?:\s[^>]*)?\/?>/
        .ignoresCase()

    /// The marks of a piece of a line that is not code.
    static func prose(_ piece: String) -> String {
        var text = piece
        text.replace(/!\[([^\]]*)\]\([^)]*\)/) { String($0.1) }             // image → its alt text
        text.replace(/\[([^\]]+)\]\([^)]*\)/) { String($0.1) }              // link → its text
        text.replace(/<(https?:\/\/[^>\s]+)>/) { String($0.1) }               // <https://…> → the URL
        text.replace(tags, with: " ")
        text.replace(/(\*\*\*|\*\*|~~)/, with: "")
        text.replace(/(^|[\s(])\*([^*\s][^*]*)\*/) { "\($0.1)\($0.2)" }      // *emphasis*
        text.replace(/(^|[\s(])_{1,3}([^_\s](?:[^_]*[^_\s])?)_{1,3}(?=$|[\s).,;:!?])/) { "\($0.1)\($0.2)" }
        return text
    }

    /// Is this word, which has two slashes or more, a path? `12/20/2026` and `yes/no/maybe`
    /// are not: a path starts at a root, ends in a slash, or ends in a file name.
    static func isPath(_ word: String) -> Bool {
        if word.allSatisfy({ $0.isNumber || "/.-".contains($0) }) { return false }
        if ["/", "~/", "./", "../"].contains(where: word.hasPrefix) || word.hasSuffix("/") { return true }
        return word.firstMatch(of: /[^\/]\.[A-Za-z][A-Za-z0-9]{0,5}(?::\d+)*$/) != nil
    }

    /// One word: a URL becomes "link to github.com", a long path its last part.
    static func shorten(_ word: String, tongue: Tongue? = .english) -> String {
        // Keep what surrounds the word: "(see https://x.y/z)." still ends the sentence.
        let opening = String(word.prefix { "([\"'<".contains($0) })
        var core = String(word.dropFirst(opening.count))
        var closing = ""
        while let last = core.last, ")]\"'>.,;:!?".contains(last) {
            closing.insert(last, at: closing.startIndex)
            core.removeLast()
        }
        if core.hasPrefix("http://") || core.hasPrefix("https://") {
            guard let host = URLComponents(string: core)?.host, !host.isEmpty else { return word }
            let short = host.hasPrefix("www.") ? String(host.dropFirst(4)) : host
            return "\(opening)\(tongue.map { $0.link + " " } ?? "")\(short)\(closing)"
        }
        let parts = core.split(separator: "/", omittingEmptySubsequences: false)
        if parts.count >= 3, isPath(core), let last = parts.last(where: { !$0.isEmpty }) {
            // "src/serve/web.rs:120" → "web.rs:120"; "and/or" has one slash and stays.
            return "\(opening)\(last)\(closing)"
        }
        return word
    }

    /// A small table is read row by row with the header's names; a big one is announced.
    static func read(table: [[String]], tongue: Tongue?) -> [String] {
        guard let header = table.first else { return [] }
        let rows = Array(table.dropFirst())
        if rows.isEmpty { return [header.filter { !$0.isEmpty }.joined(separator: ", ") + "."] }
        if rows.count > tableRowsRead { return tongue.map { [$0.table(rows: rows.count)] } ?? [] }
        return rows.map { row in
            let cells = row.enumerated().compactMap { index, cell -> String? in
                if cell.isEmpty { return nil }
                let name = index < header.count ? header[index] : ""
                return name.isEmpty ? cell : "\(name): \(cell)"
            }
            return cells.joined(separator: ", ") + "."
        }
    }

    // MARK: - Parts by language

    /// A sentence with fewer letters than this is too short to tell its language: it takes
    /// its neighbour's.
    static let lettersToDetect = 12

    /// English or Spanish, or nil when the text doesn't say (too short, or neither is likely).
    static func detect(_ text: String) -> Tongue? {
        guard text.filter(\.isLetter).count >= lettersToDetect else { return nil }
        let recognizer = NLLanguageRecognizer()
        recognizer.languageConstraints = [.english, .spanish]
        recognizer.processString(text)
        let odds = recognizer.languageHypotheses(withMaximum: 2)
        let english = odds[.english] ?? 0, spanish = odds[.spanish] ?? 0
        // Close odds are a guess: let the neighbours decide.
        guard max(english, spanish) >= 0.6 else { return nil }
        return english >= spanish ? .english : .spanish
    }

    static func sentences(_ paragraph: String) -> [String] {
        let tokenizer = NLTokenizer(unit: .sentence)
        tokenizer.string = paragraph
        let found = tokenizer.tokens(for: paragraph.startIndex..<paragraph.endIndex)
            .map { paragraph[$0].trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        return found.isEmpty ? [paragraph] : found
    }

    /// Cleaned text → the parts to read, each with its language. A sentence whose language
    /// can't be told takes the one before it (the first takes `fallback`). Sentences in a
    /// row in the same language, inside one paragraph, are one part: one voice reads them
    /// without a break.
    static func chunks(
        _ cleaned: String, fallback: Tongue, detect: (String) -> Tongue? = SpeechText.detect
    ) -> [Chunk] {
        var result: [Chunk] = []
        var current = fallback
        for paragraph in cleaned.components(separatedBy: "\n\n") {
            let text = paragraph.trimmingCharacters(in: .whitespacesAndNewlines)
            guard text.contains(where: { $0.isLetter || $0.isNumber }) else { continue }
            var open: Chunk?
            for sentence in sentences(text) {
                current = detect(sentence) ?? current
                if let now = open, now.tongue == current {
                    open = Chunk(text: now.text + " " + sentence, tongue: current)
                } else {
                    if let now = open { result.append(now) }
                    open = Chunk(text: sentence, tongue: current)
                }
            }
            if let open { result.append(open) }
        }
        return result
    }

    /// A reply as it came from Claude → what is read.
    static func parts(of markdown: String) -> [Chunk] {
        // The language of the whole decides the spoken notes and the first short sentence.
        // It is told from the reply's own words: English notes would tip a short Spanish one.
        let main = detect(clean(markdown, tongue: nil)) ?? .english
        return chunks(clean(markdown, tongue: main), fallback: main)
    }
}
