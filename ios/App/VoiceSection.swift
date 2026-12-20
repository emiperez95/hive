import SwiftUI

/// The reading-aloud part of the settings sheet: who reads, with which voice per language,
/// and how fast.
struct VoiceSection: View {
    @ObservedObject var page: HivePage
    @AppStorage(VoiceSettings.phoneKey) private var onPhone = true
    @AppStorage(VoiceSettings.rateKey) private var rate = VoiceSettings.defaultRate
    @AppStorage(VoiceSettings.voiceKey(.english)) private var english = ""
    @AppStorage(VoiceSettings.voiceKey(.spanish)) private var spanish = ""
    /// Read from the system once per sheet.
    @State private var voices = Speaker.installed()

    var body: some View {
        Section {
            Picker("Read aloud with", selection: $onPhone) {
                Text("iPhone voice").tag(true)
                Text("hive's server").tag(false)
            }
            .onChange(of: onPhone) { page.tellVoiceMode() }
        } header: {
            Text("Read aloud")
        } footer: {
            Text(onPhone
                ? "“Read Last” is read on this iPhone, with the voices below. It needs no server."
                : "“Read Last” and “TLDR” are read by the server that hive web was started with (--tts-host).")
        }
        if onPhone {
            ForEach(Tongue.allCases) { tongue in
                Section(tongue.name) {
                    let ranked = VoiceChoice.ranked(tongue, among: voices, phoneRegion: Speaker.phoneRegion)
                    Picker("Voice", selection: tongue == .english ? $english : $spanish) {
                        Text(ranked.first.map { "Best installed (\($0.name))" } ?? "Best installed").tag("")
                        ForEach(ranked) { Text($0.label).tag($0.id) }
                    }
                    .pickerStyle(.navigationLink)
                    // A chosen voice that was deleted in iOS since: back to the best one.
                    .onAppear {
                        let chosen = tongue == .english ? english : spanish
                        guard !chosen.isEmpty, !ranked.contains(where: { $0.id == chosen }) else { return }
                        if tongue == .english { english = "" } else { spanish = "" }
                    }
                    Button("Play sample", systemImage: "play.circle") { page.speaker.sample(tongue) }
                        .disabled(ranked.isEmpty)
                }
            }
            Section {
                Slider(value: $rate, in: VoiceSettings.rates) {
                    Text("Speed")
                } minimumValueLabel: {
                    Image(systemName: "tortoise")
                } maximumValueLabel: {
                    Image(systemName: "hare")
                }
                .accessibilityIdentifier("Speed")
            } header: {
                Text("Speed")
            } footer: {
                Text("Better voices: Settings > Accessibility > Spoken Content > Voices, then download an Enhanced or Premium one. Siri voices are not available to apps.")
            }
        }
    }
}
