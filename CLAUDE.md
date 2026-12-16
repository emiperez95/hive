# hive

Interactive Claude Code session dashboard for tmux. Runs as a popup (`prefix + d`) to monitor, switch between, and manage parallel Claude sessions.

## Quick Reference

```bash
cargo test                # 819 tests (770 unit + 41 CLI smoke + 5 ask + 3 remote-view; the last two need tmux)
cargo build               # dev build
cargo clippy --all-targets -- -D warnings
cargo fmt                 # CI has a fmt gate — run before committing
cargo install --path . --root ~/.local  # install binary
hive setup                # register hooks + tmux keybinding
```

> `cargo test` prints 1337 passing because `common/` + `ipc/` compile into **both** the lib and
> bin targets and run twice. Distinct tests: 770 unit + 41 smoke + 5 ask + 3 remote-view.

## The TUI (conversation-first)

hive has a single interactive view: the **conversation-first** TUI in
`src/cli/conversations.rs`. Its base entity is the **Claude conversation** (UUID-keyed), so
closed/resumable and frozen conversations are first-class, not just live tmux sessions. `main.rs`
dispatches bare `hive` / `hive tui` to it; see **Conversations TUI** below.

The old **classic session-first TUI** (`src/tui/`) was retired in the cutover — `git log` for
its history. Its one non-ported feature, permission approve/reject from the dashboard, is
documented in `docs/permission-approve-reject.md` for future revival. The web dashboard
(`serve/`) has also been ported to the conversation model: it now projects the shared
`ConversationRegistry` (via `common/conversations.rs`) into its wire shapes, so both the TUI
and the web run off one gather. The old per-endpoint session gather (`gather_session_data`) and
`/api/sessions` are gone; `ClaudeStatus` survives only as the JSONL-parse intermediate the
registry's live-status recovery uses.

## Architecture

File-based state, no daemon, no async runtime:

```
Claude hook fires → hive hook <event>  → reads stdin JSON, updates state.json, sends notification
TUI (1s refresh)  → reads state.json   + tmux sessions + sysinfo + libproc + Chrome JXA (on-demand)
```

**Data flow**: `hive hook` writes `state.json` atomically (write .tmp, rename). TUI reads it each refresh cycle. No locking needed.

**Important**: `state.json` is *ephemeral* — the hook handler prunes entries after 10 min of
inactivity, so a long-idle-but-running Claude window often has **no** hook entry. Anything
that must see every live Claude window (the conversation model) cannot rely on it alone.

## CLI

```
hive                    # open conversations TUI (default; also prefix + s)
hive --detail           # conversations detail for the current window (prefix + d)
hive --project-detail   # PROJECT detail for the current window (prefix + a)
hive --picker           # conversations, start in Browse + search
hive --filter <q>       # conversations, start in Browse + search pre-filled with <q>
hive conversations      # explicit; --list for a static listing (also used when piped)
hive overview [-p <key>]… [--profile <name>] [--since <days>] [--json]  # what every conversation is doing + what is left to do, per project; read-only
hive read <id> [--last N] [--full]  # one conversation's recent messages as plain text; opens and wakes nothing
hive stats [--days N]   # usage summary from the activity log (default 7 days)
hive open <url>…        # focus the Chrome tab that already has the URL (reloading an Artifact), else open it
hive start              # auto-attach to first available session (or fall through to picker)
hive start --sidebar    # …in Ghostty, first open the terminal sidebar as a split of this tab
hive sidebar            # the sidebar as a terminal UI (see Terminal sidebar)
hive sidebar --split    # open it on the right of the current Ghostty tab (no-op if there is one)
hive --debug            # enable debug logging
hive hook <event>       # process hook event from stdin (Stop, PreToolUse, PostToolUse, PermissionRequest, UserPromptSubmit, Notification)
hive setup              # register hooks, agent, tmux keybindings
hive uninstall          # remove hooks + tmux keybindings
hive update             # update to latest version from GitHub + re-run setup
hive --version          # print current version
hive cycle-next         # switch to next tmux session (skipping skipped)
hive cycle-prev         # switch to previous tmux session
hive cycle-free         # jump to the next non-busy Claude window, in attention order
hive window-next        # switch to next tmux window in the current session
hive window-prev        # switch to previous tmux window in the current session
hive connect <key>      # create/attach tmux session for a registered project
hive project add <key>  # add a project to the registry (all config flags, incl. --auth-profile)
hive project remove <key> # remove a project from the registry
hive project archive <key>   # archive a project (hide from picker + default list)
hive project unarchive <key> # unarchive a project
hive project list [--all]    # list configured projects (--all includes archived)
hive wt new <project> <branch>  # create worktree + tmux session (hooks), switch into it
hive wt new <project> <branch> --no-switch  # …and stay where you are
hive fork [-- <directive>]                  # split the conversation running this in two: fork in a new window beside it
hive fork --wt <branch> [-- <directive>]    # …into a NEW worktree branched off the source's checked-out branch
hive fork --to <project|project/branch>     # …into a registered project / worktree   (--switch: land in the fork)
hive spawn <project> <branch> -- <brief>    # hand work to a FRESH conversation in a new worktree; it reports back to the one running this
hive report -- <summary>                    # (the spawned conversation) tell the manager it's done — adds branch, commits ahead, clean/dirty
hive inbox [--all] [--peek]                 # read the reports and messages sent to it, and the replies it owes
hive children                               # (the manager) what it spawned and where each stands, incl. idle-but-unreported
hive wait --all | --any                     # (the manager) freeze until its children report or end; woken when they do
hive spawn <project> <branch> --ship --model <m> --effort <e> -- <brief>  # …a child in SHIP mode: PR, review, report, remove itself (auto mode); model/effort required, haiku refused
hive msg <to> [--reply-needed] [--wait] [--thread <id>] -- <text>  # message a conversation (id, `parent`, `child:<branch>`); prints m_…
hive msg --reply-to <id> [--wait] -- <text> # answer a message in your inbox (goes to its sender)
hive wait --reply <id>                      # freeze until the reply to message <id> arrives
hive spawn <project> <branch> --discuss -- <seed>  # …a child in DISCUSS mode: the human talks it through there; it ships on their yes (auto mode, fable/low)
hive ask <project[/branch]> [--plan] [--model m] [--effort e] [--switch] -- <brief>  # a FRESH conversation in that project's OWN checkout (no worktree; the asker's own project too): does it, reports the answer, closes. --plan: the human approves its plan in its window first
hive mode <orchestrator|coordinator|discuss|ship|off> [--id]  # set a conversation's mode; the prompt hook injects ~/.hive/modes/<mode>.md
hive close --delete-worktree                # close, then `wt delete` its worktree if every commit is pushed and it is clean
hive stage <now|waiting|later|done> [-- reason]  # move the conversation running this on the board (waiting/later freeze it, done closes it)
hive freeze [-- note]                       # freeze the conversation running this — once its turn ends
hive close                                  # close the conversation running this — once its turn ends (all three take --id / --now)
hive wt delete <project> <branch>  # delete worktree + session + branch
hive wt list [project]  # list registered worktrees with tmux status
hive wt prune [project] # remove leftover Workflow agent worktrees + worktree-wf_* / wf/* branches (plan, then y/N)
hive wt prune --branches 'review-*' --dry-run  # extra branch globs; show the plan only
hive task list|show|add|move|set|done|link [-p <project>]  # the project's task board (Apple Reminders); project defaults to the cwd's
hive task set <id> --append '…'|-           # add to a task's body (`-` = stdin); --body rewrites it, '' clears
hive task schema|lint [-p <project>]        # the board's header rules / tasks that break them (read-only)
hive task boards                            # which projects have a board
hive todo list [--session <name>] [--done]  # list active (or completed) todos
hive todo list --all                        # every session's todos, grouped by project
hive todo next [--session <name>]           # print first active todo (exit 1 if none)
hive todo add <text> [--session <name>]     # add a todo
hive todo done [index] [--session <name>]   # mark todo as done (default: 1)
hive todo clear [--session <name>]          # clear completed todos
hive spread <N>                             # spread N sessions into side-by-side terminal panes (Ghostty)
hive collapse                               # collapse terminal panes back to one
hive web                                    # start web dashboard on port 8375
hive web --dev                              # dev mode: serve HTML from disk (live reload)
hive web --tts-host <url>                   # enable TTS read-aloud via TTSQwen service
hive web --port <N>                         # custom port (default: 8375)
hive web --bind 127.0.0.1                   # listen on one address (default 0.0.0.0, or `[web] bind`)
hive remote add <name> --ssh user@host --api http://host:8375   # list another machine's conversations here
hive remote list                            # each remote: answering or not, and what it reports
hive remote remove <name>                   # its rows leave every list
```

## Auth Profiles

Per-project Claude credentials via `CLAUDE_CONFIG_DIR`. Each profile (`~/.claude-{name}/`) has its own OAuth identity and conversation history, with shared resources (agents, commands, hooks, skills, plugins, settings) symlinked back to `~/.claude/`.

Set `auth_profile = "work"` on a project in `projects.toml` → hive passes `-e CLAUDE_CONFIG_DIR=~/.claude-work` to `tmux new-session` → Claude uses the work identity. Worktrees inherit the parent project's profile.

Set it at registration with `hive project add <key> --auth-profile work` (it warns, without
failing, when `~/.claude-{name}` doesn't exist yet — a missing dir makes Claude start as a fresh
unauthenticated identity rather than erroring). The `N` wizard doesn't cover it.

JSONL conversation lookup (`jsonl.rs`) searches across all `~/.claude*/projects/` dirs, so the TUI and web dashboard display conversations regardless of which profile created them.

See `docs/claude-auth-profiles.md` for full setup guide.

## `hive wt prune` — what Workflows leave behind

A background Workflow gives each agent its own worktree at `<checkout>/.claude/worktrees/wf_*`
on a `worktree-wf_*` branch. Claude's harness removes the folder when an agent ends cleanly but
**never the branch**, and agents that run `git checkout -b` inside their tree leave theirs too.
None of it is hive's (`wt delete` cleans its own worktree + branch), but hive knows every project
root, so it is the one place that can sweep them all. Measured on avateen after two months: 177
`worktree-wf_*` branches and 3 agent worktrees holding 2.7 GB.

The rule is **nothing that exists only here is removed** (`common/prune.rs`):

- An agent worktree goes only when it is clean, every commit on its HEAD is on some remote, it
  isn't locked, and git hasn't touched its admin dir for `--idle-hours` (24). Idleness is the
  load-bearing check: a *running* reviewer's tree is clean and pushed too.
- A branch (default globs `worktree-wf_*` and `wf/*` — the namespace workflow agents are told to
  use for a branch of their own — more via `--branches`) goes only when no worktree has
  it checked out and `rev-list <b> --not --remotes` is empty — hence `branch -D`: `-d` judges
  "merged" against the current HEAD, which is the wrong question.
- `git worktree remove` without `--force`, so a tree that changed after the plan was printed is
  refused by git and stays. Hive's own worktrees are never touched; they need their hooks.

> **Gotcha — the idle clock is the worktree's admin dir** (`.git/worktrees/<name>/HEAD`, `index`,
> `logs/HEAD`), and inspection runs with `GIT_OPTIONAL_LOCKS=0`. A plain `git status` refreshes
> the index and would reset the clock it is reading.

## `hive wt new` branches from a fresh base

A new branch used to start from whatever the local base branch happened to be, so a stale
`production` meant a worktree born behind. `fresh_start_point` (`common/worktree.rs`) fixes
that, best effort and never fatal (15s cap per network call, prompts disabled):

- base `origin/x` → `git fetch origin x`, keep the name.
- base local `x` → `ls-remote` the remote's tip; if local is equal or an **ancestor**, start
  from the remote's commit. Local commits the remote lacks (ahead/diverged) keep local `x`.
- offline, no remote, or unknown base → base as given. `HIVE_WT_NO_FETCH=1` skips it.

The local branch is deliberately **not** fast-forwarded: it may be checked out in the project
root, and moving the ref under that tree desyncs its index. (Claude's desktop app does
fast-forward it; starting from the tip gets the same worktree without that risk.)

`wt delete` therefore deletes the branch with `-D` when `prune::branch_unpushed == Some(0)` (every
commit is on a remote) instead of `-d`, which asks "merged into the current HEAD?" and rejects a
branch started from a tip the stale local base lacks. Unpushed commits still keep the branch.

## Probing trees we didn't make (`common/gitcmd.rs`)

Every read-only probe (`worktree_health`, `prune`, the detail's commits, fork's branch lookup)
runs git in a directory taken from a transcript's cwd, so its `.git/config` is untrusted.
`core.fsmonitor` runs a program on a plain `git status`. `gitcmd::read_only` pins
`core.fsmonitor=false` and `core.hooksPath=/dev/null` per call (and keeps
`GIT_OPTIONAL_LOCKS=0`); a test plants an fsmonitor script and asserts it never runs. New git
probes should go through it. `run_capped` is the timeout runner for anything touching a remote.

## Worktree creation switches you into it

`hive wt new` ends by switching the tmux client to the session it just made — creating a
worktree is choosing to work there, the same as `hive connect` or any TUI "start work
here" action, and it's usually run *from another Claude window* (the janus agent), where
being left behind in the window you asked from is the wrong place to be. `run_wt_new`
returns the final session name for that: a `post-copy` hook can rename the session
through the metadata protocol, so the caller can't derive it.

Two guards keep it from acting at a distance:

- **Only inside tmux** (`$TMUX` set). `switch-client` with no current client falls back to
  tmux's best guess, so a script, a CI run, or a bare terminal would otherwise yank
  whichever client happens to be attached.
- **`--no-switch`** opts out — for callers that create a worktree on someone else's
  behalf and must leave the client where it is.

The TUI's `w` goes through `attach_or_switch` instead, so creating a worktree from a
picker launched outside tmux (`hive start`) attaches rather than no-ops.

## Forking — splitting a conversation in two (`/hive:fork`, `hive fork`, `F`)

A fork is a second conversation that starts with the first one's whole history and then goes
its own way, in its own tmux window. The main entry point is **inside Claude**:
`/hive:fork [--wt <branch> | --to <key>] [--switch] [directive]` (installed globally by
`hive setup`) runs `hive fork`, which forks *the conversation running it*. The directive becomes
the fork's first message; this conversation reports where the fork went and stops. The TUI's
`F` (`f` in the conversation detail) forks the selected conversation into a window beside it and lands you there.

Claude Code's own commands don't cover this: `/branch` forks inside the same process and the
same directory, and `/fork` is a *background agent* that inherits the context — not a
conversation you can switch to. The mechanism is `claude --resume <src> --fork-session
--session-id <new> '<orientation>'`, typed into the target pane (`common/fork.rs`). What was
measured, and what it shapes:

- **Lookup is by id across the profile, not by cwd.** Run from another directory, `--resume`
  still finds the transcript, and the fork's transcript is written under the NEW cwd's slug —
  so a fork into a worktree is filed under that worktree by `resolve_parent` with no extra
  code, and nothing has to be copied. (The old `/hive:fork-to-worktree` copied
  `ls -t | head -1` — the newest transcript in the dir, i.e. often a *sibling's* — and then ran
  `claude -c`, the same guess again.)
- **It is profile-scoped.** Under another `CLAUDE_CONFIG_DIR` the same command says "No
  conversation found", so a fork into a project on another auth profile first copies the
  transcript into that profile, under the source's slug (`ForkPlan::copy_to`).
- **A conversation can fork itself mid-turn.** The `hive fork` Bash call is still running when
  the fork reads the transcript, so the fork sees a call with no result. The orientation says
  it succeeded — otherwise the fork reasonably retries it and forks again. `mid_turn` is "the
  source IS the conversation running us", from `$CLAUDE_PID`'s own `sessions/<pid>.json`
  (which follows `/clear`) before the inherited `$CLAUDE_CODE_SESSION_ID`.
- **`--session-id` with `--fork-session` is honoured**, so hive mints the fork's id itself.
  That is what lets `forked_from` land in the overlay before Claude starts (rendered as `⑂` on
  rows and `forked ⑂ from …` in the detail — the transcript keeps no link back), and it is
  what keeps the window attributed to the fork: **`parse_resume_id` returns `--session-id`
  when `--fork-session` is present** — `--resume` there names the SOURCE, which is still live
  in its own window. Without a `--session-id` it returns None rather than the source.
- **The orientation is one line.** It is normally read back from a file (next bullet), but
  when that file can't be written it is typed by `send-keys`, where a newline is an Enter —
  and both paths must carry the same text. A fork
  whose cwd differs is told its paths moved: the history is full of absolute paths into the
  old checkout, and uncommitted changes there did not come along.
- **The prompt is read from a file, not typed.** Typed input is cut at about 1,024 bytes (keys
  sent before the new window's shell is reading sit in the tty's canonical buffer), and the
  orientation alone takes ~780 into a worktree — a directive past one sentence lost the whole
  command. So the fork's prompt goes to `~/.hive/cache/prompts/<fork id>.txt` and the typed
  command ends in `"$(/bin/cat '<file>')"` (`tmux::cat_arg` — by path, since a typed `cat`
  may be an alias). The file is the user's alone (dir 0700, file 0600: a directive can carry
  anything); files older than a day are swept on the next write. If it can't be written the
  prompt is typed as before — unless the command would pass 900 bytes, where `hive fork`
  fails and says why rather than report a fork whose command was cut. `tmux::prompt_arg` does the same for the other typed prompts (new
  conversation, worktree startup) once they pass 256 bytes or hold a newline. Measured: a
  2,613-byte directive with `$(…)`, backticks and quotes arrived whole and unexpanded.
- **The window is opened with `new-window -d -P -F '#{pane_id}'`** and the keys go to that
  pane id, never to "the session's current window" — the source usually sits in the very
  session being forked into. `--wt` instead types into the fresh session's own shell
  (`hive wt new --no-startup`), so there's no empty window beside it.
- **Default is to stay** (`--switch` opts in): splitting means the original carries on where
  you are. The TUI's `F` does land in the fork — there the TUI was going to exit anyway.

## Manager and children — `hive spawn` / `report` / `inbox` / `children` (`/hive:spawn`)

A **manager** conversation hands a piece of work to a FRESH conversation in a new worktree
and is told when it is done, so it can review and merge. Not a fork: the child gets no
history, only the brief (`/hive:fork` stays the way to carry context). `common/reports.rs`
holds the model, `cli/spawn.rs` the commands.

```
hive spawn <project> <branch> [--base b] [--from <manager>] [--switch] -- <brief>   # `-` = brief on stdin
hive report -- <summary>     # run by the child when finished (or `BLOCKED: …`)
hive inbox [--all] [--peek]  # run by the manager; marks read
hive children                # working / blocked / idle — NOT reported / reported / frozen / closed
```

- **Spawn** = `run_wt_new` (no startup, no switch) + `claude --session-id <minted> "$(/bin/cat
  prompts/<id>.txt)"` typed into the new session's shell. Measured: `--session-id` is honoured
  without `--fork-session` (transcript and `sessions/<pid>.json` both carry it), so the link —
  `reports_to` in the child's overlay, beside `forked_from` — is written before Claude starts.
  `parse_resume_id` returns `--session-id` for such an argv; whichever of `--resume` /
  `--session-id` comes FIRST decides, since a brief's text may mention either.
- **Base** defaults to the manager's checked-out branch when it is in the same project (the
  work merges back there), else the project's default — resolved in `run_spawn`, so the name
  recorded is the name `wt new` was given. The overlay's `spawn` (`SpawnInfo`: `cwd`, `base`,
  `start`) keeps the worktree, that name and the commit it started at. The report counts
  commits **from the start commit**: against the repo default it would also count whatever
  the manager's branch carries, and `wt new` may start from the remote's tip, not local base.
- **Git facts are read, or absent — never guessed.** `GitFacts::probe` runs its own
  `git status` (the health probe reads a FAILED one as zero changes, which prints as "clean",
  the word a manager merges on) and the report takes the worktree from `spawn.cwd`, never
  from the caller's directory when `--id` names someone else.
- **Every id is resolved and validated** (`resolve_id`): `--from`, `report --id`, `inbox --id`,
  `children --id` all take a prefix and only ever yield a full conversation id — it becomes
  an overlay key and the inbox's file name (`Inbox::of` refuses anything else).
- **The startup command is reused only when it is a fresh interactive `claude`**: `-c` /
  `--continue` are dropped, and one carrying `--resume`, `--session-id`, `--fork-session` or
  `--print` is replaced by plain `claude`. The whole command is checked against
  `TYPED_COMMAND_MAX`. A failure after the worktree exists names it and how to delete it.
- **The brief keeps its line breaks** (it is read from a file). `reports::brief` wraps it:
  who started you, where you are, commit-don't-merge, and *run `hive report` once when
  finished*. The project's startup command is kept only when it is a `claude` invocation.
- **A Stop hook cannot mean "finished"** — it fires at every turn end — so nothing hooks it.
  "Idle, no `reported_at`" is derived by `hive children`, the one place it is shown.
- **`hive report` files first, nudges second.** The report (summary + branch / ahead / dirty
  read by hive, not claimed by the child) is appended to `~/.hive/cache/inbox/<manager>.jsonl`
  — one `O_APPEND` write, so two children can report at once. Progress is two counters in
  `<manager>.state.json` (`notified`, `read`), moved only by the manager's side — each side
  raises its OWN counter, from a fresh read, under a lock (`update_state`). Then a
  detached `hive deliver <manager>` (`run-shell -b` inside tmux) types ONE pointer line:
  `[hive report] … Run hive inbox …`. Losing the pointer loses nothing.

What was measured about typing into a manager (isolated tmux server, Claude Code 2.1.332)
and the rule each fact gives `reports::gate`:

| Manager | Typed line | Rule |
|---|---|---|
| mid-turn (`busy`) | queued, delivered at the next tool boundary; the turn carries on | **send** — waiting for turn end would hold a report for a whole turn for nothing |
| open prompt (`waiting`) | the Enter approved a pending Write; the text was lost | **hold** while `blocks_human()`, polling (2s, then 15s, up to 12h) |
| no session record yet | a loading Claude reads as idle from its transcript | **hold** until `sessions/<pid>.json` exists |
| frozen / closed | — | **stop**; `thaw_window` and `reopen_conversation` start `deliver --appear 120` when the inbox has something unannounced |

> **Gotcha — typed is not submitted, and pressed is not announced.** Typed the moment a prompt
> closed, the pointer reached the input box and the Enter did not send it. `announce` waits a
> beat before Enter and takes the transcript as the receipt (a submitted line is there at
> once, as a user message or a `queue-operation`): no `[hive report]` in the bytes appended
> since → Enter again, never into a prompt that opened meanwhile. It returns what happened
> (`Announced`), and **only `Submitted` moves `notified`** — the first version marked the
> report announced on every path, so a pointer left unsent was never retried. A pointer left
> typed is entered on the next pass, not typed twice; a waiter that never sees a receipt
> gives up after 4 passes and marks nothing.

> **Gotcha — an OLDER running hive erases a newer one's overlay fields.** The autostarted
> web server rewrites `conversations.json` (cached parents) through its own struct; a
> `reports_to` written by `hive spawn` was gone before the child could report.
> `ConversationOverlay.extra` (`#[serde(flatten)]`) now carries unknown fields through, which
> protects every field added from here on — but a server older than that line must be
> restarted once (`tmux respawn-pane -k -t '=__hive_web:'`).

Known gaps: a line typed while the human has a half-written draft in the manager's input is
appended to it (not guarded — detecting a draft means scraping the pane); a prompt can open
in the milliseconds between the status check and the keys. One waiter per manager is an
`flock` on `<manager>.lock`, a file that is never removed — the kernel frees it with its
holder (a pid in a `create_new` file was empty until written, so it read as abandoned). The
`reports_to` write goes through `ConversationSidecar::edit`, under `conversations.lock`. Not shown in the TUI or
the web yet — `hive children` is the only view of the link.

## Asking a project — `hive ask` (`/hive:ask`), `coordinator` and `task` modes

`hive spawn` always makes a worktree, which means nothing for a project that is an area of
life or a set of notes. `hive ask <project>` is spawn without it: a fresh conversation in a
NEW WINDOW of the project's own session (made if it isn't running), in its own checkout,
which does the brief, saves what it learned in that project's files, reports the answer and
closes. `project/branch` names a registered worktree, and the project may be the asker's own: that is
where a coordinator sends work no area owns. `cli/spawn.rs::run_ask`; everything
after "which directory" is spawn's own code (`start_in`), so `report`, `inbox`, `children`,
`wait`, `msg parent`, the depth cap and the sidebar's nesting work unchanged.

- **The target's identity, not the asker's**: session, cwd, startup flags and auth profile all
  come from `ForkTarget::registered`. Asking across profiles works in both directions and is
  not restricted.
