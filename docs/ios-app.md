# The iPhone app: the phone page with a microphone and a voice

Code: `ios/` (Swift, its own Xcode project) and two parts of `src/serve/web.html`: "Dictation" and
"The iPhone's own voice". Nothing in the Rust build or in CI touches `ios/`, except tests that read
Swift files as text.

The dashboard is plain HTTP, so Safari gives the page no microphone. The app is a web view on the
same page, plus two things a page can't have: it hears you and writes the words into the message
box, and it reads a reply aloud with the iPhone's own voices, with no server. It is installed on
your own iPhone with a free Apple account. It is not in the App Store.

## How it works

- **The page is the app.** `HivePage` shows `/` in a `WKWebView`. Nothing of the dashboard is rebuilt
  natively. `alert`, `confirm`, `prompt` and links that open a new tab are handled by the app, because a
  web view shows none of them by itself. A link that leaves hive opens in Safari. Its cache never answers
  for hive: the page is `no-cache` and the data `no-store` ([web.md](web.md)).
- **A new version of the page needs no new install**: an open page loads it by itself, best on coming back to the app
  ([web.md](web.md#the-pages)).
- **Finding hive.** A list of addresses, tried in order: all are asked at once (`GET /api/config`,
  2.5 s) and the first in the list that answers is shown. Back in the foreground the app asks again,
  and loads the page anew only when a different address won (home Wi-Fi ↔ VPN). When none answers
  there is a screen with **Try again** and **Addresses**.
- **Settings.** In the app the page's header has a gear button (`#appBtn`). It opens a native sheet:
  reload the page, reading aloud (below), and edit the address list. The built-in list comes from
  `Config/Local.xcconfig`.
- **The bridge.** Two names for the microphone and two for the voice (below), in `Bridge`
  (`HivePage.swift`) and in `web.html`; tests in `src/serve/web.rs` fail when they differ.
  - The page posts `{do: "start" | "stop" | "cancel" | "settings", run: n}` to
    `window.webkit.messageHandlers.hiveMic`. `run` numbers the recording; the app sends it back with
    every call, and the page drops a call for a recording that is no longer the current one. That handler existing is how the page knows it is in the
    app: without it, the mic and gear buttons stay hidden and nothing else changes.
  - The app calls `hiveDictation.state("listening" | "idle", run)`, `.text(all the words so far, run)`
    and `.error(message, run)`. Text travels as an argument, never inside a script.
  - Only the main frame of the page at the address being shown (same scheme, host and port) may use
    the bridge (`Hive.isHive`).
- **The app never sends.** `/api/send` types into a Claude and can answer an open permission prompt.
  The app only fills the box; a person taps send. A test holds `hiveDictation` to that.
- **Stopping.** A second tap stops and waits for the last words, at most 8 s. A tap while it is still
  starting (a permission prompt, a language download) gives up, and the microphone never goes on.
  Typing in the box ends the recording and keeps what was typed. Sending, leaving the conversation,
  the page going to the background, a reload and the app going to the background all cancel: the
  microphone goes off at once and no more text is written. An error from the app (no permission, no
  language model, a phone call taking the microphone) is shown above the message box.

## Dictation

`Dictation.swift`: `SpeechAnalyzer` with one `DictationTranscriber` per language, all fed the same
audio, recognised on the phone (iOS 26+). The first use of a language downloads its model.

- **Two languages, no switch.** English (`en-US`) and Spanish: `es-<the phone's region>` when the
  recogniser has it, else `es-ES`. A language that can't be set up is left out; one is enough.
- **Which one is shown** (`LanguageChoice.swift`). Measured on a Mac: words still being heard carry
  **no** confidence; only settled text does, and text settles at a pause. So:
  1. until something has settled, the language of the last recording is shown;
  2. after that, the other language takes over only when its average confidence over the whole
     recording is higher by 0.15, or when the shown one has none yet and the other is at 0.6 or more;
  3. at the end the higher average wins, with no margin.

  The text can therefore change language only at a pause, usually once, after the first sentence. It
  never flickers word by word. The right language scored 0.85 to 0.99 and the wrong one 0.15 to 0.56
  with computer voices. The whole recording is shown in one language.
- **Hints.** Before each recording the app reads `GET /api/projects` from the address it shows and
  gives the recogniser the `display_name` and `key` of every project that is not archived. Nothing
  else. No answer in 2 s: it records without hints.

## Reading aloud

"Read Last" can be read by the phone itself: `AVSpeechSynthesizer`, the voices installed on the
iPhone, nothing sent anywhere. `Speaker.swift` plays, `SpeechText.swift` prepares the text,
`VoiceChoice.swift` picks the voice, `VoiceSection.swift` is the settings.

- **In the page.** With the setting on "iPhone voice" (the default), the bar with "Read Last" shows
  in every conversation that has a reply, also when `/api/config` says `tts: false`, and a reply that
  is already on screen can be read while hive doesn't answer. The button becomes "Stop" while it
  reads; a second tap, entering or leaving a conversation, a reload and a phone call stop it. "TLDR"
  needs the server's summary: it stays on the server's path and is hidden when the server has no TTS.
  With the setting on "hive's server" the page behaves as in Safari.
- **The voice bridge.** The page posts `{do: "ready" | "speak" | "hush", run: n, text}` to
  `window.webkit.messageHandlers.hiveVoice`. The app calls `hiveSpeech.mode(true | false)` (its
  setting: when the page says `ready`, and whenever it changes), `.state("speaking" | "idle", run)`
  and `.error(message, run)`. `run` numbers the reading, as for dictation. Only `mode(true)` switches
  the phone's voice on in the page, so Safari and the desktop never take that path.
- **The text is cleaned first** (`SpeechText.clean`, one function, unit-tested): emphasis and heading
  marks go, a heading or a list item becomes a sentence of its own, a code block is replaced by
  "Code block." (a fence closes only with its own character, at least as long), a link is read as
  its text, a bare URL as "link to github.com", a path with two or more slashes as its last part
  (`web.rs:120`; a path starts at a root, ends in a slash or ends in a file name, so `12/20/2026`
  and `yes/no/maybe` stay), emoji and the usual HTML tags are dropped. Inline code keeps its words
  as written, and other angle brackets are text (`Vec<String>`, `<project>@<remote>`). A table of up to 8
  rows is read row by row with the header's names ("File: a.rs, Lines: 10."); a longer one is only
  announced ("Table with 9 rows."). The spoken notes are in Spanish when most of the reply's own
  words are.
- **One voice per language, per sentence.** The cleaned text is cut in paragraphs and sentences.
  `NLLanguageRecognizer`, limited to English and Spanish, names each sentence's language; a sentence
  with fewer than 12 letters, or one where neither language reaches 0.6, takes the language of the
  sentence before it. Sentences in a row in the same language, inside one paragraph, are read as one
  part. So a reply that mixes both changes voice where the language changes.
- **Which voice** (`VoiceChoice`). The one chosen in the settings while it is still installed.
  Otherwise the best installed: quality first (Premium > Enhanced > default), then the region: the
  phone's own, then for Spanish `es-419`, `es-MX`, `es-US`, any other, and `es-ES` last (first when
  the phone is set to Spain); for English `en-US`, then `en-GB`. Among equals, the voice iOS itself
  picks for that language. Joke voices (Bells, Zarvox…) are never listed.
- **Settings.** "Read aloud with: iPhone voice / hive's server", and for the iPhone's voice a picker
  per language (name, region, quality), "Play sample" for each, and a speed slider (0.35 to 0.65 of
  `AVSpeechUtterance`'s scale; 0.5 is the system's normal). Better voices are downloaded in iOS:
  Settings > Accessibility > Spoken Content > Voices. Siri's voices are not available to apps.
- **Audio.** A `.playback` session, so it is heard with the ring switch on silent; other audio gets
  quieter while it reads and comes back after. `UIBackgroundModes: audio` lets a reading go on with
  the screen locked; back in front, the app tells the page again whether it still reads.
- **Never together with the microphone.** Starting a recording stops the reading and frees the audio
  session first. A reading asked for right after a recording was cancelled waits until that
  recording has given the session back. While a recording runs, "Read Last" is refused with "Stop dictating first.", since
  ending the recording could lose its last words. Nothing in the voice's code starts the microphone
  or sends a message; a test holds it to that.

## Build and install

Needs Xcode and `xcodegen`. Nothing personal is committed: the team id, the bundle id and the default
addresses are in `ios/Config/Local.xcconfig`, which git ignores.

```bash
cd ios
cp Config/Local.xcconfig.example Config/Local.xcconfig    # then fill it in
xcodegen                                                  # writes Hive.xcodeproj (ignored)

xcodebuild -project Hive.xcodeproj -scheme Hive -configuration Debug \
  -destination 'generic/platform=iOS' -derivedDataPath build -allowProvisioningUpdates build

xcrun devicectl list devices                              # the iPhone's identifier
xcrun devicectl device install app --device <identifier> build/Build/Products/Debug-iphoneos/Hive.app
```

- The iPhone must be unlocked, trusted by this Mac and in Developer Mode. The first time, trust the
  developer on the phone: Settings > General > VPN & Device Management.
- **Free signing lasts 7 days.** After that the app no longer opens until it is built and installed
  again. Nothing here does that on a schedule yet.
- On first launch iOS asks for the local network, and on the first recording for the microphone.
- `NSAllowsLocalNetworking` lets the web view load plain HTTP from a `.local` name or an IP address. A
  public host name needs HTTPS.

## Tests

```bash
cd ios && xcodegen
# Logic only (language choice, addresses, hints, the text cleaning, the parts by language, the voice choice):
xcodebuild test -project Hive.xcodeproj -scheme Hive -derivedDataPath build \
  -destination 'platform=iOS Simulator,name=<an iOS 26+ simulator>' -only-testing:HiveTests
# The page inside the app, against a hive web you started (never the one you work in):
TEST_RUNNER_HIVE_BASE=http://127.0.0.1:<port> xcodebuild test … -only-testing:HiveUITests
```

The UI tests need a conversation whose name contains `uitest` in that `hive web`, with a reply from
Claude that takes more than a few seconds to read, and a `hive web` started without `--tts-host`.
They set `HIVE_FAKE_DICTATION`, which in a Debug build replaces the microphone with a fixed
sentence, `HIVE_MUTE_VOICE`, which makes the voice read at no volume (the timing stays real), and
`HIVE_BASE`, which replaces the address list. One types text, taps the mic, and checks that the
words land after the text and that the button shows the listening state. The others check "Read
Last" with no server TTS (speaking, a second tap, leaving the conversation, reading to the end, a
recording stopping it and being refused during one), the page under the "hive's server" setting, and
the settings sheet reaching the page without a reload.

Two worktrees that run these at the same time need different simulators: the same bundle id on one
simulator makes each run install over the other.

## Not tested

- **Real dictation on an iPhone**: a voice, two recognisers at once on the phone's processor, how
  soon text settles with a live microphone, whether the hints help. The language rule was checked
  with its unit tests and with computer voices on a Mac, not with a person.
- Signing and installing this project (the build was checked with signing off).
- **The iPhone's voices on an iPhone**: how the Enhanced and Premium voices sound, the default
  picked on a real phone (the simulator has few voices and no downloads), the change of voice inside
  a mixed reply, the ring switch, ducking of other audio, a reading with the screen locked, a phone
  call. In the simulator the reading ran muted: its start, its end and its stops were checked, not
  its sound.
- The server's "Read Last" audio after a recording: the recording changes the audio session.
- The keyboard and the safe areas on a real phone, the local-network prompt, the VPN address.
