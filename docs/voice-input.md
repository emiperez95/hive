# Voice in the web app: where it stands and the options

Written 2026-11-27 from a planning conversation. Nothing here is built except
text-to-speech. The iOS and Apple-program facts below are from memory and were
not checked against Apple's current documentation; verify them before acting.

## Where things stand

**Text-to-speech** exists in the phone page: "Read last" and "TLDR" stream audio
from the TTSQwen service through hive (`/api/tts-hls`, `/api/tts-cancel`, `/hls/*`).
Two problems as of this date:

- A plain `hive web` ignores `[web] tts_host` in `~/.hive/config.toml`. Only the
  TUI's autostart passes it (`ensure_web_autostart`, `serve/web.rs`). A manual
  restart of `__hive_web` therefore comes up with TTS off and the buttons hidden.
  Fix: fall back to the config when `--tts-host` is not given.
- The configured server, `http://10.18.1.2:9800`, answered ping but nothing
  answered on port 9800.

**Speech-to-text** is not in hive, on any branch. The voice prototype is the
separate `speakToMe` project (`/side`: a forked conversation in a popup, spoken
to with Claude Code's `/voice`, answered through a local Kokoro server). Its
README plans a move into hive as `hive side`; that has not happened.

## The goal

Dictate a message to a conversation from an iPhone or iPad, ideally with one
tap, without depending on more outside services.

## Options, least work first

| Option | One-tap button | Needs | Notes |
|---|---|---|---|
| iOS keyboard dictation | No | Nothing | Works today over HTTP. Apple's engine, on the device on recent hardware. A page cannot press the key. |
| Safari speech API (`webkitSpeechRecognition`) | Yes | HTTPS | Same Apple engine. May send audio to Apple. May not work from a home-screen icon. |
| iOS Shortcut ("Dictate Text", then POST to `/api/send`) | Sort of | A shortcut per device | Leaves the page for Shortcuts and back. Unclear how cleanly text returns to the right conversation. |
| Thin native wrapper (web view + native mic button) | Yes | Xcode, signing | Uses Apple's speech framework directly. Plain HTTP to the LAN is fine. |
| Full native app | Yes | A second UI | Rebuilds the web page in Swift. Ruled out. |

HTTPS for the Safari route does not need an outside service: hive can serve it
with a certificate generated once and trusted on each device. `tailscale serve`
is the lower-effort alternative if Tailscale is already in use.

## The native app question

A wrapper would fix speech properly and remove Safari's navigation quirks. It
would not give notifications for free: alerts while the app is closed need
Apple's push service and a paid account.

Costs: a Swift codebase beside the Rust one, and signing. With a free Apple ID an
app must be reinstalled from Xcode every 7 days. With the paid program, TestFlight
builds last 90 days.

Apple Developer Program, as recalled: one flat yearly fee (USD 99), unlimited
apps on all Apple platforms, TestFlight included, plus Mac signing and
notarization (useful for hive's public macOS binaries). No per-app fee. Apple
takes a commission only on paid apps and in-app purchases. Apps come down if the
membership lapses. A wrapper around a private dashboard would likely fail public
App Review, but TestFlight or direct install is enough for personal devices.

## Recommended order

1. Make the message box multi-line and dictation-friendly. It is a single line
   with autocorrect and capitalisation off, which suits commands, not speech.
2. Use keyboard dictation for a week. Stop here if it is good enough.
3. If a one-tap button is still wanted: with a paid developer account, build the
   thin wrapper; without one, add HTTPS to hive and the Safari speech button,
   shown only when the browser reports the API.

## Open questions

- Is a paid Apple Developer account wanted for other apps anyway? That makes the
  wrapper a cheap first project.
- How are the iPad and phone reaching the Mac (LAN address, hostname, Tailscale)?
- Does Safari's speech API work from a home-screen icon on the current iOS?
- Where does the TTSQwen service run now?