- **sonnet + high** unless `--model` / `--effort` (or the project's startup command) say
  otherwise; no model floor; `--permission-mode auto` by spawn's rule. Background: the window
  is opened with `new-window -d` and no client moves without `--switch`.
- **The checkout is shared, and that is recorded** (`shared_checkout`, top-level, apart from
  `mode` which anyone can change). Two things follow from it: the report carries NO git facts
  (`Report.shared` — dirty files there may be someone else's), and `hive close
  --delete-worktree` always refuses. Independently, `run_wt_delete` refuses a path that is a
  main checkout or any project's root, before its hooks and its session kill run.
- **`parent` is written at launch** (the launch dir's owner), so `child:<project>` is an address
  at once; it means the one still at work, and two of those need an id. `hive ask` prints it in full because the
  short form is looked up among transcripts and a starting conversation has none.
- **`task` mode** is the child's protocol, **`coordinator`** the manager's (route by the project's
  own map, ask in parallel, one combined answer). Neither names a project: any project can be
  a front door. **Both carry the same limits**, held together by a test: looking things up and
  editing the area's own files is free; what leaves the machine, spends money or deletes needs
  the human's yes, asked through the manager, which may not give it itself.
- In the sidebar a nested task child reads `<project> · <title>`: it sits under its manager,
  away from its own project, and has no branch to be named by.

- **A coordinator only asks**: never `hive spawn`, no worktree, branch or PR. Those are a
  project's own flow, so `task.md` tells the child to work in the checkout, code included, and
  to use a ship child only when that project's CLAUDE.md asks for it.
- **Two children editing the same files is the coordinator's to avoid** (`coordinator.md`). The
  safety net is a note, never a refusal: `reports::out_in_checkout` names the children, whoever
  started them, still out in the same checkout, or busy there again after reporting. Read under `ask.lock`, so two asks at once
  see each other.

**`hive ask --plan`**: the child starts with `--permission-mode plan`, looks, and presents a plan
the human approves in ITS window. Its brief says the approval covers exactly what the plan lists,
with no second yes through the manager. Measured with a real Claude (2.1.348/349):

- Plan mode runs `hive msg --wait`, `inbox`, `report` and `close` without a prompt (the auto
  classifier allows them), so a child can ask, or report "dropped" and close, unapproved.
- "Yes, and use auto mode" continues in `auto`, "manually approve edits" in `default`. The only
  sign outside Claude is `permission_mode` in the hook payload, already changed on
  `PostToolUse ExitPlanMode`. `registry::note_permission_mode` copies it to the overlay there, on
  a prompt and on `Stop`, only where a mode was recorded at the start: a child frozen while
  planning wakes planning, an approved one in what the human picked. The hook never records
  `bypassPermissions`: a child that left plan mode for it wakes in `auto`.
- With two `--permission-mode` flags the last wins, so ours goes after the project's. A startup
  command with `--dangerously-skip-permissions` refuses `--plan`.
- `hive children` says `waiting for the human to approve its plan, in its window` and `hive
  overview` `needs you: approve its plan…`. Hook state is pruned after 10 minutes and a plan waits
  longer, so an open `ExitPlanMode` / `AskUserQuestion` is also read off the transcript.

**An untrusted folder is refused before anything starts** (`common/trust.rs`): the child would sit at
Claude's trust dialog with nobody looking. The record is `projects[<real path>].hasTrustDialogAccepted`
in the TARGET profile's `.claude.json` (`~/.claude.json` for the default). Measured: a trusted folder
above counts only up to the repository root (a repository inside a trusted plain folder is asked
about), a linked worktree also counts its main checkout, a nearer `false` undoes nothing, the home
folder is never recorded. A file that is missing or has another shape → it starts, with a note.
hive never writes trust, and no protocol lets a conversation accept a prompt in another window.

> **Gotcha — a frozen child comes back in the mode it was in, or it stalls.** `hive msg parent
> --wait` freezes the child, and a thaw used to replay the model and effort but not the
> permission mode, so it woke in the default mode and stopped at the first prompt with nobody
> looking. `permission_mode` is recorded with the tier, kept current by the hook (above), and
> `registry::tier_flags` replays it.
> Its profile was read from the SESSION's environment, while ask sets it per window:
> `freeze_window` now takes it from where the transcript is (the session's, when a cross-profile
> fork left copies in both). A default-profile child in a session that carries another profile's
> `CLAUDE_CONFIG_DIR` is started with `env -u` (`default_profile_prefix`), also on thaw and resume.

> **Gotcha — parallel asks race on `conversations.json`.** They write their links in the same
> millisecond (a spawn's are seconds apart) and the later save dropped the other's `reports_to`.
> `ConversationSidecar::edit` and `persist_parents` now hold a lock on `conversations.lock` (2s at most,
> then they go on without it). `ask.lock` does the same for creating a session two asks both need.

Known gap, not measured: a Claude set to clear the context when a plan is accepted
(`showClearContextOnPlanAccept`) probably goes on under a new conversation id, as after any
`/clear`, and hive would not link that one to the manager.

## Waiting for children — `hive wait --all | --any` (`/hive:wait`)

A manager with nothing to do until its children finish stops running: `hive wait` freezes
its window at the end of the turn (no Claude process while it waits) and hive thaws it when
the wait is met, with the usual `[hive report]` pointer as its next message.

```
hive wait --all      # wake when EVERY child has reported or ended
hive wait --any      # wake on ONE new inbox entry (a report, or a child that ended)
hive children        # ends with: frozen, waiting (--all) for: hive/a, hive/b — thaw it to wake it by hand
```

- **Only a manager that asked is ever woken.** The wait is `wait` in the manager's overlay
  (`reports::Wait`: mode, when, the inbox length then, `armed`). A manager frozen or closed
  by hand has none: its reports are filed and announced on a manual thaw, as before.
- **Two steps, like `hive freeze`.** From inside, `hive wait` records the wait and defers
  `hive wait … --now --id <id>` to the turn's end (`stage::run_wait`). That step checks the
  wait AGAIN: met in the meantime → the window stays and the held pointer is typed; else it
  sets `armed`, moves the card to Waiting with a note naming who it waits for, and freezes.
  Only an `armed` wait wakes: a deferred freeze that never ran leaves a request, not a
  promise, and a later freeze by hand must not be woken by it.
- **Any thaw ends the wait** (`thaw_window_in` clears it with `return_to_now`): the wake's,
  the board's, the TUI's, `hive stage now --id`. That is also how to wake one by hand.
- **The wake is `reports::wake_if_due`, run by the `hive deliver` waiter** every report
  already starts: at `Gate::Gone`, and once up front when nothing is unannounced. Met →
  `frozen::thaw_window_in(id, background = true)`, which starts the pointer's delivery.
  In the background the window is opened with `new-window -d -P` and the keys go to its
  pane id, so a client sitting in that session keeps its screen. No client is switched.
- **One lock for freeze, wake and typing** (`Inbox::wake_lock`, `<manager>.wake.lock`,
  blocking). The freeze step holds it from its check to the kill; a deliver pass holds it
  from its gather to its Enter. Without it a pointer is typed into a window being killed
  (and counted as announced), and two reports thaw twice. Measured: two `hive report`
  started together → one `thawed`, one window, one pointer announcing both.
- **A pointer is held back from a manager that asked to wait and is not frozen yet**
  (`hold_for_unarmed`), unless the wait is already met. It gives up after 35 minutes —
  the deferred freeze's own limit is 30 — so a report is never held for a freeze that
  is not coming.

**What counts as done** (`reports::standing`, pure):

| Child | `--all` |
|---|---|
| ran `hive report` (ever) | done |
| ended without reporting, and hive saw it | done — an inbox entry says `NO REPORT` and how |
| running, or spawned under 3 minutes ago | out |
| **frozen** | **out** — it was set aside, not finished; it reports when thawed |
| no window, not frozen, nothing recorded | done ("lost"), noticed at the next check |

- **Ended without a report is filed, once** (`reports::note_ended` → an inbox entry with
  `ended: <how>` and the worktree's git facts, `ended_at` on the child, then the waiter):
  a deliberate exit (SessionEnd `prompt_input_exit`), `hive close`, `hive stage done`, the
  TUI's `Del`, the web's close-window, a discarded frozen entry. A later `hive report`
  clears `ended_at`.
- **A kill, a crash and a reboot fire nothing usable** (SessionEnd says `other`, which a
  freeze and a reboot of every window also produce). Such a child is `Lost`, and only
  seen when something looks: the next report or ending of a sibling, or **`hive children`**
  run for that manager, which starts the check. The wake files its `no window` entry.
- **`--any` counts inbox lines past the baseline taken when it was asked**, not the
  `read` counter, which the manager moves itself. `hive wait` refuses while reports are
  unread, and does nothing when the wait is already met.

What can still leave a manager waiting, and the way out: a **frozen child** (thaw it, or
discard it — discarding counts as ended); a child **killed with no sibling event after it**
(run `hive children --id <manager>`); children **not restored after a reboot** are the
opposite case — they read as lost and wake the manager at the next check. To wake a
manager by hand, thaw it. Remote managers and children are out of scope: `hive wait`
names the machine and refuses, like `hive freeze`.

> **Gotcha — a new field goes on the overlay itself, not inside a nested struct.** The
> spawn time was first `spawn.at`; the older `hive web` still running rewrote
> `conversations.json` within a second and dropped it (`extra` carries unknown fields at
> the top level only). Without it a child whose Claude was still loading read as lost, so
> `hive wait` answered "nothing to wait for". It is `spawned_at` now.

Not measured with real conversations, only as unit-tested rules: a report landing inside
the turn that asked to wait (the hold, and "already met — not freezing").

## Messages and modes — `hive msg` / `hive mode` (`/hive:mode`; spec `docs/messages.md`)

One primitive, a **message with an id** (`m_<8 hex>`), between any two conversations of
this machine. It rides the report machinery whole (`common/reports.rs`): one `O_APPEND`
line in the recipient's `inbox/<id>.jsonl`, then the same `hive deliver` waiter types a
one-line pointer (`[hive msg] from hive/x (reply needed): "<80 chars>" — run hive inbox`)
through the same gate, locks and receipt (the receipt looks for the pointer's own
`[hive …]` tag).

- **One line type for the inbox** (`Report`, `kind: msg | report | ended`), so the
  `notified` / `read` counters keep indexing lines. New lines use the spec's names
  (`from`, `body`); old report lines (`child`, `summary`, no `kind`) still load as
  reports. `hive report` behaves as before.
- **Addresses**: full id, any unambiguous prefix, `parent` (`reports_to`) or
  `child:<branch>`. Always resolved to a full id — it becomes an inbox file name.
- **Owed is derived, never stored**: the sender keeps a copy in `inbox/<id>.sent.jsonl`;
  a message is owed while it has `reply_needed` and nothing in the recipient's outbox
  has `reply_to` = its id. `hive inbox` lists them under "Owed replies".
- **`--wait`** = `--reply-needed` + `hive wait --reply <id>` deferred to the turn's end
  (`WaitMode::Reply`, `Wait.msg`). Met when the waiter's inbox holds a line with
  `reply_to` = id; `wake_if_due` thaws it exactly as for `--any` / `--all`. The frozen
  card's note and the board's Waiting reason are the question itself.
- **Depth cap 2**: `hive spawn` refuses from a conversation already two `reports_to`
  hops down (`reports::depth`, `MAX_DEPTH`).
- **`hive close --delete-worktree`**: refused while children are out; after the window
  closes, `wt delete` runs only when `prune::branch_unpushed == Some(0)` AND the tree is
  clean, else it says why (in `after-turn.log` when deferred).

**Modes** (`common/modes.rs`): `mode` (`orchestrator` | `coordinator` | `discuss` | `ship` | `task`) and `mode_injected` are
top-level overlay fields. hive's `UserPromptSubmit` hook prints the protocol
(`~/.hive/modes/<mode>.md`, source `assets/modes/`, embedded as the fallback) as
`additionalContext` when the mode changed since the last injection, a one-line reminder
otherwise, and "<mode> mode is off …" once after it is turned off. `SessionStart` (now
registered by `hive setup`) re-injects it whole after `compact` / `resume`. The no-mode
path costs one file read and a substring check. `hive mode` run from inside the
conversation prints the protocol itself and records it as injected. `hive spawn --ship`
sets `mode: ship` before Claude starts and adds `--permission-mode auto` unless the
project's startup command picks a mode. **`--ship` requires `--model` and `--effort`**
(`check_tier`; optional on a plain spawn; effort is a clap `ValueEnum`): without them it
refuses and the error carries the tier rubric (`SHIP_TIER_RUBRIC`, held by a test to
`assets/modes/orchestrator.md`) — the refusal teaches, like the workflow-model-tiering
hook. Haiku is refused for a ship child — on what RUNS, so a project startup command
with `--model haiku` refuses too, before the worktree exists (the floor is sonnet: the
child judges; it delegates the mechanical work down, which `ship.md` now says, along with
scaling the athena review to the diff). A `--model` / `--effort` the project's startup
command sets wins and is named (`resolve_tier`, over a quote-aware `shell_split`). What
runs is recorded as top-level `model` / `effort` overlay fields before Claude starts;
`hive children` prints it (`fable/low`) and thaw / resume replay it
(`registry::tier_flags`).

**Discuss** (`hive spawn --discuss -- <seed>`, `hive mode discuss`, icon `✎`) is for a
feature the human wants to talk through in the child before it is built: a brief loses
what it leaves out, a child that held the discussion does not. It starts in auto mode
(the same rule as ship) so it can explore and prototype, on fable + low unless
`--model` / `--effort` say otherwise (`discuss_defaults`; ship's floor holds — it ships
later), and its brief footer sends it to the human in its window, not to its parent.
**The switch is the child's own `hive mode ship`, run only after it offered and the
human said yes** (`assets/modes/discuss.md`); nothing in hive switches it. `--ship` and
`--discuss` exclude each other.

**Choosing a mode** is a selector on every surface, never a cycle (a cycle really set every
mode passed on the way). One list, `modes::CHOICES` with `label` / `icon` / `about`: none,
orchestrator, coordinator, discuss, ship. `task` is added only for a conversation that is in
it, so it shows as current and can be left. The sidebar (click the Mode line, or `o` on a
row) and the TUI (`o`) share `cli/mode_picker.rs`: options, keys, drawing (40 columns whole;
a short height loses the hint, then the border, then scrolls). The pages copy the list as
`MODES`, and a test compares the whole table. The selector holds the conversation's **id**
from when it opened, so a tmux switch, a refresh or a `/clear` behind it changes nothing. A
remote conversation is refused before it opens. A waiting manager's row takes `o` too. In the sidebar, clicks in the first 300ms
are ignored: the second half of a double click on the Mode line would land on an option.

> **Gotcha — a new mode must not be written under `mode`.** A build that can't name the
> variant (an older `hive web` still running) fails the whole of `conversations.json`,
> reads it as empty and saves that: every overlay gone. `discuss` (and `coordinator` and `task`) is therefore written
> as `mode_ext` (carried through `extra` by such a build) — `save_to` moves it out,
> `load_from` folds it back, in memory it is always `mode`. From this build on an
> unknown mode reads as none (`lenient_mode`, also on `ConvMarks` for an old sidebar),
> and an unknown `mode_ext` is kept as read, so a save doesn't erase a newer build's
> mode. A future mode: leave it out of `Mode::read_by_older_builds`.
>
> What this does NOT cover, so restart them on upgrade: a sidebar from before discuss
> fails `/api/active` once a discuss conversation is listed (the wire carries the
> mode as is), and an old `hive web` turning a discuss conversation's mode off leaves
> `mode_ext` behind, so it reads as discuss again.

**Marks** are computed server-side (`reports::conv_marks` → `WindowView.marks`, and
`marks` on `/api/frozen` rows): mode, `reports_to`, depth, ONE message mark (`?` owes >
`✉` unread > `⧗` frozen by its own armed wait — `--reply`, `--any` or `--all`), owed /
unread counts, the first owed question, children and how many wait on a reply, and
`waiting` (`any` | `all` | `reply`, only for an ARMED wait; read leniently).

**A waiting manager stays in its place** (sidebar, Live view). A row of `/api/frozen`
whose marks carry `waiting` froze ITSELF and hive wakes it, so `model::build_items`
lists it with the live rows — same project group, same coupling rules, the group header
drawn even when it is the only row — with its children still nested under it, and leaves
it out of the Frozen fold and the fold's count. It is drawn asleep: `⧗` in place of the
💤, dimmed, named like a live row (window name, or `⎇ branch` when coupled), and a second
dim line says what it waits for (the freeze note, or the question). Details follows the
window the client is on, which a frozen row is not, so the reason is on the row. Click /
Enter thaws it like any frozen row, and any thaw ends the wait. A conversation frozen
by hand has no armed wait and stays in the fold. Attention does not rank it (it needs
nothing from you), so there it stays in the Frozen fold, counted; Projects lists it
with the same look. Found 2026-12-15: an orchestrator
ran `hive wait --any` with a second topic still open, its row moved to the fold, and it
read as closed — hence also the orchestrator protocol's rule to wait only when every
topic the human raised is settled or handed off. The sidebar nests a child under its
parent with `↳` in the Live view (`model::nest_children`; frozen children leave the
Frozen fold), draws `◆` / `⇡` before the title, the message mark in a fixed column
before the age, `↰ <parent>` on Attention rows, and Details lines — the Mode line is
clickable and opens the mode selector (`POST /api/mode`).

Measured for the next steps (Claude Code 2.1.346; full notes in the doc): a Stop hook's
`decision: block` reason is the model's next input in the same turn and does not loop
when `stop_hook_active` is checked (Claude caps an always-blocking hook at 9);
Claude's own `SendMessage` reaches only live sessions of one profile and fails hard for
a closed one, so it is no transport for hive; `claude --resume <id> -p` appends to the
same conversation.

The phone page sets the mode from the info sheet (the `Mode` row opens the shared sheet on top) and the board from the
card menu (`Mode ▸`), both through `POST /api/mode`; both draw the mode's icon before the
title (`/api/board` cards carry `mode`). Not built: the other marks (`↳`, `? ✉ ⧗`) in
the TUI and web lists, nesting in the sidebar's Projects view, and everything the doc
lists as v2.

## Reading the others — `hive overview` / `hive read`

For a manager conversation that is the human's front door: what is going on in every
project, then the text of one conversation when the title is not enough. Both are one-shots
that change nothing: no overlay, inbox counter or tmux client is touched (the scan cache is
rewritten, as by any gather). `src/cli/overview.rs`, `src/cli/read.rs`.

**`hive overview`**: projects by most recent use, the main checkout first, then its worktrees.
- Running and frozen conversations always; closed ones used within `--since` (7) days, 5 per
  project, then `(N more closed)`. Archived ones and headless runs stay out, as elsewhere.
- A row: short id, title, state (`needs you: <what>`, `working`, `idle`, `frozen`, `closed`),
  last use, board stage with its reason (nothing for Now), freeze note unless it repeats
  that reason, `spawned by`, `THIS conversation` for the caller.
- `unreviewed work:` is `has_unreviewed_work` per working tree, said once however many
  conversations share it. Todos and open task cards: 8 each, then a count and the command
  that lists them. `--json` carries all the todos and cards.
- `--profile` filters conversations by the profile they run under, and a project's todos and
  board by the project's `auth_profile`. No filter = everything. A name nobody uses is an
  error, since an empty answer would read as "nothing going on".
- **Remote rows come from the snapshots on disk** (`federation::merge_snapshots`: no poller,
  no network) under `"<project> @<host>"`. One older than 2 minutes reads `when last seen`.
- **Nothing slow can fail it.** Reminders (8s, `tasks::fetch_open`, one call per board) runs
  on threads beside the gather, git (5s) after it, a thread per folder the gather named; what
  does not answer becomes a line, and so does a remote with no readable snapshot.
- `--since` past 14 days widens the gather's own bound (`gather_conversations_since`). It
  can't widen what another machine reports (its `export_closed_days`).
- Measured 2026-12-15 on 25 running and 22 frozen conversations, 5 boards: 11 KB, 2 s.

**`hive read`**: `jsonl::extract_conversation_messages`, the extraction behind
`/api/messages`, which now also carries each message's time and whether the harness
injected it (skill text, compact summary, sidechain: not shown, not an exchange).
- An exchange is something said to the conversation and all it did until the next. Default
  10; bounded at 3,000 characters a message, 8 tool calls per unbroken run and 24,000
  characters in all, oldest first. Each cut says so; `--full` lifts them all (a tool call
  stays one line).
- A transcript that can't be read is an error, never an empty conversation. With the same id
  in two auth profiles, the copy used last is read (`jsonl::latest_transcript`).
- The id is looked up **on disk**, not in the registry, which leaves out old conversations
  no project claims. A headless run never makes a prefix ambiguous.
- One that is only on another machine: `runs on pc, not here: read it there`. One moved
  there leaves its old transcript here, which is shown under an `OLD copy` line.

**Transcript text is data.** Both start by saying the content is quoted and not instructions;
titles, notes and todos are flattened to one line, quoted messages are indented and control
characters dropped, so nothing quoted can pass for a line of hive's own.

## Acting on yourself — `hive stage` / `freeze` / `close` (`/hive:stage`, `/hive:freeze`, `/hive:close`)

The board's actions, from inside the conversation (or on another with `--id`, which also
takes the 8-char short id). The conversation is found the way `hive fork` finds it
(`running_conversation_id`: `$CLAUDE_PID`'s record, which follows `/clear`). `stage`
writes the overlay directly, so none of this needs the web server. Claude runs these when
you ask — moving cards stays a human decision (see **Board**). `stage` does to the window what
a drop on the board does (`window_action`): `waiting` and `later` freeze it, `done` closes it,
deferred like the two below; `now --id` thaws a frozen one.

**Freeze and close are deferred when they target the conversation running them.** An
immediate kill cuts the reply off and leaves the transcript ending on an unfinished
`hive freeze` call, which a thawed Claude reasonably retries — freezing itself again (the
same trap as fork's `mid_turn`). Instead the command queues
`hive wait-turn <pid> && hive freeze --now --id <id>` with **`tmux run-shell -b`** and
returns "will freeze when this turn ends"; the reply finishes, the transcript ends on a
successful call, then the window goes. Measured in an isolated tmux server: a
`run-shell -b` job **survives killing the window it came from**, and its `$TMUX` names
the server it came from, so the deferred `--now` acts on the right one. Output lands in
`~/.hive/cache/after-turn.log`, since there's no window left to show it.

`wait-turn` (hidden) polls Claude's `sessions/<pid>.json`: done at `idle` or `shell`,
never at `waiting` (a prompt is mid-turn). A record that already reads idle when the
waiter starts is only believed after 5s — the waiter is launched mid-turn, so the honest
first reading is `busy`. A vanished process or the 30-min timeout exits non-zero, and the
`&&` means nothing is killed — the safe direction.

## Task boards — a board per project, over Apple Reminders (`/tasks/<project>`)

Not the conversation board. A **task** is a reminder in the project's Reminders list; the
conversation working on it is optional (`conversation:` in its header), and a conversation
may touch no task at all. Built for the lists already kept by hand (Thesis, AWS Projects):
each reminder's notes start with a `key: value` header, and `status:` is the column.

```toml
[projects.thesis.tasks]
list = "Thesis"                              # the Reminders list
columns = ["review"]                         # optional EXTRAS; every board always has the generic five
group_by = "epic"                            # swimlanes by a header field (optional)
filter = { project = "symposium" }           # one list shared by several projects
```

- **Every board has the same columns**: `todo doing blocked tracking done` (`CORE_TASK_COLUMNS`,
  `projects.rs`). A board's `columns` can only add extras (kept before `done`) or reorder — a core
  column it leaves out is put back (`with_core_columns`), because aws-hub once dropped `blocked`
  with an explicit list. `tracking` = watching only, nothing owed; it is not for work in flight.
- **`common/tasks.rs`** — `Notes` splits the header from the rest and edits ONE line,
  preserving every other key, the order and the `---` body (round-trip tests use both real
  dialects). `Task.column` = `status` if it is a configured column, else the first; a
  completed reminder is in `done` when the board has one. A column named `done` is the one
  that completes the reminder (moving out re-opens it). `filter` both selects and **stamps**
  (`add` writes the filter pairs into the header so a new task stays on its board).
- **Backend** shells out to the apple-reminders skill's EventKit CLI
  (`~/.claude/skills/apple-reminders/bin/reminders`, `HIVE_REMINDERS_CMD` overrides) with a 30s
  bound — a first run can sit on a macOS permission prompt and a web request must not. It is
  NOT bundled; a native helper is the follow-up. Only `source = "reminders"` exists.
- **Default board = the cwd's project**, worktrees included (`project_for_cwd` →
  `resolve_parent` → `project_of`), so a conversation in any checkout of a project sees its
  own cards without `--project`.
- **Every write re-reads the reminder first** (`get_owned`) and refuses one outside the
  project's list or filter, so a LAN-reachable `/api/task-move` can't touch an arbitrary
  reminder, and a phone edit made in between survives.
- **Web**: `GET /tasks/<key>` (`tasks.html`), `/api/task-boards` (config only), `/api/tasks?project=`,
  `POST /api/task-move`, `/api/task-add`. Reads are cached 4s (`fetch_cached`; a fetch is two
  process spawns) and the cache is dropped on every write.
- **`/board` and `/tasks/*` share their code**, not a copy: `board-common.css` (theme, header,
  status strip, toggles, columns, lanes, cards, dialogs, menu, toast) and `board-common.js`
  (`window.Board`: storage, toast, POST, card drag-and-drop, lane folding, segmented toggles,
  the right-click menu, the sticky header, and the board switcher dropdown beside the logo).
  Each page keeps only its own data, card HTML and actions (`board.html` ~25KB, `tasks.html`
  ~14KB). Served at `/board-common.css|js` with `no-cache`; `--dev` reads them from disk. A
  change to a shared piece reaches both pages — check both.
  **The Done column stacks** when it has more than one card (`.cell.stack` in the shared CSS): the
  most recently finished card in front (tasks: Reminders' `completedAt`; conversations: when the
  card moved to Done), the edges of the rest drawn as `box-shadow` layers so it doesn't depend on
  card heights, the others hidden, `+N more` beneath. Hovering the column — or dragging a card
  over it (`.over`) — fans it out. A page marks the cell and orders the cards; the CSS does the rest.
  The fan-out is animated (~0.36s, staggered): back cards collapse by `max-height`/margin/padding
  (`display` can't be transitioned) and the front card's edge shadows interpolate (same-shaped
  shadow list in both states). Under macOS **Reduce Motion** it degrades to a 0.18s fade/collapse
  with no sliding or stagger rather than switching off — the setting was ON in the browser this was
  tested in, and "off" would have shown the user no animation at all. The task page has a column strip with
  counts, a `Lanes: None | Area | Type | …` toggle (see below), a Priority/Stalest sort, details
  on click, drag between columns, and ⚠ chips only once a board declares a schema (`schema_on`).
- **Adding a task from the page** (`+` on every column head but Done). The dialog asks for a title
  and posts `/api/task-add`; the column is the one whose `+` you clicked. Not on Done: a task
  created there would be born completed. Only a **strict** board asks for more — `/api/tasks`
  reports `required` (`tasks::required_for_add`: the schema's required fields, minus `status` and
  any field the board's `filter` already stamps), and the dialog renders one input per field, a
  select where the schema gives a closed set. Without that, the `+` could never succeed on a
  board whose schema requires `area`. A lane field that is *not* asked for is the one surprise: with
  lanes on, the new card has no value for it and sits under `(none)`, so the dialog says so up front.
  - **`fields` is guarded server-side** (`tasks::web_fields`), because it is text written into the
    reminder's header, where a newline would start another field. Strict boards only (the schema
    then checks every name and value); plain names; one short line; and never `status` (that is the
    column) or a `filter` key (a task stamped outside the filter would vanish from the board it was
    added to). The rest — size, epic, links — is set afterwards, as before.
  - Failures show **inside** the dialog and keep the title: a toast would sit under the overlay.
    A second submit while one is in flight is ignored (a double Enter must not create the
    reminder twice).
- **Lanes group by one header field, switchable on the page.** `group_by` is the board's lead
  field (`area` when unset); `area`, `epic` and `type` are offered too, once at least one task
  carries them, so a board with no `type` never shows an empty Type button. The chosen field is
  remembered per board (`lanes:<project>`; older builds stored a boolean, read as the lead field),
  and folded lanes per field — the lead field keeps the original `folded:<project>` key, the others
  get `folded:<project>:<field>`. A card drops whichever field its lane already names. Lanes
  still start OFF unless the board sets `group_by`. A lane header counts what is still OPEN —
  the big number and the per-column dots both leave out done; the total follows in parentheses
  (`2 (4)`) only when something in the lane is finished.
- **Agents**: `/hive:tasks` (installed by `hive setup`) tells Claude how to read and write the
  board. Only the completed tasks within the latest 15 are loaded; older ones aren't addressable.

### The schema — one core, extended per board (`common/task_schema.rs`)

hive's CLI is the only writer that can enforce anything, so the rules live in it. A shared
**core** is defined in code (`status area epic type size est blocked-by files links repo
worktree conversation`, in that canonical order); a board's `[projects.<k>.tasks]` extends it:
`fields.<name>` (new field, or `values` to narrow a core one — `area` is free on most boards, a
closed set on Thesis), `required`, `renames` (legacy name → core name), `id_prefix` (`area`
value → `[PREFIX-nnn]` title id, numbered after the highest existing, completed included).
`strict = true` turns enforcement on for `add` / `set` / `move`; it is **off by default** so a
schema can be reviewed with `hive task lint` first (draft + migration table:
`docs/task-schemas.md`).

- **Enforced on what is written, not on the whole task** (`validate_write`): a legacy-dirty task
  can still be moved without being cleaned first. `validate` (every rule, whole header) feeds
  `lint` and each card's `issues` (the ⚠ chip on the page).
- Cross-field rules: `blocked` ⇔ `blocked-by` present (moving to `blocked` needs `--by`,
  leaving it drops the reason and says so); `done` ⇔ reminder completed. Placeholders (`none`,
  `-`, empty) are errors — absence is the "no value" — and enum case is canonicalised (`s` → `S`).
- A renamed field is reported as `legacy field X — now Y`, plus whether its value would survive
  the rename (a URL in `artefact` is flagged "put it in `links`" — the split case).
- **`renames` may swap** (`area → epic`, `project → area` on aws-hub) because they are applied
  together; remove the table once the reminders are migrated, or it will misread the new `area`.
- **`hive task set` edits Reminders' own fields too**: `priority=` (none|low|medium|high),
  `due=` (ISO date or datetime; empty clears) and `title=` (`tasks::edit_native`). Those three
  names are reserved — never written to the header. A title edit may not lose or change a
  leading `[PREFIX-nnn]` id (ids are cited in notes and PRs).
- **`hive task set --append` / `--body` edit the body** (`tasks::edit_body`, `Notes::set_body` /
  `append_body`) — the free markdown after the `---` fence, which no other command could change
  (a `/hive:tasks` agent told "put it in the body" had no way to). `--append` adds after a blank
  line and leaves what is there byte-for-byte; `--body` rewrites it (`''` clears, fence included).
  `-` as the value reads stdin, since a review or a rationale is long and multi-line.
  - **Reminders keeps no history**, so a rewrite echoes the old body to stderr — that output is
    the only copy. The `/hive:tasks` command tells agents to append and to rewrite only when asked.
  - **The header is not touched**: no reordering on a strict board, no schema validation (the
    body is free text). A body edit that changes nothing writes nothing, because Reminders'
    `modified` is the staleness clock and any write resets it.
  - **The fence is always written.** A body with no `---` above it would be re-read as header
    fields if its first line looked like `Summary: …`. An existing fence is kept as written.
  - Not in the web page: `tasks.html` shows the body but can't edit it (it can only *create* a task, title-first).
- **Custom metadata, two ways.** A board *declares* a field (`fields.<name>` in `projects.toml`,
  optionally typed / restricted — Thesis `log`, AWS `parent`), or a task carries a one-off
  **`x-` field** (`--field x-reviewer=niko`) that no schema needs to know about: free text,
  optional, any board, still no placeholders. Anything else undeclared is refused on a strict board.
- Edits made in the Reminders app are never blocked; lint is how that drift shows. Migrating
  existing reminders is a separate, explicit step — nothing rewrites them implicitly.

- **Staleness is Reminders' own `modified` date**, not a header field: it covers phone edits and
  can't drift. The apple-reminders CLI was patched to return `modified` / `completedAt`
  (`reminders.swift`, beside `created`). Cards show `⏱ Nd` for open tasks, amber at `stale_days`
  (default 7, per board); the page can sort stalest-first; `hive task list` appends `untouched Nd`.
  It means *last edited by anyone* — any write, hive's own included, resets it.

> **Gotcha — `-f` is taken.** `hive --filter` is a global flag, so a subcommand can't claim `-f`
> (clap panics at parse time, only when that subcommand runs).

## Janus WT Portal

The **janus-wt-portal** agent (`.claude/agents/janus-wt-portal.md`) ships with hive and is installed by `hive setup`. It's the primary way to manage worktrees interactively — detects ticket mentions, extracts branch names, resolves the project from git remote, and runs `hive wt` commands.

Installed to `~/.claude/agents/janus-wt-portal.md` globally so it's available in all projects.

## Project Structure

```
src/
├── main.rs                 CLI entry point: arg parsing + dispatch (~125 lines)
├── lib.rs                  exports common + ipc modules for the bench binary
├── bin/bench.rs            benchmark tool
├── cli/
│   ├── mod.rs              Args, Command, subcommand enums
│   ├── conversations.rs    ★ conversation-first TUI (self-contained: gather, views, render, keys) — ~7.4k lines
│   ├── sidebar/            terminal sidebar for a Ghostty split: api (HTTP client) · model (pure rows/views) ·
│   │                         render (draw + click map) · editor (notes text editor) · mod (state, input)
│   ├── fork.rs             run_fork(): `hive fork` — source from $CLAUDE_PID, target beside / --wt / --to
│   ├── spawn.rs            `hive spawn` / `ask` / `report` / `inbox` / `children` / (hidden) `deliver` — manager ⇄ child
│   ├── mode_picker.rs      the mode selector the sidebar and the TUI share (options, keys, drawing)
│   ├── msg.rs              `hive msg` (addresses, replies, `--wait`) and `hive mode`
│   ├── overview.rs         `hive overview`: every project's conversations, todos and open tasks as text / JSON
│   ├── read.rs             `hive read`: one conversation's recent messages as text
│   ├── open.rs             run_open(): `hive open` — focus the tab that has the URL, else a new one; `--dedupe` for the publish hook
│   ├── hook.rs             run_hook(): parse stdin JSON, update state, notify (honors muted projects)
│   ├── setup.rs            run_setup(), run_uninstall(), is_hive_hook_command()
│   ├── worktree.rs         run_wt_new/delete/list/import(): full worktree lifecycle
│   ├── project.rs          run_project_add/remove/list/import()
│   ├── remote.rs           `hive remote add/list/remove` — the machines whose conversations are listed here
│   ├── task.rs             run_task(): `hive task` — a project's task board (see Task boards)
│   ├── todo.rs             run_todo*(), resolve_session()
│   ├── session.rs          run_cycle/spread/collapse/connect/start()
│   ├── stats.rs            run_stats(): usage summary from the activity log
│   └── update.rs           run_update(): self-update from GitHub
├── common/
│   ├── types.rs            TmuxSession/Window/Pane, ProcessInfo, ClaudeStatus (ClaudeStatus shared with serve/)
│   ├── remote.rs           the remote view's attach window: ssh + `tmux attach` in the hidden `__hive_remote` session
│   ├── registry.rs         ★ conversation model: Conversation, ConversationId, Lifecycle, TmuxPlacement,
│   │                         ConversationRegistry::from_shadow(), resolve_parent(), sidecar/overlay
│   ├── instances.rs        ★ per-WINDOW Claude detection (a session may host many); HookIndex pane→id resolve
│   ├── fork.rs             split a conversation: ForkSource/ForkTarget, plan (pure), launch, forked_from
│   ├── reports.rs          manager ⇄ child: inbox lines (report / ended / msg), outbox, owed, the gate, marks
│   ├── modes.rs            orchestrator / coordinator / discuss / ship / task: the protocol texts and the hook's inject rule
│   ├── frozen.rs           freeze/thaw one Claude window (FrozenState/FrozenEntry, frozen.json)
│   ├── activity.rs         append-only activity log + open-windows snapshot; compute_stats()
│   ├── machine.rs          machine sleep/wake intervals from `pmset -g log` (macOS), for accurate usage time
│   ├── tmux.rs             tmux helpers (list-sessions/windows, switch, send-keys, kill, get_all_windows, layout)
│   ├── process.rs          Claude process detection, process tree, build_cmdline_map/parse_resume_id
│   ├── ports.rs            listening port detection via libproc (macOS only, #[cfg] guarded)
│   ├── chrome.rs           Chrome over JXA: tabs matched to ports, and tab reuse — find/focus/reload/close by id (macOS only, #[cfg] guarded)
│   ├── trust.rs            does Claude already trust a folder (read from a profile's .claude.json) — `hive ask`
│   ├── terminal.rs         the emulator around tmux — Ghostty (detect, spread/collapse, sidebar split)
│   ├── ghostty.rs          what hive wants from a Ghostty config — read by `hive setup`, never written
│   ├── jsonl.rs            JSONL parsing + transcript scan (all auth profiles), mtime-keyed scan cache
│   ├── persistence.rs      file persistence for all txt-based state (favorites, todos, muted, etc.)
│   ├── projects.rs         project registry (projects.toml)
│   ├── todos.rs            every session's todos regrouped by owning project (TUI `t`, `todo list --all`)
│   ├── task_schema.rs      the task schema: shared core + per-board extensions, validate/lint
│   ├── tasks.rs            per-project task boards over Apple Reminders: notes header parser, Reminders backend, cache
│   ├── prune.rs            leftover Workflow agent worktrees/branches + the keep/remove rules (`hive wt prune`)
│   ├── worktree.rs         worktree lifecycle (types, state, git ops, file ops, hooks, memory seed)
│   ├── worktree_health.rs  git state of ONE working tree (dirty/ahead/behind/merged), mtime-cached
│   ├── cache_warmth.rs     when a conversation's prompt cache expires, estimated from its transcript's usage
│   ├── usage.rs            per-conversation token usage, accumulated incrementally from the transcript
│   ├── federation.rs       the remote view: one poller per `[[remotes]]` entry, the on-disk snapshot, the merge
│   └── debug.rs            debug logging to cache dir
├── daemon/
│   ├── hooks.rs            handle_hook_event(): maps HookEvent → SessionState updates
│   └── notifier.rs         platform-native notifications (terminal-notifier/osascript/notify-send)
├── ipc/
│   └── messages.rs         HookEvent, SessionState, HookState (load/save), SessionStatus
├── serve/                  web dashboard — projects the ConversationRegistry (conversation model)
│   ├── mod.rs              module registration (metrics, server, web, web_types)
│   ├── server.rs           gather_active_views()/build_conversation_views() — project the registry
│   ├── dispatch.rs         todo → work: branch naming (ticket / Haiku / slug), worktree jobs
│   ├── metrics.rs          Prometheus text exposition for GET /metrics (scraped by OTel)
│   ├── web.rs              HTTP web server (tiny_http), API endpoints, TTS proxy
│   ├── board-common.css    styles shared by /board and /tasks/* (theme, header, columns, lanes, cards, dialogs)
│   ├── board-common.js     `window.Board`: the behavior they share (drag-and-drop, menu, toggles, switcher)
│   ├── tasks.html          per-project task board page (`/tasks/<key>`)
│   ├── web.html            embedded mobile-first SPA (HTML/CSS/JS)
│   └── web_types.rs        SessionView, ProcessView, ConversationMessage, ToolSummary (web JSON)
└── tests/
    ├── cli_smoke.rs        41 integration tests: CLI arg parsing, read-only commands, todo roundtrip
    ├── ask.rs              `hive ask` end to end: private `$HOME` + tmux server, a fake `claude`
    └── remote_view.rs      the two-home test: two $HOMEs, two private tmux servers, two `hive web`s
```

(The classic session-first TUI lived in `src/tui/` — removed in the cutover; see git history
and `docs/permission-approve-reject.md`.)

## Key Types

**Conversation model** (the re-rooted model behind `hive conversations`):

- `Conversation` (common/registry.rs) — the base entity, keyed by the Claude conversation UUID
  (the `<uuid>.jsonl` basename): id, cwd, lifecycle, status, last_activity, placement, parent,
  frozen, note, pinned, archived (+ `archive_reason`/`archived_at`), notify_override, title,
  auth_config_dir, runtime-only `cpu`/`mem_kb`, and `host` — `Some(name)` when it lives on
  another machine (`is_remote()`; see **Remote view**)
- `ConversationId` — newtype over the UUID (machine-independent, unlike tmux names)
- `Lifecycle` — `Live` | `Closed`. **A live tmux placement is the SOLE discriminator** for Live
- `TmuxPlacement` — where a conversation currently runs (session_name, window_index, window_name,
  pane_id). Ephemeral — tmux names are per-host, the UUID is not
- `ConversationRegistry` (common/registry.rs) — `HashMap<id, Conversation>`, built read-only via
  `from_shadow(hook, disk_ids, live_placements, sidecar)` — a left-join over state.json + a disk
  scan + the overlay sidecar
- `ConversationSidecar` / `ConversationOverlay` — writable per-conversation overlay
  (note/pinned/archived + `archive_reason`/`archived_at`, notify_override, cached `parent`), persisted to
  `conversations.json`
- `ClaudeInstance` (common/instances.rs) — one running Claude **window** (session, window_index,
  window_name, pane, cwd, pids, session_id, `cwd_shared`)

**Session model** (hooks + web dashboard):

- `HookState` (ipc/messages.rs) — `HashMap<session_id, SessionState>`, serialized to state.json
- `SessionState` — session_id, cwd, status, needs_attention, last_activity
- `SessionStatus` — Working, Waiting, NeedsPermission, EditApproval, PlanReview, QuestionAsked, RunningWorkflow (derived; see Background Tasks), NeedsInput (derived; Claude's own `waiting` with no specific prompt known — see Claude's own session registry)
- `ClaudeStatus` (common/types.rs) — JSONL-parsed status enum; `serve/` maps it to wire `SessionStatus`
- `ProjectRegistry` (common/projects.rs) — `HashMap<name, ProjectConfig>`, loaded from projects.toml
- `ProjectConfig` (common/projects.rs) — project definition (emoji, path, startup, ports, files, hooks_dir, auth_profile, etc.)
- `WorktreeState` (common/worktree.rs) — `HashMap<"{project}/{branch}", WorktreeEntry>`, persisted to worktrees.json
- `WorktreeEntry` (common/worktree.rs) — worktree record (project_key, branch, type, path, session_name, metadata, created_at)
- `FrozenState` (common/frozen.rs) — `HashMap<entry_key, FrozenEntry>` (key = claude_session_id, else `session#window`), persisted to frozen.json
- `FrozenEntry` (common/frozen.rs) — one frozen Claude *window* (session_name, window_name, window_index, cwd, claude_session_id, claude_config_dir, note, frozen_at)
- `FreezeTarget` (common/frozen.rs) — the window chosen to freeze (session_name, window_index, window_name, cwd, claude_session_id)
- `SessionView` (serve/web_types.rs) — serializable session data for the web API (name, status, cpu, ports, pane, skipped, messages)
- `ProcessView` (serve/web_types.rs) — minimal process info for the web dashboard
- `ConversationMessage` (serve/web_types.rs) — chat message with role, text, and tool summaries
- `ToolSummary` (serve/web_types.rs) — compact tool use info (name, summary, detail for modal)

## Data Directory

All hive data lives under `~/.hive/`. The janus-wt-portal agent is installed to `~/.claude/agents/`.

```
~/.hive/
├── projects.toml              # project registry
├── config.toml                # global settings — `[web]` autostart (common/config.rs)
├── modes/                     # ship.md, orchestrator.md, discuss.md, coordinator.md, task.md — mode protocols the hook injects (`hive setup` keeps them current)
├── cache/                     # runtime state
│   ├── state.json             # hook state (session statuses) — PRUNED after 10min idle
│   ├── worktrees.json         # registered worktrees
│   ├── frozen.json            # frozen (hibernated) Claude windows — resume metadata + notes
│   ├── conversations.json     # per-conversation overlay: note / pinned / archived (+ reason, when) / mute override / cached parent
│   ├── conversation-scan.json # mtime-keyed transcript scan cache (warm gather ~6x faster)
│   ├── conversation-usage.json # byte-offset-keyed token-usage cache (sidebar stats pane)
│   ├── remote-<name>.json     # the last answer of the `[[remotes]]` entry <name> (see Remote view)
│   ├── activity.jsonl         # append-only lifecycle/focus event log (feeds `hive stats`)
│   ├── open-windows.json      # the RECOVERY FRAME: live windows, reconciled by the gather
│   ├── favorites.txt          # favorite session names
│   ├── todos.txt              # per-session todo lists (active)
│   ├── todos-done.txt         # per-session completed todos
│   ├── muted.txt              # muted session names
│   ├── muted-projects.txt     # muted PROJECT keys (remembered preference; honored by the hook notifier)
│   ├── auto-approve.txt       # auto-approve session names
│   ├── skipped.txt            # skipped-from-cycling session names
│   ├── restore.txt            # sessions to restore
│   ├── muted-global           # global mute flag (empty file)
│   ├── inbox/                 # <id>.jsonl: reports + messages to it; <id>.sent.jsonl: what it sent (+ .state.json, .lock, .wake.lock)
│   ├── prompts/               # prompts a typed command reads back (fork, long first messages); swept after a day
│   └── debug.log              # debug log (--debug)
└── projects/                  # per-project config
    └── {project_key}/
        ├── hooks/             # lifecycle hook scripts
        └── lib/               # shared shell libraries for hooks
```

Files are created on demand — `muted-projects.txt` only exists once you mute a project, and
`conversations.json` once a TUI or web loop has cached a parent (or you pin/note a conversation). (Old installs may also have a stale `parked.txt`
that no current code reads, and a `remote-<key>.json` from the March 2026 remote monitor: one whose name
matches a configured remote is read as a snapshot, fails to parse, and counts as none.)

## Platform Guards

macOS-only features use `#[cfg(target_os = "macos")]` with empty stubs for other platforms:
- `ports.rs`: `get_listening_ports_for_pids()` — uses `libproc`
- `chrome.rs`: `get_chrome_tabs()`, `focus_all_matched_tabs()`, and tab reuse's `all_tabs()` / `focus_tab()` / `close_duplicates()` — uses JXA (sees all Chrome profiles). Off macOS, `hive open` falls back to `xdg-open` and always opens a new tab
- `terminal.rs`: `pane_count()`, `spread_panes()`, `collapse_panes()`, the Ghostty sidebar split helpers — AppleScript against the emulator `detect()` finds (Ghostty)

## Conversations TUI (`hive` / `hive conversations`, `prefix + s`, `prefix + d`, `prefix + a`)

The conversation-first view. Self-contained in `src/cli/conversations.rs` (~3.9k lines) over
the `common/registry.rs` model. Base entity is the **conversation** (Claude UUID), not the tmux
session — so closed/resumable and frozen conversations are first-class, and identity survives
tmux renames (a prerequisite for the future distributed/offload tier).

### Two views

**Active** (default) — live conversations grouped by the tmux session running them. It is
**session-first-complete**: every live tmux session shows, bucketed claude / other / skipped,
so nothing is invisible.

```
🐝 hive  (2, 1 live)          ← sessions running claude
 1 ● abc12345  my task          → working  (2m ago)  12%  340M
 2 ❯ 2         server             window     ← non-claude window of that session

  ── other ──                 ← live sessions with NO claude
📁 00-main
 3 ❯ 1         ssh                window

  ── skipped ──               ← skipped sessions (dim blue)
🌳 Clear Session  (2, 2 live)
```

- A session's tmux windows that host **no** conversation render as dimmed `❯ … window` rows.
  They're switch targets like conversations (numbered 1-9, Enter switches).
- Bare (0-conversation) headers show just the session name; Enter attaches.
- `s/v/m/!` on a window row or session header act on the **parent session** (these flags are
  session-level).

**Browse** (`/`) — a project launchpad: flat project list (empty registered projects included),
`💤 frozen` bucket pinned first. Typing searches **projects first** — a query is matched against
every registered project's key and `display_name` (`projects_matching`), and a named project
surfaces *even with zero conversations* and sorts above the conversation hits — then conversations
(`matches_query`). Archived projects hide on the full list but surface on search or via `Ctrl+R`.

> Search must match project *names*, not just conversations: the registry is age-bounded, so a
> long-archived project has no conversations left to match — before this it was unreachable, i.e.
> archiving was a one-way door.

**Worktrees are Browse rows too.** Each project's registered worktrees (from `worktrees.json`,
*not* from conversations) render above its conversations as `● branch … worktree` rows —
`●` = its tmux session is up, `○` = not running — and the header carries an `N wt, M up` badge.
`browse_worktrees()` filters them by branch / session name / path, and every worktree of a
project the query NAMED comes along; `build_browse` then surfaces that project even with zero
conversations, exactly as `matched_projects` does for a name hit. `Enter` on a worktree row
opens its session (`connect_worktree` — `ensure_tmux_session` at the worktree path with the
project's startup command + auth env when it isn't running), `→` opens the project detail,
`Del` deletes the worktree behind the usual y/n confirm.

> Same age-bounding problem as archived projects, one level down: a worktree with no
> conversations — fresh, or old enough that its conversations aged out — matched nothing, so
> `/` couldn't reach it at all. Keying the rows off the worktree registry is what fixes that.

**`Tab` expands/collapses a project.** The unsearched flat list starts fully collapsed (25
projects, 30 worktrees would otherwise be a wall), so `Tab` is how you open one project and see
its worktrees + conversations without typing a query.

**Each section pages at `BROWSE_PAGE` (5).** An expanded project shows its 5 latest worktrees
and 5 latest conversations, each followed by a `… N more <section>` row; Enter/`→` on that row
reveals the rest and flips it to `… show fewer`. `visible_rows` takes the `page` cap and the
`expanded` set (keyed by `(group key, Section)`, so it survives a rebuild reordering the groups
and resets whenever the query changes). Both sections page independently, and the More row sits
*after* its items — so expanding in place leaves the cursor on the first revealed row.

> `page` is `Some(5)` for Browse and **`None` for Active**: a live window that isn't listed is a
> window you can't get back to, so the Active view stays session-first-complete.

The **project detail** pages the same way, but with its own mechanism: a single `show_all` flag on
`ProjectDetailState` toggles both sections, `Tab` flips it, and each section ends with a
non-selectable `… N more <section> — Tab to show all` line (there's no per-section cursor to hang
an expandable row on). `num_items()` counts only the VISIBLE rows, so the cursor can't walk off
into rows that aren't drawn, and digits `1-9` stop at the cap for the same reason. `show_all` is
carried across the detail's rebuilds (archive/unarchive/discard) so a refresh doesn't silently
re-cap a list you just opened.

"Latest" for worktrees means the newest activity across the worktree's conversations, falling
back to its `created_at` (a worktree created five minutes ago has no conversations yet and must
still rank as recent). Running worktrees still sort above everything.

**Browse is always in search mode**: entering it (`/`, `--picker`, `--filter`) sets `searching`,
and only Esc clears it — which also returns to Active. So `view == Browse` ⟹ `searching`, the
`if searching { … } continue;` block shadows the main key match, and **every Browse action must
live in that block**. Only non-letter keys can act there (letters are query text): Enter, `Tab`,
`→`, arrows, `Del`, and Ctrl-chords. Project-level actions otherwise belong in the project detail.

### Detail screens

Stack above the list; `←`/`h`/`Esc` pops back.
- **Project detail** — config, todos, its conversations, then worktrees w/ live·frozen counts;
  `n` new conversation, `r` resume-last, `w`/`x` create/delete worktree, `m` mute, `a`
  archive/unarchive the PROJECT (the `[archived]` tag reads from `Flags`, reloaded on each
  toggle), `A` archive/unarchive the selected CONVERSATION — see below. The worktree section
  is **dropped entirely when the project has none** (an empty "Worktrees (0) / none" block is
  noise), and sits *below* the conversations: worktrees are places to go, not work in flight.
- **Worktree detail** — the same screen, drilled into from a worktree row (`Enter`/`→`). Keyed by
  the worktree key (`project/branch`), which `conv_in_project` already matches exactly, so it needs
  no new filter: what changes is `wt_info` being set — its own path + session in the header, no
  nested worktree list, todos from its own registered session, `n` opening a conversation there and
  `x` deleting *it*. Details **stack**: `detail_stack` holds the parent, so `Esc` pops worktree →
  project → list (`q` leaves outright).
- **Conversation detail** — **async** (`std::thread` + `Arc<Mutex<…>>`, no tokio): paints
  instantly from the registry, then fills CPU/mem, processes, ports (+Chrome titles), git
  commits, and a transcript tail as they arrive.

The detail's cursor runs **todos → conversations → worktrees**, matching the drawn order;
`selected_todo()` / `selected_conv()` / `selected_worktree()` slice `sel` by the VISIBLE counts, so
the offsets follow the cap and `item_pos` must be pushed in that same order.

**Opening a detail straight from tmux.** `prefix + d` (`--detail`) opens the current window's
CONVERSATION detail; `prefix + a` (`--project-detail`) opens its PROJECT detail.
`current_window_project()` resolves the project two ways, because the window you press `a` from
may not be running Claude at all: the current window's conversation names its `parent`, and
failing that the pane's cwd goes through `registry::resolve_parent` — the same rule the registry
groups by. A worktree resolves **up to its project** (that screen lists the worktree, its
siblings, and every conversation under any of them; the worktree's own detail is one `Enter`
away). The two flags are independent and compose: with both, the conversation detail draws on
top and `Esc` pops to the project rather than out to the list.

**Conversation sections.** The list is sectioned by sub-headers so a frozen conversation is
visible as *pending*, not lost: `sort_project_convs` puts live first, then **frozen**, then plain
closed, then the archived tail, and the draw emits `💤 Frozen (n)` / `Closed (n)` / `Archived (n)`
at each boundary (`frozen_from()` / `closed_from()` / `archived_from()`).

> Frozen used to sort *below* closed, which put the one conversation you froze in order to
> remember it past the 5-row cap — invisible on the screen whose title bar counts it.

`Closed (n)` only appears when a Frozen section precedes it (otherwise closed rows just continue
the list unlabelled, as before), and `frozen_from()` returns `None` when *everything* is frozen —
on the 💤 bucket the header would only restate the screen title and each row's own 💤 marker.

**The buckets (`💤 frozen`, `(unassigned)`) are not projects** — `bucket: true` on the state. They
own no config, no worktrees and no "new conversation" target, so the worktree section and the
project-level footer actions are dropped, and because their rows come from *everywhere* each one is
labelled with `project_label()` (`🌳 Clear Session / CSD-2723`), which conv_line renders as a
leading column right after the marker and *before* the id — where a row lands is the first thing
you need when you can't place it — and which suppresses the subpath column (in a cross-project list
the cwd's shared-prefix remainder just restates the project).

> That column is padded with `fit_cells()`, not `{:<n}`: an emoji is one char but **two display
> cells**, so char padding shifts every row whose project has an icon. (Residual drift on emoji
> written with a VS16 selector — `👁️` — is tmux's width table disagreeing with the terminal, not
> the padding.) `unicode-width` is a direct dependency for this; it was already in the tree via
> ratatui.

### Keys

| Key | Action |
|---|---|
| `1-9` | switch to the Nth switch target (conversation **or** window) |
| `f` | hint-jump — 2-char home-row labels on every conversation (Vimium-style) |
| `Tab` then `Enter` | conversation detail: select an Artifact or link, open it in the browser (see **Tab reuse**) |
| `Enter` | conversation → switch/resume · worktree → open its session · window → switch · header → project detail |
| `→`/`l` | drill into detail · `←`/`h`/`Esc` back |
| `/` | Browse + search (types immediately) — projects, worktrees, conversations |
| `Tab` | Browse: expand/collapse the project under the cursor · project detail: full lists ⇄ latest 5 |
| `Enter`/`→` on `… N more` | reveal the rest of that section (5 shown by default) / fold it back |
| `Enter`/`→` on a worktree row | project detail: open that worktree's own detail (`Esc` pops back) |
| `v` `m` `s` `!` | favorite · mute · skip · auto-approve (session-level) |
| `M` | mute override 🔔 (per conversation) · `G` global mute · `P` pin conversation · `e` edit note |
| `o` | Active list: the mode selector for the conversation — arrows + Enter or `1`-`5`, Esc cancels |
| `F` | fork the conversation — same history, new window beside it, and land there (see **Forking**). In the conversation detail plain `f` works too (no hint-jump there) |
| `z`/`Z` | freeze a Claude window (prompts for a note) |
| `t` | todos screen — every project's todos in one list (see below) |
| `R` | recovery screen — reopen the windows that were open when hive last saw the machine |
| `Del` | close live conv (kill window) · discard frozen · archive project (Browse header) · delete worktree (confirm) |
| `a` | project detail: archive / unarchive the project |
| `A` | project detail: archive the selected conversation (prompts for a reason) / unarchive |
| `L` `N` | terminal spread/collapse · new-project wizard (key → emoji → path) |
| `Ctrl+R` | Browse: reveal/hide archived |

**Mute has three levels**: `m` per-session, `G` global, and `m` on a *project* (project detail)
= a remembered preference in `muted-projects.txt` honored by the hook notifier, so future
sessions of that project stay silent.

**…and one override, per CONVERSATION** (`M`): `notify_override` in the conversation's overlay
(`conversations.json`) makes the hook notify for that conversation *even under global, project
or session mute*. All three mute levels are coarse — they silence a whole session, project or
machine — so without an escape hatch "silence everything except the one run I'm waiting on" was
impossible. The rule is one line, `cli::hook::should_notify`: `override || !(global || project ||
session)`. An overridden notification is prefixed `🔔` — a popup arriving under global mute
otherwise reads as a bug.

The sidecar is only read when something *would* have silenced the event, so the unmuted common
path never touches `conversations.json`. Toggling lives where per-conversation actions already
do: the Active list, the project detail, and the conversation detail (rendered as a trailing
`🔔` on the row / a `flags` entry in the detail). **Not in Browse** — that view is always in
search mode, so letters are query text (same constraint as `P` and `A`).

> The key is `M` so it pairs with the lowercase `m` — same letter, opposite direction: `m`
> silences this session, `M` makes this conversation ring anyway. Global mute moved off `M`
> onto **`G`** to free it.

**The new-project wizard (`N`) validates each step** instead of discarding silently. Enter only
advances when the step is satisfied; otherwise the footer shows why, in red, next to the field
(`wizard_key_error` / `wizard_path_error`): key required, key already registered (re-adding
would clobber that project's auth profile / ports / worktrees dir with defaults), path required.
A failed `reg.save()` puts the wizard back **with everything you typed** rather than dropping
it. Emoji stays optional and defaults to 📁. It writes only key/emoji/path — for the full set
(auth profile, worktrees, ports, hooks) use `hive project add`.

### Todos screen (`t`)

Todos are stored **per tmux session** (`todos.txt`), which is the right key for adding one
from inside a window and the wrong one for reading them back: a project's work is spread over
its own session plus one per worktree. `common/todos.rs` regroups them by the PROJECT that owns
each session, resolved by **name** — the project's derived session name, or a worktree's
registered `session_name` — so it needs no tmux and no registry gather. Two fallbacks keep a
todo from vanishing:

- A session named `{emoji} [{project}] {branch}` whose worktree is no longer registered is
  still claimed by its `[project]` tag, as long as that project is registered.
- A session nothing claims shows as its own `(no project)` group, after the projects.

Archived projects' todos are **hidden until `Ctrl+R`** (the same reveal chord as Browse); the
title counts what the filter hides, so a hidden todo never reads as a lost one. Unclaimed
sessions have no project to be archived and always show. `Enter` starts a `task: <todo>`
conversation in the todo's session (same as in the project detail), `x` marks done, `a` adds
to the selected row's session, `Del` deletes (y-confirmed — unlike done, it's unrecoverable),
`→` opens the worktree's detail (else the project's) on top, `J`/`K` jump between projects.
The list re-reads every ~2s so a `hive todo add` from elsewhere shows up.

**Removal clears them.** `hive project remove` drops the todos (active and done) of the
project's session and every registered worktree session of it; `hive wt delete` (and the
TUI's) drops the worktree session's, once the worktree is actually gone. Both print what
they dropped. Before this nothing ever cleared them — a removed project's todos sat in the
`t` screen as `(no project)` forever. Removal from a hand-edited `projects.toml` still
can't be seen; those orphans are `Del`-able from the `t` screen.

### Archived conversations (`A`)

Archiving sets a conversation aside **without losing it**. `A` in the project detail prompts
for a reason ("archive reason: …"; empty is allowed) and writes `archived` / `archive_reason` /
`archived_at` to the conversation's overlay in `conversations.json`. `A` again unarchives and
clears all three, so a re-archived conversation never carries a stale reason.

The whole point is that it is hidden *somewhere* and explained *somewhere*:

| Surface | Archived conversation |
|---|---|
| Browse (`/`), `--list`, web Resume view | **hidden** |
| Project detail | shown, under an `Archived (n)` section at the bottom |

The project detail renders it dimmed with an `[archived]` tag plus an indented
`archived <when> — <reason>` line (`archive_reason_line`; "no reason given" when empty), and the
title bar carries an `N archived` count separate from `closed`. `sort_project_convs` puts the
archived tail last — `archived_from()` is where the section header goes.

Two consequences worth knowing:

- **The registry keeps archived conversations.** `should_surface_closed` deliberately does *not*
  treat archived as a bound (it once did, which is why archived conversations were unreachable
  rather than merely hidden) — they're still bounded by age/parent/pin like anything else, and
  each consumer decides whether to display them. That's the one filter to remember when adding
  a new listing surface.
- **Opening an archived conversation unarchives it** (`activate`), mirroring un-skip-on-switch:
  otherwise it would run while invisible in Browse. `r` (resume-last) skips archived ones, so
  archiving the newest conversation doesn't make `r` reopen the thing you just set aside.

### Archived projects — starting work un-archives them

The same rule, one level up. An archived PROJECT (`a` in the project detail, `Del` on a Browse
header, or `hive project archive`) is hidden from the unfiltered Browse list, so a conversation
started in one used to be invisible: the group was dropped whole, live conversations and all.
Two independent guards now prevent that:

- **`projects::activate_project(key)` clears the flag whenever work starts there** — new
  conversation (project or worktree), resume/thaw (`common::conversations::reopen_conversation`,
  so the web's `/api/resume` is covered too), `connect_worktree`, `hive connect`, `hive wt new`.
  It accepts a worktree key (`project/branch`) and writes nothing when the project is already
  active, so it costs one registry read on the common path.
- **`build_browse` never hides an archived project that has a live conversation** — "you can't
  hide something that's running", the project-level twin of the conversation rule above. This is
  the guard that matters for a conversation started *outside* hive (a bare `claude` in a tmux
  window), which no unarchive-on-start hook can see. Its worktree rows come back with it.

Archiving stays a display preference, never a bound on the registry — same as for conversations.

### How a live conversation is resolved (the tricky part)

`gather_conversations_inner()` must map each running Claude **window** to its conversation UUID.
`state.json` can't be trusted for this (pruned after 10min idle — often 1 entry while 10 windows
run), and a cwd shared by several Claude windows makes "newest transcript in this cwd" ambiguous.
Resolution order per window:

0. **Claude's own record** — the `~/.claude*/sessions/<pid>.json` of a process in the
   window's tree (`claude_sessions::session_in_tree`). The only source that follows
   **`/clear`**: the process keeps its pid and its argv, so a window launched
   `--resume A` still advertises `A` after `/clear` moved it to `B`. Ranked below argv,
   that froze `A` (a light-mode conversation) for a window running `B` (Thorsten Ball),
   and thawing brought back the wrong one. Ambiguous (two records in one tree) → skipped.
1. **Hook id** — pane-bound `state.json` entry (authoritative when present).
2. **`claude --resume <id>` from process argv** — pruning-proof, but it is the LAUNCH id
   and goes stale on `/clear`; hence below the record. Read via
   `process::build_cmdline_map()` (`ps -axww`), because **sysinfo's `cmd()` is empty for claude
   on macOS** — which is also why `is_claude_process` falls back to the version-string process
   *name*. Validated against an on-disk transcript. Covers every hive thaw/reopen (they launch
   with `--resume <id>`).
3. **Recency fill** — a plain `claude` (no id in argv) takes the newest transcript for its cwd
   not already claimed by a sibling window (N live windows ↔ N newest transcripts).

*Known residual*: fresh **parallel** `claude` sessions in one cwd are matched by recency — a
best-effort guess, not a true window↔transcript link (none exists off-process: claude doesn't
hold the jsonl open). Exact wherever argv has `--resume`.

> **Gotcha — a conversation's cwd is its LAUNCH dir, not the hook's.** `registry::home_cwd`
> makes the transcript's first `cwd` win over the hook payload's for every conversation;
> the hook cwd only fills in for a transcript that has none yet. The hook reports where the
> process is *now*, and a background Workflow moves that into a Claude-managed agent worktree,
> `<main checkout>/.claude/worktrees/wf_*` — the harness stamps it on hook events and on the
> `<task-notification>`. Because that path sits under the MAIN checkout, longest-prefix
> `resolve_parent` re-homed a `worktrees/avateen/test-harness` conversation into main
> `avateen`, and recovery then restored it into `📊 Avateen`. Ordinary `cd api/` drift never
> changed a parent (measured: 0 of the live hook entries), which is why this stayed invisible.
>
> **A parent, once known, is cached and never re-derived from a shifting cwd** —
> `registry::settle_parent`, applied by the gather against the overlay's `parent`. A cached
> parent wins while its owner is still registered; it may only *refine* into its own worktree
> (`avateen` → `avateen/test-harness`, registered later), never move to another project; a
> cached parent whose owner was pruned is ignored, so those conversations still age out
> (`should_surface_closed` exempts anything parented); and only a LAUNCH-dir resolution is ever
> cached, never the hook-cwd fallback, which would make a transient cwd permanent. The gather
> only records new parents in `ConversationRegistry::pending_parents`; `persist_parents` writes
> them from the TUI and web loops, merging into a freshly loaded sidecar so it can't undo a
> pin/note made in between.

### Performance

`jsonl::scan_all_disk_conversations_cached()` keys an on-disk cache
(`conversation-scan.json`) by transcript mtime: it stats every transcript but only re-parses
changed ones. Warm gather **0.43s → 0.07s (~6x)**. The list auto-refreshes on a 2s idle tick,
preserving selection by conversation id.

**A headless run is not a conversation.** `claude -p` and SDK calls each leave a transcript,
and hive used to list every transcript as resumable: one automation on the home server
(`claude -p` from `/tmp/kingshot-claude`, once per decision) put 660 rows in this machine's
set-aside list. The marker is on every entry line: `"entrypoint":"sdk-cli"`, against `"cli"`
for an interactive one (the only two values across this machine's transcripts, 2026-12-15;
metadata lines carry none). The scan records `DiskConversation.headless` when `sdk-cli` was
seen and **nothing else** was — a mix (`claude --resume <id> -p` appends to an interactive
conversation; 2 here), an unknown value or no marker counts as a conversation, so the wrong
direction is "still listed". It is read off the same head and tail lines as the cwd and
titles — about the first 40 lines once the cwd is known, and the last 64KB — so an interactive
stretch only between the two is the one mix it cannot see. The recency fill never offers a
headless transcript to a plain `claude` window: an automation in that directory writes the
newest file there, and the window would be listed as that run. `ConversationRegistry::drop_headless` (the gather, after `apply_frozen`)
leaves a headless one out unless it runs in a window right now, is frozen, or its overlay
holds anything besides the cached `parent`, which the gather writes itself
(`ConversationOverlay::only_cached_parent` — a new field hive writes on its own for every
conversation must be exempted there). hive's own
headless call (the branch namer) passes `--no-session-persistence` and leaves no transcript.

**"Last used" is the last real entry's timestamp, never the file's mtime.** Claude Code
re-stamps the transcript of every RUNNING session in bulk: measured 2026-12-15, 16 files got
an mtime within one second of each other, again exactly an hour later, while their last
messages were from 4 to 14 December and nothing timestamped had been appended (cause not
found; several end in untimestamped state lines such as `artifact-autoreact-ledger`). With
the mtime as `last_activity`, every idle row read "now" each hour, the Attention view's
oldest-first order in the ready and idle tiers was noise, and a touched closed conversation
never aged out. So the scan (`jsonl::scan_one`) reads the time off the transcript:

- **Real** = a `user` or `assistant` line of the main thread with a `timestamp`
  (`real_entry_time`): a prompt, a reply, a tool call, its result. Not `system` lines
  (`turn_duration`, `away_summary`), not `queue-operation` (an artifact watch enqueues one
  hours later), not `isMeta` or sidechain lines, not anything untimestamped.
- Read from the same 64KB tail as the titles; when that holds only bookkeeping (request
  blobs run to 100s of KB) one 2MB tail read follows. `DiskConversation` stores the two
  facts, `last_entry` and `mtime`; `last_activity()` is the entry, else the mtime.
  Measured over the 448 transcripts here: 0 fallbacks. A re-parse that finds no entry
  keeps the one the previous scan had (a transcript only grows).
- **The cache is still keyed on the mtime** (`DiskConversation.mtime`, its own field): that
  answers "did the file change", so a bulk touch costs one re-parse per file and moves no age.
- **In the gather the entry time beats the hook's stamp** (`settle_last_activity`).
  The hook writes "now" on every event, a `Notification` included, so an idle row with a
  fresh hook entry read "now" too. The hook's time is used only when the transcript has no
  real entry yet.
- For a live conversation Claude reports `idle`, a time that is only a guess (hook stamp or
  mtime fallback) is capped at Claude's `statusUpdatedAt` (`cap_at_idle`): nothing real
  happens after going idle. It is a cap, not the source — a thawed window "went idle" when
  its process started, long after its last message.

**The same tail read yields the prompt-cache clock** (`common/cache_warmth.rs`,
`DiskConversation.cache` → `Conversation.cache` → `WindowView` / `ConversationView` /
`BoardCard` / `/api/frozen` rows). What ships is the expiry INSTANT plus the class and the
tokens a cold cache rewrites, never a state: a cached scan can't go stale and a client
colours it by its own clock. The rules, from the prompt-caching docs:

- Class (1h / 5m) is the one the last main-thread reply wrote (`usage.cache_creation`); a
  reply that only read refreshes the class it read, so the last write's class stands.
  Sidechain, `<synthetic>` and uncached replies move nothing.
- **The lifetime runs from the START of the request**, so the clock starts at the `user`
  entry (prompt or tool result) before the reply, not at the reply. When the 64KB tail
  can't vouch for that start, the 2MB one is read.
- Unknown (`None`, never coloured): no usable reply, nothing since a `compact_boundary`,
  headless, an older peer.
- It is an estimate. A `/model` switch invalidates the cache with no transcript line until the
  next reply, so it reads warm. Checked against what the next reply really read, over this
  machine's transcripts (2026-12-15): 1h class, 316 of 316 gaps called warm/expiring were
  reads, 893 of 920 called cold were rewrites. For the 5m class half the "cold" ones still
  hit (80 of 166): the docs' TTL is a minimum.

Not changed: `list_jsonls_for_cwd_by_recency` (the recency fill for a plain `claude` window)
still orders by mtime.

The cache also carries a **`SCAN_PARSER_VERSION`**; a mismatch discards it wholesale. The
mtime key answers "did the file change?", not "did our *reading* of it change?" — so without
this, a parser fix stays invisible on exactly the conversations it repairs. Bump it whenever
the parse yields something different from an unchanged transcript.

> **Gotcha — `read_conversation_meta` bounds the head by BYTES, not lines.** A transcript can
> open with a long metadata preamble (`file-history-snapshot`, `mode`, `agent-name`) that
> carries no `cwd`, and the old 40-line window stopped short of it: one conversation's first
> cwd sat on line 45 behind 35 snapshot entries, so it scanned as cwd-less. An empty cwd means
> no `resolve_parent`, which means the conversation shows under `(unassigned)` **and** cannot
> be recovered — there is nothing to `-c` into.
>
> **And the budget is spent AFTER reading a line, never before.** Decrementing first
> meant one line bigger than the remaining budget was skipped whole instead of ending
> the scan after it — and the first substantive entry is exactly where the cwd lives.
> Measured: a transcript whose line 4 is **576KB** against the 256KB budget, carrying
> the cwd, scanned as cwd-less. Rare (1 of 191 transcripts here) and invisible until
> something asks that conversation where it lives. The budget bounds how far the scan
> *continues*, never which lines it *looks at*.

## Recovery — reopening the windows a restart wiped (`R`)

A reboot kills every tmux session and with it every running Claude. The conversations survive
on disk, so the hard part was never *restoring* one — `common/conversations.rs::reopen_conversation`
already does that (resolves the target session from the conversation's PARENT, passes the auth
profile, `tmux::exact` targeting, delegates frozen entries to `thaw_window`). The hard part is
knowing **which** conversations to reopen.

### The frame is a mirror, not a log

`open-windows.json` is continuously reconciled to *the set of live Claude windows right now* —
add on appear, drop on disappear. Nothing detects a shutdown: a reboot is just the mirror
going still, so the last write left on disk is the frame that was open at that moment.

The writer is **`activity::sync_open_windows`, driven by the registry gather** — called from
the web data thread (`serve/web.rs`, autostarted as `__hive_web`) and the TUI's refresh loop.
It is *not* the hook, and that distinction is the whole feature:

> A hook fires from inside a running Claude, so it can only report **presence**. A window that
> hasn't run a turn since it opened never fires one and stays invisible — and that failure
> peaks exactly when it matters, because right after a restore every window is idle by
> definition. Measured on a live machine: **the hook-written file held 4 entries while 11
> Claude windows were running.** The gather sees all 11, and it also sees **absence**, which
> is what lets a deliberately-closed window leave the frame.

Two guarantees worth keeping:

- **An empty live set never overwrites the frame** (`reconcile_open_windows` returns `None`).
  The state right after a reboot is "nothing running", and the first gather would otherwise
  erase exactly what it is about to restore. Closing every window by hand instead leaves a
  stale frame that ages out on its own — the harmless direction to be wrong in.
- **An unchanged set is not rewritten**, since this runs on a 1s loop. Only the set and each
  window's placement/title count as change; `last_seen` alone does not.

### The screen (`R`, or automatic when nothing is live)

`build_recover` offers every frame entry that is **not currently live**, ordered by
(session, numeric window index) so replaying rebuilds the layout you left. Reconciling against
the registry — not against a process's `--resume` argv — is what makes it idempotent: argv
holds the id a window was *launched* with, which goes stale the moment that window starts a
different conversation (observed: a window advertising `--resume beb3e754` while actually
running `ad96d075`).

Rows are the registry's own `Conversation`s, so restore goes through `reopen_conversation` and
inherits its parent-based session resolution. A session name captured before a reboot is a
guess about a world that no longer exists — the same mistake behind the thaw bug in `f51860b`.

- Everything starts ticked; `Space`/`1`-`9` toggle, `a` all, `n` none, `Enter` reopens the set.
- **A clean restore exits hive and lands you in the work** — the most recently active restored
  conversation (`landing_target`), on its exact window. Its window index is captured the moment
  `reopen_conversation` returns, because a later restore into the same session becomes that
  session's current window. Goes through `Action::SwitchWindow`: `switch-client` inside tmux,
  `select-window` + `attach` from a bare terminal (the post-reboot `hive start`). Any failure
  keeps you on the screen instead, since the footer is where errors are shown.
- Restored rows are dropped from the list **optimistically**, not by re-gathering: Claude takes
  seconds to come up, so an immediate re-gather still reports it Closed and the row would
  linger as if nothing happened. A failed row stays put and carries its error in the footer.
- The header says "last seen", never "as of shutdown" — hive knows when it last *observed* the
  set, not when the machine died, and on a box that idled first those differ.
- It auto-opens when nothing is live (the post-reboot state) and otherwise hides behind `R`.
  It only ever *offers*; nothing reopens until Enter.
- `R` with nothing to recover says so in the footer for 4s rather than doing nothing. That is
  the COMMON case — during normal use the frame equals the live set — and silence there reads
  as a broken key.

> **Gotcha — the SessionEnd hook must not drop the frame on a signal.** A reboot fires
> SessionEnd in every running Claude at once, and the hook used to remove its window from
> the frame unconditionally — nine hooks within 300ms on 2026-10-19 emptied it down to the
> one entry that survived their load-modify-save race, under the very guard above that
> stops the gather from doing the same. The hook now drops an entry only when Claude's
> `reason` is `prompt_input_exit` (`activity::session_end_drops_window`); `other` is what a
> signal produces, and `clear` / `resume` / `logout` keep the window. The `window_close`
> log line carries the `reason` so `hive stats` can tell a reboot from an exit.

**Known limitation**: the mirror is only honest while something is gathering. With no web
autostart and the TUI closed, a window closed in that gap stays in the frame and will be
offered. Relatedly, two hive instances watching *different* tmux servers will fight over the
file, each reconciling it to its own server's windows.

## Remote view — another machine's conversations, listed and opened here (`hive remote`)

Run hive on a second machine that stays on (a home server), and its conversations appear in
this machine's TUI, sidebar, board and phone dashboard — and this machine's in that one's, when
each registers the other. The plan and its build order are in `docs/remote-view-product.md`;
what an earlier attempt (branch `remote-boxes`, PR #5) found out is in
`docs/remote-view-learnings.md`. **Built: rows are listed; a running one is opened in a
window attached to it over ssh; text can be sent to one, and one can be frozen, thawed and
resumed — each done by the machine that runs it; `Ctrl+g` / `Ctrl+n/p` visit them; this
machine rings when one starts waiting on a decision.** Still refused for a remote row:
closing or killing its window, fork, the board's columns, notes and todo dispatch.

```toml
[[remotes]]                       # `hive remote add <name> --ssh … --api …` appends this
name = "homeserver"               # letters, digits, - and _ : it becomes a file and a session name
ssh  = "me@10.0.0.9"              # what the attach window connects to; not used to list
api  = "http://10.0.0.9:8375"     # that machine's `hive web`. Without one it lists nothing

[web]
bind = "0.0.0.0"                  # default. `hive web --bind` wins over it
export_closed_days = 14           # how long a CLOSED conversation stays in what this machine reports
attach_idle_minutes = 30          # close an attach window nobody has looked at for this long (0 = never)
```

```
other machine                                this machine
hive web ── GET /api/registry ───────────▶  poller thread (1 per remote, 1 s; 300 ms connect, 800 ms read)
  (its own rows: running, frozen,             └▶ memory + cache/remote-<name>.json
   closed within export_closed_days)               └▶ gather_conversations_federated → merge_remote, host = <name>
                                                        └▶ TUI · sidebar · board · phone
```

**The rules, and where each one lives** (`common/federation.rs`, `ConversationRegistry::merge_remote`):

- **A conversation belongs to the machine that reports it.** Nothing here records where one
  lives. `host` is set by the merge and by nothing else.
- **The gather never touches the network.** It merges what the pollers last stored. A remote
  that is down costs one connect timeout on its own thread.
- **Rows outlive a silent machine.** The last good answer is on disk; a hive that starts while
  the remote is down shows those rows at once. After two failed polls in a row they are marked
  (`host_unreachable`, `@name ✗ 5m` in the TUI's title bar, `@name ✗` in the sidebar's, the
  `unreachable` field on the wire) and take no place in the attention queue: a "blocked" from
  three days ago would otherwise sit first. `hive remote remove` drops the block and the file.
- **Never pass on another machine's rows.** `local_registry_json` exports only rows with no
  `host`, and the merge drops a row that arrives with one. That is what lets two machines list
  each other without a row travelling in a circle (`two_machines_listing_each_other_never_echo_a_row`,
  and the two-home test registers each home with the other).
- **Running and frozen rows always, closed ones for 14 days.** The reporting machine applies
  `[web] export_closed_days` before sending. The receiving one applies its own value again,
  because the `hive-boxes` build still on the server sends its whole registry.
- **A closed row no project claims is not listed**, unless it is pinned or frozen
  (`merge_remote`). Those are one-shot headless runs: 660 of the home server's 667 rows on
  2026-12-15, leaving 4. A machine on this build no longer reports them (its registry drops
  headless transcripts, so there is no wire field), but an older build sends its whole
  registry and the row carries no marker, so the receiving side judges by what it has.
  A *running* row with no project still gets its `(unassigned) @host` group.
- **A conversation running here beats a claim for the same id** (the same transcript can be on
  two disks, from a copied project), and one frozen here beats a remote that merely has it
  closed. A plain closed local copy yields.
- **What arrives is data.** Ids must be plain ids (`is_plain_id`). A registry answer is read row
  by row: a row this build cannot read (a status it has no name for) is retried without its
  status, then left out, and never costs the others. Anything but a 200 is "no answer", never
  "no rows" — which is why `/api/registry` says 503 until the first gather.
- **The two machines may run different builds.** Every wire field defaults, unknown ones are
  ignored, and the names are the earlier build's: `GET /api/registry`, `"<session> @<host>"`,
  `__hive_remote` (the hidden session the attach windows live in; filtered like `__hive_web`).

### A remote row names nothing on this machine

Both machines have a `🐝 hive` session, a pane `%1` and a project `hive`. So `merge_remote`
rewrites every name a local lookup could collide with, and drops the pids:

| On the other machine | In the merged row |
|---|---|
| session `🐝 hive` | `🐝 hive @pc` — flags, groups and `SessionView`s key on it |
| pane `%7` | `%7@pc` — no tmux target here resolves it |
| parent `hive/feat` | `hive @pc/feat` — a group of its own in Browse, no project here (`project_key` stays `None`); only the icon is borrowed (`bare_group_key`) |
| no parent | `(unassigned) @pc` — never this machine's `(unassigned)` bucket |
| pids | dropped — another machine's pids are unrelated processes here |

This is the second line of defence: a local action that forgot to ask `is_remote()` aims at a
session that does not exist, instead of at the local one of the same name.

### Every local guard (the list from `docs/remote-view-learnings.md` §1, plus what turned up)

| Action | Where it is refused |
|---|---|
| Any dashboard request naming a remote session, id or frozen key | **one gate** in `serve/web.rs`, before the handlers (`remote_refusal`): `{"error": "'🐝 hive' runs on pc, not here"}`. Nothing is done here: `/api/switch` opens the attach window; send, freeze, thaw, discard, resume, todos and the reads messages / session-info are **forwarded** to that machine (see "Acting on one"); fork, stage, close-window, kill-session, connect, todo-dispatch, conv-notes, conv-stats and conv-work are refused. Only `/api/toggle-flag` and `/api/web-event` may name a remote session: skip / favorite are this machine's preferences |
| freeze | never done HERE: `freeze_target_of` carries the host and `freeze_window` hands it to that machine. For a local target it refuses a session that is not on this tmux server **before** writing the entry (it used to record first and kill second) |
| close window / kill | `close_conversation`; `cli/stage.rs::placement` |
| resume, thaw | never done HERE: `reopen_conversation` and `target_session` refuse a remote row; the TUI and the gate ask its machine |
| fork | `fork_beside`; `ForkSource::locate` names the machine when the id is in a snapshot |
| stage, pin, note, archive, ring-override | the TUI's `remote_allows` (below); the gate for the web |
| the recovery frame | `live_windows` skips remote rows; the "nothing is live" check that opens the recovery screen counts local rows only |
| `/metrics` | `RegistrySnapshot::from_registry` counts local rows only — each machine reports its own series |
| the attention git probe | `annotate_attention` never probes a window with a `host` (its cwd is a path on another disk) |
| pings | on for remote rows: landing in the attach window clears the mark, since `focused` holds the row it shows |
| the conversation detail | `gather_conv_resources` reads nothing off this machine for a remote row; `ConvDetailState::session()` is `None` |
| one-shot commands (`hive freeze/close/stage/fork --id`, `--list`) | they use the plain gather, which holds no remote row. `federation::elsewhere_note` reads the snapshots so the error says `… runs on pc, not here` |

**In the TUI a remote row takes only the keys in `remote_allows`** — an allowlist, so a key
added later is refused until someone decides otherwise: the cursor, `Enter`, `→`, and `s` / `v` /
`m` (flags kept under the listed name). `c` reconnects, `z` freezes it on its machine. Each screen asks it before its key match (the list, the
project detail, the conversation detail, Browse's `Del`), and answers in the footer:
`abc12345 lives on pc — Enter opens it; this is done there`. `Enter` and the digits go through one macro,
`open_conv!`: a remote row that is running becomes `Action::OpenRemote`, a frozen or closed one
`Action::ResumeRemote`, and one on a silent machine says where it was last seen.
A remote machine's project (`"hive @pc"`) opens a detail with `remote: Some(host)`: no `n`, `r`,
`w`, `a` there.

> **Gotcha — only the two long-running loops merge.** `gather_conversations_federated` is for
> the TUI loop and the web data thread. `gather_conversations` / `_stats` stay local, and
> `hive cycle-free` reads the dashboard's list instead (see **Keys**), and `_stats` without it.
> The exception is a one-shot that only LISTS: `hive overview` adds the saved rows with
> `federation::merge_snapshots`. One that acts must not.

> **Gotcha — the pollers follow `config.toml` without a restart**, re-reading it every 3 s. A
> config that cannot be parsed at that moment (saved half-written) changes nothing: read as
> "no remotes" it would drop every row and every snapshot (`HiveConfig::load_quiet` → `None`).

Not built, and how each stands:

- **The board column of a remote card** is this machine's (unset → Now): the stage lives in the
  other machine's overlay, which is not on the wire.
- **`hive setup` does not write a LaunchAgent** for `hive web` on the server. What that machine
  needs is in the product document ("What the other machine needs"); the file is still made by hand.

### Opening one — the attach window (`common/remote.rs`, step 2 "Open")

`Enter` in the TUI (and the digits, and hint-jump), a click on a sidebar row, a click on a
board card and `POST /api/switch` all open a remote conversation that is **running** on a
machine that answers. All of them end in `remote::open_window`:

```
tmux window "<session> @<host>:<index>"   in the hidden session __hive_remote
  └ (in a loop that reconnects)
    ssh -t -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 <target>
      "PATH=…; <find the server's own tmux>; exec "$t" new-session -t '=<session>' -s __hive_view_<index>_<pid> \; … select-window -t ':<index>'"
```

- **Find or create, by window name.** The name is the only record of what a window shows: a
  second open finds it (`attach_windows`), and `/api/ambient` maps a client sitting in it back
  to the row the lists draw (`shown_position`), so the sidebar's "you are here" follows.
  `automatic-rename` and `allow-rename` are switched off on the window, or tmux would name it
  after the running program.
- **Never prompts, never hangs.** `BatchMode=yes`, `ConnectTimeout=8`; keepalives end a
  connection that died silently after about 45 s. `c` on a remote row (list or detail) drops
  the local window and opens a fresh one.
- **A lost connection reconnects by itself** (`window_command` is a loop). ssh's own exit
  status, 255, means the connection failed: it is retried up to 5 times in a row with a
  growing wait, and a connection that lasted 20 s starts the count again. Any other failure
  is the other machine saying no (no such window) and is not retried. When the window gives
  up it sets `@hive_down` on itself, says why and waits for Enter — a window that just
  vanished reads as a click that did nothing.
- **A window that gave up is never reused.** `open_window` replaces one marked `@hive_down`,
  so the next click reconnects. The old window is removed only after the new one exists:
  killing the last window of `__hive_remote` destroys the session. The session has
  `detach-on-destroy off`, so a client sitting in the last attach window when it closes lands
  in another session instead of being thrown out of tmux. Windows are killed by tmux's
  window id, never by index.
- **Idle windows are closed by the web data thread** (`remote::AttachIdle`): one that gave
  up, as soon as no client shows it; a working one after `[web] attach_idle_minutes` (30;
  `0` = never) without being on a client's screen. "Not used" is "not looked at", never "no
  output" — a long job prints all the time. The window a client is in is never closed. Only
  the local window goes; the next open takes about a second.
- **A window whose conversation ended there is closed, even while shown** (`target_gone`,
  10 s after its machine stops listing it; a silent machine says nothing). The view session
  shares the real session's windows, so when its own window goes it does not exit: it shows
  ANOTHER conversation of that session under the old one's name. Found 2026-12-01 by closing
  a conversation on the server.
- **Quoted twice**: the session name comes from another machine and reaches two shells. The
  window index must be digits, the host a configured remote with an ssh target, and the
  listed name must be what this machine would call that host's session.
- **The status line names the conversation**, not `__hive_remote`: every global option that
  shows `#S` gets a session-level override showing `#W` (`name_status_after_window`). The
  user's config is read, never written.
- **Copying text** needs `set-clipboard on` in both tmux servers; each side is switched only
  from the default `external`, and locally `get-clipboard off` keeps it one way.
- **Not running there** (frozen, closed): `Enter` asks that machine to thaw or resume it
  (`Action::ResumeRemote`), waits for its window, then opens it. **A silent machine**:
  nothing can be asked of it; the footer says so.
- **Each attach gets its own view of the session.** The remote side runs
  `new-session -t '=<session>' -s __hive_view_<index>_<pid>` (a session GROUPED with the real
  one), then `select-window`. A plain `attach -t session:window` is not enough: every client
  of one tmux session shows that session's current window, so two conversations of one
  session opened side by side both showed whichever was selected last. The view session is
  destroyed with its client (`destroy-unattached`), has no status line of its own, and is
  hidden from hive's listings on that machine (`config::VIEW_SESSION_PREFIX`) — which is why
  that machine needs this build too.

> **Gotcha — a tmux client must match its server, and `brew upgrade` breaks that silently.**
> Homebrew upgraded tmux on the home server to 3.8 under a server that had been running
> 3.5a for four days. Every attach, a brand-new session included, answered `open terminal
> failed: not a terminal`; `list-windows`, `display-message` and `new-session -d` kept
> working, so hive's listing showed nothing wrong. The attach therefore asks the server for
> its pid and runs the executable that process was started from (`/proc/<pid>/exe`, or `lsof`
> on macOS — `ps` only shows the PATH symlink, which already points at the new version),
> falling back to `tmux` on PATH. When the old version is gone from disk, only restarting
> tmux there fixes it, and the window's message says so.

> **Gotcha — a dropped connection leaves the pane in the remote tmux's terminal modes.**
> Found 2026-12-01: a network change ended three of four attach windows at once (`Read from
> remote host …: Can't assign requested address`). The remote tmux never got to send its
> exit sequence, so mouse reporting stayed on and each pane filled with `^[[<35;…M` on every
> pointer move, under a message nobody had seen; every click on the row then landed on that
> dead window. The loop now resets the modes (`RESET_TERMINAL`) before it prints anything.

> **Gotcha — an attach needs a real terminal at both ends.** Checking one from a script with
> its output redirected fails with the same `not a terminal`, for the ordinary reason.

### Acting on one — done by the machine that runs it (step 4)

The dashboard's gate (`serve/web.rs`) does one of three things with a request that names a
remote row: **open** (`/api/switch`), **forward** it to that machine's own API, or **refuse**.

| | Endpoints |
|---|---|
| Forwarded | `send`, `freeze`, `todos` (by session); `thaw`, `discard-frozen`, `resume` (by id); the reads `messages`, `session-info`, `todos` |
| Refused | `kill-session`, `close-window` (another machine's windows are not ours to destroy), `fork`, `stage`, `connect`, `todo-dispatch`, the notes, `conv-stats`, `conv-work` |

- **The host is the row's own, never a field of the request** (a `host` in the body is
  dropped). The body is rewritten to name things as that machine does (`for_the_remote`):
  the bare session name, its own pane id.
- **A session-keyed action is forwarded only when the SESSION named is the remote one**
  (`names_remote_session`). A request naming a local session and, beside it, a remote id is
  refused, not sent anywhere.
- **`thaw` of a row that is merely closed there becomes `resume`**: the set-aside list
  (`/api/frozen`) shows another machine's frozen AND closed conversations as rows
  (`elsewhere_rows`), and thaws by id.
- **The TUI** talks to that machine directly (`federation::proxy_post`): `z` freezes a remote
  row there (`FreezeTarget.host`), `Enter` on a frozen or closed one resumes it there.
- Nothing is recorded here: the frozen entry, the todos and the transcript stay on the
  machine that owns the conversation.
- **A forwarded request is answered from its own thread.** The request loop is serial, and
  a machine that accepts the connection and then answers slowly would hold every other
  request for up to 8 s.
- **`/api/freeze` refuses a window that has moved on** (`server::freeze_target_moved`), for
  every caller. A freeze names its window by index, the asker's list may be old (another
  machine is a poll behind), and tmux reuses an index at once: the window there may now
  hold another conversation, or a shell, and freezing kills the window. When the request
  names a conversation, the window must be KNOWN to hold exactly that one.
- **What this machine reports is taken before other machines' rows are merged in**
  (the data thread). The registry is keyed by id, so a peer's copy of a conversation that
  is merely closed here replaces the local row; an export filtered after the merge dropped
  a conversation this machine still owns.

**Keys.** `Ctrl+g` and `Ctrl+n/p` read this machine's `/api/active` (`session.rs::
dashboard_active`: one localhost request, no other machine contacted on a keypress), which is
the list the sidebar draws, remote rows and ranks included; a remote target is opened
(`go_to`). With the dashboard down they fall back to local windows only. A pane of an
attach window counts as the row it shows (`remote::shown_position`), for the keys,
`/api/ambient`, pings and `prefix + d`.

**Notifications.** The other machine's hook notifier rings its own screen. `RemoteNotifier`
(web data thread) rings HERE when a remote conversation becomes blocked: once, never on first
sight, never for a silent machine's last-seen state, and under the same mute rule as local
ones (`should_notify`; session mute under the listed name, project mute under `"hive @pc"`).

Still not built: the remote conversation's detail shows only what its machine reported (no
transcript tail), and the phone page has no unreachable marker.

### The server's own dashboard

Nothing new: `hive web` on the server serves the same pages, for the phone, and a machine with
remotes configured serves them too (the two-home test fetches `/`, `/board`, `/api/board` with
remotes on both sides). It must run **in the desktop session** (a LaunchAgent in `gui/<uid>`),
or Claude there cannot read its login from the keychain. `--bind 127.0.0.1` takes it off the
LAN — but then no other machine can list it either, except through an ssh forward.

## Frozen Windows (Freeze / Thaw)

Granularity is the **Claude window**, not the tmux session. A project session can host several
Claude windows (see `common/instances.rs`); each can be frozen/thawed independently. **Skip vs
Freeze** are two distinct ways to set work aside:

| | Skip (`S`) | Freeze (`Z`) |
|---|---|---|
| Scope | whole session | one Claude window |
| tmux | stays alive | **window killed** (its Claude process + RAM/CPU freed) |
| Use case | watching a server, waiting for input — don't kill | postpone one task, tackle later |
| Restore | un-skip | re-add window + `claude --resume <id>` |

Freeze works because Claude persists every conversation to JSONL on disk.

- **Freeze** (`freeze_window`): captures the window's Claude `session_id`, cwd, window name,
  and `CLAUDE_CONFIG_DIR` (from where its transcript is, else `tmux show-environment`) into a `FrozenEntry` keyed by the
  conversation id, then `tmux kill-window` on just that window. The session and its other
  windows keep running; freezing the last window lets tmux drop the empty session. Worktree
  dirs and conversation history on disk are untouched.
- **Thaw** (`thaw_window`): if the parent session is still alive, `tmux new-window` in it +
  `claude --resume <id>` (falls back to `claude -c`); if the session is gone, recreate it via
  `ensure_tmux_session` with that window. Then the entry is removed.

Window enumeration at freeze time uses `instances::instances_for_session` (builds the process
table + hook index on demand — fine for a one-shot action).

### Thaw restores by CWD, not by the recorded session name

`FrozenEntry.session_name` is where the window was *running* when frozen — that is what
`kill-window` must target, so freeze records it as observed. It is **not** where thaw puts the
window back. `restore_session_name` resolves the parent that owns `entry.cwd`
(`registry::resolve_parent_session_name` → the worktree's registered `session_name`, else the
project's derived one) and only falls back to the recorded name for a cwd nothing claims.

Two ways the two diverge:

- The pair is built from two different sources and nothing forces them to agree —
  `freeze_target_of` takes `session_name`/`window_index` from the live **tmux placement** and
  `cwd` from the **hook payload**. A pane sitting in one worktree's session with its shell cwd
  in another (or a window opened in the wrong session) is recorded faithfully, then replayed:
  right transcript, right directory, wrong session. That is the bug this fixes — a sos-avatar
  conversation reopening inside `📊 [avateen] live-avatar`.
- An entry can sit parked for weeks while sessions around it are killed, recreated and
  renamed, so a name captured at freeze time is stale by construction. The cwd is durable.

Freeze logs the divergence via `debug_log` at the moment it appears (`--debug`), since that is
the point where it is diagnosable; the entry itself keeps the observed name as the record of
where the window actually was.

**TUI**: `Z` in the detail view freezes a Claude window — if the session has several, a window
picker (`FreezeWindowPick`) appears first; then a note prompt (`FreezeNote`). Frozen windows
are pinned as a `💤 … [frozen]` group at the top of the search picker (`/`), showing
`session · window`, the note, and relative time; the main-list header shows a `💤 N frozen`
count. Enter on a frozen row thaws + switches to it; `Del` discards a frozen entry (history
stays on disk). Frozen rows sit alongside the parent session row (which may still be live), not
in place of it.

### The 💤 screen is the one list that isn't one row per conversation

Opening the `💤 frozen` bucket gives each entry a **three-line card** (`frozen_card`) instead of
the shared one-row `conv_line`. It is the only screen that diverges, gated on
`state.key == FROZEN_GROUP`; the `💤 Frozen (n)` section *inside* a normal project detail keeps
one-liners, so frozen rows still read uniformly next to their live siblings.

```
  1  💤 📊 Avateen / sos-avatar                          [work]  frozen 45m ago
  ▌     SOS: Waiting for approval
  ▌     Branch from experiment crisis colombia · 4a44b59a
```

Top-down in the order you ask the questions: **where it lives**, **why you parked it**, **what it
was**. `conv_line` puts the note last, so at popup width (`display-popup -w 80%`, ~100 cells) the
terminal truncated away the one field that says why the window is parked — the entire reason
freeze exists. You got `📝 SOS: W`.

- The **profile + age tail is right-aligned** against the body width and the project label is
  fitted (`fit_cells`) to what's left, so the label gives before the age does. Age comes from
  `FrozenInfo::frozen_at`, not `last_activity` — on parked work "I set this down 35 days ago" is
  the number that decides thaw-vs-discard.
- **All three lines always render** (`card_note` falls back freeze note → overlay note →
  `(no note)`; title falls back to `(untitled)`, project to the cwd). Fixed height is what lets
  the eye scan a column instead of re-finding each field per row.
- Selection is the **reversed headline plus a blue `▌` in the continuation lines' gutter** — three
  rows of inverse video for one selection reads as a wall, and the bar binds the card either way.
- `item_pos` anchors on the card's **last** line (the `archive_reason_line` trick), so scrolling
  down to an entry brings the whole card on screen rather than just its headline.
- The title bar reads `N parked` here, not `0 live · N closed` — parked isn't closed, and the
  count made the `💤 N frozen` badge next to it redundant. The section heading is `Parked (n)`.
- **It never pages.** `visible_convs()` returns the whole list when `is_freeze_screen()`, so
  there's no `BROWSE_PAGE` cap, no `… N more` row, and `Tab show-all` is dropped from the footer
  (it has nothing left to reveal). Paging exists to stop a long conversation list pushing a
  project's config, todos and worktrees off screen — this screen has none of those competing for
  the space, and hiding entries behind a More row would hide exactly the window you froze in
  order not to forget it. `num_items()` follows, so the cursor reaches the last card and
  scrolling brings it up whole.

**Web**: same `frozen.rs` layer via `/api/frozen` (list), `/api/freeze`, `/api/thaw`,
`/api/discard-frozen`. The info modal shows a per-window Freeze button (the window identity
comes from the live `/api/active` `windows` array); a `FROZEN` section in the session list
thaws on tap and discards via a trash icon.

## Background Tasks (workflow detection)

Claude can launch work that runs **in the background** while the main thread goes idle:
a `Workflow`, or an `Agent`/`Bash` tool call with `run_in_background`. When that happens the
main transcript's last entries are the launch followed by a `Stop`, so naive status detection
(hook state *or* jsonl) reports the session as **idle** even though work is in flight — the
session looks free when it's actually busy.

`jsonl.rs::detect_active_background_tasks` recovers the real state from the transcript. Every
background launch is a `tool_use` (name `Workflow`, or input `run_in_background: true`), and
when the task finishes the harness injects a `<task-notification>` whose `<tool-use-id>` equals
the launching tool_use's id. Pairing launches with notifications by that id yields the tasks
still running. This is windowing-safe (a completion always follows its launch), so reading a
bounded transcript tail is sufficient.

When a session's resolved status is otherwise **Waiting**, the call sites overlay it with
`RunningWorkflow(summary)` if `background_running_summary()` reports in-flight work. The overlay
fires only on an idle base status (so it never masks a permission/plan/question prompt) and is
applied at every status site: TUI single-window + multi-window (`tui/app.rs`) and the web
per-window builder (`serve/server.rs`). Display: TUI shows `flow` (blue) in the list / `⚙ <summary>`
in detail; the web shows a blue **Workflow** badge (falls back to a generic Busy if the JS is
older).

> **The pairing decides *whether*; Claude decides *whether* now.** An unmatched launch
> is in-flight work as far as the transcript can tell, and for a backgrounded
> **service** that is permanently wrong: a dev server exits only when killed, so it
> never emits a notification, so the conversation reads as busy forever. Measured
> across 191 transcripts: 12 orphaned Bash launches (every sampled one a server) and
> 30 orphaned Workflows. Nor does it self-heal — detection reads a 256KB byte-tail, so
> the launch clears only once that much *new* transcript pushes it out, which an idle
> conversation never produces. Since `common/claude_sessions.rs`, the decision is
> Claude's `shell` status and the transcript supplies only the summary; the pairing is
> still what names the task, and still the fallback where no session record exists.

## Claude's own session registry — the first-party status source

Every running Claude writes `~/.claude*/sessions/<pid>.json` and rewrites it on each
status change. `common/claude_sessions.rs` reads it, and `gather_conversations_inner`
lets it settle every live conversation's status (`reconcile_with_claude`).

It matters because **everything else hive has is an outside view**. The hook fires
from inside Claude, so it reports presence rather than state, and its entry is pruned
after 10 min idle. The transcript is read from outside and only ever shows what was
written down. Both are stale in precisely the cases that decide attention: a long-idle
conversation with a prompt open, and a background launch that never got a completion.

| Field | What it settles |
|---|---|
| `sessionId` | the conversation UUID — hive's own key, no resolution needed |
| `status` | `busy \| shell \| idle \| waiting`, off Claude's live task table |
| `statusUpdatedAt` | a real status-**transition** timestamp (see `StateAges`) |
| `tmux` | `session:@window.%pane` — the link `instances.rs` reconstructs. Not consumed yet |

The mapping is in `reconcile_with_claude`, and it is not a straight replacement —
Claude decides *which* state, hive keeps the detail Claude's vocabulary lacks:

- **`busy` → `Working`** and **`idle` → `Waiting`**, overriding whatever we inferred.
  That is the point: an orphaned background launch, or a permission prompt the hook
  recorded and never retracted, both persist indefinitely in hive's own reading.
- **`waiting`** means a human is needed but not what for, so a *specific* blocking
  status we already know (which permission, which file, a plan, a question) is kept.
  With nothing specific it becomes `SessionStatus::NeedsInput` — a new variant, because
  the alternative was reporting it as plain `Waiting`, i.e. **idle**. Hiding the one
  window that cannot move without you is the worst way for an attention panel to be wrong.
- **`shell`** means the main thread is idle *with background shells running* — the state
  hive inferred by transcript pairing. The summary still comes from the transcript, via a
  **closure**, so that tail is read only in this branch: 2 of 11 live conversations here
  rather than all 11 every tick.

Three things shape how the files must be read:

- **Profile-scoped**, like everything Claude writes — glob all of `~/.claude*/sessions/`,
  the same rule `jsonl::claude_slug_dirs` follows. Measured: 5 of 11 live sessions under
  `~/.claude`, the rest under `~/.claude-work` and `~/.claude-local`.
- **No heartbeat.** `updatedAt == statusUpdatedAt` on every live session — the file is
  written *only* on a status change, so a four-day-old timestamp is indistinguishable by
  age from one a dead process left behind. `index_confirmed` therefore accepts a record
  only when its pid is in the process tree the gather already resolved for that
  conversation — which rules out both a stale file and a recycled pid, for no syscalls.
- **The vocabulary is Claude's**, so an unrecognised status parses as `None`
  (`lenient_status`) and `index_confirmed` drops the record rather than keeping a
  half-answer: callers read "entry present" as "Claude told us", which suppresses the
  transcript fallback.

> **Gotcha — `claude agents --json` is the worse door onto the same data.** It reports
> only the *current* auth profile (5 of 11 sessions here), omits `tmux` and
> `statusUpdatedAt`, and costs 0.17s to spawn against 0.005s to read the files.

Anthropic's own Agent View buckets sessions as `review / blocked / working / done`
("Needs input" for blocked) — the same four tiers as hive's attention view, arrived at
independently. It has no equivalent of tier 2's git-derived "unreviewed work".

## `hive start`

Auto-attach to a tmux session. Designed as the terminal's startup command for new tabs/panes (Ghostty's `initial-command`, and each pane `hive spread` opens).

1. Find the first non-skipped session **not attached** to another client → `exec tmux attach`
2. If all non-skipped sessions are attached, attach to **any** non-skipped session (duplicates are fine)
3. If no sessions exist at all → fall through to TUI picker (search mode)

When the picker is used (case 3), selecting a session returns an `Action` which
`run_conversations_tui` executes **after** `ratatui::restore()` — `attach_or_switch`
`exec`s into tmux once the TUI is cleaned up. (There is no `PostAction` type; the
TUI's own `Action` enum is the only post-exit dispatch.)

## `hive spread/collapse`

`hive spread N` opens N-1 new side-by-side panes via AppleScript — Ghostty's `split … direction right` followed by `equalize_splits` (each split halves the last). Each new pane runs `env PATH='...' /path/to/hive start` — PATH is captured from the current process since a new split starts with launchd's PATH (no Homebrew, so no tmux). Each `hive start` independently picks a session.

`hive collapse` closes all terminal panes in the tab except the focused one. Tmux sessions stay alive (just detached).

In the TUI, `L` toggles: if multiple panes exist → collapse, otherwise → show SpreadPrompt for digit input.

**Tmux pane layout adjustment**: Spread and collapse also rearrange tmux panes within each session to optimize for the available space. Only windows with 2 or 3 panes are affected (1 or 4+ are left untouched):

| Panes | Spread (narrow terminal columns) | Collapse (full width) |
|-------|-------------------------------|----------------------|
| 2 | top 70% / bottom 30% | left 70% / right 30% |
| 3 | top 70% / bottom two side-by-side in 30% | left 70% / right two stacked in 30% |

Layout logic lives in `tmux.rs::set_all_sessions_layout()`.

## Chrome Integration

Hive detects Chrome tabs matching a session's listening ports (`localhost:PORT`, `127.0.0.1:PORT`, `[::1]:PORT`).

Uses **JXA (JavaScript for Automation)** instead of AppleScript because Chrome's AppleScript dictionary only exposes windows from the main profile. JXA sees all windows across all profiles and incognito.

- **Detail view**: Chrome tab titles shown next to matching ports (fetched once on entering detail view)
- **`O` key** (detail view): Focus all Chrome windows/tabs matching the session's ports. Uses `AXRaise` via System Events to bring only matched windows to front (other Chrome windows may still appear behind due to macOS limitations)
- **`Enter` on a port** (detail view): Focus the matching Chrome tab, or open `localhost:PORT` if no tab exists
- Chrome tabs are fetched **on-demand** (not every refresh cycle) to avoid spawning `osascript` every second

## Tab reuse — `hive open <url>`

Opening a page that is already open focuses its tab instead of making another. Built for
Artifacts, whose link is stable across republishes, so "open it again" used to mean one more
tab per publish. `hive open <url>…` (`cli/open.rs`, `common/chrome.rs`):

- **A tab already shows it** → select it, raise only its window, and reload it when it is an
  Artifact (the tab may hold an older version). With several, the oldest wins.
- **None does** → a new tab in the Chrome profile matching `CLAUDE_CONFIG_DIR`
  (`~/.claude-work` → `Profile 2`, else `Default`; `CHROME_PROFILE` overrides) — the rule
  `~/.local/bin/open-url` had, which is now a wrapper over this. `--dry-run` prints the choice.

**Chrome is the only record.** Nothing is stored about what hive opened: a list of our own goes
stale the moment a tab is closed by hand. One listing of every tab costs 0.17s for 87 tabs
(`all_tabs`: one Apple event per window via `tabs.url()`, not one per tab).

**Matching** (`match_key`): an Artifact is its id, whatever follows — measured, 4 of 6 open
Artifact tabs carried `?sk=<key>` and two a `#play-…` view that the published link never has.
Any other URL keeps its query (it usually *is* the page) and loses the fragment and a trailing
slash. `…/artifact/<id>/` answers 200 without redirecting, so the slash is ours to normalise.

**Tabs are addressed by Chrome's ids**, never by index: window order is z-order (focusing a
window renumbers them all) and a tab index shifts with every tab opened to its left. Ids come
back from JXA as strings. A higher tab id is a newer tab, which is how "oldest" is decided.

