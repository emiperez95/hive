# Remote view — product document

Written 2026-11-26. Status: **steps 1 to 4 are built** (see, open, the keys, act), on branch
`remote-view`; how it works is in [remote-view.md](remote-view.md). Of step 5, the phone's lists and its send
work through the same gate; the remote conversation detail and the notes and stats proxies
are not built.
What the earlier attempt found out is in [remote-view-learnings.md](remote-view-learnings.md);
section numbers below (L1, L3, …) point into it.

## The problem

Some Claude conversations run on another machine: a home server that stays on. Today hive on
the laptop cannot see them. To know whether one is waiting for an answer you must ssh in and
look.

## The goal

Conversations on another machine appear in hive on this machine and are used the same way as
local ones: listed, ranked by attention, opened with the same keys, answered, frozen and
resumed. They stay on the other machine. hive never copies a conversation, a checkout or a
credential between machines.

## What it is not

- **Not a way to move work.** No pack, push or pull. A project lives where its checkout is, and
  getting it there is done by hand (`git clone`).
- **Not a sandbox**, and not a way to register projects on another machine.
- **Not authentication.** The dashboard API stays a trusted-LAN surface. This feature must not
  make it able to do more than it can today.
- **Not a way to start a new conversation on the other machine** in the first version. See
  *Later*.

## The user

One person, two Macs on one LAN, ssh keys already set up between them, both running hive.
The laptop is where they sit. The server runs long jobs and is rarely looked at directly.

## What the user can do

| # | The user can | Detail |
|---|---|---|
| 1 | Register a machine | `hive remote add <name> --ssh user@host --api http://host:8375`, `hive remote list`, `hive remote remove <name>`. |
| 2 | See its conversations | In the TUI, the sidebar, the board and the phone dashboard: one row per conversation, in a session named `"<session> @<name>"`, with the status that machine reports. |
| 3 | See them in attention order | Remote rows are ranked with local ones. A blocked remote conversation is as visible as a blocked local one. |
| 4 | Be told when one needs them | A local notification when a remote conversation becomes blocked. The mute levels and the per-conversation override apply. |
| 5 | Open one | `Enter`, a sidebar click, `Ctrl+g` and `Ctrl+n/p` open a tmux window that is attached to that conversation over ssh. A second visit goes to the same window. |
| 6 | Work in it as if it were local | Type, copy text to this machine's clipboard, see the conversation's name in the status line, see "you are here" in the sidebar. |
| 7 | Act on it without opening it | Send text, freeze, thaw, discard a frozen one, read and edit todos. |
| 8 | See and resume ones that are not running | Frozen ones always. Closed ones that were active in the last 14 days. A click or `Enter` resumes it on its machine, then opens it. |
| 9 | Know when the machine is not answering | Its rows stay, marked unreachable, with the last state that was seen. The title bar shows `@name ✗`. |
| 10 | See its details | `→` and `prefix + d` show CPU, memory and the transcript tail, asked of that machine. |

## Rules

1. **A conversation belongs to the machine that reports it.** There is no record on this
   machine of where a conversation lives. This removes the three records that could disagree
   on the earlier branch (L1, L9).
2. **A remote row is never acted on locally.** Every action either goes to that machine's API,
   opens the attach window, or is refused with a message that names the machine (L1).
3. **This machine never passes on another machine's rows.**
4. **A machine that is slow or down never delays this one.** Pollers have their own threads and
   short timeouts; the gather reads a cache (L2).
5. **Rows outlive an unreachable machine.** The last good answer from each remote is kept on
   disk (`cache/remote-<name>.json`) and shown, marked unreachable, with its age. It is dropped
   when the remote is removed.
6. **What another machine sends is data.** Ids are checked to be plain ids. Session and window
   names are quoted before they reach a shell or a tmux target. A `host` field in a request
   routes only the paths that need it (L5).
7. **Destructive actions are not forwarded**: kill session and close window are refused for a
   remote row.
8. **The two machines may run different builds.** Unknown fields are ignored and missing ones
   default (L2).

## How it works

```
other machine                               this machine
─────────────                               ────────────
hive web  ── GET /api/registry ──────────▶  poller thread (1 per remote, 1s)
  (its own conversations:                     └▶ cache  +  cache/remote-<name>.json
   running, frozen, recent closed)                 └▶ gather merges rows, host = <name>
                                                        └▶ TUI · sidebar · board · phone · keys
tmux  ◀── ssh -t … tmux attach ──────────  window in hidden session __hive_remote
hive web  ◀── POST /api/send|freeze|… ───  proxied action
```

The export is the registry's own rows. The export applies the 14-day bound for closed
conversations, so the bound is the reporting machine's.

## What the other machine needs

Listed here because most of the trouble on the earlier branch was here, not in the code (L6).

- hive installed, `hive setup` run, and `hive web` running **in the desktop session** as a
  LaunchAgent, so Claude there can read its login from the keychain.
- Claude logged in once by a person.
- tmux installed. hive adds the Homebrew and `~/.local/bin` paths to commands it sends.
- `hive setup` on that machine should offer to write the LaunchAgent. This is new work: on the
  earlier branch the file was written by hand.

## Build order

Each step ends in something usable and can be merged alone. Nothing in a later step is needed
to make an earlier one safe.

