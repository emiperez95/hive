# The iPhone app: the phone page with a microphone

Code: `ios/` (Swift, its own Xcode project) and the "Dictation" part of `src/serve/web.html`.
Nothing in the Rust build or in CI touches `ios/`, except one test that reads a Swift file as text.

The dashboard is plain HTTP, so Safari gives the page no microphone. The app is a web view on the
same page, plus the one thing a page can't have: it hears you and writes the words into the message
box. It is installed on your own iPhone with a free Apple account. It is not in the App Store.

## How it works

- **The page is the app.** `HivePage` shows `/` in a `WKWebView`. Nothing of the dashboard is rebuilt
  natively. `alert`, `confirm`, `prompt` and links that open a new tab are handled by the app, because a
  web view shows none of them by itself. A link that leaves hive opens in Safari.
- **Finding hive.** A list of addresses, tried in order: all are asked at once (`GET /api/config`,
  2.5 s) and the first in the list that answers is shown. Back in the foreground the app asks again,
  and loads the page anew only when a different address won (home Wi-Fi ↔ VPN). When none answers
  there is a screen with **Try again** and **Addresses**.
- **Settings.** In the app the page's header has a gear button (`#appBtn`). It opens a native sheet:
  reload the page, and edit the address list. The built-in list comes from `Config/Local.xcconfig`.
- **The bridge.** Two names, in `Bridge` (`HivePage.swift`) and in `web.html`; a test in
  `src/serve/web.rs` fails when they differ.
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
# Logic only (language choice, addresses, hints):
xcodebuild test -project Hive.xcodeproj -scheme Hive -derivedDataPath build \
  -destination 'platform=iOS Simulator,name=<an iOS 26+ simulator>' -only-testing:HiveTests
# The page inside the app, against a hive web you started (never the one you work in):
TEST_RUNNER_HIVE_BASE=http://127.0.0.1:<port> xcodebuild test … -only-testing:HiveUITests
```

The UI test needs a conversation whose name contains `uitest` in that `hive web`. It sets
`HIVE_FAKE_DICTATION`, which in a Debug build replaces the microphone with a fixed sentence, and
`HIVE_BASE`, which replaces the address list. It types text, taps the mic, and checks that the words
land after the text and that the button shows the listening state.

## Not tested

- **Real dictation on an iPhone**: a voice, two recognisers at once on the phone's processor, how
  soon text settles with a live microphone, whether the hints help. The language rule was checked
  with its unit tests and with computer voices on a Mac, not with a person.
- Signing and installing this project (the build was checked with signing off).
- "Read Last" audio after a recording: the recording changes the audio session.
- The keyboard and the safe areas on a real phone, the local-network prompt, the VPN address.