**Claude opens a tab itself** on a session's first publish of an Artifact (measured: one new
tab at the bare link, its window raised; a second publish from the same session opens
nothing). That open doesn't go through hive, so the `PostToolUse` hook handles it after the
fact: on an `Artifact` publish whose result carries the link (`published_artifact_url` — the
hook receives the tool's structured result, `{"url": …, "seq": 3, …}`, not the text the model
reads) it
spawns a detached `hive open --dedupe <url>`, which polls up to 8s for a second tab on that
Artifact, closes all but the oldest, and focuses + reloads the one kept
(`collapse_duplicates`). It never closes the only tab showing a page, and a first publish with
no tab open is left exactly as Claude made it. The listing it decided from is old by the time
it acts, so the one script that closes checks again (`close_duplicates`): the tab being kept
must still be open on the URL it was listed with, or nothing is closed, and a duplicate that
has navigated since is left alone. Detached because the tab can take seconds to
appear and a hook must not (the hook itself returns in ~20ms).

> **Gotcha — a plain page publish says `Published <file> at <url>`**, not `… Artifact at
> <url>` (that wording is for Artifacts made from a type). `jsonl::artifact_outcome` only knew
> the second, so the web's Artifact cards and `conv_work` missed every ordinary publish —
> found because the hook, fed a real result, did nothing.

