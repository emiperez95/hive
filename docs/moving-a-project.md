# Moving a project to another machine: what has to travel

Written 2026-11-28. No mechanism is defined here, on purpose: how a project gets to the other
machine depends on the project (`git clone`, rsync, a fresh start). This page is the list of
what to take, so whichever way is used, nothing that matters is left behind without knowing.

It is the remote view's companion: [remote-view-product.md](remote-view-product.md) covers
seeing and using conversations where they run. The paths below were checked on the laptop on
2026-11-28. The longer list an earlier attempt wrote is on branch `remote-boxes`
(`git show remote-boxes:docs/what-a-move-carries.md`).

## The two facts that shape everything

- **Claude files a project under its absolute path.** `/Users/me/Projects/hive` becomes the
  folder `-Users-me-Projects-hive` ("the slug") inside `<profile>/projects/`. Keep the same
  absolute path on the other machine and every file below lands where Claude looks for it. A
  different path means renaming the slug folder, and old transcripts still name the old path.
- **Everything of Claude's is per profile.** `<profile>` is `~/.claude`, or `~/.claude-work`
  for a project with `auth_profile = "work"`. That profile must exist and be logged in on the
  other machine.

## Must move, or the project loses something

| What | Where | Note |
|---|---|---|
| The checkout | the project's path | Including what git does not hold: untracked and ignored files (`.env`), unpushed commits, other local branches, stashes. |
| **Claude's memory for the project** | `<profile>/projects/<slug>/memory/` (`MEMORY.md` and one file per memory) | One folder per project, keyed by the MAIN checkout. Worktrees share it: a worktree's own slug folder has no `memory/`. |
| The project's instructions | `CLAUDE.md`, `.claude/` (settings, agents, commands, skills) inside the checkout | Travels with the checkout when committed. `.claude/settings.local.json` is usually ignored by git: copy it. |
| hive's registration | the `[projects.<key>]` block in `~/.hive/projects.toml` | Emoji, path, startup command, auth profile, ports, task board. |
| hive's project hooks | `~/.hive/projects/<key>/hooks/` and `lib/` | Worktree lifecycle scripts. Outside the repo. |

## Move to keep the conversations, not needed for a fresh start

| What | Where |
|---|---|
| Transcripts | `<profile>/projects/<slug>/<id>.jsonl`, and one slug folder per worktree |
| Each conversation's side folder | `<profile>/projects/<slug>/<id>/` (subagent transcripts, workflow records, saved tool results) |
| What hive knows about a conversation | its entry in `~/.hive/cache/conversations.json` (note, pin, archive, board column, forked-from) and in `frozen.json` |
| hive's todos | the project's sessions in `~/.hive/cache/todos.txt` and `todos-done.txt` |
| Registered worktrees | their entries in `~/.hive/cache/worktrees.json`, plus the worktree directories |

## Does not move with a project (set up once per machine, or lost)

- **Per user**: `<profile>/CLAUDE.md`, `settings.json` (hooks, permissions), skills, agents,
  commands, plugins, user-level MCP servers, the login.
- **Per project, in `~/.claude.json`** under the project's path: "always allow" decisions, the
  trust prompt, MCP servers added for that project, which `.mcp.json` servers are enabled. They
  are asked again on the other machine.
- **Per conversation**: file checkpoints (`<profile>/file-history/<id>`), plans, Claude's own
  todo lists, shell snapshots, prompt history. Rewinding edits made before the move is lost.
- **The machine**: installed tools and versions, secrets outside the tree (keychain, `~/.ssh`,
  cloud credentials, `gh`), launch agents, containers, databases, macOS permissions, the
  network it sits on. Copied build output (`node_modules`, a Python venv) may not run.
- **The task board**: an Apple Reminders list, read by a tool installed on the machine.

## One project, one place

The aim is that a project lives on one machine at a time. Nothing enforces that today, and
step 1 of the remote view does not depend on it: a project of the same key on two machines is
two separate groups (`hive` and `hive @pc`), and the same conversation id on two disks is
settled by rule (the one running here wins). What is still to decide, when a move mechanism is:

- whether hive refuses to start work in a project that was moved away, or only warns;
- what happens to the checkout left behind;
- which machine's memory wins if both were written.

## The procedure, as done for Secretary (2026-11-28)

Secretary was moved from the laptop to the home server by hand, with its two open
conversations. These are the steps that were run, in order. It was the easy case: a clean
checkout on GitHub, no worktrees, no hook scripts, the default Claude profile, and the same
home path on both machines.

**Before starting, look at both sides.**

| Check | Why |
|---|---|
| Laptop: `git status`, unpushed commits, other local branches, stashes, git-ignored files | Whatever git does not hold has to be copied or it is lost. |
| Server: same absolute home path | Transcripts and memory are filed under the path. A different one means renaming folders. |
| Server: tmux, Claude logged in, GitHub access, a tmux server already running in the desktop session | A tmux server started from a plain ssh shell cannot read Claude's login. |
| Server: the project is not already checked out or registered | A second checkout would need a decision, not a copy. |
| Laptop: every conversation to move is **idle** | A transcript copied mid-turn is cut off. |

**The steps.**

1. **Server: clone at the same path**, and check it is at the commit the laptop is on.
2. **Server: register it with hive**, with the settings the laptop has in `projects.toml`:
   `hive project add <key> --emoji … --path … --display-name … --startup …`.
3. **Laptop: close the windows of the conversations that move** (`hive close --id <id> --now`).
   The transcripts stay on the laptop's disk.
4. **Copy to the same paths on the server** (`rsync -a`, nothing deleted):
   - `~/.claude/projects/<slug>/` — transcripts, their side folders, and `memory/`;
   - `~/.claude/file-history/<id>/` for each conversation, so edits can still be rewound.
5. **Check the transcripts are byte-identical** on both sides (`shasum`) before starting anything.
6. **Server: start each conversation with `claude --resume <id>`**, in a tmux session named as
   hive names the project (`<emoji> <display name>`), one window each, in the project
   directory. Not `hive connect`: its `claude -c` resumes whichever transcript is newest, and
   with two conversations that is a guess. Send the command to a shell window so the window
   outlives Claude.
7. **Laptop: check** `hive remote list` and the list: the conversations show as
   `<session> @<server>`, running. The closed copies on the laptop yield to them.
8. **Laptop: archive the project** (`hive project archive <key>`), so no work is started in it
   by accident. The checkout and the transcripts stay as a copy.

**What to expect afterwards.**

- Claude on the server may ask whether to trust the folder, once, because the checkout is new there.
- "Always allow" decisions and project MCP choices are asked again.
- The conversations run on the server. This machine lists them and opens each in a
  window attached to it over ssh (`Enter` on the row, or a click in the sidebar); the
  server's own dashboard works too.
- Going back is the same procedure the other way: close there, copy the transcripts back,
  resume here, unarchive the project.

**What Secretary did not need, and another project will.** Uncommitted and ignored files
(`.env`, a local `.claude/settings.local.json`), a build environment to recreate (a Python
venv, `node_modules`), registered worktrees and their folders, hook scripts in
`~/.hive/projects/<key>/`, a task board (Apple Reminders does not exist on the server), a
second Claude profile, and anything that depends on where the machine sits on the network.