| Step | Delivers | Done when |
|---|---|---|
| 1. See | `[[remotes]]` config, `hive remote add/list/remove`, `GET /api/registry`, pollers, the on-disk snapshot, merge, `@host` naming, every local guard, `@name ✗`. Rows are read-only: `Enter` says where the conversation runs. | Two-home test: B's running, frozen and closed conversations are listed on A; none can be frozen, killed or forked from A; B stopped → rows stay, marked. |
| 2. Open | The hidden session, the attach command (PATH, batch mode, keepalives, quoting), find-or-create by window name, status line, both clipboard settings, Reconnect. `Enter` in the TUI. | Two-home test attaches through the fake ssh. By hand: type and copy text against the real server. |
| 3. Keys | Sidebar click, the "you are here" marker, `Ctrl+g`, `Ctrl+n/p`, `prefix + d` / `prefix + a` from an attach window. | By hand with the sidebar; unit tests for the cycle stops and the marker. |
| 4. Act | Proxied send, freeze, thaw, discard, todos, messages, session-info; resume with `host`; the not-running rows in the set-aside section; local notifications. | Two-home test: a frozen conversation on B is thawed from A and runs on B. A closed one is resumed from A. |
| 5. Phone and details | Remote rows in the phone's Resume view (pass `host`), the remote conversation detail, proxies for notes and stats. | By hand on the phone. |

Tests use two `$HOME`s with private tmux servers (L7). The macOS CI job installs tmux in step 1.

## Decisions to confirm

| Question | Proposed |
|---|---|
| How long a closed remote conversation stays listed | 14 days since last activity; `[web] export_closed_days` to change it. |
| Port forwards in the attach command | Leave out of the first version. Not used so far. |
| `hive web --bind` | Include in step 1. Small, and it is the only way to take the dashboard off the LAN. |
| The sidebar trace and the action menu (not remote features, but only on the old branch) | Bring the trace over in step 3, where it is needed to debug clicks. Bring the menu over in step 2 only as far as `Reconnect` needs it, or put Reconnect on a key. |
| What happens to PR #5 | Keep the branch as the reference until step 4 is merged, then close the PR. Do not merge it. |

## What exists today, and stays as it is

Recorded 2026-11-26. Both machines run the old branch's build (0.1.109) and keep running it
until the new build can replace it. Nothing below is changed, removed or migrated by this plan
before then. The owner will bring the existing conversations into the new setup.

| Where | What is there | Under the new build |
|---|---|---|
| Laptop, installed binary | `~/.local/bin/hive` built from `remote-boxes`. | Replaced only when step 4 is merged. **A build of `main` installed before that removes the remote view**: the remote rows disappear from every list, and the conversation keeps running on the server. |
| Server, installed binary | `~/.local/bin/hive-boxes`, started by a LaunchAgent; an older `~/.local/bin/hive` (0.1.0) beside it. | The new build replaces `hive-boxes`. The export must stay readable by the laptop's build during the change (rule 8). |
| Laptop, `config.toml` | Two `[[remotes]]`. One has `hive_path` pointing at `hive-boxes`. | Read as they are. `hive_path` is still honoured. |
| Laptop, `cache/project-hosts.json` | One entry: the lock that refuses local work on the one project that was moved. | Not read. The file is a leftover. |
| Laptop, `conversations.json` | One conversation with a `location`: the one that was moved. | The field is ignored and must not make the load fail. The row comes from the server's report instead. |
| Laptop, the moved project's checkout | Stashed when the project was moved. A stale copy. | Untouched. With the lock gone, hive will let work start in it again; the owner decides whether to delete it or keep it. |
| Laptop, `~/.hive/boxes/` | 4 boxes, 5.4 MB. | Not read. |
| Laptop, tmux | Hidden session `__hive_remote` with one attach window. | Same session name and window name, so an open window is found again. |
| Server | The moved project runs there, unsandboxed, in the desktop session's tmux. The server has no hive Claude hooks. | Unchanged. `hive setup` there is part of *What the other machine needs*. |

Two things follow for the build:

- **Old fields must load.** `location` in an overlay, `accept_boxes` and `[sandbox]` in a
  config, `hive_path` on a remote: the new build ignores what it does not use and never fails
  on it. Step 1 has a test that loads a config and an overlay written by the old build.
- **Keep the names.** `__hive_remote`, the `"<session> @<host>:<index>"` window name, the
  `"<session> @<host>"` session name and `GET /api/registry` stay as they are, so the two
  machines can be updated one at a time.

## Later

Not in this plan. Listed so they are not designed out.

- **Start a project, or a new conversation in one, on the other machine from here.** Asked for
  on 2026-11-28. Step 1 leaves room: a remote machine's project is already a group of its own
  (`hive @pc`) with nothing project-level offered on it yet.
- **One project, one place, and a way to move it.** The aim is that a project lives on one
  machine at a time. No mechanism is defined (it depends on the project); what has to travel is
  listed in [moving-a-project.md](moving-a-project.md).
- Reopen that machine's conversations after it reboots.
- Authentication on the dashboard API.
- The inner tmux prefix (a key that passes the prefix to the remote tmux).
- Trace the truncated long prompt on `/api/send` (L8). If it shows up in step 4, it is fixed
  there.

## Risks

- **A guard is missed.** One local action that trusts a remote placement can kill a local
  window of the same name. Step 1 ships the guards before any row can be opened, and the test
  for it tries each action against a remote row.
- **Only one real second machine.** Every by-hand check is against one Mac on one LAN.
- **The rebuild is slower than trimming the old branch.** It is chosen for a smaller, reviewed
  change set. If step 1 takes more than its share, trimming `remote-boxes` is the fallback: the
  code to keep is about 1,000 lines in `federation.rs` and `remote.rs` plus the merge rules.