**Every JXA call is capped at 5s** (`jxa`): a Chrome that isn't answering, or macOS asking
whether the terminal may control it, must not hold the hook's worker or the TUI. Its stdout is
drained on a thread, since a long tab listing can fill the pipe and a child blocked on a full
pipe looks exactly like a hung one. `focus_tab` counts the tab being SELECTED as success;
raising the window is best effort, because System Events lists only the current Space's
windows and Chrome's window index can point past them — a throw there used to read as "no
such tab" and open a duplicate.

**In the TUI**: the conversation detail lists `Artifacts (n)` and `Links (n)` (newest 10; a
link that only repeats a listed Artifact is dropped) from `conv_work`, loaded on the detail's
worker thread. `Tab` / `Shift+Tab` walk them, `Enter` opens the selected one through the same
path (on its own thread; the footer says what happened), `Esc` lets go of the selection first. The profile for a new tab is the CONVERSATION's
auth profile, not the popup's environment.

## Web Dashboard (`hive web`)

Mobile-first web app for monitoring and interacting with Claude sessions from a phone browser. Runs a local HTTP server using `tiny_http` (sync, no async runtime).

```
hive web                                        # start on default port 8375
hive web --dev                                  # serve web.html from disk (edit + refresh)
hive web --tts-host http://10.18.1.2:9800       # enable TTS read-aloud via TTSQwen service
hive web --port <N>                             # custom port (default: 8375)
hive web --dev --tts-host http://10.18.1.2:9800 # both
```

