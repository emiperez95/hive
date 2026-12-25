# The dashboard: `hive web`, the board, usage, metrics, Chrome tabs

Code: `serve/web.rs` (HTTP, endpoints), `serve/server.rs` (views, attention), `serve/dispatch.rs` (todo →
work), `serve/metrics.rs`, `serve/*.html`, `board-common.{css,js}`, `common/usage.rs`, `common/conv_work.rs`,
`common/chrome.rs`. The endpoints are the `match` in `web.rs`.

```bash
hive web --dev    # from the repo root: pages are read from disk. Otherwise they are compiled in
hive web --port <n> --bind 127.0.0.1 --tts-host <url>
```

`[web] autostart = true` in `config.toml` makes the TUI start it in the hidden session `__hive_web`. Off
by default, because it listens on the LAN **with no login**.

## Structure

- **One data thread** gathers once a second, then publishes projections (active, conversations, metrics,
  registry). Handlers read those. One that is polled must never gather.
- **A refresh starts about 7 processes, whatever the number of windows** (one `list-panes -a`, two `ps`,
  and four small tmux questions), plus one `capture-pane` per session without a Claude, and a git probe
  when an idle tree changed. The gather leaves its tmux listing on the registry (`tmux_sessions`), and the
  active view reads that one. It was about 320 with a call per window and bare command names.
- **The request loop is serial.** Anything slow (a long-poll, the branch namer, a forwarded request)
  answers from its own thread, or every client stalls.
- This machine's export (`/api/registry`) is taken **before** other machines' rows are merged in.
- A request that names a remote row stops at one gate before every handler: see
  [remote-view.md](remote-view.md).
- The data thread also writes the recovery frame and the cached parents, so it is what keeps both right
  when no TUI is open.

## Endpoint rules

- Take an id, a session name or a registered key, and look the rest up here. The directory git runs in,
  or a new conversation starts in, never comes from the request. One exception stands: `/api/freeze`
  records the `cwd` it is sent, and the thaw starts there.
- An overlay is written only for a conversation that exists (`/api/stage`, `/api/conv-notes`).
- `/api/freeze` refuses when the named window no longer holds the named conversation.
- `/api/send` types whatever it gets, open prompt or not, because the phone answers prompts with it. Don't
  use it for text hive writes.
- Todo indices are 0-based.
- `/api/switch` moves the attached client, and so does starting a todo unless `switch: false` is sent. The
  phone sends it: it must not move the client on the desk.

**Starting a todo** (`dispatch.rs`): "send" is refused while the conversation blocks on a decision, since
the Enter would answer it. The branch namer runs `claude -p` with no user settings and no saved session,
so hive's own hooks don't record it. Its prompt goes on stdin: `--tools` swallows a trailing one.
In a new worktree the todo rides on the startup command only if that runs `claude`; else it would be typed
into some other program. Starting a todo never completes it.

## The pages

- `web.html` is the phone page. **The history entry is the state**: every overlay is in `OVERLAY_IDS` and
  opens through `openOverlay`, or closing it leaves the conversation.
- **The Attention tab, tapped while it is open, turns its order around**: newest first inside each tier,
  the tiers unmoved. It is the server's rank mirrored, never a second ranking, and only this page does it. A row
  with no rank stays last in both orders.
  The choice stays on the device (`hive.attentionNewestFirst`); the tab's arrow shows it.
- The mic button and the gear in the header show only inside the iPhone app, which fills the message
  box and never sends: see [ios-app.md](ios-app.md).
