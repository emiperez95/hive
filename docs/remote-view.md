# Remote view: another machine's conversations

Code: `common/federation.rs` (polling, snapshots, forwarding), `common/remote.rs` (the ssh window),
`ConversationRegistry::merge_remote`, the gate in `serve/web.rs`.

Why it is built this way: [remote-view-product.md](remote-view-product.md). What an earlier attempt found
out: [remote-view-learnings.md](remote-view-learnings.md), with setting up the other machine in section 6.

```toml
[[remotes]]                       # `hive remote add <name> --ssh … --api …`
name = "homeserver"
ssh  = "me@10.0.0.9"              # only to open a window
api  = "http://10.0.0.9:8375"     # its `hive web`; without it nothing is listed

[web]
export_closed_days = 14           # how long a closed conversation is reported to others
attach_idle_minutes = 30          # close an ssh window nobody looked at (0 = never)
```

## The one danger

Both machines have a `🐝 hive` session and a pane `%1`. A local action that trusts a remote row's placement
hits the **local** window of that name. There are two defences; keep both.

1. Ask `Conversation::is_remote()` before any local action (kill, freeze, resume, fork, stage, a git
   probe, the recovery file, metrics), or use the plain gather, which has no remote rows.
2. `merge_remote` rewrites every name so it matches nothing here: session `🐝 hive @pc`, pane `%7@pc`,
   parent `hive @pc/feat`. The pids are dropped.

A command that acts uses the plain gather. One that only lists may add `federation::merge_snapshots`.

## Listing

- A conversation belongs to the machine that reports it. Nothing here records where one lives.
- The gather never waits for the network: one poller per remote stores its last answer, also on disk, so
  rows outlive a silent machine. They are marked and take no rank.
- Only a machine's own rows are exported, and a row that arrives with a `host` is dropped. That lets two
  machines list each other.
- Running here beats a remote claim for the same id. Frozen here beats closed there. A closed row that no
  project claims is not listed, unless it is pinned or frozen.
- **Anything but a 200 is "no answer", never "no rows".** `/api/registry` says 503 until its first gather.
- The two machines may run different builds: every wire field defaults, a row that can't be read costs
  only itself, and `/api/registry`, `__hive_remote` and `<session> @<host>` keep their names.
- A config that fails to parse at that moment changes nothing: read as "no remotes", it would drop every
  snapshot.

## What happens to a request about a remote row

| | |
|---|---|
| opened here | `/api/switch`, `Enter`, a click, `Ctrl+g`, `Ctrl+n/p`: the ssh window |
| forwarded to its machine | send, freeze, thaw, discard, resume, todos; reading messages, session info, todos |
| **refused** | close window, kill session, fork, stage, mode, connect, starting a todo, notes, stats |
| done here | skip, favorite and auto-approve, which are this machine's own flags |

- Its frozen entry, todos and transcript stay on its machine; nothing is recorded here. Thawing a row
  that is merely closed there is sent as a resume.
- The host is the **row's own**, never a field of the request. A session-keyed action is forwarded only
  when the session it names is the remote one.
- Forwarding answers from its own thread: a slow machine must not stall the dashboard.
- These are allowlists (`PROXIED_POSTS`, `PROXIED_GETS`, `REMOTE_SAFE_PATHS`, and `remote_allows` for TUI
  keys), so something new is refused until it is added. The gate finds a remote row by the request's
  `session`, `session_name`, `session_id`, `id` or `key` (a GET: `session`, `id`, `key`): **name a new
  endpoint's target with one of those**.
- A remote conversation that starts waiting on a person rings here (`RemoteNotifier`), never on first
  sight, and under the same mute rules.

## The ssh window

`remote::open_window` makes or finds a window named `<session> @<host>:<index>` in the hidden session
`__hive_remote`. That name is the only record of what it shows.

- **Quote twice**: the session name comes from another machine and crosses two shells. The index must be
  digits, the host a configured remote, and the name the one this machine gives that host's session.
- ssh runs with `BatchMode=yes`, a connect timeout and keepalives: it must never prompt or hang in a window
  nobody sees.
- **Each attach gets its own view**, a session grouped with the real one (`__hive_view_*`). Clients of one
  session share its current window, so two conversations of it would show the same one.
- The client must be the binary the running server was started from: after a `brew upgrade` a newer client
  fails with `not a terminal` while listing still works.
- Only exit status 255 (connection lost) is retried. A window that gave up sets `@hive_down` and is
  replaced, not reused: open the new one first, because killing the last window kills the session.
- Idle windows are killed by tmux id, never by index. The web data thread closes one that nobody looked at, or whose
  conversation ended there: the view would otherwise show another conversation under the old name.
- A dropped connection leaves mouse reporting on, so the terminal modes are reset.
- Copying text needs `set-clipboard on` at both ends; it is changed only from tmux's default.

`HIVE_SSH` replaces ssh in `tests/remote_view.rs`, where two `$HOME`s stand in for two machines.
