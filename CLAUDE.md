# hive

Interactive Claude Code session dashboard for tmux, in Rust: a TUI popup, a web dashboard, a
terminal sidebar and a CLI for parallel Claude conversations and their worktrees.

**This file loads in every conversation, so it stays small.** It holds what can break things from
anywhere, plus an index. A feature is documented in its file under `docs/`, never here: at most it
gets one line in the index. A rule whose violation destroys data or kills sessions is also here.

## Commands

```bash
cargo build
cargo test                                  # common/ + ipc/ run twice (lib and bin targets)
cargo clippy --all-targets -- -D warnings
cargo fmt                                   # CI fails on unformatted code
cargo install --path . --root ~/.local      # how changes are tried by hand
hive setup                                  # hooks, tmux keys, slash commands, mode protocols
hive --help                                 # every command; `hive <cmd> --help` for its flags
```

- A pre-commit hook (`.githooks/`) bumps the patch version. Never bump it by hand.
- Stage files by name, never `git add -A`.
- After an install, a running `hive web` is still the old build. When it was autostarted (hidden tmux
  session `__hive_web`), restart only that one: `tmux respawn-pane -k -t '=__hive_web:'`.

## Architecture

No daemon, no async runtime: files are the state.

```
Claude hook → `hive hook <event>` → cache/state.json (+ notification, mode protocol)
the gather (common/conversations.rs; every 1 s in `hive web`, 2 s in the TUI)
   = transcripts on disk + live tmux windows + Claude's sessions/<pid>.json + state.json + overlay
   → ConversationRegistry → TUI · /api/* → sidebar, board, phone
```

