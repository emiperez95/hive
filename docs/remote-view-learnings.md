# Remote view — what the `remote-boxes` branch taught us

Written 2026-11-26. The `remote-boxes` branch (PR #5, 30 commits, 8,800 lines) built two things:
moving a conversation between machines, and seeing another machine's conversations here. Only
the second is in daily use. This page keeps what that work found out, for a rebuild of the
second part alone from `main`. The plan for the rebuild is in
[remote-view-product.md](remote-view-product.md).

Each item says what happened, not only the rule, so it can be judged again if the design changes.
Code names refer to the `remote-boxes` branch; read them there with
`git show remote-boxes:<path>`.

## 1. The model

- **A remote conversation is a row with a host, and nothing local may trust its placement.**
  It carries the other machine's tmux session and window. Any local action that takes those at
  face value hits a local session of the same name. On the branch every such action goes through
  `Conversation::is_remote()` / `flag_session()`. The places that needed a guard: freeze, close
  window, kill session, stage, fork, the recovery frame, `/metrics`, the attention git probe,
  `reopen_conversation`, the board's close-window.
- **Name remote sessions `"<session> @<host>"` wherever a name is a key.** Flags (skip, mute,
  favorite), groups and `SessionView` all key on the session name. Two machines both have a
  `🐝 hive` session.
- **One row per remote conversation.** The first version put the ssh window in a local session
  named after the project. The project was then listed twice, once as if it ran here. The ssh
  windows moved to a hidden session (`__hive_remote`), filtered like `__hive_web`.
- **Where a conversation is must not depend on a process being alive.** The other machine
  rebooted for a macOS update; its tmux died; the row vanished here, because the merge took only
  running and frozen conversations. Nothing was lost, but it looked lost. A machine must report
  its closed conversations too, and this machine must keep the last known rows when the other
  one does not answer, marked unreachable.
- **A local live window beats a remote claim for the same id.** The same transcript can exist on
  two disks (a copied project). The running local one wins; a stale local closed copy does not.
- **Never pass on a third machine's rows.** The export is this machine's own conversations only.

## 2. The wire

- **Export the registry's own `Conversation` rows (`GET /api/registry`), not `/api/active` or
  `/api/conversations`.** Those two are projections for the web page: no parent, no placement.
  The peer needs the model to merge.
- **One poller thread per remote; the gather only reads its cache.** 300 ms connect, 800 ms
  read, 1 s cadence. A remote that is down costs the 1 s gather nothing. The title bar shows
  `@name ✗`.
- **One-shot commands merge once, on demand** (`federation::merge_now`): `cycle-free`,
  `--detail`, `--project-detail`. They have no poller. All other one-shots use the plain gather
  and so cannot pick a remote row by accident.
- **A non-200 answer is an error, not an empty list.** Read as empty, it removes every row.
- **Fields must default when absent.** The two machines will run different builds for a while
  after every deploy.
- **Status, tier, age and pings come from the remote.** Nothing is derived again here. The git
  probe for "ready for review" never runs for a remote row: the checkout is not on this disk.

## 3. The attach window

The command is `ssh -t <host> "<PATH prefix>; tmux attach-session -t '=<session>:<index>'"`,
run in a window of the hidden session.

- **Prefix a PATH on every command sent over ssh** (`remote::REMOTE_PATH`: `/opt/homebrew/bin`,
  `/usr/local/bin`, `~/.local/bin`, `~/.cargo/bin`). A non-interactive ssh shell on macOS has
  none of them. `tmux attach` answered "command not found" on a machine where tmux works at its
  own prompt.
- **`BatchMode=yes` on every ssh hive runs.** It must fail, never prompt.
- **Keepalives** (`ServerAliveInterval=15`, `ServerAliveCountMax=3`). Without them a dead
  connection left a frozen window that looked alive. With them the window closes and the next
  `Enter` opens a new one. A `Reconnect` action does the same on request.
- **Quote the session name.** It holds spaces, emoji and `[brackets]`, and it comes from another
  machine. The branch has a test with a hostile name. Use `tmux::sh_quote` and the `=` exact
  target.
- **Window name `"<session> @<host>:<index>"`**, read back by `remote::attached_target`. This
  one name is how the sidebar marks "you are here", how a second `Enter` finds the open window,
  and how `prefix + d` knows which conversation the window shows.
- **The status line must name the conversation.** In an attach window tmux shows the session,
  which is `__hive_remote`. The branch rewrites the status format for that session to show the
  window name, and gives an unnamed window its conversation's title.
- **Copying text needs `set-clipboard on` in both tmux servers.** The selection belongs to
  Claude on the remote, so the copy runs there. The path back is remote tmux → OSC 52 → the ssh
  pane in the local tmux → the terminal. The default `external` drops it in the local tmux.
  Set it on every attach, on both sides, only when the value is still the default. Locally also
  set `get-clipboard off`, so a pane can write the clipboard but not read it.
- **A tmux client must match its server.** Found 2026-11-29: `brew upgrade` moved the home
  server's tmux to 3.8 under a server that had run 3.5a for four days. Every attach answered
  `open terminal failed: not a terminal`; listing commands kept working. The attach now runs
  the binary the running server was started from (`FIND_SERVER_TMUX` in `remote.rs`).
- **Two clients on one tmux session show the same window.** Found 2026-11-29 with two
  conversations in one session: both attach windows showed whichever was selected last.
  Each attach now makes a session grouped with the real one (`new-session -t`).
- **Every open connection ends together.** Found 2026-12-01: a network change (sleep, a VPN
  that reconnects) dropped three of four attach windows at once, and each stayed on a failure
  message that the next click reused. The window now reconnects by itself, a window that gave
  up is replaced on the next open, and the dashboard closes the ones nobody is looking at.
- **Nested tmux prefix.** The inner tmux needs a way to get the prefix. It was documented (an
  `F12` toggle in the server's `tmux.conf`) and never built or tested.
- **Port forwards** (`-L port:localhost:port`) are in the attach command on the branch. They
  were not used with the one real project.

## 4. Keys and the sidebar

- **The sidebar tried to `switch-client` to `"<session> @<host>"`**, a session that does not
  exist. The click did nothing. A click, the list's `Enter` and `Ctrl+g` must all go through one
  function that opens or finds the attach window.
- **`/api/ambient` must map a client sitting in an attach window back to the remote row**, or
  the "you are here" marker disappears.
- **`Ctrl+n/p` must read the same list the sidebar shows.** They first cycled only through
  attach windows already open, so a remote row in the sidebar could not be reached by key. They
  now read this machine's `/api/active` (one localhost request, no other machine contacted on a
  keypress) and fall back to open attach windows when the dashboard is down.
- **`Ctrl+g` ranks remote rows in the same attention order**, after one `merge_now`.
- **A conversation that is not running on its machine** is listed in the set-aside section. A
  click resumes it there (`/api/resume` or `/api/thaw` with a `host` field) and then attaches.
- **The detail of a remote conversation is asked of that machine**: CPU and memory from the
  federated row, the transcript tail from its `/api/messages`. Nothing local is probed.

## 5. Actions sent to the other machine

- A request that names a remote session is performed by that machine through its own API.
  Proxied on the branch: `send`, `freeze`, `thaw`, `discard-frozen`, `todos`, `resume`, and the
  reads `messages`, `session-info`, `todos`.
- **`kill-session` on a remote row is refused.** `switch` opens the attach window.
- **A `host` field in a request body may route only the paths that need it** (`thaw`,
  `discard-frozen`, `resume`). On any other path it is ignored. Otherwise it forwards
  `kill-session` past its refusal.
- **Notifications are raised here, not there.** The remote's hook notifier rings the remote's
  screen. `RemoteNotifier` in the web data thread rings locally when a remote conversation
  enters a blocked state, once, never on first sight, and it obeys the three mute levels and
  the per-conversation override through `should_notify`.
- **Not proxied on the branch:** `todo-dispatch`, `conv-notes`, `conv-stats`. The TUI detail
  disables todos for a remote row.

## 6. Running hive on the other machine (macOS)

- **The web server must run in the desktop session.** Over ssh the login keychain is locked, and
  Claude keeps its login there. A tmux server started from an ssh shell gives every Claude in it
  "Not logged in". Run `hive web` as a LaunchAgent in the `gui/<uid>` domain; the tmux server it
  starts inherits the unlocked keychain. Never start tmux there from a plain ssh shell while no
  server is running.
- **Claude must be logged in on that machine**, once, by a person.
- **Never overwrite the binary in place.** `scp` over an existing executable rewrites the same
  inode, the cached code signature no longer matches, and every run is `Killed: 9`. Copy to a
  new name and `mv`.
- **A reboot closes everything and nothing reopens it.** The recovery screen only offers, and
  nobody is at that screen. macOS installed an update and rebooted the machine at least once.
- **Without `hive setup` on that machine there are no Claude hooks**, so a prompt shows as
  "needs you" without saying which prompt.
- **The dashboard has no authentication.** It binds `0.0.0.0` by default. `hive web --bind
  127.0.0.1` plus an ssh forward was built and verified as the closed alternative.

## 7. Testing

- **Two `$HOME`s stand in for two machines.** Each has its own private tmux server and its own
  `hive web` on a free port. `HIVE_SSH` replaces the ssh program with a script that runs the
  command under the second home.
- **A fake `claude` must write its own `sessions/<pid>.json`**, or it is not detected as live.
- **tmux socket paths are limited to about 104 bytes.** A long temp directory name fails with
  "File name too long".
- **A test that builds a remote command must not reach the real tmux.** Put a fake `tmux` first
  on `PATH` and remove `$TMUX`.
- **The macOS CI runner has no tmux.** Install it in the workflow, or these tests fail there.
- **Real Ghostty clicks cannot be reproduced from a test.** The sidebar's always-on trace
  (`cache/sidebar-trace.log`) is how the click bugs were found.

## 8. Known problems, not solved

| Problem | Detail |
|---|---|
| `/api/send` truncated a long prompt | The remote Claude reported the end missing. Not traced. |
| Pings on remote rows | They clear when the conversation goes busy, not when you land on its attach window. |
| Phone Resume view | Does not pass `host`, so it cannot resume a closed remote row. |
| Reopen after a reboot | Nothing does it on a machine with nobody at the screen. |
| Not-running remote rows | Covered by unit tests only; never exercised against a real closed remote conversation. |
| Started on the remote, then closed | Listed only while running or frozen, unless a move had been recorded. |
| ssh | Tested through a shim, plus daily use with one real machine. No automated test uses a real sshd. |

## 9. What the rebuild leaves out, and what goes with it

Left out: boxes (pack, unpack, push, pull, send, mark), the box HTTP API and
`accept_boxes`, `project export/import`, the sandbox (`srt`), the "project lives on another
machine" lock, the overlay's `location`, pre-trusting an unpacked worktree, the pack gate.

Rules that only existed because of moves, and so are not needed:

- "A closed remote row is listed only when it was shipped from here or its project lives there."
- `settle_homes`, `project-hosts.json`, `check_unchanged_since_pack`, whole-id-only requests.

## 10. Other work that is related

Checked on 2026-11-26: every branch, local and on the remote, and all five pull requests.

| Where | What | Use |
|---|---|---|
| PR #5 `remote-boxes` | The only open PR. 30 commits. | Source for this page. |
| Uncommitted in the `remote-boxes` worktree | Clipboard fix (keep); whole-project move (left out). | The clipboard fix is in section 3. |
| `7a213c4` (2026-03-20), removed in `909ead7` (2026-04-21) | An earlier remote monitor over an ssh stdio protocol: `hive serve --stdio`, `hive remote sync` writing `remote-<key>.json`, reconnect with backoff, permission approval sent over ssh. Removed before the repo went public "to revisit with a clearer design". | Not reused. It shows the feature has been wanted since March. Its on-disk snapshot per remote is the idea section 1 asks for again. |
| `feature/remote-sessions`, `feature/remote-launch` | The same March work; one extra commit that is already on `main`. | Nothing to take. |
| `backup/remote-boxes-pre-rebase`, `…-rebase2` | Older copies of this branch. | Nothing that is not on `remote-boxes`. |

Three things on the branch are not about remotes at all and would be lost with it. Each needs
its own decision:

- **The sidebar trace** (`5cdb886`): every click and switch appended to `sidebar-trace.log`.
- **The action menu** (`a4b67a2`): `Space` in the conversation and project details opens a menu
  of the screen's own keys.
- **`hive web --bind`** (`48de8a5`): choose the address the dashboard listens on.
