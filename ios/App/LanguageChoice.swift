import Foundation

/// Which of the languages that listen at once is shown.
///
/// Every recogniser hears the whole recording and writes its own reading of it. Only text
/// that is settled (a "final" result, at a pause) comes with a confidence; the words still
/// being heard have none. So the choice can change only when a pause settles some text,
/// never on every word:
///
/// - Until a confidence exists, the language of the last recording is shown.
/// - After that, another language takes over only when its average confidence over the
///   recording is clearly higher (`margin`), or when the shown one has none yet and the
///   other is good on its own (`bar`).
/// - At the end the higher average wins, with no margin.
///
/// The whole recording is shown in one language: a message that changes language halfway
/// is read in the stronger one.
struct LanguageChoice {
    struct Reading {
        fileprivate var settled = ""
        fileprivate var live = ""
        fileprivate var sum = 0.0
        fileprivate var weight = 0.0

        var text: String { settled + live }
        /// The average over the settled characters that carry one.
        var confidence: Double? { weight > 0 ? sum / weight : nil }
    }

    /// A stretch of settled text and how sure the recogniser is of it (0...1).
    typealias Sure = (length: Int, confidence: Double)

    static let margin = 0.15
    static let bar = 0.6

    private(set) var readings: [Reading]
    private(set) var shown: Int

    init(languages: Int, first: Int) {
        readings = Array(repeating: Reading(), count: max(languages, 1))
        shown = (0..<readings.count).contains(first) ? first : 0
    }

    var text: String { readings[shown].text.trimmingCharacters(in: .whitespacesAndNewlines) }

    /// A result from one recogniser: live text replaces its live text, final text is added
    /// to what is settled.
    mutating func heard(_ language: Int, text: String, sure: [Sure] = [], isFinal: Bool) {
        guard readings.indices.contains(language) else { return }
        guard isFinal else {
            readings[language].live = text
            return
        }
        readings[language].settled += text
        readings[language].live = ""
        for part in sure where part.length > 0 {
            readings[language].sum += part.confidence * Double(part.length)
            readings[language].weight += Double(part.length)
        }
        choose(margin: Self.margin, bar: Self.bar)
    }

    /// The recording is over: the higher average wins.
    mutating func finish() {
        choose(margin: 0, bar: 0)
    }

    private mutating func choose(margin: Double, bar: Double) {
        let current = readings[shown].confidence
        var best: (index: Int, confidence: Double)?
        for (index, reading) in readings.enumerated() where index != shown {
            guard let confidence = reading.confidence else { continue }
            let beats = current.map { confidence > $0 && confidence >= $0 + margin } ?? (confidence >= bar)
            if beats, confidence > (best?.confidence ?? -1) { best = (index, confidence) }
        }
        if let best { shown = best.index }
    }
}