- The base entity is the **conversation**, keyed by its Claude UUID (the transcript's basename).
  tmux names and paths are where it runs now, never its identity.
- One gather feeds every view. Order, tiers and marks are computed in Rust; clients only draw.

| Where | What |
|---|---|
| `src/main.rs`, `src/cli/` | argument parsing, one file per command; `cli/conversations.rs` is the TUI, `cli/sidebar/` the sidebar |
| `src/common/registry.rs`, `conversations.rs` | the model and its overlay; the gather |
| `src/common/instances.rs`, `claude_sessions.rs`, `jsonl.rs` | which windows run Claude; Claude's own records; transcripts |
| `src/common/tmux.rs`, `gitcmd.rs`, `process.rs` | the helpers the rules below are about |
| `src/common/foreman.rs` | the conversations another program, foreman, holds |
| `src/common/asleep.rs`, `auto_sleep.rs`, `run_work.rs`, `input_box.rs`, `cli/sleep_view.rs` | `hive sleep`: Claude ends, its window shows a view |
| `src/common/finished.rs`, `close_unused.rs` | children that reported and sleep; closing a window nobody uses |
| `src/common/timers.rs` | which idle conversations wait for a wakeup, a cron or a Monitor |
| `src/common/frozen.rs`, `activity.rs` | freeze / thaw; the activity log and the recovery frame |
| `src/common/fork.rs`, `reports.rs`, `modes.rs` | fork; spawn, messages and waits; modes |
| `src/common/worktree.rs`, `prune.rs`, `worktree_health.rs` | worktree lifecycle, cleanup, git state |
| `src/common/federation.rs`, `remote.rs`, `relay.rs` | other machines: polling and forwarding; the ssh window; asks over ssh |
| `src/common/tasks.rs`, `task_schema.rs` | task boards over Apple Reminders |
| `src/daemon/`, `src/ipc/` | hook events → `SessionState`, notifications; `state.json` |
| `src/serve/` | `hive web`: server, views, metrics, pages |
| `assets/modes/`, `.claude/commands/hive/` | texts that `hive setup` installs |

Modules open with a `//!` comment on how they work and why: read it before changing one.

**Data** is in `~/.hive/`: `projects.toml`, `config.toml`, `projects/<key>/hooks/` and `cache/`
(`state.json`, `conversations.json`, `frozen.json`, `worktrees.json`, `open-windows.json`,
`inbox/`, `todos.txt`, …). Transcripts belong to Claude, in `~/.claude*/projects/`: read them in
every profile, never edit one (`hive fork` copies one into another profile).

**Session names**: project `{emoji} {display_name or key}`, worktree `{emoji} [{key}] {branch}`
(a type other than `worktree` gives `{type}-{branch}`).

## Rules that apply everywhere

### tmux

- **Never touch the user's tmux server in a test or an experiment**: their conversations run in it.
  Isolate with `tmux -L <name>`, or set `TMUX_TMPDIR` **and unset `TMUX`**. With `TMUX` still set,
  `TMUX_TMPDIR` is ignored and `kill-server` hits the real one. hive passes no `-L`, so only
  the second form isolates a `hive` process.
- **tmux falls back to the user's server without a word when `TMUX_TMPDIR` names a missing directory.** A test
  that removed its directory before its `kill-server` ended every conversation once. End a server by its
  socket (`-S`), before its directory goes. Tests take their commands and that kill from
  `tests/support/`, which refuses a shared server. In `src/`, tmux is only started by `tmux::command()`.
- **Every target that names a session goes through `common/tmux.rs`.** tmux matches a bare name by
  prefix, so `-t "📊 Avateen"` can kill `📊 Avateen Hub`, and `[key]` reads as a pattern.
  - session: `exact` · window: `exact_window` · pane: `exact_pane`
  - `send-keys` to a session's current window: `exact_active_pane`. `exact` is not a pane target:
    the command is silently never typed.
  - ids (`%12`, `@34`) are already exact; don't wrap them. After `new-window -d`, type into the pane id
    it prints (`-P -F '#{pane_id}'`): the new window is not the current one.
- **A window index does not stay with its window**: it is reused once free, and closing one window can
  renumber the others. Close a conversation through `conversations::close_window` or `freeze_window`: both
  look again and kill by pane id. Any other kill goes by `@id`.
- **hive never types on its own into a Claude that `blocks_human()`**: the Enter approves the open
  permission prompt. Type only when its status is known (`reports::gate`). `/api/send` does not check:
  it is for text a person typed.
- **Anything interpolated into a shell command goes through `tmux::sh_quote`.** `{:?}` is not shell
  quoting: `$(…)` and backticks still run. A typed command is cut at about 1,024 bytes, so a prompt
  goes through `prompt_arg`, which has a long one read from a file (limit: `TYPED_COMMAND_MAX`).
- Hidden sessions (`__hive_web`, `__hive_remote`, `__hive_view_*`) never appear in a list or a cycle
  (`config::is_hidden_session`).

### foreman

- **A conversation that foreman holds is never opened or typed into**: two programs would write one
  transcript. A path that opens a known conversation or types into one asks `foreman::check` right before
  it does. hive never writes in foreman's folder (`~/.local/state/foreman`).

### State files

- **`state.json` is not the list of running conversations**: an entry goes after 10 idle minutes.
  Use the gather for anything that must see every live window.
- **A file that does not parse loads as empty, and must never be saved over as that.** `load` is for
  showing. What changes a file, or acts on something *not* being in it (a wait cleared, a child filed as
  ended, a checkout deleted), reads with `load_strict`, as `edit` does: an error that names the file
  and leaves it alone. Pass that error on to the person; a `let _ =` needs a comment that says why not.
  `state.json` and the caches are written anew instead. Which file is which: `docs/conversations.md`.
- A new field is `#[serde(default)]`, or the files written without it don't parse. A new value of an
  existing enum makes an older running build fail, and one from before `load_strict` then saves empty:
  write it under a new field, as modes do.
- **Older builds keep running** (`hive web`, sidebars) and rewrite the files. A field they don't know
  survives only at the **top level** of `ConversationOverlay` (`extra`): not inside a nested struct, and
  not in any other file. A new **mode** is written as `mode_ext`; leave it out of
  `Mode::read_by_older_builds` and that happens by itself.
- **Write `conversations.json`, `frozen.json`, `worktrees.json` and `projects.toml` through their `edit`**, the
  todos through `edit_active_todos` / `edit_todos` (a lock around load-modify-save). Nothing slow inside it, and never one `edit` of a file in another of the same.
- JSON and TOML state and the todo lists are written to `.tmp` and renamed (the other `.txt` lists are
  not). Append-only files get one `write_all` per line on an `O_APPEND` handle, newline included.
- `ProjectRegistry::add_project` replaces the whole entry: a caller refuses a key that is registered.
- **An empty live set never overwrites `open-windows.json`.** After a reboot nothing runs, and that
  file is the list of what to reopen.
- **A parser change needs a version bump** (`jsonl::SCAN_PARSER_VERSION`,
  `usage::USAGE_PARSER_VERSION`): the caches only notice that a file changed, not its reading.
- An id becomes a file name and an overlay key: resolve it to a full, plain id first (`resolve_id`,
  `registry::is_plain_id`).

### Deleting work

- **A branch or worktree is removed automatically only when nothing exists only there**: a clean
  tree and `prune::branch_unpushed == Some(0)`. `None` means "can't tell", so it stays. Check `HEAD` as
  well: another branch, or none, may be checked out there. Ignored files (`.env`, a local database) do
  not count as changes and go too.
- Never decide a deletion on `WorktreeHealth`: `merged` is true of a branch made a minute ago, and 0
  changes can mean that `git status` failed. Use `prune::worktree_facts`.
- `hive wt delete` kills the worktree's session with everything in it, so nothing automatic may call it
  while another conversation lives there (`instances::claudes_at`). It
  refuses a main checkout before its hooks and that kill: keep that order. A conversation started by
  `hive ask` shares its checkout and never deletes it.
- Freezing writes the entry to `frozen.json` **before** it kills the window, and refuses a session
  that is not on this tmux server. The entry is all that brings the window back.
- Freezing or closing the conversation that runs the command waits for its turn to end
  (`cli/stage.rs`). An immediate kill leaves an unfinished call that a thawed Claude runs again.
- Reminders keeps no history: every write to a task goes through `tasks::get_owned`, and a body is
  appended to (`--append`), not rewritten.

### Other machines

- **A row with a `host` is never acted on here.** Its session and window name things on another
  machine, and a local session may have the same name. Ask `Conversation::is_remote()` first.
- A command that acts uses the plain gather, which holds no remote row. Only the TUI loop and the
  web data thread merge them. A new TUI key is refused on a remote row until `remote_allows` lists it.
- A dashboard request about one is stopped by the gate in `serve/web.rs`, **which only sees a target sent
  as `session`, `session_name`, `session_id`, `id` or `key`** (a GET: `session`, `id`, `key`). An endpoint
  that names its target any other way skips the gate.
- **A child asked on another machine (`hive ask <project>@<remote>`) has `remote` on its overlay here**,
  and nothing here runs under its id: count it, read and answer it through `common/relay.rs`, never
  look for its window, transcript or worktree here. Its `spawn.cwd` is a path on that machine.
- Nothing typed by a person goes into an ssh command line: the remote runs fixed words
  (`relay::remote_line`, every one `sh_quote`d); briefs and messages go over stdin.

### Untrusted input

- **A read-only git probe goes through `gitcmd::read_only`**: the directory comes from a transcript,
  and `core.fsmonitor` in its config would run a program on `git status`. Network calls use
  `gitcmd::run_capped`.
- The dashboard has no login and listens on the LAN. A new endpoint takes ids and registered keys that
  hive looks up itself, never a path or a command, and creates no record for an unknown id. What another
  website sends is refused before every handler (`serve/guard.rs`); an endpoint that does something is a `POST`.

### Code

- No `tokio`, no async. Background work is `std::thread` with a mutex or a channel.
- On macOS `sysinfo`'s `cmd()` is empty for Claude and its parent links can be wrong: use
  `process::build_cmdline_map` and `build_children_map`. Keep the `System` alive between refreshes, or
  CPU reads as zero.
- The gather does no network and no git. The only git in the 1 s loop is the cached probe of idle
  windows (`annotate_attention`). A slow web request answers from its own thread: the loop is serial.
- What runs on a refresh loop or a polled request is spawned with `tmux::command()` or
  `process::command(name)`, never by bare name: on macOS that costs one process per PATH entry
  tried. One call for a whole listing, never one per session or window.
- The hook runs on every prompt and tool call: keep it fast and never let it fail.
- macOS-only code is behind `#[cfg(target_os = "macos")]` with a stub, since CI also builds on Linux.
- `-f` belongs to the global `hive --filter`: clap panics when a subcommand that claims it runs.
- Take the environment as parameters (`build_active`, `merge_remote`), so logic is testable without
  tmux. Errors are `anyhow::Result`.

## Tests

Unit tests are in the modules. `tests/cli_smoke.rs` runs the binary. Those with a
`no_tmux` guard (`ask.rs`, `new.rs`, `remote_view.rs`, …) need tmux (skipped without it, a failure in CI).

- A test that runs `hive` sets its own `$HOME` and unsets `CLAUDE_CONFIG_DIR`, `CLAUDE_PID`,
  `CLAUDE_CODE_SESSION_ID`, `TMUX` and `TMUX_PANE`: run from a conversation, it would otherwise act on that
  conversation and write into a real profile. Copy `World::cmd` in `tests/ask.rs`, and end its
  server with `support::kill_server`; the older smoke tests don't do all of this.
- A test command that can start something that stays (a tmux server, `hive web`) goes through
  `support::isolated`. On macOS it can otherwise hold another test's pipe, and that test never ends.
- The temp root of the tmux tests is `/tmp` **canonicalized** (`/private/tmp` on macOS): transcripts are filed under
  the resolved path, so with `/tmp` a window reads as not running Claude. Keep it short too: a tmux
  socket path is limited to about 104 bytes.

## Docs: read the one for what you are about to touch

| Before touching | Read |
|---|---|
| the gather, window → conversation, status, "last used", parents, foreman, freeze / thaw, recovery, the TUI lists, `hive overview` / `read` | `docs/conversations.md` |
| `hive fork`, `spawn`, `ask`, `report`, `wait`, `children`, `freeze`, `close`, `stage`, finished children | `docs/children.md` |
| `hive msg`, `hive inbox`, `hive mode`, `assets/modes/` | `docs/messages.md` |
| `hive link`, a click on a link to a conversation, `/c/<id>`, `prefix+b` | `docs/links.md` |
| `cli/sidebar/`, attention order, pings, Ghostty | `docs/sidebar.md` |
| `serve/`, the pages, the board, token usage, `/metrics`, Chrome tabs | `docs/web.md` |
| `hive task`, task boards | `docs/tasks.md`, then `docs/task-schemas.md` for the fields |
| anything with a `host`, `hive remote`, ssh windows, `hive ask <project>@<remote>`, the relay, `scripts/deploy-homeserver.sh` | `docs/remote-view.md` |
| `hive wt`, worktree cleanup, git probes | `docs/worktrees.md`, and `docs/hooks.md` for hook scripts |
| `ios/`, the mic button of the phone page | `docs/ios-app.md` |
| auth profiles (`CLAUDE_CONFIG_DIR`) | `docs/claude-auth-profiles.md` |
| `hive new`, `assets/alfred/` | `docs/alfred.md` |
| `hive greeting`, the conversation that hive opens once a day | `docs/greeting.md` |
| moving a project to another machine | `docs/moving-a-project.md` |
