import SwiftUI
import WebKit

/// The names shared with the page (`src/serve/web.html`). A test in `src/serve/web.rs`
/// keeps both sides equal.
enum Bridge {
    /// The page posts `{do: "start" | "stop" | "cancel" | "settings"}` to this handler.
    static let handler = "hiveMic"
    /// The page's object the app calls: `state(s)`, `text(t)`, `error(message)`.
    static let page = "hiveDictation"
}

/// hive's dashboard in a web view, and the bridge that lets the page use the microphone.
///
/// The app only fills the message box. It never sends: sending types into a Claude and can
/// answer an open permission prompt, so that stays a tap on the page's own button.
@MainActor
final class HivePage: NSObject, ObservableObject {
    enum Phase: Equatable {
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
    /// start / stop / cancel run one after the other, in the order the page asked.
    private var queue: Task<Void, Never>?
    private var connecting = false

    override init() {
        let config = WKWebViewConfiguration()
        config.allowsInlineMediaPlayback = true
        config.mediaTypesRequiringUserActionForPlayback = []
        view = WKWebView(frame: .zero, configuration: config)
        super.init()
        config.userContentController.add(Weak(self), name: Bridge.handler)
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
        dictation.onText = { [weak self] text in self?.tell("text", text) }
        dictation.onFailure = { [weak self] message in self?.fail(message) }
    }

    // MARK: - Finding hive

    /// Find the first address that answers and show it. With `keepPage`, a page that is
    /// already showing that address is left as it is.
    func connect(keepPage: Bool = false) {
        guard !connecting else { return }
        connecting = true
        if !(keepPage && phase == .page) { phase = .connecting }
        Task {
            let found = await Hive.firstAnswering(Addresses.urls)
            connecting = false
            guard let found else {
                // A page that is showing stays: hive may only be asleep for a moment.
                if phase != .page { phase = .unreachable }
                return
            }
            if keepPage, phase == .page, found == base { return }
            base = found
            view.load(URLRequest(url: found, timeoutInterval: 10))
        }
    }

    func reload() {
        enqueue { await $0.dictation.cancel() }
        connect()
    }

    /// The app left the foreground: the microphone goes off.
    func leftForeground() {
        guard dictation.isListening else { return }
        enqueue {
            await $0.dictation.cancel()
            $0.tell("state", "idle")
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

    fileprivate func asked(_ what: String) {
        switch what {
        case "start": enqueue { await $0.start() }
        case "stop":
            enqueue {
                await $0.stopFake()
                await $0.dictation.stop()
                $0.tell("state", "idle")
            }
        case "cancel": enqueue { await $0.dictation.cancel() }
        case "settings": showSettings = true
        default: break
        }
    }

    private func start() async {
        if await startFake() { return }
        var hints: [String] = []
        if let base { hints = await Hive.projectNames(base) }
        do {
            try await dictation.start(hints: hints)
            tell("state", "listening")
        } catch {
            tell("error", error.localizedDescription)
        }
    }

    private func fail(_ message: String) {
        enqueue {
            await $0.dictation.cancel()
            $0.tell("error", message)
        }
    }

    /// Call one function of the page's object. The text travels as an argument, never as
    /// part of the script.
    private func tell(_ function: String, _ value: String) {
        view.callAsyncJavaScript(
            "window.\(Bridge.page) && window.\(Bridge.page)[name](value)",
            arguments: ["name": function, "value": value], in: nil, in: .page)
    }

    // MARK: - A stand-in for the microphone, for the UI test

    #if DEBUG
    private var fake: String? { ProcessInfo.processInfo.environment["HIVE_FAKE_DICTATION"] }
    private func startFake() async -> Bool {
        guard let fake else { return false }
        tell("state", "listening")
        tell("text", String(fake.prefix(fake.count / 2)))
        return true
    }
    private func stopFake() async {
        guard let fake else { return }
        tell("text", fake)
    }
    #else
    private func startFake() async -> Bool { false }
    private func stopFake() async {}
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
        // Only hive's own page, in its main frame, may ask for the microphone.
        guard message.frameInfo.isMainFrame,
              let body = message.body as? [String: Any], let what = body["do"] as? String
        else { return }
        Task { @MainActor in
            guard let page, message.frameInfo.request.url?.host == page.base?.host else { return }
            page.asked(what)
        }
    }
}

extension HivePage: WKNavigationDelegate {
    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        // Anything that isn't hive opens in Safari: this view is only the dashboard.
        guard action.targetFrame?.isMainFrame == true, let url = action.request.url,
              let scheme = url.scheme, ["http", "https"].contains(scheme)
        else { return .allow }
        if url.host == base?.host, url.port == base?.port { return .allow }
        await UIApplication.shared.open(url)
        return .cancel
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        // A new page knows nothing of a recording the old one began.
        enqueue { await $0.dictation.cancel() }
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
        connect()
    }

    private func failed(_ error: Error) {
        if (error as NSError).code == NSURLErrorCancelled { return }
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
        guard let presenter else { return otherwise() }
        presenter.present(alert, animated: true)
    }
}
