# Remote view: another machine's conversations

Code: `common/federation.rs` (polling, snapshots, forwarding), `common/remote.rs` (the ssh window),
`ConversationRegistry::merge_remote`, the gate in `serve/web.rs`.

Why it is built this way: [remote-view-product.md](remote-view-product.md). What an earlier attempt found
out: [remote-view-learnings.md](remote-view-learnings.md), with setting up the other machine in section 6.

```toml
[[remotes]]                       # `hive remote add <name> --ssh … --api …`
name = "homeserver"
ssh  = "me@10.0.0.9"              # only to open a window
api  = "http://10.0.0.9:8375"     # its `hive web`, by address or its own `.local` name (web.md)
                                  # without it nothing is listed

[web]
export_closed_days = 14           # how long a closed conversation is reported to others
attach_idle_minutes = 30          # close an ssh window nobody looked at (0 = never)
```

## The one danger

Both machines have a `🐝 hive` session and a pane `%1`. A local action that trusts a remote row's placement
hits the **local** window of that name. There are two defences; keep both.

1. Ask `Conversation::is_remote()` before any local action (kill, freeze, resume, fork, stage, a git
   probe, the recovery file, metrics), or use the plain gather, which has no remote rows. A command that
   only lists may add them with `federation::merge_snapshots`.
2. `merge_remote` rewrites every name so it matches nothing here: session `🐝 hive @pc`, pane `%7@pc`,
   parent `hive @pc/feat`. The pids are dropped.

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
  keys), so something new is refused until it is added. That holds only for a target the gate can see: the
  field names are in `CLAUDE.md`.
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
- Idle windows are killed by tmux id, never by index. The web data thread closes one that nobody looked at,
  or whose conversation ended there: the view would otherwise show another conversation under the old name.
- A dropped connection leaves mouse reporting on, so the terminal modes are reset.
- Copying text needs `set-clipboard on` at both ends; it is changed only from tmux's default.

`HIVE_SSH` replaces ssh in `tests/remote_view.rs`, where two `$HOME`s stand in for two machines.

## Asking a project there

`hive ask <project>@<remote> -- <brief>` hands work to a project registered on the other machine, and
the answer comes back here like a local child's. Code: `common/relay.rs` (why it is built this way is in
its `//!`), `cli/relay.rs`, `run_ask_remote` in `cli/spawn.rs`; test: `tests/remote_ask.rs` (two homes,
a fake ssh). Over the ssh the remote already has: no web endpoint, no API auth.

| Step | Where | What |
|---|---|---|
| check | there | `hive relay hello --project <p>`: version, protocol, whether it knows the project |
| record | here | the child's overlay: `reports_to`, `remote`, `spawned_at`, under an id minted here |
| start | there | `hive ask <p> --from <manager> --child-id <id> -` with the brief on ssh's stdin |
| relay | here | `hive relay pull <remote> <manager>`, detached, one per pair (`flock`) |
| fetch | there | `hive relay feed --manager <m> --after <n>`: inbox lines past the cursor, the children there |
| answer | there | `hive relay post`: messages as JSON lines on stdin, appended once per id |

- **The child knows nothing of this.** It reports and asks (`hive report`, `hive msg parent --wait`) into
  ITS machine's inbox file for the manager, whose id is unknown there; its wait and wake are that
  machine's. The relay brings the lines here (`host` set), then starts the usual `hive deliver`, so the
  pointer, `hive inbox`, `hive wait` and the wake work unchanged. A report settles the child's record
  here (`reported_at`), which `hive children` and `hive wait --all` count; until then it is **out**,
  never "lost" for having no window here.
- **Not lost, not twice**: the remote is only read; the cursor (`inbox/<m>.relay-<remote>.json`) moves
  after the append; a line already here is recognized by its id. A message to a child there
  (`--reply-to` on a line with `host`, or `child:<project>`) is appended to the outbox first (with
  `host`: the queue), posted, and retried by the relay with the same id; the remote skips an id it has.
- **The relay runs while there is something to fetch**: a child out, a child still open there (it may
  write again), a message not posted, a question sent there with no answer. It polls every 10 s, then
  30 s, backing off on failures; `hive inbox` fetches at once; `hive children`, `wait` and `msg` restart
  one that died, and so does `hive web` every minute (`relay::sweep`): a manager that sleeps for `hive wait`
  runs nothing itself, and its remote child counts as out until a report arrives.