**Autostart (opt-in).** So the dashboard is live whenever you're at your machine without
manually running `hive web`, the TUI can ensure a server exists on launch. Add to
`~/.hive/config.toml`:

```toml
[web]
autostart = true
port = 8375                          # optional (default 8375)
tts_host = "http://10.18.1.2:9800"   # optional — passed as --tts-host
```

Cost display in the sidebar's stats pane needs rates, which hive deliberately does
not ship (see **The stats pane**). Per-million-token, per class. **The numbers
below are placeholders showing the shape — fill in the rates actually being
billed**; hive never invents one, and a model left out shows tokens without cost.

```toml
[pricing.opus]        # matched by longest substring, so this covers every opus
input = 15.0
output = 75.0
cache_write = 18.75
cache_read = 1.5

[pricing."claude-sonnet-5"]   # or pin an exact model id
input = 3.0
output = 15.0
cache_write = 3.75
cache_read = 0.3
```

`run_conversations_tui` then calls `serve::web::ensure_web_autostart()` **once** at startup (never
in the refresh loop, so there's no ongoing polling cost). It's idempotent and best-effort:

- A sub-millisecond localhost probe (`web_server_listening`) short-circuits if a server is already
  up — so a second popup, or a manually-run `hive web`, never double-spawns.
- Otherwise it launches the server as a **detached, hidden tmux session** named `__hive_web`
  (`common::config::WEB_SESSION`), so it outlives the ephemeral TUI popup (a thread inside the
  popup would die when the popup closes). Runs non-`--dev` (embedded HTML — the popup's cwd is
  arbitrary). Stop it with `tmux kill-session -t __hive_web`.
- `__hive_web` is filtered out of every session listing (`common::tmux` — `get_all_windows`,
  `get_tmux_sessions`, `get_current_tmux_session_names`), so it never shows as a switch/cycle
  target in the TUI, the web dashboard, or `hive start`.

Default is **off**: autostart binds `0.0.0.0:<port>`, a LAN-exposed surface, so it must be opted
into explicitly.

**Architecture:**

```
┌──────────────────┐     ┌──────────────────────────────────────┐
│  Data Thread      │     │  HTTP Thread (main, blocking recv)   │
│  (1s refresh)     │     │                                      │
│  gather registry  │     │  GET /             → embedded HTML   │
│  once, project →  │     │  GET /api/active   → session view    │
│  active + convs   │     │  GET /api/conversations → resume set │
│  → Arc<Mutex>     │     │  GET /api/messages → conversation    │
│                   │     │  POST /api/send    → tmux send-keys  │
└──────────────────┘     │  POST /api/resume  → reopen closed   │
                         │  POST /api/tts-hls → HLS via TTS    │
                         │  GET /hls/*        → proxy segments  │
                         └──────────────────────────────────────┘
```

**API endpoints:**

| Method | Path | Description |
|--------|------|-------------|
| GET | `/` | Serve embedded HTML (or from disk in `--dev` mode) |
| GET | `/metrics` | Prometheus text exposition — see **Metrics** below |
| GET | `/api/registry` | This machine's OWN conversations as the registry's rows, for a machine that lists them — see **Remote view**. 503 until the first gather |
| GET | `/api/active` | Active view (live convs grouped by tmux session + bare/startable sessions), projected from the registry; SessionView shape, polled every 1.5s |
| GET | `/api/conversations` | Closed/frozen conversations for the Resume view (ConversationView) |
| POST | `/api/resume` | Reopen a closed conversation by id (`claude --resume <id>` in its project session) |
| GET | `/api/messages?session=X` | Full conversation for a session (user + assistant + tool uses) |
| GET | `/api/config` | Feature flags (`{"tts": true/false}`) |
| GET | `/api/projects` | All registered projects with exists flag |
| GET | `/api/session-info?session=X` | Enriched session data: CWD, ports, processes, flags, todos |
| POST | `/api/send` | Send text to session: `{"session": "...", "text": "..."}` |
| POST | `/api/tts-hls` | Create HLS TTS session, waits for first segment: `{"text": "...", ...}` |
| POST | `/api/tts-cancel` | Cancel TTS generation: `{"session_id": "..."}` |
| POST | `/api/toggle-flag` | Toggle favorite/auto_approve/skip: `{"session": "...", "flag": "..."}` |
| GET | `/api/todos?session=X` | Active + done todos for one session (`{todos, done}`) |
| POST | `/api/todos` | Manage todos: `{"session": "...", "action": "add|done|delete|reopen", ...}` — `reopen` indexes the DONE list; replies with both lists |
| POST | `/api/connect` | Create/attach session: `{"session_name": "..."}` |
| POST | `/api/new-conversation` | Start a conversation: `{"project", "branch"?, "prompt"?}` opens a `claude` window in the project's (or that worktree's) session; `{"project", "new_branch", "prompt"?}` creates the worktree first and answers `{job}` for `/api/job`. Registered keys only, never a path |
| POST | `/api/fork` | Fork a live conversation into a window beside it: `{"id"}` (session looked up server-side) |
| POST | `/api/kill-session` | Kill tmux session (with frontend confirmation): `{"session": "..."}` |
| GET | `/api/frozen` | List frozen Claude windows (key, session_name, window_label, note, relative) |
| POST | `/api/freeze` | Freeze one window: `{"session","window_index","window_name","cwd","session_id","note"}` |
| POST | `/api/thaw` | Thaw a frozen window by key: `{"key": "..."}` |
| POST | `/api/discard-frozen` | Discard a frozen window (no restore): `{"key": "..."}` |
| GET | `/api/ambient` | Sidebar ambient state: the attached client's session/window, `global_mute`, `muted_projects`, and the focus `gen` it reflects |
| GET | `/api/ambient-wait?gen=N` | The same payload, held open until the focus generation passes N (≤25s). No `gen` answers at once |
| POST | `/api/focus-nudge` | Sent by `hive event focus` (the tmux focus hooks): wakes every held `ambient-wait` |
| GET | `/api/conv-notes?id=X` | The sidebar Notes pane's scratchpad for one conversation |
| POST | `/api/conv-notes` | Save it: `{"id","notes"}` — refused for an id with no transcript |
| GET | `/api/todo-target?session=X` | The project a session belongs to (`null` ⇒ no worktree option) |
| GET | `/api/todo-branch?session=X&text=Y` | Suggested branch for a todo + its `source` (ticket / model / slug). Answers from its own thread |
| POST | `/api/todo-dispatch` | `{session, text, mode: send\|new\|worktree, window?, branch?}` |
| GET | `/api/job?id=N` | A worktree dispatch's progress: `running` / `ok` (+ session) / `error` |
| GET | `/api/conv-stats?id=X` | Token spend for ONE conversation (per model, main vs subagent) + cost when priced |
| GET | `/api/conv-work?id=X` | ONE conversation's background tasks still running (live only), the Artifacts it published (one row each, newest version) and the links written in its messages |
| GET | `/api/project-artifacts?project=K` | Artifacts across a project's conversations, grouped by checkout / worktree. Answers from its own thread |
| POST | `/api/switch` | Move the attached tmux client: `{"session","window_index"}` |
| POST | `/api/toggle-mute` | Toggle global mute (`muted-global`) |
| POST | `/api/toggle-project-mute` | Toggle a project's mute: `{"key": "..."}` |
| GET | `/board` | The board page (`board.html`, its own page — see **Board**) |
| GET | `/api/board` | Board cards: live + skipped + frozen conversations, each with its hand-set `stage` |
| POST | `/api/close-window` | Close a live conversation's tmux window by id (board menu; the window is looked up server-side) |
| POST | `/api/stage` | Move a card: `{"id", "stage": "now"\|"waiting"\|"later"\|"done"\|null, "note"?}` — note kept only for waiting |
| GET | `/hls/{id}/playlist.m3u8` | Proxy HLS playlist from TTS server (same-origin for iOS) |
| GET | `/hls/{id}/*.m4s` | Proxy HLS fMP4 segments from TTS server |

