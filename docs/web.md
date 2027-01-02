# The dashboard: `hive web`, the board, usage, metrics, Chrome tabs

Code: `serve/web.rs` (HTTP, endpoints), `serve/guard.rs` (what another website sends is refused), `serve/server.rs` (views, attention), `serve/dispatch.rs` (todo →
work), `serve/metrics.rs`, `serve/wire.rs` (tags, compression, chats in parts), `serve/*.html`, `board-common.{css,js}`, `common/usage.rs`, `common/conv_work.rs`,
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

## Another website is refused (`serve/guard.rs`)

There is no login, and a page open in the person's browser can send requests here. One check, before every
handler and for every path, answers `403` with the reason. It is no login: whoever reaches the port with
`curl` still does what they like.

- **`Host` must be an address (not `0.0.0.0`), `localhost` or this machine's own `.local` name.** Any other name is refused,
  also a bare host name, a Tailscale name or one in `/etc/hosts`: with DNS rebinding another site gives its own
  name this machine's address. So `[[remotes]] api` needs an address or the machine's `.local` name, and a
  reverse proxy must send such a `Host`. The name is asked for again when an unknown `.local` one comes in,
  every 10 s at most.
- `host.docker.internal` is let in for `/metrics` alone, for Prometheus in Docker.
- **`Origin`, when there is one, must be `http://` and the `Host`, port included.** A browser sends it with every
  `POST`; `curl`, the iPhone app's own calls, the sidebar and other machines' hives send none and pass.
- **`Sec-Fetch-Site` from elsewhere is refused**, another port of this machine included, except a link followed
  to a page or to `/metrics`. Never to `/api/` or `/hls/`.
- Pages carry `X-Frame-Options: DENY`, or a site could lay hive's buttons under its own.
- `Content-Type` is not checked: `Origin` already stops such a `POST`, and the page sends `/api/web-event` as
  `text/plain`.
- A refusal reads the body first, on its own thread: tiny_http reads the rest of one when the request is
  dropped, without a time limit, and a large upload that was abandoned hung the request loop for good.
- **Not covered:** a `GET` that another site makes over a `.local` name or a LAN address, as an image would
  (browsers send no `Sec-Fetch-Site` there), and one that a typed address redirects to (it says `none`). The site
  can't read the answer. **So an endpoint that changes something, or runs a model, is a `POST`.**

## What an answer costs (`serve/wire.rs`)

The phone page polls all the time, often over mobile data. Everything here is asked for in request
headers. An older page, the sidebar and another machine's hive send no tag, and get the full answer.

- **Unchanged is a `304`.** Pages, lists and chats carry an `ETag`. The page keeps the text and sends the tag
  itself (`pollText`, `readChat`). JSON is `no-store` and pages are `no-cache`, so no browser cache, nor the iPhone
  app's, answers for hive.
- **The tag of a list covers what a person reads.** CPU, memory, `state_secs` and a busy window's last tool call are
  left out (`sessions_tag`, `board_tag`, `conversations_tag`), or it would never match. The page counts ages on by
  itself (`tickAges`) and asks for the whole list from time to time, which bounds how old those figures get: 15 s
  for `/api/active`, 60 s for the others. A new field
  that moves by itself must be left out there too. One that a person must see at once must not.
- **An open chat gets only what is new.** `X-Hive-Have` carries checkpoints, `<n>.<hash of the first n messages>`, at
  1, 16 and 256 messages before the end. The page sends back what it was given; where one still holds,
  the body starts at message `X-Hive-From`. The server remembers nothing per client. Another transcript, a
  shorter one or an old message that changed fails the hash and goes out whole. The page puts the tail on the
  messages it held **when it asked**, so answers that cross are harmless.
- The page keeps the last four chats in memory: going back to one is a `304`.
- **One poll at a time per endpoint**: a timer skips while an answer is awaited (5 s at most, 15 s for a chat that comes
  whole), or a slow connection carries the same download several times. Fetches are numbered: one asked for
  earlier never replaces a later one.
- gzip above 1 KB. Pages and chats are kept compressed, so they cost one compression per change. The full body of a list
  with moving figures is another one each second, so it is compressed each time it goes out.
- A transcript is parsed again only when its size or time changed. `/api/messages` answers from its own thread.
  A transcript that can't be read is an error, never an empty chat: the page keeps what it shows.
- **`processes` is always empty in `/api/active`**; the info window reads them from `/api/session-info`. The field stays,
  because sidebars of older builds refuse a list without it.
- A chat on another machine is fetched from it whole at each poll; the saving is between here and the phone.

Measured for one minute of the real page (18 sessions): an idle chat of 270 messages 4.4 MB → 31 KB, one of
3000 messages 95 MB → 31 KB, one being written to 4.3 MB → 46 KB, the list 783 KB → 23 KB.

## Endpoint rules

- Take an id, a session name or a registered key, and look the rest up here. The directory git runs in,
  or a new conversation starts in, never comes from the request. `/api/freeze` takes the directory from
  its own list too: pages and other machines' hives still send a `cwd`, which is not read.