- **A child that is [finished](children.md#after-the-report) and sleeps there doesn't keep it running**, or there would be an ssh
  call every 30 s for a day. A message to it starts the relay again. One that a person wakes there can report too: `hive web` makes one pass every
  10 minutes for those (`relay::look_at_resting`), and `hive inbox` asks at once.
- The remote answers each posted message on its own: **posted**; **refused** for good (not a child of
  the sender there), which leaves the queue, and `hive` files a notice in the manager's inbox that
  answers it (a `--wait` on it wakes, and the reply it carried no longer counts as answering:
  `reports::owed`); or **failed** for now (a write error there), which stays queued. A post that fails
  never holds back the lines a pass brought in.
- A report is settled here (`reported_at`) for every line a pass reads, not only a new one, and a
  failure stops the pass before the cursor moves. A relay that starts finds lines left unannounced
  and starts their delivery; `hive web` also starts one for a manager frozen by its own wait.
- **`--plan` and an older hive there**: before `--plan-mode` existed, `--plan` was Claude's plan mode and
  told the manager nothing. So on the wire a bare `--plan` (with `--child-id`) is still that, whichever side
  is older, and the new meaning is the hidden `--plan-to-manager` (`plan_via`). `relay hello` says whether it
  is known there; if not, no flag is sent and the rules travel in the brief (`plan_words`). Two gaps then, which
  `hive ask` prints: a project there that starts Claude in plan mode is not overridden, and a question the human
  answered in the child's window stays owed here until the manager replies to it.
- **The depth limit holds across machines**: the ask carries the manager's depth here
  (`--manager-depth`), recorded on the child there as `depth_above` and added by `reports::depth`.
- **Errors say which**: no such remote, no ssh target, unreachable (ssh's 255), hive not installed
  (127), too old (clap's "unrecognized subcommand", with its version), project unknown there (with its
  list), not trusted there (the remote's own refusal). Nothing is recorded before the check passes; a
  refusal by the remote `hive ask` removes the record. A link that drops or times out during the start
  keeps it: if
  the remote does not list the child within 3 minutes, the relay files it as "never started".
- `hive` there is found through `REMOTE_PATH` (`~/.local/bin` first in `hive relay`, Homebrew first in
  the attach). `hive_path` in a remote's config is still not used.
- Only fixed words reach the remote shell (`relay::remote_line`), each quoted; briefs and messages go
  over stdin.

**Not verified with two real machines** (only in the two-home test):

- **A tmux server started from ssh, and Claude's login.** When no tmux server runs there, the first ask
  starts one from the ssh session, and Claude inherits that session. On macOS Claude keeps its login in
  the keychain, which an ssh session usually can't open (`security` answers "User interaction is not
  allowed"); Claude then needs the login file in its profile (`.credentials.json`). `hive ask` prints a
  note when it started the server, and another when that profile has no login file. If Claude asks to
  log in, start tmux there from the machine's own screen (or run `claude setup-token` there) and ask
  again.
- A remote whose login shell is zsh: the tests run the remote line with `sh`.
- A laptop that sleeps: the relay's ssh fails, backs off, and resumes; not tried.

**Keeping the two in step**: `hive remote list` shows the hive installed on each remote (over ssh) next
to this machine's. `scripts/deploy-homeserver.sh`, run here after `cargo install`, puts this machine's
binary there: it refuses while a Claude process runs there, backs up to `~/hive-backup-<time>` (binary,
`settings.json`, `.tmux.conf`, commands, modes, config, the LaunchAgent plist), copies the binary under a
new name and renames it in (a new inode: macOS can kill a process whose binary was overwritten in place,
`OS_REASON_CODESIGNING`), runs `hive setup --yes`, compares `settings.json` as JSON (setup reorders its
keys), kickstarts the LaunchAgent that runs `hive web` (found by its plist, or `--label`), retries the
check for 90 s (a first start after a swap can be killed and relaunched by launchd; once restarted,
the dashboard must come back), and prints the rollback, or that nothing was replaced, on any exit after
the backup. `--force` runs it again with the same version there, to finish a deploy that stopped after
the swap. `--dry-run` only checks. It never runs `hive update`, which installs the last release
(v0.1.0) and so downgrades. Tested against a stand-in server (`tests/deploy_script.rs`).
