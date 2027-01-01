# hive

[![CI](https://github.com/emiperez95/hive/actions/workflows/ci.yml/badge.svg)](https://github.com/emiperez95/hive/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
![macOS](https://img.shields.io/badge/platform-macOS-lightgrey)

Interactive [Claude Code](https://docs.claude.com/en/docs/claude-code/overview) session dashboard for tmux.

Monitor and manage multiple parallel Claude Code sessions from a single TUI. See which ones are working, which are blocked waiting on you, and switch between them instantly. hive tracks Claude's status via Claude Code hooks and mirrors it in the dashboard.

The base entity is the **conversation**, not the tmux session — so a conversation you closed is still listed and resumable, and one you deliberately froze stays visible as pending work.

## Features

- **Conversation overview** — every Claude conversation, live or resumable, with CPU/memory and real-time status
- **Sleep / wake** — `hive sleep` ends an idle Claude to free its memory and keeps its window, with a quick view of the conversation; Enter there, or a message, loads Claude again. With `[sleep] auto = "on"` in `~/.hive/config.toml` hive does it by itself once the prompt cache has expired (`"log"` only writes down what it would do, `hive sleep --dry-run` says it now)
- **Daily greeting** — with `[greeting]` in `~/.hive/config.toml`, hive opens one conversation a day in a project, named with the date, on a prompt that is a file of that project ([docs/greeting.md](docs/greeting.md)); `hive greeting` goes to it
- **Freeze / thaw** — park one Claude window (killing its process, freeing the RAM) and resume it later from its transcript
- **Detail views** — per-project todos, worktrees and conversations; per-conversation ports, Chrome tab matching, process tree, transcript tail
- **Search** — search across registered projects, their worktrees, and conversations
- **Project registry** — emoji identifiers, startup commands, per-project auth profiles
- **Worktree management** — create/delete git worktrees with tmux sessions and lifecycle hooks
- **Mobile dashboard** — `hive web` exposes a phone-friendly UI with conversation view, TTS playback, and remote session control
- **Ghostty pane spread** — split into N panes, each auto-attaching to a session
- **Terminal sidebar** — `hive sidebar` keeps the attention list (who needs you, what is idle, what is running) in a split beside tmux; it sits outside tmux, so it stays put as you switch sessions
- **Notifications** — native macOS notifications when sessions need attention
- **Hook-based status** — Claude Code hooks push status into hive in real time
- **Port + Chrome matching** — discovers each session's listening TCP ports and maps them to Chrome tabs

## Prerequisites

- **macOS** — v0.1.0 is macOS-only (Apple Silicon or Intel). Linux is deferred.
- **[tmux](https://github.com/tmux/tmux)** on your `PATH`.
- **[Claude Code](https://docs.claude.com/en/docs/claude-code/overview)** CLI on your `PATH`.
- `curl` and `tar` (installed by default on macOS) for the prebuilt install path.
- Optional: Ghostty for pane spread/collapse and the terminal sidebar; Chrome for tab matching.

## Install

### Prebuilt binary (recommended)

```bash
curl -fsSL https://raw.githubusercontent.com/emiperez95/hive/main/install.sh | bash
```

This downloads the latest mac tarball from [GitHub Releases](https://github.com/emiperez95/hive/releases/latest) and drops `hive` into `~/.local/bin/`. If that's not on your `PATH`, the script tells you what to add to your shell rc.

To pin a version: `./install.sh v0.1.0`.

### Build from source (contributors)

Needs a stable Rust toolchain (`rustup` from [rustup.rs](https://rustup.rs)).

```bash
git clone https://github.com/emiperez95/hive
cd hive
cargo install --path . --root ~/.local
```

### Update

```bash
hive update
```

Downloads the latest release tarball and replaces the running binary in place, then re-runs `hive setup` to keep hook paths current.

## Setup

Register Claude Code hooks and tmux keybindings:

```bash
hive setup
```

This will:
- Add hook entries to `~/.claude/settings.json` (preserves existing hooks)
- Install the `janus-wt-portal` agent to `~/.claude/agents/`
- Install the `hive/create-project` slash command to `~/.claude/commands/`
- Optionally bind `prefix+s` (list view), `prefix+d` (detail view), `prefix+a` (project detail), `Ctrl+n`/`Ctrl+p` (cycle), `prefix+b` and a click on a link to a conversation (`hive link`) in tmux

> Tmux keybindings are applied to the **currently running tmux server only** — they don't persist across reboots. `hive setup` prints the `bind-key …` snippets you should paste into `~/.tmux.conf` for persistence. The keys of links (`prefix+b`, the click) are the exception: setup keeps them in `~/.hive/link-keys.tmux` and adds the line that reads it.

Running `hive setup` again shows what's already installed and only offers to add what's missing. Pass `--yes` (`-y`) to auto-accept every prompt — useful for scripted installs.

To remove everything (hooks, agent, command, tmux bindings):

```bash
hive uninstall            # interactive
hive uninstall --yes      # non-interactive
```

## Quick start

After `hive setup`, register your first project and watch it light up:

```bash
# 1. Register a project — emoji + path
hive project add myproj --emoji 🚀 --path ~/code/myproj

# 2. Create the tmux session and attach
hive connect myproj

# 3. Inside the tmux session, start Claude
claude

# 4. In another pane (or tmux window), open the dashboard
hive
```

As Claude runs tools, its status in the dashboard flips between Working / Waiting / Needs Permission in real time. Press `Enter` on a conversation to switch to it and answer the prompt (permissions can also be approved without switching from the [mobile dashboard](#mobile-dashboard-hive-web)).

## Commands

### Core

```bash
hive                    # open TUI dashboard (default)
hive start              # auto-attach to first available tmux session
hive --detail           # open on the current window's conversation detail
hive --project-detail   # open on the current window's project detail
hive --picker           # open in Browse + search
hive -f pattern         # open in Browse + search pre-filled with <pattern>
hive conversations --list  # static listing, no TUI (also what you get when piped)
```

### Session Navigation

```bash
hive cycle-next         # go to the conversation below the current one, as the sidebar lists them
hive cycle-prev         # go to the one above (never used the sidebar, or no dashboard: next / previous session)
hive connect <key>      # create/attach tmux session for a registered project
hive new <key> [text]   # new conversation there, with text as its first message (also from Alfred: docs/alfred.md)
```

### Ghostty Panes and Sidebar

```bash
hive spread <N>         # split into N vertical Ghostty panes (each runs hive start)
hive collapse           # close all panes except the current one
hive sidebar --split    # open the sidebar in a split on the right of this tab
```

The sidebar workflow needs two lines in your Ghostty config: `initial-command = hive start --sidebar`
(the first window opens tmux with the sidebar beside it) and `unfocused-split-opacity = 1` (Ghostty
dims the split without focus, which is usually the sidebar). `hive setup` checks for them and prints
what is missing; it never edits your terminal config.

### Project Registry

```bash
hive project add <key>  # add a project (supports --emoji, --path, --startup, etc.)
hive project remove <key>
hive project list
```

### Worktrees

```bash
hive wt new <project> <branch>    # create worktree + tmux session (with hooks)
hive wt new <project> <branch> --no-switch  # don't switch into the new session
hive wt delete <project> <branch> # delete worktree + session + branch
hive wt list [project]            # list registered worktrees with status
```

Creating a worktree switches your tmux client into its session once it's ready (only when
you're inside tmux — `--no-switch` opts out).


### Todos

```bash
hive todo list [--session <name>] [--done]
hive todo next [--session <name>]
hive todo add <text> [--session <name>]
hive todo done [index] [--session <name>]
hive todo clear [--session <name>]
```

### System

```bash
hive setup              # register hooks, agent, and tmux keybindings
hive setup --yes        # non-interactive: auto-accept all prompts
hive update             # update to latest prebuilt release + re-run setup
hive uninstall          # remove hooks and keybindings
hive uninstall --yes    # non-interactive uninstall
hive hook <event>       # process hook event from stdin (used by Claude Code hooks)
hive --debug <command>  # enable verbose logging to ~/.cache/hive/debug.log
```

Set `HIVE_NO_NOTIFY=1` to suppress desktop notifications (useful for CI / scripts).

### Tmux Keybindings

| Key | Action |
|---|---|
| `prefix+s` | Open hive popup (list view) |
| `prefix+d` | Open hive popup (conversation detail for the current window) |
| `prefix+a` | Open hive popup (project detail for the current window) |
| `prefix+b` | Back to where you clicked a link to a conversation (`hive link`) |
| `Ctrl+n` | Next conversation, in the order of the sidebar's current view |
| `Ctrl+p` | Previous conversation, in the same order |

### Keyboard Shortcuts

The TUI is **conversation-first**: the thing you select is a Claude conversation, so
closed-but-resumable and frozen ones are listed alongside the live ones. `?` shows this
list in-app.

#### List

Two views: **Active** (live conversations grouped by their tmux session) and **Browse**
(`/` — every project, its worktrees, and its conversations, searchable).

| Key | Action |
|---|---|
| `↑↓` / `j/k` | Move selection |
| `1-9` | Switch to the Nth conversation or window |
| `f` | Hint-jump — type a 2-char label to switch (Vimium-style) |
| `Enter` | Conversation: switch / resume · worktree: open its session · project: detail |
| `→` / `l` | Drill into detail · `←` / `h` back |
| `/` | Browse + search — projects, worktrees, conversations |
| `Tab` | Browse: expand / collapse the project under the cursor |
| `S` | Put a conversation to sleep: Claude ends, its window stays and shows a quick view; or wake it |
| `z` | Freeze a Claude window (prompts for a note) |
| `v` `m` `s` `!` | Favorite · mute · skip from cycling · auto-approve (session-level) |
| `G` | Toggle global mute (silence all notifications) |
| `M` | Mute override 🔔 — this conversation notifies even while muted |
| `P` | Pin / unpin the conversation (sorts to top, survives age-bounding) |
| `F` | Fork the conversation — same history, new window beside it, and land there |
| `t` | Todos of every project in one list |
| `R` | Recovery — reopen the windows that were open when hive last saw the machine |
| `Del` | Close a live conversation (kills its window) · discard a frozen one |
| `L` / `N` | Spread / collapse Ghostty panes · new-project wizard |
| `Ctrl+R` | Browse: reveal / hide archived projects |
| `r` / `?` / `q` | Refresh · help · quit |

#### Project detail

Reached with `→` on a project, or `prefix+a` from any tmux window. Lists the project's
todos, its conversations (frozen ones sectioned near the top so parked work stays
visible), and its worktrees.

| Key | Action |
|---|---|
| `↑↓` / `j/k` | Move through todos → conversations → worktrees |
| `Enter` | Todo: start a conversation for it · conversation: switch / resume · worktree: its own detail |
| `Tab` | Show every conversation and worktree instead of the latest 5 |
| `n` / `r` | New conversation here · resume the most recent one |
| `w` / `x` | Create a worktree · delete the selected one |
| `m` / `a` | Mute the project (remembered) · archive / unarchive it |
| `A` | Archive the selected conversation (asks why) / unarchive it |
| `Esc` | Back one level (worktree → project → list) |

#### Conversation detail

| Key | Action |
|---|---|
| `↑↓` / `j/k` | Scroll |
| `Enter` | Switch to it, or resume it if closed |
| `p` | Jump up to its project detail |
| `e` / `P` | Edit its note · pin it |
| `z` | Freeze its window |
| `v` `m` `s` `!` | Session-level flags, as in the list |
| `Del` | Close it (live) or discard it (frozen) |
| `Esc` / `q` | Back |

## Mobile dashboard (`hive web`)

Start a local HTTP server that exposes hive to your phone over your LAN:

```bash
hive web                            # default port 8375
hive web --port 9000                # custom port
hive web --tts-host <url>           # optional: read messages aloud via TTSQwen
hive web --dev                      # serve web.html from disk for live editing
```

The dashboard is mobile-first: tap to switch sessions, swipe a session row to skip, tap the header to see cwd / ports / flags, send text back to Claude, and approve or reject pending permission prompts from the phone. Conversations render with markdown and tool-use cards (Bash, Write, Edit, Read, Grep, Agent) you can expand.

See [docs/web.md](./docs/web.md) for how it works inside.

## Architecture

```
Claude hook fires
  → hive hook <event>        (reads stdin JSON, updates state.json)

TUI refreshes every 1s
  → reads state.json          (session status from hooks)
  → tmux list-sessions        (discover sessions, windows, panes)
  → sysinfo                   (CPU/mem per process)
  → libproc                   (listening ports, macOS only)
  → Chrome tabs               (AppleScript, macOS only)
```

No background daemon. No async runtime. No Unix sockets. Just a state file.

## Advanced

- **[Auth profiles](./docs/claude-auth-profiles.md)** — assign each project a separate Claude identity via `CLAUDE_CONFIG_DIR`. Useful for keeping work + personal accounts separate.
- **[Worktree lifecycle hooks](./docs/hooks.md)** — project-specific shell scripts (`pre-create`, `post-worktree`, `post-copy`, `post-setup`, `pre-delete`, `post-delete`) run at defined points of `hive wt new` / `hive wt delete`. Contract, env vars, and examples.
- **[Web dashboard internals](./docs/web.md)** — structure, endpoint rules, the board, token usage, metrics, dev mode.

## Platform support

v0.1.0 is **macOS-only** (Apple Silicon and Intel). Linux is deferred — the signature integrations (port detection, Chrome tab matching, Ghostty pane spread) all rely on macOS-specific APIs.

## Troubleshooting + contributing

- Stuck? Check the [troubleshooting guide](./docs/troubleshooting.md).
- See something off or want to hack on it? Start with [CONTRIBUTING.md](./CONTRIBUTING.md).
- Reporting a vulnerability: [SECURITY.md](./SECURITY.md).
- Change history: [CHANGELOG.md](./CHANGELOG.md).

## License

MIT
