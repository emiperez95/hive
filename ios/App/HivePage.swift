import SwiftUI
import WebKit

/// The names shared with the page (`src/serve/web.html`). A test in `src/serve/web.rs`
/// keeps both sides equal.
enum Bridge {
    /// The page posts `{do: "start" | "stop" | "cancel" | "settings", run: n}` to this
    /// handler. `run` numbers the recording.
    static let handler = "hiveMic"
    /// The page's object the app calls: `state(s, run)`, `text(t, run)`, `error(message, run)`.
    /// The page drops a call whose `run` is not its current recording.
    static let page = "hiveDictation"
    /// Reading aloud. The page posts `{do: "ready" | "speak" | "hush", run: n, text: …}` to
    /// this handler. `run` numbers the reading.
    static let voice = "hiveVoice"
    /// The page's object for it: `mode(phone)` says whether "Read Last" uses the iPhone's
    /// voice, `state("speaking" | "idle", run)` and `error(message, run)` follow a reading.
    static let speech = "hiveSpeech"
}

/// hive's dashboard in a web view, and the bridge that lets the page use the microphone
/// and the iPhone's voices.
///
/// The app only fills the message box. It never sends: sending types into a Claude and can
/// answer an open permission prompt, so that stays a tap on the page's own button.
@MainActor
final class HivePage: NSObject, ObservableObject {
    enum Phase {
        case connecting
        case page
        case unreachable
    }

    @Published private(set) var phase = Phase.connecting
    @Published private(set) var base: URL?
    @Published private(set) var background = Color(.systemBackground)
    @Published private(set) var pageIsLight = true
    @Published var showSettings = false

    let view: WKWebView
    private let dictation = Dictation()
    /// Reads replies aloud. The settings sheet plays its samples through it too.
    let speaker = Speaker()
    /// The reading the page asked for that still runs, and the last one that ended: the
    /// page is told again when the app comes back, in case it slept through the end.
    private var reading: Int?
    private var lastRead: Int?
    /// start and stop run one after the other, in the order the page asked. A cancel does
    /// not wait in this line: it must be able to end a start or a stop that hangs.
    private var queue: Task<Void, Never>?
    /// The recording the page wants now. Nil after a cancel: a start that is still setting
    /// up sees it and never switches the microphone on.
    private var run: Int?
    /// A start waits for the cancels before it, or one could end the new recording.
    private var cancelling: Task<Void, Never>?
    /// Counts connection attempts: only the newest may load a page.
    private var attempt = 0
    private var probing = false

    override init() {
        let config = WKWebViewConfiguration()
        config.allowsInlineMediaPlayback = true
        config.mediaTypesRequiringUserActionForPlayback = []
        view = WKWebView(frame: .zero, configuration: config)
        super.init()
        config.userContentController.add(Weak(self), name: Bridge.handler)
        config.userContentController.add(Weak(self), name: Bridge.voice)
        view.navigationDelegate = self
        view.uiDelegate = self
        view.allowsBackForwardNavigationGestures = true
        view.scrollView.contentInsetAdjustmentBehavior = .never
        view.scrollView.bounces = false
        view.isOpaque = false
        view.backgroundColor = .clear
        #if DEBUG
        view.isInspectable = true
        #endif
        dictation.onText = { [weak self] text in
            guard let self, let run = self.run else { return }
            self.tell("text", text, run)
        }
        dictation.onFailure = { [weak self] message in
            guard let self, let run = self.run else { return }
            self.cancelDictation()
            self.tell("error", message, run)
        }
    }

    // MARK: - Finding hive

    /// Find the first address that answers and show it. With `keepPage` (the app came back
    /// to the front), a page that already shows that address is left as it is, and nothing
    /// is asked while another attempt runs. Without it the request is the person's own
    /// (retry, reload, new addresses): it replaces any attempt still running.
    func connect(keepPage: Bool = false) {
        if keepPage, probing { return }
        attempt += 1
        let mine = attempt
        probing = true
        let keep = keepPage && phase == .page
        if keep { tellReadingAgain() }
        if !keep {
            cancelDictation()
            hush()
            phase = .connecting
        }
        Task {
            let found = await Hive.firstAnswering(Addresses.urls)
            guard mine == attempt else { return }
            probing = false
            guard let found else {
                // A page that is showing stays: hive may only be asleep for a moment.
                if !keep { phase = .unreachable }
                return
            }
            if keep, found == base { return }
            cancelDictation()
            base = found
            view.load(URLRequest(url: found, timeoutInterval: 10))
        }
    }

    func reload() {
        connect()
    }

    /// The app went to the background: the microphone goes off, also one that is still
    /// being set up.
    func leftForeground() {
        guard let run else { return }
        cancelDictation()
        tell("state", "idle", run)
    }

    /// End the recording now, wherever it is: listening, still starting or stopping.
    private func cancelDictation() {
        run = nil
        let before = cancelling
        cancelling = Task {
            await before?.value
            await dictation.cancel()
        }
    }