**Frontend features (web.html):**

- **Conversation-first list, four tabs**: Attention (the server's tiers and `attention_rank`, pings,
  time held in a state), Live (sessions, as before), Projects (project → worktree → conversation,
  per-project mute, archived hidden unless they have conversations) and Resume. Skipped and Frozen
  fold at the bottom. It reads the same endpoints as the terminal sidebar and ranks nothing itself.
- **Two panes from 700px** (an iPad mini in either orientation): the list is a 320px column beside
  the conversation; selecting another conversation REPLACES the history entry, so Back doesn't walk
  through every one looked at.
- **"+" starts a conversation** (`/api/new-conversation`): project → checkout, a worktree, or a new
  worktree → optional first message. `/api/connect` only ever created a missing session with the
  project's startup command, so on a running project the old picker did nothing.
- **Start a todo** (▶): send to the conversation (refused while it blocks on a decision), a new
  conversation, or a new worktree. The page passes `switch: false` to `/api/todo-dispatch`: a phone
  has no tmux client, and moving the one on the desk is a surprise.
- **Info sheet**: spend, git state, board column, notes, done todos (reopen), fork, close window.

- **Links open**: bare `http(s)` URLs and markdown links become anchors in a new tab
  (`linkOpenTag`); anything else, `javascript:` included, stays text. A `localhost` /
  `127.0.0.1` link is pointed at the host the page was loaded from, since on a phone
  "localhost" is the phone.
- **Artifact cards**: an `Artifact` tool call shows what it published and `created` /
  `version N`, with an Open button to its claude.ai page. The link of a NEW artifact exists
  only in the call's result, so `extract_conversation_messages` pairs the two by tool-use id.
- **Info sheet: Running in background / Artifacts / Links** (`common/conv_work.rs`, read on
  demand from the whole transcript, cached on its mtime). A section with nothing in it is not
  drawn. Links come from message TEXT only: tool input and output would list every URL a
  `curl` or a search touched. A publish counts only when its result carries the artifact's
  link, so a refused one adds nothing. The Projects tab has an **Artifacts** button per project.
- **Background work is named**: an idle conversation with something still running reads
  Shell / Agent / Workflow instead of one "Workflow" label, with what it is on the row's
  second line. The kind is read from the summary's prefix (`bgTask` ↔
  `jsonl::background_tasks_summary`), so the two change together.

> **Gotcha: the history entry is the state.** Every entry is `list`, `detail` or
> `overlay {base, open}` and `popstate` renders the one it lands on (`openOverlay` / `closeOverlay`).
> The old handler guessed from which modal was open, but a modal closed by its own X hid itself
> BEFORE calling `history.back()`, so the handler found nothing open and showed the list: closing
> the info sheet threw you out of the conversation. New overlays go in `OVERLAY_IDS`.

> **Gotcha: the input bar must not hide on scroll.** It did, which resized the chat, which changed
> "at the bottom", which showed it again: the view flapped.

> **Gotcha: `/api/todos` indices are 0-based.** The page sent `i + 1`, so done/delete hit the todo
> below the one tapped.

- Light theme based on Google Stitch designs (Inter font, Material Symbols icons, glass blur effects)
- Session list: emoji in rounded squares, status labels (Idle=green, Busy=red), CPU/mem, todo count badges
- Swipe left on session items to skip/unskip
- Floating + button opens session picker (search/filter projects, connect/create)
- Skipped sessions in separate section with solid gray background
- Full conversation view with markdown rendering (headers, bold, italic, code blocks, lists, links, tables)
- Syntax highlighting via Prism.js CDN (JS, TS, Rust, Python, Bash, YAML, JSON, TOML)
- Tool use cards (Bash, Write, Edit, Read, Grep, Glob, Agent) with expandable detail modals
- Styled tool modals: dark terminal block for Bash (copy button), unified LCS diff for Edit, file viewer for Write/Read
- Tappable session header opens info modal: CWD, ports, processes, flag toggles (favorite, auto-approve, skip), todo management (add/done/delete), per-window Freeze buttons, kill session button
- Frozen windows: a `FROZEN` section (💤) in the session list — tap to thaw (resume), trash icon to discard; freeze from the info modal prompts for a note
- Quick action buttons (Approve/Reject/yes) — only shown when session needs attention
- Text input with Send button for typing messages to sessions
- TTS buttons (only when `--tts-host` configured):
  - **Read Last** — reads the most recent assistant message aloud
  - **TLDR** — summarizes all assistant messages + tool uses since user's last message into a spoken briefing
- iOS keyboard handling via `visualViewport` API (body is `position: fixed`, height set by JS)
- Browser back gesture navigation via History API (all modals use pushState)
- Auto-scroll to bottom, preserves scroll position when reading older messages
- Jump-to-bottom button appears when scrolled up, bottom bar auto-hides on scroll
- Consecutive same-role messages collapse the role label
- Smart re-rendering: session list and messages only update on actual data changes (JSON comparison)
- Auto-approved sessions show as Busy (not Permission) since Claude auto-approves before the UI updates
- Honeycomb app icon (SVG source in `assets/icon.svg`, embedded as favicon + iOS touch icon)

**JSONL conversation extraction (`jsonl.rs`):**

- `get_conversation_messages(cwd)` — reads the full JSONL file, extracts all user + assistant messages
- Handles both string content (user messages) and array content blocks (assistant messages)
- Extracts tool_use blocks with per-tool summaries (command, filename, pattern, etc.)
- UTF-8 safe string truncation for tool details

**Process tree traversal:**

- Uses `ps -eo pid,ppid` instead of `sysinfo` for accurate parent-child relationships
- `sysinfo` caches stale/dead processes on macOS, inflating CPU/memory counts by 10-50x
- Resources counted only from the Claude pane's process tree (not all session panes)

**TTS integration:**

- Uses HLS streaming via hls.js (12KB CDN) for ~3x faster time-to-audio vs full WAV download
- Flow: POST `/api/tts-hls` → creates HLS session on TTS server → waits for first segment → returns playlist URL → hls.js handles segment fetching/playback
- HLS segments proxied through hive at `/hls/*` (same-origin avoids iOS Safari CORS issues)
- fMP4 segments with AAC-LC audio at 44100Hz stereo
- Cancel endpoint (`POST /api/tts-cancel`) stops TTS generation on navigation/stop
- Default config: Michael Caine voice (`voice: "michael_caine"`), English, 1.0x speed, `summarize: true`
- iOS audio unlock: plays silent WAV synchronously in tap handler before async HLS fetch
- Logs TTS session creation time and first-segment latency to stderr

**Dev mode (`--dev`):**

- Reads `src/serve/web.html` from disk on every `GET /` request
- Edit HTML/CSS/JS → refresh phone browser → see changes (no recompile needed)
- Falls back to embedded HTML if file not found
- For web development without affecting installed binary: `cargo run -- web --dev`

## Board — project management over conversations (`/board`)

A Jira/Trello-style board at `http://localhost:8375/board`: one card per **conversation**
(live, skipped and frozen, plus closed ones marked Done), in four columns: Now · Waiting ·
Later · Done. Swimlanes toggle between none, **project** and **env** (= auth profile);
`?lanes=project` bookmarks one.

**A drop acts on the window** (`moveCard`). The stage is set first, so the overlay, keyed by
conversation id, keeps the card in its column when it comes back frozen or closed:

| Column | Asks | Window |
|---|---|---|
| Now | — | a frozen card is thawed, a closed one resumed; a live one is left as it is |
| Waiting | what it's waiting on | frozen, note `Waiting: <reason>` |
| Later | nothing | frozen, no note |
| Done | nothing | closed; a frozen card's entry is discarded |

**Thawing moves the card back to Now**, from any surface (`frozen::thaw_window` →
`ConversationOverlay::return_to_now`), and drops the Waiting reason: those columns describe
parked work, and a thawed conversation is running again.

A running turn gets one confirmation on Later and Done, which otherwise have no dialog to
stop a stray drag. A closed card only moves to Now, which resumes it: off Done it would
leave the board. The card hides a note
that only restates its reason. Project chips filter the board (click adds, ⌘-click
shows just one, `?projects=a,b` bookmarks); they scroll away while the column names
stay pinned. **Right-click a card** for its menu: Open / Resume (thaw), Move to any
stage, Freeze… (asks a note), Skip/Unskip session, and Close window… (live) or
Discard… (frozen), both confirmed in-page. Click switches the tmux client to it; a
frozen card has a Thaw button instead, a closed one Resume.

**The stage is set by hand, never inferred.** It lives in the conversation's overlay
(`stage` / `stage_at` / `stage_note` in `conversations.json`, `registry::Stage`); unset
reads as **Now** (`Stage::default`), so a new conversation lands there with no write and
`/api/board` never sends an unset stage. (An Unsorted column for unset was tried and
removed — every new conversation needed filing before the board said anything.) Serde aliases read the older column names (`todo`/`in_progress` → Now, `blocked` → Waiting, `planning` → Later). It is deliberately separate from the runtime status: each card also shows what
Claude is doing *now* (needs you · review · idle · working · flow · frozen), because a card
in Now whose Claude is waiting on a permission is exactly what the board must not
hide. Within a column cards keep the attention order — `build_board` emits them in
`Ctrl+g`'s order, frozen last. (A highlighted "next" card was tried and removed: it
read as a stage of its own.)

- Its own page (`board.html`), not a mode of `web.html`: that one is built mobile-first
  for the phone, a board is wide. `--dev` re-reads it from disk too.
- `/api/board` joins the data thread's two projections (`/api/active` for attention,
  skipped and pings; `/api/conversations` for title/project/profile/frozen) with the
  overlay **loaded per request**, so a moved card is in its new column on the next poll
  rather than after the next gather.
- `/api/stage` only accepts an id that is on the board — a LAN-reachable endpoint must
  not mint overlay records (same rule as `/api/conv-notes`). Any move other than to
  Waiting clears the note, so a stale reason never follows a card.

## Sidebar — `hive sidebar`, a terminal UI in a Ghostty split

The always-visible counterpart to the TUI, which is a popup and so is gone the
moment you pick something. A narrow column of live conversations, what each is
doing, and which one you're on.

> **History.** It began as an iTerm2 Toolbelt panel: `web.html` in a `body.sidebar` mode
> (`/?sidebar=1`), registered by an AutoLaunch script. Ghostty has no Toolbelt, so the
> terminal form below was built to match it feature for feature; once it did, the web mode,
> the script and the iTerm-only focus handoff (`focus_current_session`, the `refocus` flag on
> `/api/switch`) were deleted. `hive setup` and `hive uninstall` still sweep a leftover
> `hive_sidebar.py`. The old design is in `git log -- assets/iterm-sidebar.py`.

tmux can't host a pane outside its windows (every pane belongs to one window; the status line
is the only per-client chrome). So the sidebar lives in a **Ghostty split** beside the one
running `tmux attach`: outside tmux, it never moves when the client switches sessions, with no
extra layer. `hive start --sidebar` opens it before attaching; `hive sidebar --split` adds it to
the current tab. It has Live / Attention / Projects views, folded Skipped and Frozen sections
(click thaws), global and per-project mute, the archived filter, Details (spend + git chips),
Notes, Todos with the start-todo dialog, and resizable panes.

**It decides nothing.** Every row, tier, rank, age, ping, figure and dispatch rule comes
from the dashboard's JSON API (`cli/sidebar/api.rs`), computed by the web data thread's one
gather — so its attention order is `Ctrl+g`'s, and one sidebar per tab costs one HTTP poll
each. Focus is pushed over the `/api/ambient-wait` long-poll (see **Focus is pushed**). It
needs `__hive_web`, and calls `ensure_web_autostart` on launch.

**Three views:**