- An overlay is written only for a conversation that exists (`/api/stage`, `/api/conv-notes`).
- `/api/freeze` refuses when the named window no longer holds the named conversation; with no id it means
  the one the window holds. `/api/close-window` takes the id alone. Both look again right before the kill,
  which takes a gather, so they answer from their own thread.
- `/api/send` refuses a conversation that [sleeps](conversations.md#asleep): its window has no Claude to type to. The pages
  offer Wake, which is `/api/resume`: for a sleeping one that loads Claude, not the view.
- Otherwise `/api/send` types whatever it gets, open prompt or not, because the phone answers prompts with it. Don't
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
  the tiers unmoved. It is the server's rank mirrored, never a second ranking, and only this page does it.
  The choice stays on the device (`hive.attentionNewestFirst`); the tab's arrow shows it.
- **The Recent tab and the moon in the header** draw what the server says (`recent_rank`, `recent_group`, `hideable`):
  the rules are in [sidebar.md](sidebar.md#recent-and-hiding-what-sleeps). Lists take their rows through `awake(s)`,
  which also keeps the conversation that is open here. A working row reads "for 40m" here in Recent too,
  where the sidebar, which has no room for the word, reads `now`. Why a row is active (`active_why`) stands on the line where a
  busy one says what it runs: beside the place there is no room for it. The quiet line with the count sits above the list, outside of it.
  The choice stays on the device (`hive.hideAsleep`). Resume hides nothing: it lists closed conversations.
- Finished children ([sidebar.md](sidebar.md#finished-children)) are drawn by `finishedUnder`, below the row of their manager. Each list
  starts from `collectFinished`, takes them out as it draws, and puts what is left at its end (`finishedRest`).
  Which ones are open stays on the device (`hive.finishedOpen`).
- **Message marks** (`msgMark`): `?`, `✉` or `⧗`, the one the server names, on the rows of every list, before "Unsent draft". The sidebar has one
  column for the two and shows the mark alone. A test holds `MSG_MARKS` to `MsgMark`.
- In the flat lists (Attention, Recent) a child's row says who started it (`↰ <title>`), cut like the place. It is no link.
- **The lists are the sidebar's.** `cli/sidebar/parity.rs` draws one set of data in both (the page in node, through
  `tests/phone_lists.js`) and compares rows, order, headings, marks and folds, with and without hide sleeping. A change to one list fails
  there until the other has it. Groups and nesting of Live and Projects are built here as well (`renderLiveList`, `projectInfo`), from `placeOf`.
  **Different on purpose:**
  - A row that works reads "for 40m" in Recent, and a blocked one "waiting 8m", where the sidebar has the age of the last use.
  - The Attention order can be turned around. Several projects can be open, and a tap on the moon or an arrow is this device's own.
  - Titles are the conversations' own, also in Live, where the sidebar names a worktree's only row by its branch and takes other names from the tmux window.
    The branch is on the second line.
  - A message mark and "Unsent draft" both show. A draft is marked on the open conversation too: the page doesn't show that input box.
  - In Live a swipe skips the session, and its first row has its count of todos. Muting a project is in Projects.
  - Projects lists the worktrees where nothing runs, for starting a conversation there. What runs outside of a project has no bell and no buttons.
  - Skipped is one row per session, for the swipe that brings it back, and Frozen is not grouped by project: each row names its session.
  - A refresh is drawn at once. The sidebar holds one back while the pointer is over the list.
  - How many need you, which the sidebar has in its header, is the first heading of Attention.
- A machine that doesn't answer has no rows in Attention, a `✗` after its name elsewhere, and a line above the lists. Its rows show
  when they were last used, never "for 40m": that state may be over.
- "Unsent draft" on a row, and "Stays awake" in the info sheet, are `kept_awake` ([conversations.md](conversations.md#asleep)).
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
- **An open page follows the build** ("The page follows the build"). The server puts an id of the page's own content into it
  (`PAGE_ID`, `phone_page`) and sends the one it has now with every `/api/active`, as `X-Hive-Page`, a `304` too. So a build that left the
  page alone reloads nothing, and the id says nothing of the machine. When they differ the page reads `/` and loads itself anew, then shows the same tab,
  conversation and place (`viewNow`, `startPage`). The conversation is found by its id, and waited for: a hive that has just started lists nothing at first.
  - **It waits while something would be lost** (`wouldLose`): text in the message box, a message that is not in the chat yet or failed,
    the microphone, reading aloud, an open overlay, notes that are not saved, a conversation that is being started. Meanwhile a line reads "New version · Reload".
    **What can be lost by a reload and is in no overlay goes into `wouldLose`.**
  - Not within 10 s of a touch or a key, and not while hidden. Coming back to the page asks at once.
  - **Once per id and tab** (`sessionStorage`), also when the old page comes again. Without storage it never does it by itself. An older server sends no id, and nothing happens.
- The logic of these, and of the polling, is run in node by `tests/phone_page.rs`, which takes the page's script from the
  section comments: keep them (`// --- … ---`). The test names one that is gone.
- A link to a conversation (`/c/<id>`) opens it in place: see [links.md](links.md).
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
