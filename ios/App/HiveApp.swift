import SwiftUI
import WebKit

@main
struct HiveApp: App {
    var body: some Scene { WindowGroup { RootView() } }
}

struct RootView: View {
    @StateObject private var page = HivePage()
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        ZStack {
            page.background.ignoresSafeArea()
            WebView(page: page)
                .ignoresSafeArea(.keyboard)
                .opacity(page.phase == .page ? 1 : 0)
            switch page.phase {
            case .page: EmptyView()
            case .connecting: ProgressView("Looking for hive")
            case .unreachable: Unreachable(page: page)
            }
        }
        .preferredColorScheme(page.phase == .page ? (page.pageIsLight ? .light : .dark) : nil)
        .sheet(isPresented: $page.showSettings) { SettingsView(page: page) }
        .onAppear { page.connect() }
        .onChange(of: scenePhase) { _, now in
            // Back in front: the network may have changed (home Wi-Fi ↔ VPN).
            // Only the background ends a recording: a banner or a permission prompt makes
            // the app inactive for a moment.
            if now == .active { page.connect(keepPage: true) }
            if now == .background { page.leftForeground() }
        }
    }
}

struct WebView: UIViewRepresentable {
    let page: HivePage
    func makeUIView(context: Context) -> WKWebView { page.view }
    func updateUIView(_ view: WKWebView, context: Context) {}
}

/// hive didn't answer at any address.
struct Unreachable: View {
    @ObservedObject var page: HivePage

    var body: some View {
        let tried = Addresses.urls
        VStack(spacing: 16) {
            Image(systemName: "wifi.exclamationmark").font(.system(size: 44)).foregroundStyle(.secondary)
            Text(tried.isEmpty ? "No address for hive yet" : "Can't reach hive").font(.title2.bold())
            if tried.isEmpty {
                Text("Add the address where `hive web` answers.")
            } else {
                Text("Nothing answered at:")
                VStack(spacing: 4) {
                    ForEach(tried, id: \.self) { Text($0.absoluteString).font(.footnote.monospaced()) }
                }
                Text("Is `hive web` running on the Mac, and is this iPhone on the same Wi-Fi or on the VPN?")
                    .font(.footnote).foregroundStyle(.secondary)
            }
            HStack(spacing: 12) {
                Button("Addresses") { page.showSettings = true }.buttonStyle(.bordered)
                Button("Try again") { page.connect() }.buttonStyle(.borderedProminent)
            }
        }
        .multilineTextAlignment(.center)
        .padding(32)
    }
}

/// The addresses, reading aloud (`VoiceSection`), and a way to load the page again.
struct SettingsView: View {
    @ObservedObject var page: HivePage
    @Environment(\.dismiss) private var dismiss
    @State private var rows: [Row] = Addresses.saved.map { Row(text: $0) }

    struct Row: Identifiable {
        let id = UUID()
        var text: String
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Button("Reload the page", systemImage: "arrow.clockwise") {
                        save()
                        page.reload()
                        dismiss()
                    }
                } footer: {
                    Text(page.base.map { "Showing \($0.absoluteString)" } ?? "Not connected")
                }
                VoiceSection(page: page)
                Section {
                    ForEach($rows) { $row in
                        TextField("my-mac.local or 10.0.0.2", text: $row.text)
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                    }
                    .onMove { rows.move(fromOffsets: $0, toOffset: $1) }
                    .onDelete { rows.remove(atOffsets: $0) }
                    Button("Add an address", systemImage: "plus") { rows.append(Row(text: "")) }
                } header: {
                    Text("Addresses")
                } footer: {
                    Text("Tried from the top; the first one that answers is shown. A name or an address is enough: http and port \(Addresses.defaultPort) are assumed.")
                }
                Section {
                    // Only fills the rows: Done saves, and then sees that the list changed.
                    Button("Back to the built-in addresses", role: .destructive) {
                        rows = Addresses.defaults.map { Row(text: $0) }
                    }
                }
            }
            // A sample that still talks ends with the sheet.
            .onDisappear { page.speaker.stop() }
            .navigationTitle("Hive")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) { EditButton() }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") {
                        if save() || page.phase != .page { page.connect() }
                        dismiss()
                    }
                }
            }
        }
    }

    /// True when the list changed.
    @discardableResult
    private func save() -> Bool {
        let typed = rows.map { Addresses.normal($0.text) }.filter { !$0.isEmpty }
        guard typed != Addresses.saved else { return false }
        if typed == Addresses.defaults { Addresses.reset() } else { Addresses.saved = typed }
        return true
    }
}