    // MARK: - The bridge

    private func enqueue(_ work: @escaping @MainActor (HivePage) async -> Void) {
        let before = queue
        queue = Task { [weak self] in
            await before?.value
            guard let self else { return }
            await work(self)
        }
    }

    fileprivate func asked(_ what: String, run asked: Int) {
        switch what {
        case "start":
            // The two can't share the audio session, and the microphone would hear the voice.
            hush()
            run = asked
            enqueue { await $0.start(asked) }
        case "stop":
            guard run == asked else { return }
            enqueue { await $0.stop(asked) }
        case "cancel":
            if run == asked { cancelDictation() }
        case "settings": showSettings = true
        default: break
        }
    }

    private func start(_ mine: Int) async {
        await cancelling?.value
        guard run == mine else { return }
        if startFake(mine) { return }
        var hints: [String] = []
        if let base { hints = await Hive.projectNames(base) }
        do {
            try await dictation.start(hints: hints) { [weak self] in self?.run == mine }
            guard run == mine else { return await dictation.cancel() }
            tell("state", "listening", mine)
        } catch is CancellationError {
            // The page already knows: it cancelled.
        } catch {
            guard run == mine else { return }
            run = nil
            tell("error", error.localizedDescription, mine)
        }
    }

    private func stop(_ mine: Int) async {
        guard run == mine else { return }
        stopFake(mine)
        let finished = await dictation.stop()
        guard run == mine else { return }
        run = nil
        if finished {
            tell("state", "idle", mine)
        } else {
            tell("error", "Dictation didn't finish cleanly. The last words may be missing.", mine)
        }
    }

    // MARK: - Reading aloud

    /// What the page asked of the iPhone's voice. Nothing in here starts the microphone.
    fileprivate func voiceAsked(_ what: String, run asked: Int, text: String) {
        switch what {
        case "ready": tellVoiceMode()
        case "speak":
            hush()
            guard VoiceSettings.onPhone else { return say("state", "idle", asked) }
            // A recording owns the audio session; ending it here could lose its last words.
            guard run == nil else { return say("error", "Stop dictating first.", asked) }
            reading = asked
            // A recording that was just cancelled gives the audio session back in a task of
            // its own. Reading before that ends would lose the session to it.
            let ending = cancelling
            Task { [weak self] in
                await ending?.value
                self?.read(text, asked)
            }
        case "hush": hush()
        default: break
        }
    }

    /// Start the reading the page asked for, unless something ended it while it waited.
    private func read(_ text: String, _ asked: Int) {
        guard reading == asked, !speaker.isSpeaking else { return }
        guard run == nil, VoiceSettings.onPhone else {
            reading = nil
            return say("state", "idle", asked)
        }
        let began = speaker.read(text) { [weak self] in
            guard let self, self.reading == asked else { return }
            self.reading = nil
            self.lastRead = asked
            self.say("state", "idle", asked)
        }
        if began {
            say("state", "speaking", asked)
        } else {
            reading = nil
            say("state", "idle", asked)
        }
    }

    /// End the reading now, also one that has not begun to talk yet.
    private func hush() {
        if let reading, !speaker.isSpeaking {
            self.reading = nil
            lastRead = reading
            say("state", "idle", reading)
        }
        speaker.stop()
    }

    /// The setting changed, or a new page asks: does "Read Last" use the iPhone's voice?
    func tellVoiceMode() {
        if !VoiceSettings.onPhone { hush() }
        call(Bridge.speech, "mode", VoiceSettings.onPhone, 0)
    }

    /// A reading goes on with the screen locked, but the page sleeps then and may miss
    /// its end.
    private func tellReadingAgain() {
        if let reading {
            say("state", "speaking", reading)
        } else if let lastRead {
            say("state", "idle", lastRead)
        }
    }

    private func say(_ function: String, _ value: String, _ run: Int) {
        call(Bridge.speech, function, value, run)
    }

    private func tell(_ function: String, _ value: String, _ run: Int) {
        call(Bridge.page, function, value, run)
    }

    /// Call one function of one of the page's objects. The text travels as an argument,
    /// never as part of the script.
    private func call(_ object: String, _ function: String, _ value: Any, _ run: Int) {
        view.callAsyncJavaScript(
            "window[object] && window[object][name](value, run)",
            arguments: ["object": object, "name": function, "value": value, "run": run],
            in: nil, in: .page
        ) { result in
            if case .failure(let error) = result {
                print("hive: the page did not take \(function): \(error.localizedDescription)")
            }
        }
    }

    // MARK: - A stand-in for the microphone, for the UI test

    #if DEBUG
    private var fake: String? { ProcessInfo.processInfo.environment["HIVE_FAKE_DICTATION"] }
    private func startFake(_ run: Int) -> Bool {
        guard let fake else { return false }
        tell("state", "listening", run)
        tell("text", String(fake.prefix(fake.count / 2)), run)
        return true
    }
    private func stopFake(_ run: Int) {
        guard let fake else { return }
        tell("text", fake, run)
    }
    #else
    private func startFake(_ run: Int) -> Bool { false }
    private func stopFake(_ run: Int) {}
    #endif

