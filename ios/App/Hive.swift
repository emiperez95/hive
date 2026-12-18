import Foundation

/// Where hive's dashboard may answer, in the order tried. The defaults come from the build
/// (`Config/Local.xcconfig`, through Info.plist); the settings screen can replace them.
enum Addresses {
    private static let key = "addresses"

    static var defaults: [String] {
        let info = Bundle.main.infoDictionary
        let hosts = (info?["HiveHosts"] as? String ?? "").split(separator: " ").map(String.init)
        return hosts.map { normal($0) }.filter { !$0.isEmpty }
    }

    static var defaultPort: String {
        let port = Bundle.main.infoDictionary?["HivePort"] as? String ?? ""
        return Int(port) == nil ? "8375" : port
    }

    static var saved: [String] {
        get { UserDefaults.standard.stringArray(forKey: key) ?? defaults }
        set { UserDefaults.standard.set(newValue, forKey: key) }
    }

    static func reset() {
        UserDefaults.standard.removeObject(forKey: key)
    }

    static var urls: [URL] {
        #if DEBUG
        // The UI test points the app at its own hive web.
        if let forced = ProcessInfo.processInfo.environment["HIVE_BASE"], let url = URL(string: forced) {
            return [url]
        }
        #endif
        return saved.compactMap { URL(string: normal($0)) }
    }

    /// `my-mac.local` → `http://my-mac.local:8375`. Empty when it can't be an address.
    static func normal(_ typed: String, port: String = defaultPort) -> String {
        var text = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return "" }
        if !text.contains("://") { text = "http://" + text }
        while text.hasSuffix("/") { text.removeLast() }
        guard var parts = URLComponents(string: text), let host = parts.host, !host.isEmpty,
              parts.scheme == "http" || parts.scheme == "https"
        else { return "" }
        if parts.port == nil, parts.scheme == "http" { parts.port = Int(port) }
        parts.path = ""
        parts.query = nil
        parts.fragment = nil
        return parts.string ?? ""
    }
}

/// The few things the app asks hive itself. The dashboard has no login.
enum Hive {
    private static func session(seconds: TimeInterval) -> URLSession {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = seconds
        config.timeoutIntervalForResource = seconds
        config.waitsForConnectivity = false
        return URLSession(configuration: config)
    }
    private static let probes = session(seconds: 2.5)
    private static let hints = session(seconds: 2)

    /// Does hive answer here? Asks the smallest endpoint and checks that it is hive's.
    static func answers(_ base: URL) async -> Bool {
        struct Config: Decodable { let tts: Bool }
        guard let (data, _) = try? await probes.data(from: base.appending(path: "api/config"))
        else { return false }
        return (try? JSONDecoder().decode(Config.self, from: data)) != nil
    }

    /// The first address in the list that answers. All are asked at once, and the wait ends
    /// as soon as every address before an answering one has said no.
    static func firstAnswering(_ bases: [URL]) async -> URL? {
        await withTaskGroup(of: (Int, Bool).self) { group in
            for (index, base) in bases.enumerated() {
                group.addTask { (index, await answers(base)) }
            }
            var known: [Int: Bool] = [:]
            for await (index, ok) in group {
                known[index] = ok
                if let winner = winner(known) {
                    group.cancelAll()
                    return bases[winner]
                }
            }
            return nil
        }
    }

    /// The lowest index that answered, once every index before it is known to be dead.
    static func winner(_ known: [Int: Bool]) -> Int? {
        var index = 0
        while let ok = known[index] {
            if ok { return index }
            index += 1
        }
        return nil
    }

    /// Is this hive's own page? Scheme, host and port must all be the ones being shown. It
    /// decides who may use the microphone bridge and what stays inside the app.
    static func isHive(_ url: URL?, base: URL?) -> Bool {
        guard let url, let base, let host = url.host, !host.isEmpty else { return false }
        return url.scheme == base.scheme && host == base.host && url.port == base.port
    }

    /// The names of the projects that are not archived: hints for the recogniser. Empty when
    /// hive doesn't answer in two seconds, and the recording goes on without them.
    static func projectNames(_ base: URL) async -> [String] {
        guard let (data, _) = try? await hints.data(from: base.appending(path: "api/projects"))
        else { return [] }
        return projectNames(from: data)
    }

    static func projectNames(from data: Data) -> [String] {
        struct Project: Decodable {
            let key: String
            let display_name: String?
            let archived: Bool?
        }
        guard let projects = try? JSONDecoder().decode([Project].self, from: data) else { return [] }
        let names = projects.filter { $0.archived != true }.flatMap { [$0.display_name ?? $0.key, $0.key] }
        return Array(Set(names.filter { !$0.isEmpty })).sorted()
    }
}