- **Attention** — the same live conversations, ordered by how much they want a
  human instead of by which tmux session hosts them. Four tiers: **blocked**
  (a decision is pending) → **ready for review** (idle, with work in its tree
  nobody has looked at) → **idle** → **working**. Tier 2 is the only new
  information; the rest hive already knew and never ranked.

  **Working sorts LAST, below idle**, and every tier renders open. The order is by
  what you could *do* about a row, not by how busy the machine is: an agent
  mid-turn keeps going whether or not you look at it, while an idle conversation
  is a window you can pick up right now. Idle folded at first, on the theory that
  it's the tail you never act on — but it is exactly the list of free windows,
  which is half of what this view is for, and a fold is one click between you and
  it every time the panel rebuilds.

- **Live** — conversations grouped by project, then folded `Skipped` / `Frozen`
  sections. One row per CONVERSATION, not per session: a session hosting three of
  them must not collapse to one line. Rows are single-line — the title elides while
  the age and the state dot hold fixed right-aligned columns. A worktree session with
  several conversations keeps a group of its own (`[HIVE] REMOTE-BOXES`).
- **Projects** — every registered project, layered project → worktree →
  conversation, collapsible one project at a time (the other sections fold as a
  unit; this one can't, since 54 projects would dump at once). It merges live,
  skipped *and* frozen, so a project shows everything hive knows about it.
  Projects with conversations sort first with a count, the rest alphabetically.

**A worktree holding ONE conversation has no heading of its own** (`model::push_body`,
and the `coupled` closure in the Live arm). Its row sits directly under the project,
after the checkout's own rows, as ONE line named by its branch alone — `⎇ branch` in place
of the title, since it is that worktree's only conversation (`Item::Conv { branch }`). A
frozen one keeps its note after the branch (`Item::Frozen { branch }`, `render::branch_tag`,
which leaves the note at least half the room): the note is why it was parked. A second line
for the branch, and branch + title on one line, were both tried and dropped; a worktree with several keeps today's layout — a `⎇` heading
in Projects and the folds, its own session group in Live. Measured on a real Live list:
10 groups for 10 conversations, 5 of them one-conversation worktrees at three lines each
(header, row, blank).

- **"One" is counted per list, by what that list draws.** A worktree with one live and
  one frozen conversation is coupled in Live and in the Frozen fold, and a two-row `⎇`
  worktree in Projects, which merges both. Counting everything everywhere would leave a
  heading over a single visible row.
- **Coupled rows come before the `⎇` headings.** After a heading, a row reads as that
  worktree's.
- A second conversation gives the worktree its heading (or group) back, and closing it
  folds the row under the project again. Item keys don't include the branch, so the
  cursor follows the conversation through the move.
- Live's project header comes from the project (`Place`), not the session name, since a
  project whose only live conversations are in worktrees has no session row to name it.

**The header's first line carries no 🐝**: it read as the icon of the first project whenever
that project was hive. (Dropping the blank line between Live groups was also tried, and put
back: the list read as cramped.)

**One mark per fact on a row.** The state is the coloured dot at the right edge — there
is no state word beside it (it repeated the dot's colour) and no dot on the left. A ping
is the blue left edge alone, not an edge plus a dot. The cost is deliberate: the four
blocked kinds (`perm` / `plan` / `ask` / `edit`) are one yellow dot in the list, and which
one it is shows in Details.

**The age number is yellow when the prompt cache is about to expire, red once it has**
(`Theme::age`; last 10 min of a 1h cache, last minute of a 5m one): the next message there
rewrites the whole context. Frozen rows too: a row frozen here shows
time since it was frozen, and the colour still follows the cache. A working or blocked row is
never coloured (`Conv.busy`, from the status: a skipped session's tier stays idle). Details says
it in words (`Cache  cold · 190k tokens to rewrite`). The phone page and the board colour
the same way (`cacheState`, the JS twin of `CacheInfo::warmth`, in both files, held to it by a test; a 5s tick
recolours between renders). The board card's last-used age beside the state was added for
this: the age in its foot is time in the column. Not in the TUI. How it is computed: see
**Performance**.

**Archived projects** are hidden behind a header toggle (33 of 54 here, so it's the
difference between a 21- and a 54-row list). `/api/projects` reports `archived` and
does **not** filter on it — archived is a display preference and each surface
decides, the same rule the registry follows for conversations. A project with
conversations is never hidden even when archived: you can't hide what's running.

**Mute is surfaced here** because it is invisible and sticky — the flag had been on
for nine days unnoticed when this was built. The header carries global mute and
every project header its own, writing the same `muted-global` / `muted-projects.txt`
the TUI's `G` and project `m` write.

### The attention view — ranking, and what keeps it usable

**The tier AND the order are computed in Rust** (`serve/server.rs::tier_for` and
`attention_key`, shipped as `WindowView.attention` / `attention_rank`), never in a
client — the sidebar just sorts by the rank it is handed.

> **The order has two consumers and they must agree.** `Ctrl+g` (`cycle-free`)
> walks the same ranked list the panel draws; a keybinding that visits
> conversations in a different order than the panel in front of you is worse than
> either order alone. That is why the rank is assigned once, globally, in
> `rank_attention` — `SessionView` only ever sees one session's windows, and a
> per-session rank would be useless to an ungrouped view.
>
> `cycle-free` must call `annotate_attention` **itself**: `gather_active_views`
> leaves the rank unset (the pass does I/O and needs a clock), and only the web
> data thread was calling it. Miss that and every rank is `None` and the sort
> degrades silently to session-name order. A one-shot has no `StateAges`, so
> `state_secs` is `None` there and the longest-held tie-break within the blocked
> and working tiers falls back to session/window; the tiers themselves — the part
> that decides where you land — match exactly.
>
> The old behaviour, where a forward scan exhausted the current session before
> leaving it, is gone. That was a consequence of tmux ordering, never the goal:
> priority doesn't stop at a session boundary.

A client that defined "blocked" itself would drift from `SessionStatus::blocks_human` —
itself now the single canonical predicate, after being written out independently in
`common/conversations.rs`, `serve/server.rs` and `serve/metrics.rs`.

**The git probe runs only for idle windows** (`annotate_attention`). It costs
~0.045s per working tree and there are 13 live trees here, so probing busy and
blocked windows too would spend 0.59s of the 1s gather on answers that cannot
change a tier. There is a unit test asserting the call count, because this is a
performance contract rather than a preference. Skipped sessions are never probed
or ranked — the same rule `cycle-free` follows.

> **Gotcha — nothing in hive records a status transition.** `last_activity` is
> when the conversation was last USED — the transcript's last real entry, with the
> hook's stamp and the file's mtime as fallbacks (see **Performance**) — and a
> blocked conversation's last entry is the tool call it is asking about, not the
> moment it started waiting. So it cannot answer "how long has this been blocked". `StateAges` therefore watches for changes
> in the data thread, keyed on a **payload-free** discriminant — a
> `NeedsPermission` whose tool name changes is one unbroken wait, and resetting
> its timer would keep it looking perpetually fresh. First sighting yields
> `None`, never zero, so a conversation blocked before the server started cannot
> claim to be new — unless Claude's own `statusUpdatedAt` says how long it has held
> it, which seeds the first sighting. It is the **age shown on working and blocked
> rows**: their `last_activity` is stamped by every tool call and so always read "now".

> **Gotcha — unpushed commits on the mainline are not unreviewed work.** This
> repo's own `main` sits 14 ahead and always will. Counting that as
> ready-for-review pins the project in a tier that never empties, and a tier that
> never empties stops being read. `has_unreviewed_work` only counts `ahead` on a
> branch that is *not* the base branch; on a feature branch it is exactly the
> finished work that wants merging.

**Rows don't move under the pointer.** The data is regathered every second, and in
Attention a row can change tier and jump the height of the panel between deciding to
click and clicking — so a refresh that lands while the pointer was over the list in the
last 2s is held (`pending`) until it leaves. `attention_key` is also a **total** order
(tier, then age, then session and window index): a merely "mostly sorted" comparator
reshuffles ties on every poll. Measured 20 samples over 20s with zero reorders.

Within a tier, **oldest first, in every tier**: blocked and working by how long
they've held that state (a two-hour wait outranks a ten-second one, a long job is
likelier wedged), ready and idle by last activity (the one that finished an hour ago
has waited on you longest). Last activity is the transcript's last real entry, not its
mtime, which Claude re-stamps hourly on every running session (see **Performance**).

**Pings stay visible until looked at** (`server::mark_pings`). A turn ending
(busy → idle) or a conversation starting to wait on a decision marks the row with a
blue left edge, sticky until a tmux client *lands* on that window — clicking the row,
`Ctrl+g`, or getting there any other way. Going back to busy clears it (answered
from the phone). A transition in the window you're already on never marks, and a
first sighting never does either. In memory in the data thread, like `StateAges`.

**An ungrouped row is TWO lines**, and the second one is the project and worktree
(`Item::Conv { flat }`, `model::place_of`). Once the ordering stops being by project,
"where is this" is the first thing you need, and at 40 columns it cannot share a line
with a title without one of them being cut to nothing. The grouped views keep their
single-line rows — there the session header above already answers it, and density is
the point. Swapping the status dot for the project emoji was tried and rejected: an
emoji doesn't tell the four `avateen` worktrees apart, which is exactly the
distinction an unsorted list needs.

### The stats pane — spend for the conversation you're on

A pane under the list (`GET /api/conv-stats`) showing token usage and cost for
whichever conversation the tmux client is currently on. It never squeezes the list below
its minimum: `render::layout` shrinks the tallest pane first. Collapsible.

**Four token classes, never one number.** Measured on a live conversation here,
cache reads outran output tokens by ~340x (160M vs 464k). A summed "tokens" figure
is therefore dominated by the cheapest class and says nothing about spend, so
input / output / cache-write / cache-read stay apart all the way to the display.
`thinking` is reported too but is **a subset of output**, never added to a total.

**Main and subagent spend are priced separately** and the subagent rows render
with a `↳`. That split is the point: it's the only number that answers whether
fanning out to subagents paid for itself.

**Pricing is config-only** (`[pricing.<model>]` in `~/.hive/config.toml`, keyed by
exact model id else longest substring, so `[pricing.opus]` covers every opus).
Transcripts carry no cost field, and a built-in rate table would be wrong the
moment a model ships while still looking authoritative — so an unpriced model
shows its tokens, omits cost, and is **named** in a footnote. A cost that quietly
treats half the spend as free is worse than no cost at all.

> **Why this is not in the gather.** Usage needs *every* assistant line of a
> transcript; the corpus here is 446MB across 185 files (largest 67MB), and the
> conversation you're using is exactly the one whose file would be re-read every
> 1s tick. So it is computed **on demand, for one conversation**, and accumulated
> **incrementally** — `common/usage.rs` records how many bytes it has folded in
> (`conversation-usage.json`) and parses only what was appended since. Cold on the
> 67MB worst case: 0.54s; warm: ~0. The byte offset always lands on a newline, so
> a transcript caught mid-write re-reads that line whole next time instead of
> losing it, and a shrunk file or a changed head fingerprint forces a full re-read.

> **Gotcha — `<synthetic>` is a real model id** in transcripts, used for injected
> placeholder messages, and its usage is all zeros. Zero-usage entries are dropped
> at parse time; otherwise it appears in the breakdown as a model that cost nothing
> *and* gets listed as unpriced, implying a missing rate where there is no spend.

**Under the spend, what the work produced** (`common/worktree_health.rs`): the
branch actually checked out, then chips for dirty / untracked / ahead / behind,
then the base and last-commit age. Only non-zero counts render, so a clean landed
tree collapses to a branch and a `merged` chip rather than a row of zeros — the
same suppress-the-boring-state rule the rest of the panel follows.

The cwd is resolved **server-side** from the transcript's first cwd (the LAUNCH
dir, per `registry::home_cwd`), never taken from the client: it becomes the
directory `git` runs in, which is not a value a query parameter should choose.

> **Gotcha — the base branch is not `main`.** It comes from
> `git symbolic-ref refs/remotes/origin/HEAD`, falling back through
> `origin/main` → `origin/master` → `main` → `master`. avateen's default is
> **`origin/production`**, so a hardcoded `origin/main` reports every worktree
> there as zero-ahead, zero-behind and unmerged — wrong in the direction that
> looks like "nothing to do here".

> **Gotcha — a worktree's registered branch is not its checked-out branch.**
> `avateen/test-harness` is registered under that key while `test/integration` is
> what is actually checked out. The health probe reports what git says.

The probe is ~0.05–0.10s per tree, cached in memory (process lifetime) on the git
dir's `index` + `HEAD` mtimes with a 60s ceiling — the mtimes catch local edits and
commits, but ahead/behind also moves when a *fetch* rewrites remote refs, which
touches neither. Same shape as `machine.rs`'s `pmset` memoization. The cache holds
the resolved git dir so the hit path costs two stats and no subprocess; a linked
worktree's `.git` is a file, and `--absolute-git-dir` is what points at the real
per-worktree `index`. That cache is what would make a fleet-wide consumer — an
attention-ordered cycle key over every live conversation — affordable.

### Where the conversation sits on the board

Details carries a `Column` line (the board stage, how long it has been there, the Waiting
reason). Under it, the **Project** pane lists every board card in the focused conversation's
project, worktrees included, grouped by column in board order, each with its live state
(`frozen` / `closed` for a card with no process). Both read one `/api/board` poll (3s, skipped
while both panes are folded), so the sidebar never derives a column itself, and a closed
conversation appears only when it was marked Done, as on the board.

### The notes pane — a scratchpad per conversation

A pane under the stats: a textarea holding free-form notes for whichever
conversation the client is on (`GET`/`POST /api/conv-notes`). Stored as `notes` in that
conversation's overlay in `conversations.json` — **not** the existing `note`, which
is a one-line label rendered inline on TUI rows, frozen cards and search, where a
newline would break the row. Writes go through `ConversationSidecar::edit`
(load-modify-save, the same helper the TUI's `edit_overlay` now uses), so they merge
with a pin or cached parent written in between.

The editor (`sidebar/editor.rs`) keeps its buffer across refreshes — a redraw on every
poll would drop the caret mid-sentence. Saves debounce at 700ms while typing and flush
(`flush_notes`) when the focused conversation changes, when the pane loses the keyboard,
and on exit.

### The todos pane

The **session's** todos — the same `todos.txt` / `todos-done.txt` as `hive todo`, the TUI
project detail and the phone dashboard, so there is one list, not a sidebar-private one.
It follows the client's *session* (todos are session-level everywhere in hive), not its
conversation, and re-reads periodically so a `hive todo add` from a terminal shows up.
Finished items sit in a `Done (n)` tail, newest first.

**Starting a todo** (the ▶ on each row) opens a dialog with three ways to turn it
into work (`serve/dispatch.rs`):

- **Send to this conversation** — typed + submitted into the focused conversation.
  Refused *server-side* while that conversation `blocks_human()`: the Enter would
  answer the open permission / plan / question prompt with its default.
- **New conversation here** — `common::conversations::start_task_in_session` (the
  TUI's todo → task, moved to `common` minus its switch), then the picked client is
  switched to the new window.
- **New worktree** — a branch name is *suggested*, never imposed: a ticket key in the
  text wins; else Haiku names it after the project's 8 newest worktree branches; else
  a slug. The field stays editable. Creation runs `run_wt_new` in a background job
  (hooks can take minutes) that the dialog polls. The prompt rides on the project's
  startup command only when that command runs `claude`; otherwise the session starts
  as usual and the conversation gets its own window.

**Starting a todo never completes it** — starting the work isn't finishing it, so
the todo stays active until it's ticked off by hand.

> **Gotcha — the naming call must not look like a conversation.** It runs
> `claude -p --model haiku --setting-sources project --no-session-persistence --tools ''`
> from the empty `~/.hive/cache/branch-namer/`. `--setting-sources project` in an
> empty dir loads **no user settings**, so none of the user's hooks fire — hive's own
> included, which would otherwise record it and ping when it stops. `--bare` would be
> the obvious flag but requires an API key (it skips keychain/OAuth). The prompt goes
> on **stdin**: `--tools` is variadic and swallows a trailing positional prompt.
> ~6–8s; it answers from a spawned thread because the request loop is serial.

> **Gotcha — `{:?}` is not shell quoting.** `run_wt_new` used to append the prompt as
> `format!("{} {:?}", cmd, prompt)`: Rust debug quoting is *double* quotes, inside
> which the shell still expands `$(…)` and backticks. Everything interpolated into a
> command now goes through `tmux::sh_quote` (single quotes), whose test runs the
> output through a real `sh`.

### Switching the tmux client

The sidebar switches the client itself (`App::switch_to`: `tmux::list_clients` →
`pick_client` → `switch_client_to`, i.e. `switch-client -c <tty> -t =session:window`);
`POST /api/switch` takes the same path for the board's cards. Neither can use a bare
`switch-client`: that acts on "the current client" as derived from the caller's `$TMUX`,
and the sidebar runs outside tmux while the web server runs inside the detached
`__hive_web` session — in both, that is nobody. Focus is logged by the
`after-select-window` hook, so there is deliberately no `log_focus` call — it would
double-count.

> **Gotcha — `display-message -c <tty>` does NOT report that client's position.**
> `-c` only chooses which client the message is shown to; the format is still
> evaluated against the CALLER's context, so from a pane in another session it
> confidently returns the wrong window. Measured: it claimed `🐝 hive:1` while the
> client was on `📁 00-main:2`. `tmux::list_clients` evaluates each format in its
> own client's context and is the only honest source for "where is this client" —
> which is also why its fields are tab-separated, since session names carry spaces,
> emoji and `[project]` tags.

`tmux::pick_client` is the whole multi-client rule: skip control-mode clients (a
`tmux -C` connection is a tool, not a person — switching it moves nobody's screen),
then take the most recently active, which is also right after `hive spread`.

### Focus is pushed, not polled

The "you are here" marker used to move on the next 1.5s poll — 0.75s behind a
keyboard switch on average, 1.5s at worst — while a redraw takes ~3ms. All
of that lag was waiting. tmux already reports every switch (`after-select-window`,
`client-session-changed`, `client-focus-in` → `hive event focus`), so the hook now
also POSTs `/api/focus-nudge`, which bumps a generation counter (`FocusSignal`, a
`Mutex<u64>` + `Condvar`). The sidebar keeps one `GET /api/ambient-wait?gen=N` open;
it answers the moment the counter passes N. Measured: 5ms nudge → answer, 20ms
nudge → marker moved.

- **Generation, not a flag**: a waiter names what it has seen, so a nudge landing
  between two waits is never lost.
- **Each wait runs on its own thread** — the request loop is serial, and a held
  request on it would stall every other endpoint.
- **The poll still runs** and still carries focus, so a missed nudge (server down,
  `hive web --port` differing from `[web].port`, which is where the hook sends)
  degrades to the old 1.5s behaviour, never to a stuck marker. Its answer is
  dropped when its `gen` is older than the pushed one, or a slow poll would put
  the marker back.
- The nudge is bounded (100ms connect, `ECONNREFUSED` when nothing listens) and
  runs under `run-shell -b`, so it can never delay tmux.

### The Ghostty split

Things that shaped it:

- **The split is found by its terminal title** (`terminal::SIDEBAR_TITLE`): Ghostty's
  AppleScript has no other handle on "which split is the sidebar". The title is how a tab is
  checked for an existing one, how the sidebar resizes itself, and how it hands focus back.
- **It sizes itself** (`fit_width`) to 40 columns. Ghostty's `resize_split` takes screen
  POINTS while the pty reports PIXELS — the ratio is the display's scale factor, so it
  resizes once on a retina guess, measures, and corrects. The naive pixel count overshot a
  49-column split to 31.
- **One click, not two.** Ghostty never forwards the click that focuses an unfocused split
  (ghostty#6998, modelled on iTerm2). It *does* report motion there, so the sidebar tracks
  the pointer and treats focus arriving within 1.5s of it being over something as a click on
  that spot (`on_focus_gained`). Confirmed in the debug log.
- **Clicks in the header and list hand the keyboard back** to the work split
  (`focus_work_split`) — they are navigation, and otherwise the next thing typed (a `q`)
  lands in the sidebar. Clicks in Notes and Todos keep it: you clicked there to type. `Esc`
  in the list goes back to the terminal; `Tab` cycles list → notes → todos.
- **Every draw records a click map** (`App::hits`: spans per screen row), so mouse handling
  never re-derives layout. The dialog clears the rows it covers first, so nothing behind it
  is clickable.
- **Colours come from the terminal's theme** (`sidebar/theme.rs`), like Claude Code's: text and
  accents are the default foreground + ANSI palette (`Reset`, `Red`, `Blue`…), so they keep their
  place relative to everything else when the theme changes. Only the surfaces the palette can't
  express are RGB, mixed from what the terminal reports (OSC 10/11 fg/bg, OSC 4 blue/yellow): a
  card is the background 6% toward the foreground, the current row the background tinted blue. Ghostty's `theme = light:…,dark:…` follows macOS appearance; the sidebar polls
  `AppleInterfaceStyle` every 3s and re-asks when it flips (a query mid-loop is safe only
  between crossterm reads — the main thread is the only stdin reader).
- **Prefs persist** in `~/.hive/cache/sidebar.json` (view, folds, pane heights). Pane headers
  are the resize grips: drag to resize, click to fold.
- **Detection** (`terminal::detect`): `$HIVE_TERMINAL` → `$TERM_PROGRAM` → the most recent
  tmux client's `#{client_termtype}`. Inside tmux `$TERM_PROGRAM` is `tmux`, so the XTVERSION
  reply (or Ghostty's own `xterm-ghostty` `$TERM`) is the reliable signal — and the only one
  available to the detached `__hive_web` server. Ghostty is the only backend, but `Terminal`
  is still an enum so the next one is compile-guided (see `CONTRIBUTING.md`).
- **Launch**: Ghostty's `initial-command = …/hive start --sidebar` gives the first window
  tmux + sidebar; later windows, tabs and splits stay plain shells (`command` would apply to
  every split too). `open_split_on_start` retries briefly, since the first window isn't yet
  AppleScript's "front window" when the command starts.
- **`hive setup` reads the Ghostty config and never writes it** (`common/ghostty.rs`). That file is
  the user's, hand-curated and outside the repo, but two lines in it are hive's: `initial-command`
  (the launch above) and `unfocused-split-opacity = 1` (the sidebar is usually the unfocused
  split, which Ghostty dims to 0.7). Each shows as `[ok]` or `[hint]` — a hint, because the sidebar
  workflow is optional, so it never keeps setup from finishing — and what is missing is printed as
  a paste-ready snippet *before* the "already set up" early return, or that path would hide it.
  Ghostty applies settings in order and the last wins, so the check does too (`initial-command`
  may carry a path, a `direct:`/`shell:` prefix or an `env … hive start --sidebar` wrapper).
  - **The ⌘⇧ chords are optional, and derived.** `Ctrl+n/p/g/\` reach tmux as typed, so a
    `keybind = cmd+shift+…=text:\x0e` is a convenience (the author's iTerm2 map carried them over),
    never a requirement: they appear only inside the snippet, and only when an essential line is
    missing. The control byte comes from the keys tmux *actually has* in its root table
    (`tmux list-keys -T root`, `C-n` → 0x0e, `C-\` → 0x1c), not from a second list, so it cannot
    drift; a chord is skipped when some `keybind` already sends that byte. Only the suggested
    trigger names (`chord_for`) are a fixed table — a new root key with no entry just gets none.
  - Not Ghostty-config-aware elsewhere: `terminal::detect` still finds the emulator through
    `$TERM_PROGRAM` / the tmux client, never by reading this file.

> **Gotcha — a terminal-launched hive gets a bare environment.** Ghostty runs commands with
> launchd's PATH (no Homebrew) and possibly no locale. Most tmux call sites spawn a bare
> `tmux`, and without a UTF-8 locale tmux prints every emoji as `_` (`⛅ AWS Hub` →
> `__ AWS Hub`), so no session name matches. Measured: `hive start` saw 0 live sessions and
> fell to the picker. `tmux::ensure_tmux_env()`, first thing in `main`, puts tmux's dir on
> PATH and sets `LC_CTYPE=UTF-8` when no locale names UTF-8 — inherited by every child.

> **Known gap**: a split closed via AppleScript `close` sometimes left its process running
> (pty kept open by Ghostty); not yet seen when closing by hand.

## Metrics (`GET /metrics`)

`serve/metrics.rs` renders hive's state as **Prometheus text exposition**, so an OTel collector
can scrape it into the same Grafana as Claude Code's native `claude_code.*` cost/token
telemetry. The point is one pane of glass: *what the agents cost* next to *how many were
running, on what, for how long*.

A scrape endpoint rather than an OTLP push, deliberately: `opentelemetry-otlp`'s gRPC transport
pulls in tonic + tokio, and hive is synchronous by design (see **Conventions**). The web server
already runs and autostarts (`__hive_web`), so exposing text costs zero new dependencies.

**Cheap series** — computed per scrape from files + tmux:

| Series | Type | Notes |
|---|---|---|
| `hive_windows_open` | gauge | **the concurrency signal** — agents running side by side |
| `hive_frozen_windows` | gauge | frozen, awaiting resume |
| `hive_worktrees{project,state}` | gauge | `state="dead"` is the **worktree-debt backlog** |
| `hive_projects{state}` | gauge | active vs archived |
| `hive_todos{state}` | gauge | active / done, summed across sessions |
| `hive_tmux_sessions` | gauge | live sessions (`__hive_web` excluded) |
| `hive_active_seconds_total{session}` | counter | focused time, machine-sleep subtracted |
| `hive_web_seconds_total{session}` | counter | dashboard viewing time |
| `hive_windows_{opened,closed,frozen,thawed}_total` | counter | lifecycle |
| `hive_sessions_killed_total`, `hive_focus_switches_total`, `hive_web_views_total` | counter | |

**Registry series** — from `RegistrySnapshot`, the conversation model. These are what Claude
Code's own telemetry structurally *cannot* report: it knows what a session spent, not how many
sessions exist, where they live, or whether they're stuck waiting on a human.

| Series | Type | Notes |
|---|---|---|
| `hive_conversations{lifecycle}` | gauge | live vs closed-but-resumable |
| `hive_conversations_blocked` | gauge | **the attention bottleneck** — live convs awaiting a human decision |
| `hive_conversations_needs_attention` | gauge | registry's own attention flag |
| `hive_conversations_by_status{status}` | gauge | working / waiting / needs_permission / plan_review / question_asked / running_workflow / edit_approval / needs_input / unknown |
| `hive_conversations_by_project{project,lifecycle}` | gauge | grouped by PROJECT (a worktree conv rolls up to its project) |
| `hive_conversations_by_auth_profile{profile}` | gauge | `work` vs `default` — which identity is running |
| `hive_conversations_{archived,pinned}` | gauge | overlay counts |
| `hive_claude_cpu_percent{project}` | gauge | live process trees — the *local* cost of parallelism |
| `hive_claude_memory_bytes{project}` | gauge | ditto; RAM bounds concurrency before spend does |

Counters are computed over **all time** (`ALL_TIME_DAYS`), not a rolling window: the activity
log is append-only, and a rolling window would sawtooth as events age out — Prometheus reads
every decrease as a counter reset.

### Where the registry series come from

`/metrics` must **never** trigger a registry gather — that's a full process/tmux/JSONL sweep.
The web data thread already gathers once per second, so it also builds a
`metrics::RegistrySnapshot` and publishes it through a third `Arc<Mutex<…>>` alongside
`shared_active` / `shared_conversations`. The handler only formats it.

Two correctness constraints, both load-bearing:

- The snapshot is built from the **full registry**, not from `build_conversation_views` — that
  view filters archived conversations out, and a backlog count that silently omits set-aside
  work is wrong.
- `render(None)` **omits** every registry series rather than emitting zeros, so the first
  second of `hive web` (before any gather) can't be misread as "no conversations exist".

Status labels are payload-free (`needs_permission`, not the tool name) — the payload variants
carry unbounded free text and would explode series cardinality.

> **Gotcha**: `compute_stats` calls `machine::sleep_intervals`, which shells out to
> `pmset -g log` — a **~1.8s** call that renders ~45k lines. That is fine for a one-shot
> `hive stats`, but this endpoint is scraped on a timer and `/api/stats` is hit on every
> dashboard load. `machine.rs` therefore memoizes the raw `pmset` output for 5 minutes
> (process-lifetime, success-only). `/metrics` answers in ~25ms as a result. One-shot CLI runs
> see a cold cache and behave exactly as before.

> **Gotcha**: `compute_stats` calls `machine::sleep_intervals`, which shells out to
> `pmset -g log` — a **~1.8s** call that renders ~45k lines. That is fine for a one-shot
> `hive stats`, but this endpoint is scraped on a timer and `/api/stats` is hit on every
> dashboard load. `machine.rs` therefore memoizes the raw `pmset` output for 5 minutes
> (process-lifetime, success-only). `/metrics` answers in ~25ms as a result. One-shot CLI runs
> see a cold cache and behave exactly as before.

The collector stack lives outside this repo, in `claude-logging/otel-stack/`.

## Tmux Integration

- `prefix + s` — conversations popup, list view (`hive`)
- `prefix + d` — conversations popup, detail for the current window (`hive --detail`)
- `prefix + a` — conversations popup, **project** detail for the current window
  (`hive --project-detail`) — see `current_window_project()`
- `Ctrl+n` / `Ctrl+p` — cycle next/prev session
- `Ctrl+g` — jump to the next non-busy Claude window, in the sidebar's attention order
- `Ctrl+\` — cycle to next window in the current session (`window-prev` is CLI-only)
- Configured in `~/.tmux.conf`, also set by `hive setup`

## Testing

819 distinct tests. Run with `cargo test`.

> `cargo test` prints 1337 passing: `common/` + `ipc/` compile into **both** the lib and bin
> targets and run twice. Per target: lib 518 · bin 770 (the superset — adds cli/daemon/serve)
> · smoke 41 · ask 5 · remote-view 3.

**Unit tests (770)** — in-module `#[cfg(test)]` blocks:
- the remote view: `common/federation.rs` (a non-200 or a non-list is an error, a row from the
  earlier build is read, a row with an unknown status keeps its place, an unreachable remote
  fails fast), `common/registry.rs` (`merge_remote`: the row names nothing local; running, frozen
  and recent closed are listed; an unparented closed row is dropped unless pinned or frozen;
  `drop_headless` keeps a headless run only when running, frozen or touched; local live / local frozen win; a third machine's row and a
  non-plain id are dropped; an overlay with the old `location` loads and keeps it),
  `common/config.rs` (a config written by the earlier build loads whole; removing a remote
  leaves every other line), `serve/server.rs` (the export is local rows only and bounded; two
  machines never echo a row; a remote window is never probed, never pings, and a silent
  machine's is unranked), `serve/web.rs` (the gate, whatever field names the target; `--bind`),
  `cli/conversations.rs` (a remote session and a remote project are groups of their own;
  `remote_allows`; the acting functions refuse on their own; the detail reads nothing local)
- `cli/sidebar/`: `model` (attention follows the server rank across sessions, Live groups by
  project and couples a one-conversation worktree under it while a two-conversation one keeps
  its session group, a second conversation gives a worktree its heading back, Skipped/Frozen
  fold and nest project → worktree (one row = coupled, counted per list), Projects view puts
  busy projects first and never hides an archived one with conversations, held-for vs
  last-activity ages, item keys stable across rebuilds), `render` (`layout` shrinks the tallest
  pane first and keeps the list's minimum, never underflows), `editor` (wrap by display width,
  cursor across soft/hard lines, up/down keep the column, paste), `api` (query encoding, the
  conv-stats wire shape), and TestBackend draws of the whole app — panes, the click map
  matching the screen, the dialog owning its clicks, done todos newest-first with the server's
  index, no panic down to 4×3
- `common/ghostty.rs`: the launch command in its usual forms (path, `direct:`/`shell:`, `env` wrapper)
  and what it is not (`hive start` without `--sidebar`, `nothive`, a commented line); the last setting
  wins; opacity < 1 or unset still dims; `C-n` → 0x0e / `C-\` → 0x1c; only root keys bound to hive
  count (not prefix ones); a chord is offered only for a byte nothing sends yet, and never alongside a
  config that already has the essentials; config files read in load order
- `common/chrome.rs` (tab reuse): `artifact_id` from every link form and not from a look-alike
  host; an Artifact matches whatever its query and fragment while other URLs keep their query;
  matching tabs come oldest first; the profile follows the config dir with `CHROME_PROFILE` on
  top; a URL cannot break out of the close script (`js_tab_list`)
- `cli/hook.rs`: `published_artifact_url` — the structured result Claude sends, the text forms,
  and nothing for a read, an asset upload or a refused publish
- `cli/conversations.rs` (pages): `next_page` lets go past either end; `detail_pages` drops a
  link that repeats a listed Artifact, and the row drawn as selected is the page Enter opens
- `common/terminal.rs`: emulator detection — `$TERM_PROGRAM`, a tmux client's
  `client_termtype`/`termname` (Ghostty by either; an unrecognised terminal is `None`, never mistaken
  for Ghostty), and the most recent non-control client wins even over an older attached Ghostty one
- `common/trust.rs`: each launch that was measured (parent, nested repository, worktree, symlink,
  nearer `false`), and an unreadable record is unknown, never untrusted
- `common/prune.rs`: `git worktree list --porcelain` parsing (detached, valued `locked`,
  `prunable`, slashed branches), only `.claude/worktrees/` counts as an agent worktree, and the
  keep rules — dirty, unpushed, locked, recently used or unreadable all keep; a branch goes only
  when nothing has it checked out and every commit is on a remote
- `common/jsonl.rs` (last used): the last real entry's time survives system lines, `isMeta`,
  sidechain, `queue-operation` and untimestamped lines after it; a touch with unchanged
  content re-parses and keeps the age; the mtime is the fallback only when nothing real is
  timestamped; an entry behind 100KB of request blob is still found. `serve/server.rs`: the
  a re-parse with no entry keeps the previous one. `common/conversations.rs`:
  `settle_last_activity` (entry, then hook, then mtime) and `cap_at_idle`
- `common/cache_warmth.rs`: the clock starts at the request and runs for the last reply's class;
  a read-only reply refreshes the class it read; sidechain / synthetic / uncached move nothing;
  unknown before any write and after a compact; the boundaries of both classes. The sidebar's two
  colours (and none on a working row) are a render test in `cli/sidebar/mod.rs`
- `common/usage.rs`: `accumulate_line` (per-model accumulation, sidechain kept apart,
  thinking not double-counted, zero-usage `<synthetic>` entries dropped, unlabelled
  model bucketed as `unknown`) and `scan_from` (stops at the last complete line, so a
  transcript caught mid-write counts that line exactly once on the next pass)
- `serve/server.rs`: `build_board` (live/skipped/frozen only, frozen last, stage + note
  from the overlay, attention order), `tier_for` (blocked outranks a dirty tree; busy is never
  ready; idle splits on unreviewed work), `AttentionTier` ordering (working sorts
  BELOW idle — it is the tier that needs nothing from you), `rank_attention`
  (blocked → ready → idle → working; ranks are global across sessions and dense,
  since the view is ungrouped; a skipped session's windows get no rank and so are
  never a routing target), `StateAges`
  (first sighting is `None` not zero, reset only on a kind change, payload churn
  ignored, gc drops ended conversations), and `annotate_attention` — including
  **the probe-call-count contract** (idle windows only, skipped sessions never,
  no shelling out on an empty cwd)
- `ipc/messages.rs`: `blocks_human` is exactly the five decision states (the four
  prompt kinds plus `NeedsInput`), and `RunningWorkflow` is not one of them
- `common/claude_sessions.rs`: the record parses from a verbatim live
  `sessions/<pid>.json` (unknown keys ignored), every status in Claude's vocabulary
  round-trips, an unrecognised one degrades to `None` rather than failing the record,
  and `index_confirmed` drops a file a dead process left behind, one whose pid was
  recycled, and one whose status we can't read — the three ways a registry with no
  heartbeat lies
- `common/conversations.rs`: `reconcile_with_claude` — `busy`/`idle` override a stale
  hook prompt and an orphaned background launch; `waiting` keeps a specific prompt but
  never reads as idle without one; `shell` falls back to a generic summary; and the
  transcript tail is read for `shell` **only** (a call-count contract, like
  `annotate_attention`'s probe)
- `common/worktree_health.rs`: `ttl_for` (deterministic, bounded, and spread so
  13 trees can't expire on one tick), unpushed-commits-on-the-mainline,
  `parse_status_counts` (tracked vs `??`),
  `parse_ahead_behind` (left is BEHIND — inverting it silently flips the display),
  `base_from_symbolic_ref` (a non-`main` default must not be read as main), and
  `has_unreviewed_work` (dirty/untracked/ahead count; being *behind* is not work
  this conversation produced)
- `common/config.rs`: `[pricing]` parse + empty default, `price_for` (exact then
  longest-substring), `cost_breakdown` (each class at its own rate, subagent spend
  priced on its own row, unpriced models named rather than counted as zero)
- `common/tmux.rs`: `parse_clients`/`pick_client` (tab-separated fields, control clients
  never a switch target, most-recent-activity wins) and
  `exact`/`exact_window`/`exact_pane`/`exact_active_pane` target building —
  the `=` that stops tmux prefix/fnmatch-matching a session name onto a longer one, and the
  trailing `:` that makes a send-keys target a PANE (see **Conventions**)
- `common/`: types, projects, worktree, jsonl, chrome, process (claude detection,
  `parse_resume_id`), projects (incl. `unarchive` — worktree key, no-op when already active),
  persistence (escape/unescape, set/todo file roundtrips), registry
  (from_shadow left-join, `resolve_parent` determinism, bounding, frozen overlay,
  `notify_override` applied from the sidecar + its by-id lookup / serde omission,
  `resolve_parent_session_name` — the worktree's registered name over the project's,
  subdirectories, unclaimed cwd; `settle_parent` — a registered cached parent is kept, it
  refines only into its own worktree, a pruned owner is ignored, only launch-dir resolutions
  persist; `home_cwd` launch-dir-over-hook + the agent-worktree re-homing trap), instances, frozen (incl. `restore_session_name`: the
  cwd's owner beats the recorded session name, agreeing entries unchanged, unclaimed cwd
  falls back), activity (incl. `entry_line` single-line/one-syscall invariant), config
  (`[web]` parse, defaults-off, legacy `[defaults]` ignored)
- `common/reports.rs` (waiting): `standing` (reported or ended settles; frozen and starting are
  still out; no window and nothing said is lost), `should_wake` (`--any` on one new inbox line or
  a lost child; `--all` only when nobody is out, ended-unreported included), `hold_for_unarmed`
  (a pointer waits only for a young, unmet wait whose freeze is still to come), the pointer's
  wording for a child that ended without reporting, and old inbox lines loading without `ended`
- `common/reports.rs` (messages): old report lines load as `kind: report` and new lines use
  `from` / `body`; owed = a question with no reply in the outbox; a message's pointer quotes it
  on one line, mixed batches count what needs a reply; the mark is owed > unread > waiting;
  message ids are minted and validated; a `--reply` wait is never decided by the children
- `cli/spawn.rs` (tiers): `check_tier` — ship needs both, haiku is below the floor (also when the project's startup sets it), empty, option-like or shell-unsafe models refused, Bedrock/Vertex ids accepted; `--model` / `--effort` reach the command unless the project sets them (then named and recorded); `shell_split` follows quotes, so flag text inside a quoted value is not that flag; the rubric matches `orchestrator.md`; `registry::tier_flags` replays the tier on resume
- `common/modes.rs`: a mode is injected whole once, then reminded, whole again after a compact
  or a change (discuss → ship included); turning it off is said once; `task` is a
  choice only where it is on; the pages' `MODES` tables are the Rust list whole; `common/registry.rs`: discuss is written
  as `mode_ext`, read back as `mode`, and an unknown mode costs that value, not the file;
  `cli/spawn.rs`: a discuss child gets auto mode and fable/low unless told otherwise, and the
  ship floor; `common/reports.rs`: its brief sends it to the human and never to a PR unasked
- `cli/mode_picker.rs`: opens on the current mode, one key picks, 40 columns show every option whole,
  a short one scrolls; `cli/sidebar/mod.rs`: a click opens it and a click picks (the request read back
  from a local listener) for the conversation it was opened on, cancelling posts nothing, a double click
  does not choose, a remote row is refused
- `cli/msg.rs`: `depth` counts `reports_to` hops and ends on a loop; `cli/spawn.rs`: a ship
  child runs in auto mode unless the project picks a mode
- `cli/sidebar/model.rs`: a spawned child (live, and frozen out of the fold) sits right under
  its parent and its emptied heading goes; a waiting manager (armed wait) stays in its
  project group with its children under it and out of the Frozen fold and its count, alone it
  still gets its header, a hand-frozen one stays folded; `cli/sidebar/mod.rs`: its row draws `⧗`
  once, no 💤, and what it waits for beneath
- `cli/overview.rs`: projects by last use and rows by how much they want you; closed ones bounded
  by age and count, frozen ones not; `--profile` hides the other profile's conversations, todos
  and board; a project filter takes its worktrees and its remote copies; git said once per tree;
  a board that fails or doesn't answer is a line. `cli/read.rs`: exchanges counted from the end,
  injected text left out, every cut said and lifted by `--full`, no quoted line can pass for
  hive's, a headless run never makes a prefix ambiguous
- `common/fork.rs`: the command resumes the source under the minted id (and `parse_resume_id`
  attributes it to the fork), same-profile forks copy nothing even across directories, a
  cross-profile fork copies under the source's slug, the prompt is one quoted shell word with
  no newline, orientation names a move only when there is one and tells a self-fork its call
  succeeded; `common/process.rs`: a `--fork-session` argv is named by `--session-id`, never
  by its source
- `ipc/messages.rs`: HookState operations, cleanup, serialization roundtrips
- `daemon/hooks.rs`: all HookEvent variants, status transitions, session lifecycle
- `cli/hook.rs`: `should_notify` — each mute level silences, and the per-conversation
  override beats all of them (see **Mute**)
- `cli/conversations.rs`: `build_active` bucketing (normal/other/skipped), bare-session
  surfacing, covered-window exclusion, `build_browse` archived visibility (project hidden on
  the full list, but never while one of its conversations is live) + name-matched
  (conversation-less) projects surfacing first, `projects_matching`, `browse_worktrees`
  (branch/session/path filtering, project-named pass-through, live-conversation counts,
  recency ordering) + `visible_rows` section paging (cap, per-section expand, Active uncapped) +
  project-detail paging + cursor offsets (`visible_convs`/`num_items` under the cap,
  `selected_todo`/`selected_conv`/`selected_worktree` boundaries, `detail_more_line`),
  `project_label`, `fit_cells` (display-width padding/truncation) +
  `build_browse` surfacing a project for its worktrees alone, archived conversations
  (hidden in `build_browse` unless live, `sort_project_convs` tail, `archived_from` /
  resume-last skipping them, `archive_reason_line`), frozen conversations sectioned above
  closed (`sort_project_convs` order, `frozen_from`/`closed_from`/`section_counts`, no header
  on an all-frozen list), the 💤 screen's three-line cards (`frozen_card` line order +
  fixed height, cwd/`(untitled)` fallbacks, right-aligned age surviving a narrow width;
  `card_note` preferring the freeze reason over the overlay note) and its uncapped list
  (`is_freeze_screen` ⇒ `visible_convs`/`num_items` ignore `BROWSE_PAGE`, while a normal
  project detail with the same list still pages), hint labels, `sh_quote`,
  new-project wizard validation
  (`wizard_key_error` empty/duplicate, `wizard_path_error` empty)
- `serve/metrics.rs`: Prometheus label escaping (reserved chars, emoji/space passthrough),
  `scalar` HELP/TYPE/sample shape, `render()` well-formedness (every non-comment line ends in a
  parseable numeric value) + registry series omitted without a snapshot, and `RegistrySnapshot`
  (lifecycle counts, worktree convs rolling up to their project, archived still counted,
  blocked-vs-working split, closed convs contributing no status/resources, auth-profile
  defaulting, payload-free status labels)

**Integration tests (41)** — `tests/cli_smoke.rs`, run the actual binary:
- `--version`, `--help`, all subcommand help pages
- Read-only commands exit 0 (project list, wt list, todo list, conversations)
- Invalid args exit non-zero
- Todo full roundtrip (add → list → next → done → clear)
- Project archive roundtrip (add → archive → list hides → `--all` shows → unarchive), isolated via a temp `$HOME`
- `--auth-profile` persists to `projects.toml`, and is absent from the TOML when the flag is omitted
- `wt new --help` still lists `--no-switch`
- `fork --help` lists `--wt` / `--to` / `--id` / `--switch`; `fork` outside a conversation fails pointing at `--id`
- `wait --help` lists `--all` / `--any` / `--id` / `--now`; `wait` with no mode, or both, fails
- `spawn` / `report` / `inbox` / `children` help lists their flags; outside a conversation they point at `--from` / `--id`; a conversation nobody spawned can't report, and files nothing
- `stage` / `freeze` / `close` help lists their flags; outside a conversation they point at `--id`; `stage` rejects an unknown stage before touching anything
- `task set --help` lists `--append` / `--body`; `task set` with nothing to set fails, and `--body` excludes `--append`
- `overview` (text, `--json`, `--profile`) and `read` over one transcript, todo and board (isolated `$HOME`); every file but the scan cache unchanged
- `wt prune --dry-run` over an empty registry is a no-op (isolated `$HOME`)
- `msg` / `mode` / `close --delete-worktree` / `wait --reply` / `spawn --ship` help; a question is owed until answered and the answer reaches the sender (isolated `$HOME`, the real binary)
- `spawn --ship` without `--model` / `--effort` refuses with the rubric, and `--model haiku` with "floor is sonnet", before anything is looked up
- `spawn --discuss` needs no tier, keeps the floor, and is refused with `--ship`; `mode discuss` lands in `mode_ext` on disk


**The ask test (5)** — `tests/ask.rs`, the real binary against a private `$HOME` and tmux server with a
fake `claude` that logs its argv, cwd and profile: an archived project with no session and its own
startup flags, two asks at once into another profile, freeze → thaw on the same profile and permission
mode, the report without git facts, `--delete-worktree` refused (in a registered worktree and with the mode
changed too), `wt delete` of a main checkout refused, the depth cap; the own project; an untrusted folder
starting nothing; `--plan` frozen while planning and after approval; the same-checkout note. Skipped without tmux, a failure in CI.

**The two-home test (3)** — `tests/remote_view.rs`. Two `$HOME`s stand in for two machines:
each has a private tmux server (`TMUX_TMPDIR`, `$TMUX` removed — hive spawns a bare `tmux`, so
that, not `-L`, is what isolates it), its own `hive web` on a free port, and a `[[remotes]]`
entry for the other. A fake `claude` writes its own `sessions/<pid>.json`. It checks: B's
running, frozen and closed conversations are listed on A (and A's on B); destroying one,
forking it and moving its card are refused from A, over HTTP and from the command line, with
both machines' windows and files unchanged afterwards; two windows of one session open as two
views; text sent from A lands in B's pane; a frozen one is thawed and a closed one resumed ON
B; a running one is frozen ON B and shows in A's set-aside list; B stopped → its rows stay, marked, and survive a restart of A from the
snapshot; B back → the mark goes; `hive remote remove` → rows and snapshot go. Opening goes
through `HIVE_SSH`, a fake that runs the command under B's home: A gets one window named
`"<session> @b:<index>"`, B's tmux gets a client, and a second open finds the same window. Plus the
`remote add/list/remove` roundtrip and `--bind 127.0.0.1` not answering on the LAN address.
**It needs tmux**: skipped with a message where tmux is missing, a failure when `$CI` is set (the
workflow installs it on both runners).

> **Gotcha — the test's temp root must be canonical** (`/private/tmp` on macOS). A pane's cwd
> is the resolved path and a transcript is filed under its launch dir's slug; with `/tmp` the
> fake transcript is never matched and the window reads as not running Claude at all.

No TUI rendering tests (interactive). No other tmux-dependent tests — hence the pure `build_active`/`build_browse` functions take their tmux/flag
inputs as parameters, which is what makes them unit-testable.

## Conventions

- No `tokio` or async — everything is synchronous. Background work (conversation detail) uses
  `std::thread` + `Arc<Mutex<…>>`, not a runtime
- Atomic file writes for state.json (write to .tmp, rename) — same idiom for frozen.json,
  conversations.json, worktrees.json
- `anyhow::Result` for error handling throughout
- `sysinfo::System` is kept alive in `App` / the conversations loop for CPU delta accuracy
  (needs two refresh calls)
- Stale sessions cleaned up after 10 minutes of inactivity (in hook handler) — so **never treat
  `state.json` as a complete list of live Claude windows**
- **Gotcha**: `sysinfo`'s `cmd()` is empty for claude on macOS — use `ps` (`build_cmdline_map`)
  for argv, and note `is_claude_process` therefore keys off the version-string process *name*
- **Gotcha — every tmux session-name target needs `tmux::exact`.** tmux resolves `-t <name>`
  as exact match → fnmatch pattern → **prefix**, so `-t "📊 Avateen"` silently resolves to a
  running `📊 Avateen Hub`. Bare targets meant `has-session` reported the wrong session alive
  (new conversations opened in the *other* project), and `kill-session` / `rename-session`
  acted on it. Wrap session names in `tmux::exact` (`=name`), window/pane targets in
  `exact_window` / `exact_pane` — the `=` also stops the `[project]` in a worktree session
  name being read as an fnmatch character class. Pane (`%12`) and window (`@34`) ids are
  already unambiguous — never wrap those.
- **Gotcha — `send-keys` takes a PANE target, so it needs `tmux::exact_active_pane`.**
  `exact` produces `=name`, which is a *session* target: `send-keys -t "=name"` fails with
  `can't find pane: =name` and the command is never typed. That's how "resume a conversation"
  opened a window sitting at a bare shell — and it silently hit thaw, new-conversation, and
  every session startup command too. `exact_active_pane` (`=name:`) keeps the `=` exactness
  while the trailing `:` resolves to the current window's active pane, which is exactly the
  window `new-window` just created.
- Prefer pure functions taking their environment as parameters (e.g. `build_active(reg, skipped,
  session_windows)`) so tmux-dependent logic stays unit-testable

## Session Naming

- **Projects**: `{emoji} {display_name|key}` — e.g. `🌳 Clear Session`, `🐝 hive`
- **Worktrees (default type)**: `{emoji} [{project_key}] {branch}` — e.g. `🌳 [clear-session] CSD-2527`
- **Worktrees (non-default type)**: `{emoji} [{project_key}] {type}-{branch}` — e.g. `🌳 [clear-session] spike-CSD-2597`

The `[project_key]` tag identifies which project a worktree belongs to. The `worktree` type prefix is omitted since it's the default; other types (spike, feature, etc.) are shown.

On first TUI launch after upgrade, old-format names (`{emoji} {type}-{branch}`) are automatically migrated: worktrees.json entries are updated, live tmux sessions are renamed, and all persistence files (favorites, skipped, auto-approve, restore, todos) are updated.

## Worktree Hooks

Project hooks live in `~/.hive/projects/{project_key}/hooks/` (or custom `hooks_dir`). Shell scripts named `<hook>.sh`:

| Hook | When | Use case |
|------|------|----------|
| pre-create | Before git worktree add | Validation, pre-checks |
| post-worktree | After git worktree add | Port allocation, resource setup |
| post-copy | After file copy/symlink + memory seed | Database setup, env config |
| post-setup | After tmux session + registry | Final setup steps |
| pre-delete | Before cleanup starts | Database teardown, resource cleanup |
| post-delete | After full cleanup | Final teardown steps |

**Hook env vars**: `HIVE_PROJECT_KEY`, `HIVE_BRANCH`, `HIVE_WORKTREE_PATH`, `HIVE_PROJECT_ROOT`, `HIVE_SESSION_NAME`, `HIVE_WORKTREE_TYPE`, `HIVE_METADATA` (JSON), `HIVE_METADATA_FILE` (write path).

**Metadata protocol**: Hooks write JSON to `$HIVE_METADATA_FILE`. If `session_name` key is present, it overrides the default. All keys are stored in `worktrees.json` and passed to future hooks.
