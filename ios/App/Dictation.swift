import AVFoundation
import Speech

/// Microphone to text, recognised on the phone, in English and Spanish at once.
///
/// One `SpeechAnalyzer` feeds a `DictationTranscriber` per language with the same audio.
/// `LanguageChoice` says which reading is shown. One recording at a time: the caller
/// (`HivePage`) runs `start`, `stop` and `cancel` one after the other, never together.
@MainActor
final class Dictation {
    /// The text of the recording so far, in the language that is shown.
    var onText: (String) -> Void = { _ in }
    /// The recording broke while it ran (a phone call, the recogniser failing).
    var onFailure: (String) -> Void = { _ in }

    private(set) var isListening = false

    private let engine = AVAudioEngine()
    private var analyzer: SpeechAnalyzer?
    private var input: AsyncStream<AnalyzerInput>.Continuation?
    private var results: [Task<Void, Never>] = []
    private var interruption: NSObjectProtocol?
    private var routeChange: NSObjectProtocol?
    private var choice = LanguageChoice(languages: 1, first: 0)
    private var languages: [String] = []
    private var tapped = false
    private var sessionActive = false

    private static let lastLanguage = "dictationLanguage"

    struct Problem: LocalizedError {
        let errorDescription: String?
        init(_ text: String) { errorDescription = text }
    }

    /// `wanted` is asked again after every wait (the permission prompt, a download): when it
    /// says no, the microphone is never switched on and `CancellationError` is thrown.
    func start(hints: [String], wanted: @escaping @MainActor () -> Bool) async throws {
        guard !isListening else { return }
        do {
            try await begin(hints, wanted)
            isListening = true
        } catch {
            await tearDown()
            throw error
        }
    }

    /// Hear the last words out, then end. The final text goes through `onText`. False when
    /// the recogniser failed to finish: the text shown may lack the last words.
    @discardableResult
    func stop() async -> Bool {
        guard isListening else { return true }
        stopMicrophone()
        var finished = true
        do {
            try await analyzer?.finalizeAndFinishThroughEndOfInput()
            for task in results { await task.value }
        } catch {
            // The result streams may never end now: don't wait for them.
            finished = false
        }
        // `cancel` ran while this waited: nothing more is reported.
        guard isListening else { return true }
        choice.finish()
        if !choice.text.isEmpty { onText(choice.text) }
        if languages.indices.contains(choice.shown) {
            UserDefaults.standard.set(languages[choice.shown], forKey: Self.lastLanguage)
        }
        await tearDown()
        return finished
    }

    /// End now. Nothing more is reported.
    func cancel() async {
        await tearDown()
    }

    // MARK: - Setting up

    /// English, and the Spanish of the phone's region when the recogniser has it.
    private static func locales() async -> [Locale] {
        var found: [Locale] = []
        if let english = await DictationTranscriber.supportedLocale(equivalentTo: Locale(identifier: "en-US")) {
            found.append(english)
        }
        let region = Locale.current.region?.identifier
        for identifier in [region.map { "es-\($0)" }, "es-ES"].compactMap({ $0 }) {
            if let spanish = await DictationTranscriber.supportedLocale(equivalentTo: Locale(identifier: identifier)),
               spanish.language.languageCode == .spanish {
                found.append(spanish)
                break
            }
        }
        return found
    }

