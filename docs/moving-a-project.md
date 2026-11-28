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
