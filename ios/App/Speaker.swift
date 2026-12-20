import AVFoundation

/// What the person set for reading aloud. Kept in `UserDefaults`; the settings sheet
/// writes the same keys through `@AppStorage`.
enum VoiceSettings {
    static let phoneKey = "readAloudOnPhone"
    static let rateKey = "speechRate"
    static func voiceKey(_ tongue: Tongue) -> String { "voice." + tongue.rawValue }

    /// The slider's ends. `AVSpeechUtterance` takes 0...1, but beyond these nobody follows.
    static let rates: ClosedRange<Double> = 0.35...0.65
    static let defaultRate = Double(AVSpeechUtteranceDefaultSpeechRate)

    private static var store: UserDefaults { .standard }

    /// Read with the iPhone's voice (the default), or leave it to hive's server.
    static var onPhone: Bool { store.object(forKey: phoneKey) == nil || store.bool(forKey: phoneKey) }
    static var rate: Double {
        let saved = store.object(forKey: rateKey) as? Double ?? defaultRate
        return min(max(saved, rates.lowerBound), rates.upperBound)
    }
    /// Nil: the best installed voice.
    static func chosen(_ tongue: Tongue) -> String? {
        let id = store.string(forKey: voiceKey(tongue)) ?? ""
        return id.isEmpty ? nil : id
    }
}

/// Reads text aloud with the iPhone's own voices, on the phone. One reading at a time.
///
/// It only plays. It never starts the microphone, and `HivePage` stops it before a
/// recording starts: the two can't share the audio session.
@MainActor
final class Speaker: NSObject {
    private let synthesizer = AVSpeechSynthesizer()
    /// The last part of the reading that runs now. Nil when nothing is read. Kept alive
    /// here, so no later utterance can get its address while it is compared by identity.
    private var last: AVSpeechUtterance?
    private var onEnd: (() -> Void)?
    private var interruption: NSObjectProtocol?

    var isSpeaking: Bool { last != nil }

    override init() {
        super.init()
        synthesizer.delegate = self
        interruption = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification, object: nil, queue: .main
        ) { [weak self] note in
            let began = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
                == AVAudioSession.InterruptionType.began.rawValue
            // A phone call: the reading ends. Carrying on afterwards would surprise.
            if began { Task { @MainActor in self?.stop() } }
        }
    }

    /// The installed English and Spanish voices. Joke voices (Bells, Zarvox…) are left out.
    static func installed() -> [Voice] {
        AVSpeechSynthesisVoice.speechVoices().compactMap { voice in
            if voice.voiceTraits.contains(.isNoveltyVoice) { return nil }
            let quality: Voice.Quality
            switch voice.quality {
            case .premium: quality = .premium
            case .enhanced: quality = .enhanced
            default: quality = .standard
            }
            let own = AVSpeechSynthesisVoice(language: voice.language)?.identifier == voice.identifier
            let found = Voice(
                id: voice.identifier, name: voice.name, language: voice.language,
                quality: quality, isSystemDefault: own)
            return found.tongue == nil ? nil : found
        }
    }

    static var phoneRegion: String? { Locale.current.region?.identifier }

    /// Read a reply: cleaned, cut by language, each part with that language's voice.
    /// `onEnd` is called once, when the last part was read or the reading was stopped.
    /// False when there is nothing to read; `onEnd` is not called then.
    @discardableResult
    func read(_ markdown: String, onEnd: @escaping () -> Void) -> Bool {
        speak(SpeechText.parts(of: markdown), onEnd: onEnd)
    }

    /// One sentence in one language's voice: the settings' "Play sample".
    func sample(_ tongue: Tongue, onEnd: @escaping () -> Void = {}) {
        speak([SpeechText.Chunk(text: tongue.sample, tongue: tongue)], onEnd: onEnd)
    }

    @discardableResult
    private func speak(_ parts: [SpeechText.Chunk], onEnd: @escaping () -> Void) -> Bool {
        stop()
        guard !parts.isEmpty else { return false }
        let session = AVAudioSession.sharedInstance()
        do {
            // Playback is heard with the ring switch on silent; other audio gets quieter
            // while this talks.
            try session.setCategory(.playback, mode: .spokenAudio, options: .duckOthers)
            try session.setActive(true)
        } catch {
            // The synthesizer may still be heard through whatever session there is.
            print("hive: no playback session: \(error.localizedDescription)")
        }
        let voices = Self.installed()
        let rate = Float(VoiceSettings.rate)
        var utterances: [AVSpeechUtterance] = []
        for part in parts {
            let utterance = AVSpeechUtterance(string: part.text)
            let voice = VoiceChoice.voice(
                part.tongue, chosen: VoiceSettings.chosen(part.tongue), among: voices,
                phoneRegion: Self.phoneRegion)
            utterance.voice = voice.flatMap { AVSpeechSynthesisVoice(identifier: $0.id) }
                ?? AVSpeechSynthesisVoice(language: part.tongue.rawValue)
            utterance.rate = rate
            utterance.postUtteranceDelay = 0.15
            if Self.muted { utterance.volume = 0 }
            utterances.append(utterance)
        }
        last = utterances.last
        self.onEnd = onEnd
        utterances.forEach(synthesizer.speak)
        return true
    }

    /// Stop at once. The audio session is given back here, not when the synthesizer says
    /// it stopped: a recording that starts right after must find it free.
    func stop() {
        guard isSpeaking else { return }
        synthesizer.stopSpeaking(at: .immediate)
        ended()
    }

    private func ended() {
        guard isSpeaking else { return }
        last = nil
        let done = onEnd
        onEnd = nil
        do {
            try AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        } catch {
            // Right after a stop the synthesizer may still hold it. A recording sets its own
            // category and activates again, so all that is lost is other audio staying quiet.
            print("hive: the playback session was not given back: \(error.localizedDescription)")
        }
        done?()
    }

    fileprivate func finished(_ utterance: ObjectIdentifier) {
        if let last, ObjectIdentifier(last) == utterance { ended() }
    }

    /// The UI test runs with no sound: the reading takes its time, but nobody hears it.
    static var muted: Bool = {
        #if DEBUG
        ProcessInfo.processInfo.environment["HIVE_MUTE_VOICE"] != nil
        #else
        false
        #endif
    }()
}

extension Speaker: AVSpeechSynthesizerDelegate {
    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        let which = ObjectIdentifier(utterance)
        Task { @MainActor in self.finished(which) }
    }
    // A cancelled part needs nothing: `stop` already ended the reading, and a new one may
    // have begun by the time this arrives.
}