    private func begin(_ hints: [String], _ wanted: @MainActor () -> Bool) async throws {
        guard await AVAudioApplication.requestRecordPermission() else {
            throw Problem("Allow the microphone for Hive in Settings.")
        }
        guard wanted() else { throw CancellationError() }

        // A language whose model can't be fetched is left out; one is enough to listen.
        var transcribers: [DictationTranscriber] = []
        var lastError: Error?
        languages = []
        for locale in await Self.locales() {
            let transcriber = DictationTranscriber(
                locale: locale, contentHints: [], transcriptionOptions: [.punctuation],
                reportingOptions: [.volatileResults, .frequentFinalization],
                attributeOptions: [.transcriptionConfidence])
            do {
                if let download = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
                    try await download.downloadAndInstall()
                }
                transcribers.append(transcriber)
                languages.append(locale.language.languageCode?.identifier ?? locale.identifier)
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                lastError = error
            }
            guard wanted() else { throw CancellationError() }
        }
        guard !transcribers.isEmpty else {
            let why = lastError.map { " (\($0.localizedDescription))" } ?? ""
            throw Problem("Dictation isn't available: no language could be set up on this iPhone\(why).")
        }

        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.record, mode: .measurement, options: .duckOthers)
        try session.setActive(true)
        sessionActive = true

        let natural = engine.inputNode.outputFormat(forBus: 0)
        guard natural.sampleRate > 0,
              let format = await SpeechAnalyzer.bestAvailableAudioFormat(
                  compatibleWith: transcribers, considering: natural),
              let converter = AVAudioConverter(from: natural, to: format)
        else { throw Problem("The microphone gave no usable audio.") }
        converter.primeMethod = .none

        let analyzer = SpeechAnalyzer(modules: transcribers)
        self.analyzer = analyzer
        if !hints.isEmpty {
            let context = AnalysisContext()
            context.contextualStrings[.general] = hints
            try await analyzer.setContext(context)
        }

        let last = UserDefaults.standard.string(forKey: Self.lastLanguage)
        choice = LanguageChoice(languages: transcribers.count, first: languages.firstIndex(of: last ?? "") ?? 0)
        results = transcribers.enumerated().map { index, transcriber in
            Task { [weak self] in
                do {
                    for try await result in transcriber.results {
                        self?.heard(index, result.text, isFinal: result.isFinal)
                    }
                } catch is CancellationError {
                } catch {
                    self?.broke("Dictation stopped: \(error.localizedDescription)")
                }
            }
        }

        let (stream, input) = AsyncStream.makeStream(of: AnalyzerInput.self)
        self.input = input
        try await analyzer.start(inputSequence: stream)
        // The last moment before the microphone goes on.
        guard wanted() else { throw CancellationError() }
        Self.tap(engine.inputNode, natural, converter, format, input)
        tapped = true
        engine.prepare()
        try engine.start()

        interruption = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification, object: session, queue: .main
        ) { [weak self] note in
            let began = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
                == AVAudioSession.InterruptionType.began.rawValue
            guard began else { return }
            Task { @MainActor in self?.broke("Dictation stopped: something else took the microphone.") }
        }
        // Headphones plugged or pulled: the engine stops by itself and hears nothing more.
        routeChange = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: .main
        ) { [weak self] _ in
            Task { @MainActor in self?.broke("Dictation stopped: the microphone changed.") }
        }
    }

    private func heard(_ language: Int, _ text: AttributedString, isFinal: Bool) {
        var sure: [LanguageChoice.Sure] = []
        if isFinal {
            for run in text.runs {
                guard let confidence = run.transcriptionConfidence else { continue }
                sure.append((text[run.range].characters.count, confidence))
            }
        }
        choice.heard(language, text: String(text.characters), sure: sure, isFinal: isFinal)
        if isListening { onText(choice.text) }
    }

    private func broke(_ message: String) {
        guard isListening else { return }
        onFailure(message)
    }

    /// Outside the main actor: the audio thread calls the block.
    nonisolated private static func tap(
        _ node: AVAudioInputNode, _ natural: AVAudioFormat, _ converter: AVAudioConverter,
        _ format: AVAudioFormat, _ input: AsyncStream<AnalyzerInput>.Continuation
    ) {
        node.installTap(onBus: 0, bufferSize: 4096, format: natural) { buffer, _ in
            let frames = Double(buffer.frameLength) * format.sampleRate / natural.sampleRate
            guard let out = AVAudioPCMBuffer(
                pcmFormat: format, frameCapacity: AVAudioFrameCount(frames.rounded(.up)) + 16)
            else { return }
            var given = false
            var error: NSError?
            converter.convert(to: out, error: &error) { _, status in
                status.pointee = given ? .noDataNow : .haveData
                defer { given = true }
                return given ? nil : buffer
            }
            if error == nil, out.frameLength > 0 { input.yield(AnalyzerInput(buffer: out)) }
        }
    }

    // MARK: - Ending

    private func stopMicrophone() {
        if tapped {
            engine.inputNode.removeTap(onBus: 0)
            tapped = false
        }
        if engine.isRunning { engine.stop() }
        input?.finish()
        input = nil
    }

    private func tearDown() async {
        isListening = false
        if let interruption { NotificationCenter.default.removeObserver(interruption) }
        if let routeChange { NotificationCenter.default.removeObserver(routeChange) }
        interruption = nil
        routeChange = nil
        stopMicrophone()
        await analyzer?.cancelAndFinishNow()
        for task in results { task.cancel() }
        results = []
        analyzer = nil
        if sessionActive {
            sessionActive = false
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        }
    }
}