- **A sent message is drawn at once**, from the page's own list (`outbox`, in memory, per session and
  window), as sending → sent, or "Not sent" with Retry. The transcript's copy replaces it: a `user`
  message with the same text beyond those the chat already held, since `/api/messages` carries no time.
  **It may never come**: an answer to a prompt, and often a message typed while Claude is working (the
  transcript files it as `queued_command`, which the chat doesn't read). After 20 s it reads "not in the
  chat yet" and goes when the conversation is entered again.
- The message box is a `textarea` of one to five lines. Write it with `setBox`, which resizes it: a
  write from a script fires no `input` event. Enter sends, also with Shift; line breaks, which only a
  paste or dictation can put there, are turned to spaces on send.
- The logic of both is run in node by `tests/phone_page.rs`, which takes the page's script from the
  section comments: keep `// --- The message box ---` and `// --- Polling ---` around it.
- Links: only `http(s)` becomes an anchor. A `localhost` link is pointed at the host the page came from.
- The mode list (`MODES`) and the cache colours (`cacheState`) are copies of Rust tables, held equal by
  tests.
- `/board` and `/tasks/*` share `board-common.{css,js}`. Check both after a change.
- Text to speech is proxied (`/hls/*`) so the page stays same-origin, which iOS needs.

## The board

One card per conversation, in Now · Waiting · Later · Done. **The stage is set by hand, never inferred**,
and is separate from what Claude is doing. Unset reads as Now.

A drop acts on the window: Waiting and Later freeze it, Done closes it, Now thaws or resumes it. The stage
is written first, so the card stays in its column when the conversation comes back as frozen. A move to
anything but Waiting clears the reason. `hive stage` does the same from the CLI, but can't resume a closed
one.

## Token usage and cost

- The four token classes are never summed: cache reads dwarf the rest. `thinking` is part of output.
- Main and subagent spend are kept apart.
- **Prices come only from `[pricing.<model>]`** in `config.toml` (exact name, else the longest match). An
  unpriced model is named, never counted as free. hive ships no rates.
- Usage is read on demand for one conversation, from the byte where the last read stopped, which is
  always a line end. Never put it in the gather: it reads whole transcripts.
- `conv_work` takes links from message text only, and counts a publish only when its result has the link.

## `GET /metrics`

Prometheus text, scraped. Not pushed over OTLP, which needs an async runtime.

- A scrape must not gather: it formats the snapshot of the data thread. Before the first one, registry
  series are **left out**, not zero.
- Counters cover all time. A rolling window would read as counter resets.
- Status labels carry no payload (`needs_permission`, not the tool name), or the series multiply.
- Remote rows are not counted: each machine reports its own.
- A scrape answers from its own thread, on a copy of the snapshot: it never holds the request loop or the
  data thread. So does `/api/stats`, which shares its numbers.
- **No request waits for `pmset -g log`** (about three seconds of CPU). `machine::known_sleep_log` returns the
  last reading and starts the next in the background once that one is five minutes old. Only `hive stats`
  waits for its own.
- Active and web time are counted **up to the last reading, never past it**: time after it may turn out to
  be sleep, and taking it back would make a counter fall, which reads as a reset. So these two series
  move in steps of about five minutes, and are **left out** until the first reading is there (a few seconds
  after the first scrape). `/api/stats` says how far they reach in `time_until`, `null` before the first.
- `activity.jsonl` is parsed once per process: `ActivityLog` keeps the parsed lines and reads on from the
  last complete one. A file that shrank, was replaced or no longer has that line there is read again whole.
- macOS keeps about a week of `pmset` log. A sleep older than that is no longer subtracted, so an interval that
  held it grows again, by at most the two-hour cap.

## Chrome tabs (`hive open`, ports)

- JXA, not AppleScript, which sees only the main profile. Run it through `jxa()`, which gives up after
  5 s: Chrome can hang. The older port-tab calls don't yet.
- `hive open <url>` focuses a tab that already has it. **Chrome is the only record**: hive stores nothing
  about tabs. An Artifact matches by its id whatever its query; any other URL keeps its query.
- Address tabs by Chrome's ids. Indices move whenever a window is focused or a tab opens.
- After an Artifact is published, the hook starts a detached `hive open --dedupe`. It never closes the
  only tab on a page. The script that closes re-checks first: the tab it keeps must still be there, and a
  duplicate that has moved to another page is left alone.
- A new tab opens in the Chrome profile for `CLAUDE_CONFIG_DIR` (`CHROME_PROFILE` overrides). The TUI passes
  the conversation's own.
