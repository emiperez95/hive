import Foundation

/// One installed voice, as much of it as the choice needs. `Speaker` fills it from
/// `AVSpeechSynthesisVoice`; the tests make their own.
struct Voice: Equatable, Identifiable {
    enum Quality: Int, Comparable {
        case standard = 1, enhanced, premium

        static func < (a: Quality, b: Quality) -> Bool { a.rawValue < b.rawValue }
        var name: String {
            switch self {
            case .standard: "Default"
            case .enhanced: "Enhanced"
            case .premium: "Premium"
            }
        }
    }

    let id: String
    let name: String
    /// BCP 47, as iOS gives it: `es-MX`, `en-US`.
    let language: String
    let quality: Quality
    /// The one iOS itself picks for this `language`.
    var isSystemDefault = false

    var tongue: Tongue? { Tongue(rawValue: String(language.prefix(2)).lowercased()) }
    var region: String { language.split(separator: "-").dropFirst().first.map { $0.uppercased() } ?? "" }

    /// "Paulina · Spanish (Mexico) · Enhanced"
    var label: String {
        let place = Locale.current.localizedString(forIdentifier: language) ?? language
        return "\(name) · \(place) · \(quality.name)"
    }
}

/// Which voice reads a language when the person chose none.
enum VoiceChoice {
    /// Regions in the order wanted, best first. A region that is not listed comes after
    /// them, and for Spanish `ES` comes last unless the phone is set to Spain: someone in
    /// Latin America wants any Latin American voice before a Castilian one.
    static func regions(_ tongue: Tongue, phoneRegion: String?) -> [String] {
        let phone = (phoneRegion ?? "").uppercased()
        let usual = tongue == .spanish ? ["419", "MX", "US"] : ["US", "GB"]
        return ([phone] + usual).filter { !$0.isEmpty }
    }

    static func regionRank(_ voice: Voice, _ tongue: Tongue, phoneRegion: String?) -> Int {
        let order = regions(tongue, phoneRegion: phoneRegion)
        if let index = order.firstIndex(of: voice.region) { return index }
        // After the listed ones; Castilian after every other Spanish.
        return order.count + (tongue == .spanish && voice.region == "ES" ? 1 : 0)
    }

    /// The installed voices of one language, best first: quality (Premium > Enhanced >
    /// default), then region, then the one iOS picks itself, then the name.
    static func ranked(_ tongue: Tongue, among voices: [Voice], phoneRegion: String?) -> [Voice] {
        voices.filter { $0.tongue == tongue }.sorted { a, b in
            if a.quality != b.quality { return a.quality > b.quality }
            let ra = regionRank(a, tongue, phoneRegion: phoneRegion)
            let rb = regionRank(b, tongue, phoneRegion: phoneRegion)
            if ra != rb { return ra < rb }
            if a.isSystemDefault != b.isSystemDefault { return a.isSystemDefault }
            return (a.name, a.id) < (b.name, b.id)
        }
    }

    static func best(_ tongue: Tongue, among voices: [Voice], phoneRegion: String?) -> Voice? {
        ranked(tongue, among: voices, phoneRegion: phoneRegion).first
    }

    /// The voice to use: the chosen one while it is still installed, else the best.
    static func voice(
        _ tongue: Tongue, chosen: String?, among voices: [Voice], phoneRegion: String?
    ) -> Voice? {
        if let chosen, let voice = voices.first(where: { $0.id == chosen && $0.tongue == tongue }) {
            return voice
        }
        return best(tongue, among: voices, phoneRegion: phoneRegion)
    }
}
