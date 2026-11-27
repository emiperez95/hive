# What a move carries

`hive box push <conversation> <remote>` moves a conversation to another machine;
`hive box pull <conversation>` brings it back. This page lists exactly what travels, what
does not, and what is different on arrival. The mechanics and the reasons are in
[remote-boxes.md](remote-boxes.md); the code is `src/common/boxes.rs`.

**If you are a conversation in a project that is about to be moved:** read the three lists
below against what your project actually depends on, and report anything it needs that is
in "does not move" or in neither list. The questions at the end say what to look for.

## Two kinds of move

| What is pushed | What moves |
|---|---|
| A conversation in a **linked worktree** | That one conversation and its worktree. The project stays where it is. |
| A conversation in a **project's own checkout** | The whole project: the checkout and every conversation that belongs to the project itself. From then on the project lives on the other machine, and this one refuses to start work in it. |

Conversations in the project's linked worktrees are not part of a project move. They stay,
and move one at a time.

The path is the same on both machines. A box is restored onto the absolute path it was
packed from, and refuses anything else: the transcript and everything in it are anchored
to that path.

## What moves

### The working tree

| Item | Detail |
|---|---|
| Every file in the checkout | Copied as it is on disk: tracked, modified, untracked and git-ignored files alike. `--without-ignored` leaves the ignored ones out. |
| The checked-out branch and its commit | The branch name and `HEAD`. |
| Commits that are on no remote | Only those of the checked-out branch, as a git bundle. |
| The index | Staged changes are restored as staged. |
| History that is on the remote | Not in the box. A machine with no checkout fetches it from the project's `origin`. A project with no remote has its whole history in the bundle. |

### Each conversation

For the pushed conversation, and in a project move for every other conversation of the
project:

| Item | Detail |
|---|---|
| The transcript | `<profile>/projects/<slug>/<id>.jsonl` |
| Claude's side folder | `<profile>/projects/<slug>/<id>/`: subagent transcripts, workflow records, saved tool results, a custom title. |
| What hive knows about it | Note, scratchpad notes, pin, archive flag and reason, board column and its reason, notification override, what it was forked from. |
| Its state | A running conversation is stopped and resumed on the other machine. A frozen one arrives frozen with its note. A closed one arrives closed. |

### The project

| Item | Detail |
|---|---|
| Claude's memory folder | `<profile>/projects/<slug>/memory/`, merged into the same place. A file of the same name is replaced by the box's copy; files only on the target are kept. |
| hive's todos | The active and completed todos of the project's session. |
| The project's registration | Emoji, path, startup command, ports and task-board settings, sent over ssh. A project the other machine already has is left as it is there. |

## What does not move

### Git

- **Other local branches.** Only the checked-out branch's unpushed commits are bundled. A
  second local branch with commits on no remote stays behind.
- **Stashes, the reflog, tags that are on no remote.**
- **The repository's local configuration** (`.git/config`): `core.hooksPath`, user name and
  email, extra remotes, aliases. A checkout created by the move has `origin` and the
  branch's upstream, nothing else.
- **`.git/hooks` and `.git/info/exclude`.**
- Not tested: submodules and git-lfs objects.

### Claude, per conversation

- **File checkpoints** (`~/.claude/file-history/<id>`): rewinding edits made before the move
  is not possible afterwards.
- **Claude's own plans, todo lists and task lists** (`~/.claude/plans`, `todos`, `tasks`),
  shell snapshots and session environment files.
- **Anything in flight.** A move only starts when every running conversation is idle with no
  background shell, subagent or workflow running. `--force` overrides that and loses them.
- **Prompt history** (`~/.claude/history.jsonl`) and the paste cache.

### Claude, per project

Stored in `~/.claude.json` under the project's path, and not carried:

- "Always allow" decisions for tools.
- MCP servers added for this project only, and which `.mcp.json` servers are enabled.

The folder is marked as trusted on a machine where the move created the checkout.

### Claude, per user

None of this belongs to a project, so none of it moves: `~/.claude/CLAUDE.md`,
`settings.json` (hooks, permissions, environment, model), skills, agents, commands,
plugins, output styles, user-level MCP servers, key bindings, the status line, and the
login itself. A conversation under an auth profile (`~/.claude-work`) needs that profile to
exist and be logged in on the other machine, or the whole move is refused.

### hive

- **Project hook scripts** (`~/.hive/projects/<key>/hooks` and `lib`).
- **Session flags**: favorite, skipped, muted, auto-approve.
- **The project's linked worktrees** and their conversations.
- The activity log and usage statistics (history stays where it happened), sandbox
  settings, and the other machine's own hive configuration.

### The machine

- **Installed tools and their versions.**
- **Copied build output may not work.** Ignored files travel as bytes: a Python virtual
  environment points at an interpreter path, `node_modules` may hold builds for another
  system.
- **Secrets kept outside the tree**: the keychain, `~/.ssh`, `~/.aws`, `~/.config/gh`,
  `~/.netrc`, variables set in a shell profile. A `.env` file inside the tree does travel.
- **Anything the project installed on the machine**: launch agents, cron jobs, containers
  and their volumes, databases, system configuration.
- **Files the conversation wrote outside the tree**: `/tmp`, `~/Downloads`, other checkouts.
- **macOS permissions** granted to the terminal or to tools on the source machine (Local
  Network, Full Disk Access, Automation, Reminders).
- **The machine's place on the network**: address, interfaces, VPN, what it can reach.
- **The task board's backend.** A project's task board is an Apple Reminders list read
  through a tool installed on the machine; without that tool `hive task` fails there.
- **The browser.** Chrome integration and anything open in it.

## What is different on arrival

- The conversation runs in a tmux session on the other machine, started by that machine's
  hive, with that machine's environment and `PATH`.
- This machine shows it as `<session> @<host>` and opens it over ssh. Text copied there
  reaches this machine's clipboard.
- The checkout left behind is stashed (nothing is discarded) and the project is locked here:
  no new conversation, `connect` or worktree until it is pulled back.
- Pulling any conversation of a moved project brings the whole project back, the same way.
- A refusal is whole. If one conversation cannot be restored (a missing Claude profile, a
  transcript that is longer on the target), nothing is restored and nothing is marked as
  moved; the conversations that were running are left frozen on the source.

## What to report back

1. Does the project read or write anything **outside its checkout**? Credentials, device
   tokens, a config under `~`, files in `/tmp`, another repository.
2. Does it depend on **something installed on this machine**? A launch agent, a scheduled
   job, a container, a tool at a specific version.
3. Does anything it does depend on **where this machine sits**: its address, its interface,
   what it can reach, a permission macOS granted here?
4. Is there a **service already running on the target** that came from this project, and
   would a second checkout there conflict with it or need to become its source?
5. Does it rely on a **user-level Claude setup** (a skill, an agent, a command, a hook, an
   MCP server, global instructions) that the target does not have?
6. Is there git state that matters and is on the "does not move" list: another local branch,
   a stash, a hook path?
7. Anything in the conversations themselves that would be wrong after the move: a path, a
   host name or an assumption about which machine "here" is.