    private var presenter: UIViewController? {
        var top = view.window?.rootViewController
        while let next = top?.presentedViewController { top = next }
        return top
    }
}

/// The content controller keeps its handler alive, so it gets one that doesn't keep the page.
private final class Weak: NSObject, WKScriptMessageHandler {
    weak var page: HivePage?
    init(_ page: HivePage) { self.page = page }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        // Only hive's own page, in its main frame, may ask for the microphone or the voice.
        guard message.frameInfo.isMainFrame,
              let body = message.body as? [String: Any], let what = body["do"] as? String
        else { return }
        let run = (body["run"] as? NSNumber)?.intValue ?? 0
        let text = body["text"] as? String ?? ""
        let voice = message.name == Bridge.voice
        let from = message.frameInfo.request.url
        Task { @MainActor in
            guard let page, Hive.isHive(from, base: page.base) else { return }
            if voice {
                page.voiceAsked(what, run: run, text: text)
            } else {
                page.asked(what, run: run)
            }
        }
    }
}

extension HivePage: WKNavigationDelegate {
    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        // Anything that isn't hive opens in Safari: this view is only the dashboard.
        guard action.targetFrame?.isMainFrame == true, let url = action.request.url,
              let scheme = url.scheme, ["http", "https"].contains(scheme)
        else { return .allow }
        if Hive.isHive(url, base: base) { return .allow }
        await UIApplication.shared.open(url)
        return .cancel
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        // A new page knows nothing of a recording or a reading the old one began.
        cancelDictation()
        hush()
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        phase = .page
        Task {
            let css = try? await webView.evaluateJavaScript("getComputedStyle(document.body).backgroundColor")
            guard let rgb = (css as? String).flatMap(Self.rgb) else { return }
            background = Color(red: rgb[0], green: rgb[1], blue: rgb[2])
            pageIsLight = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2] > 0.5
        }
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        failed(error)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        failed(error)
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        // The page is gone, and with it the button that stops the microphone.
        connect()
    }

    private func failed(_ error: Error) {
        if (error as NSError).code == NSURLErrorCancelled { return }
        cancelDictation()
        hush()
        phase = .unreachable
    }

    /// `rgb(247, 249, 251)` → 0...1 each.
    static func rgb(_ css: String) -> [Double]? {
        let numbers = css.split(whereSeparator: { !"0123456789.".contains($0) }).compactMap { Double($0) }
        guard css.hasPrefix("rgb"), numbers.count >= 3 else { return nil }
        if numbers.count >= 4, numbers[3] == 0 { return nil } // transparent
        return numbers.prefix(3).map { $0 / 255 }
    }
}

/// The page uses `alert`, `confirm` and `prompt`, and opens links in a new tab. A web view
/// shows none of those unless the app does it.
extension HivePage: WKUIDelegate {
    func webView(
        _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
        for action: WKNavigationAction, windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        if let url = action.request.url { UIApplication.shared.open(url) }
        return nil
    }

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String, initiatedByFrame frame: WKFrameInfo) async {
        await withCheckedContinuation { (done: CheckedContinuation<Void, Never>) in
            let alert = UIAlertController(title: nil, message: message, preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: "OK", style: .default) { _ in done.resume() })
            show(alert) { done.resume() }
        }
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String, initiatedByFrame frame: WKFrameInfo) async -> Bool {
        await withCheckedContinuation { (done: CheckedContinuation<Bool, Never>) in
            let alert = UIAlertController(title: nil, message: message, preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in done.resume(returning: false) })
            alert.addAction(UIAlertAction(title: "OK", style: .default) { _ in done.resume(returning: true) })
            show(alert) { done.resume(returning: false) }
        }
    }

    func webView(
        _ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String,
        defaultText: String?, initiatedByFrame frame: WKFrameInfo
    ) async -> String? {
        await withCheckedContinuation { (done: CheckedContinuation<String?, Never>) in
            let alert = UIAlertController(title: nil, message: prompt, preferredStyle: .alert)
            alert.addTextField { $0.text = defaultText }
            alert.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in done.resume(returning: nil) })
            alert.addAction(UIAlertAction(title: "OK", style: .default) { [weak alert] _ in
                done.resume(returning: alert?.textFields?.first?.text ?? "")
            })
            show(alert) { done.resume(returning: nil) }
        }
    }

    /// Nothing to show it on: answer as if it was dismissed, or the page waits for ever.
    private func show(_ alert: UIAlertController, otherwise: () -> Void) {
        guard let presenter, !presenter.isBeingDismissed else { return otherwise() }
        presenter.present(alert, animated: true)
        // UIKit refused (it only logs): without this the page's script would wait for ever.
        if alert.presentingViewController == nil { otherwise() }
    }
}
