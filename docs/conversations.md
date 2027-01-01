# Conversations: the model, freeze / thaw, recovery, the TUI

Code: `common/registry.rs` (model, overlay), `common/conversations.rs` (the gather),
`common/instances.rs`, `common/claude_sessions.rs`, `common/jsonl.rs`, `common/frozen.rs`,
`common/activity.rs`, `common/foreman.rs`, `common/asleep.rs`, `common/run_work.rs`, `common/input_box.rs`,
`cli/sleep_view.rs`, `common/close_unused.rs`, `cli/conversations.rs` (the TUI).

A conversation is `Live` only when a tmux window runs it now, or [foreman](#in-foreman) does, or a window shows its
view while it [sleeps](#asleep); else `Closed`. Frozen, asleep and archived are facets, not states.

## Which conversation a window runs

`gather_conversations_inner` asks, in this order:

1. **Claude's own record**, `~/.claude*/sessions/<pid>.json`, of a process in the window's tree, when
   its transcript exists (in the pane's directory, or anywhere in the scan: a pane moves). The only source that follows `/clear`.
2. **The hook's entry** for the pane. Gone after 10 idle minutes.
3. **`--resume <id>` in the process argv.** It is the id at launch and is wrong after `/clear`, so it
   must stay below the record. With `--fork-session`, `--resume` names the *source*: the window's id
   is `--session-id` (`process::parse_resume_id`).
4. **`claude attach`**: the window shows a background session, found through its record.
5. **The record again, with no transcript**: a Claude that has just started. It writes its transcript
   at the first prompt, so until then the window is a conversation with a row and nothing on disk: no
   title, the pane's directory, no parent saved, not in the recovery frame
   (`ConversationRegistry::unwritten`). It must stay above the next two, which name another
   conversation: after a `hive ask`, the child that just closed in that checkout, so the new window
   was drawn as that child under its manager.
6. **The hook's entry for the directory**, when only one Claude window uses it.
7. **A guess**: the newest transcript of that directory that no sibling window holds, never a headless
   run's. Several plain `claude` in one directory can be mismatched.

After `/clear` the window is listed as the new conversation from the next refresh, before its first prompt:
Claude writes that transcript (with the `/clear` in it) at once, and its record names it (measured with 2.1.358).
A Claude that wrote it later would be listed as the conversation it left until then (2 and 3).

## Status

Claude's record decides when there is one (`reconcile_with_claude`); hive only adds detail.

- `busy` and `idle` replace whatever hook or transcript said: both go stale.
- `waiting` keeps a specific prompt hive knows (permission, edit, plan, question), else `NeedsInput`.
  It must never read as idle.
- `shell` = idle with background work. The summary comes from the last 256 KB of the
  transcript (`background_running_summary`).
- The files have **no heartbeat**, so age says nothing. A record counts only when its pid is in the
  window's process tree (`index_confirmed`). An unknown status drops the record.
- **The transcript is read for a status only where that can change the row** (`transcript_has_a_say`): it
  happens on every refresh, for every window with no hook entry, which is most of them. Under `busy`, `idle`
  or `shell` that is only when nothing else gave a time of last use (the `shell` summary is its own read).
  Under `waiting`, or without a record, always: it names the open plan or question.
- **That read starts at the file's end** (`read_last_lines`), never at its start: 40 lines, going further
  back until they are complete, at most 32 MB. A fixed tail would miss some: one line can be MBs (an image, a
  tool result).
- Without a record, a background launch with no completion notice counts as running: for a dev server,
  forever.

`SessionStatus::blocks_human` is the one definition of "a person must act". Don't write it again. Its
opposite is not "idle": idle is `Waiting` only, never `Working`, `RunningWorkflow` or no status.

## Where it belongs, and when it was last used

- **Home directory** = the transcript's first `cwd`, not the hook's (`home_cwd`): a background Workflow
  moves the process into an agent worktree under the main checkout.
  The scan reads on until it finds one: a fork can open with hundreds of KB of `file-history-snapshot`, and
  without a cwd there is no parent, so nowhere to reopen it ("no target session").
- **The parent** (`project` or `project/branch`) is cached in the overlay and may only refine into its own
  worktree (`settle_parent`). Only the launch directory may set it. The gather only records it;
  `persist_parents` writes it, from the two long-running loops.
- **Last used** = the transcript's last real entry (a prompt, reply, tool call or result of the main
  thread), **not the file's mtime**: Claude re-stamps the files of running sessions in bulk. The hook's
  time, then the mtime, count only when there is no entry. The mtime is the scan cache's key.
- A run with only `sdk-cli` entries (`claude -p`) is not a conversation, unless it is in a window,
  frozen, foreman ran it ([below](#in-foreman)), or someone touched its overlay (`drop_headless`). A new overlay field that hive writes by
  itself for every conversation must be exempted in `only_cached_parent`.
- **Prompt cache** (`cache_warmth.rs`): the expiry time is sent, never "warm" or "cold", so a cached
  scan can't go stale. The lifetime runs from the *start* of the last request. Unknown has no colour.

## In foreman

foreman, the planned successor of hive, runs Claude without a window, on the same transcripts. Two programs
must never write one transcript, so hive reads what foreman publishes in `~/.local/state/foreman` and never
writes there. A missing file, or one that can't be read, means that nothing is held.

- **Held now**: `held.json`, `{pid, conversations: {id: {key, project, cwd, lane}}}`. Such a row is `Live` with
  `foreman` set and, unless a window has it open too, no placement. Its status is unknown: foreman doesn't say.
- **A dead `pid` does not free it.** Claude outlives a restart of foreman's daemon by minutes. It is free when the
  daemon is gone and no process is a headless Claude of that id, read from its argv: a Claude in foreman's
  sandbox writes no `sessions/<pid>.json`.
- **Refused, with the reason** (`foreman::check`, asked right before the act and not taken from a row): thaw,
  resume, recovery, waking a waiting manager, `hive msg`, `/api/send`, a todo sent into it. A new path that opens a known conversation or types into one
  asks it too.
- **`claude -c`**, the startup command of most projects, goes on with the newest conversation of the folder. Where
  foreman holds one, `claude` is typed instead (`without_continue`).
- A report to a held manager is filed as always, and announced in its window once foreman has let it go. Nothing wakes it at the
  moment foreman lets go.
- Forking is allowed, since the original is only read.
- **Nothing is started in foreman's own folder** (`check_folder`): a lane's copy belongs to the lane, also a closed
  one's. So a closed lane is listed and can be read, but only foreman goes on with it.
- A lane goes under its project by its path, `worktrees/<project>/<lane>`. hive has no worktree entry for it, so
  nothing offers to delete it.
- **Ran there, closed now**: in its transcript it can't be told from a script's `claude -p`. What says it is `ran.json`,
  `{conversations: {id: {}}}` with every conversation foreman ever ran, **which foreman does not write yet**. Until
  then: a launch folder under `worktrees/`, or `policy/<first 8 of the id>.json`, which it keeps for each session it
  started. That is a by-product, and closed ones go missing again if foreman cleans it up.

## Archived

The registry keeps archived conversations, and each view decides to hide them. Opening one unarchives
it. Starting work in an archived project unarchives the project (`activate_project`), and Browse never
hides a project that has something running.

## Freeze and thaw

Freezing acts on one **window**: it records the entry, then kills the window. Skipping acts on a
session and kills nothing.

- The entry is written before the kill, so a session that is not on this tmux server is refused first.
- **What is killed is looked up again right before** (`pane_to_kill`, for closing too): the row may be as old as
  the note took to type. A pane id stays with its window when tmux renumbers; when that pane no longer holds
  the conversation, nothing is killed and the reason is shown.
- The auth profile comes from where the transcript is: a window's can differ from its session's.
- **Thaw restores into the session that owns the cwd** (`restore_session_name`). The recorded session
  name is where the window happened to run, and goes stale.
- It replays `--model`, `--effort` and `--permission-mode` (`tier_flags`). Without the permission mode a
  thawed child stops at its first prompt with nobody looking.
- **A window hive opens for a known conversation is named after its title** (`tmux::window_name_arg`), also
  the first window of a session it creates. The hook's mirror comes too late for it: a resumed Claude fires
  no hook that sees its title before the next prompt, and until then the window reads `claude`. A frozen
  entry's `window_name` may be such a made-up name, so the transcript's title goes first.
- A thaw takes its entry out of `frozen.json` as the file is after its tmux calls, so a freeze in between
  keeps its own. Still thaw several one after another, in the background (`thaw_window_in`), or their
  commands can land in each other's pane.
- A thaw that can't be written down (`frozen.json` or `conversations.json` broke meanwhile) returns an
  error that says the conversation runs again, and where. With `frozen.json` already broken it opens
  nothing: the entry could not be taken out, and the next thaw would open a second window.
- Thawing moves the board card back to Now, ends any `hive wait`, and announces held messages.

## Asleep

`hive sleep [id]` (`S` in the TUI) ends an idle Claude to free its memory and keeps its window, which then shows
a quick view of the conversation. Enter there, a message, `hive wake <id>`, `S` again, or Wake on the pages loads
Claude in the same window. Freezing is for work set aside; sleeping changes nothing about where work stands.

**The state** is `asleep` on the overlay (top level, so an older build carries it through), written before Claude is
ended. Where it is shown is the pane whose process tree runs `hive sleep-view <id>` (`asleep::view_id`), looked up each
time: no pane id is recorded, since after a reboot it names another pane.

- With a view, the row is `Live` with a placement and **no status**: `reports::gate` then holds, and nothing is typed.
  `instances` lists the view like a Claude (`ClaudeInstance::asleep`).
- A worktree under a sleeping conversation is not deleted by itself, with or without a view (`asleep::sleeping_in`).
- Without one (it crashed, a reboot), the row is `Closed` with `asleep` still set. It is listed as asleep, `R` offers it, and
  opening it brings the view back, not Claude.
- Every list marks it with a gray dot and the word `asleep` where there is room for one. The dot of an idle Claude is green.
- **Nothing else on the overlay changes**: mode, manager, children, notes and pins are the same after a sleep and a
  wake, and so is the inbox, read marks included. A card parked meanwhile returns to Now, as on a thaw. Claude gets the protocol of its mode again, as on any resume.
- **After a reboot a message wakes nothing until something is open again** (`asleep::held_after_reboot`). `open-windows.json`
  is then the list of what to reopen, and one Claude started on its own would replace it. The message is delivered when
  the view is back.
- A Claude that runs the conversation wins over the record, and its next hook removes it (`asleep::seen_running`).
- A child that reports goes to sleep at the end of that turn, whatever `[sleep]` says ([children.md](children.md#after-the-report)).
- Closing, freezing, and killing its session end the sleep (`asleep::forget`). Closing its tmux window by hand does not: that
  looks like a reboot.

**By itself** (`common/auto_sleep.rs`), when `~/.hive/config.toml` says so, and only while `hive web` runs:

```toml
[sleep]
auto = "log"         # "off" (default), "log" or "on"
after_minutes = 60   # not used for at least this long
```

- A conversation is due when it is idle, **its prompt cache has expired** (the next message reads it whole again either
  way, so sleeping costs no tokens), and neither it was used nor its Claude loaded for `after_minutes`. Not when it is pinned, or was
  on a screen in the last 10 minutes. Then the conditions below decide, as for one put to sleep by hand.
- `log` only writes what it would do to `cache/auto-sleep.log`, and looks again at one that would sleep only after someone was there; `on` writes what it did. `hive sleep --dry-run` says it for every
  conversation now, with the reason why the others stay awake. Who was on a screen in the last 10 minutes is only in the
  memory of `hive web`, so it asks that (`GET /api/auto-sleep`), and says that it is not known when none answers.
- **The lists say why one that is due stays awake** (`WindowView::kept_awake`): what the last look found in the way, such as
  "unsent draft", a wakeup, background work, or a record or screen that can't be read. Nothing for one that is in use, working,
  warm or pinned, and nothing while automatic sleep is off. In `log` mode too, since the look is the same.
  - It is **as old as the look**, which comes every 10 minutes and not while the conversation is on a screen. So it goes with its
    time ("seen 12m ago"), and is dropped when the conversation is used, sleeps or closes.
  - An unsent or stashed draft also marks the row until someone looks at the conversation. The input box is the last thing checked, so
    when something else is in the way it is looked at once more for that. **What a draft says is never kept**: not in the log, the
    API or a file.
- A value that is not understood turns it off; `--dry-run` and the log say which. The config is read before each pass, once a minute. Five conversations a pass, the longest unused first.

**It stays awake, with the reason**, unless all of this is certain (`asleep::ready`):

- Claude's own record says `idle`, and is the only record in the window. `shell` is background work.
- Nothing of this run would end with it: a Monitor, a scheduled wakeup, a session cron or `/loop`. Read from the transcript
  since the process started (`startedAt`), with what its subagents started. In doubt it is on. The Recent view reads the same
  entries with the opposite answer in doubt (`run_work::timers`, see [sidebar.md](sidebar.md#recent-and-hiding-what-sleeps)). **A cron survives `/clear`** (measured with
  2.1.358), so the conversations that were cleared in this run are read too: a transcript names the one before
  it in a `derived-from` entry. A recurring cron counts for 30 days, after which Claude drops it.
- The input box is empty on the screen: the last two rules with a `❯` line between them. Dim text is Claude's
  suggestion. A draft stashed with Ctrl+S leaves an empty box and only the words "draft stashed" above it.
- foreman does not hold it, it is on this machine, and no message for it is on its way (unless it goes to sleep for a
  `hive wait`, which says what wakes it).

"Allow for this session" answers end with the process. hive can't see them, so the command says it.

**Waking** replaces the view by the user's shell and types `claude … --resume` in one tmux command, so that keys pressed
meanwhile can't get in between. The flags are those of a thaw, and `--effort` of the last turn when none is recorded:
Claude brings the model and the permission mode back by itself, not the effort. A flag only given by hand
(`--dangerously-skip-permissions`, `--add-dir`) is lost, as with a thaw.

- **One Claude, never two**: going to sleep and waking hold `<id>.wake.lock`. A wake keeps it until its Claude has a record, or
  its process stays for 3 s (at most about 33 s), and going to sleep until the old one has ended (0.45 s; it is told to after 5 s), so the next in line sees it.
  Without the lock neither is done. `/api/resume` starts nothing for a conversation that runs: an old page asks twice.
- The view runs `hive wake` in a session of its own, since the wake ends the view. A wake that fails leaves the view, which
  says why. When the view is gone by then, the reason is in the window, or in `cache/after-turn.log`.

**The view** reads only the end of the transcript, line by line, and more when someone scrolls up. It opens at the start of
Claude's last answer. Text goes through `sleep_view::clean`: no escape or control sequence of a transcript is drawn. Its
command ends in a shell, so a crash leaves a usable tab and the words on how to go on.

Measured on an M-series Mac with Claude 2.1.358: view on screen 0.35 s after `hive sleep`, Claude's input box 0.94 s after
Enter; the view takes 4 MB (8 MB on a 59 MB transcript) and its shell 1.5 MB.

## Recovery (`R`)

`open-windows.json` mirrors the live Claude windows. The gather keeps it equal to the live set. The hook
only tops it up, since it never sees an idle window or one that went away. After a reboot the mirror just
stands still.

- An empty live set never overwrites it, and an unchanged set is not rewritten. One that can't be read
  is not written at all until someone fixes it or moves it away.
- A `SessionEnd` hook drops a window only for `prompt_input_exit`. A reboot fires it in every Claude
  with `other`.
- `R` offers what is in the file, known and not live. It reopens nothing by itself.
- Known gap: a window closed while nothing was gathering is still offered. Two hives on different tmux
  servers overwrite each other's file.

## A state file that can't be read

No file yet is an empty state. A file that is there and can't be read or parsed is shown as empty too
(`load`), so that views and hooks go on, but no change is saved over it (`persistence::read_to_change`):
the change fails, and the error names the file, the reason and the line. hive repairs nothing. The person
fixes the file, or moves it away to start empty.

| File | Not readable |
|---|---|
| `projects.toml`, `conversations.json`, `frozen.json`, `worktrees.json` | nothing is saved: `edit` fails |
| `todos.txt`, `todos-done.txt` | the same, also for a line without a tab: `edit_todos` |
| `open-windows.json` | nothing is recorded, silently: its writers are hooks and refreshes |
| `greetings.json` | no [greeting](greeting.md) opens, by itself or by hand |
| `state.json` | written anew: every hook writes it and its entries live ten minutes, so refusing would stop every status until someone noticed |
| `favorites.txt`, `muted*.txt`, `skipped.txt`, `auto-approve.txt` | any text is a list of names; a line that is not text ends it, and the next change drops the rest |
| scan and usage caches, `inbox/*.json` (counters and relay cursors; messages are told apart by id), `sidebar.json` (the view, folds, pane sizes) | start again from nothing |
| `config.toml` | `hive remote add` and `remove` change its text, not what was parsed, so the rest stays |

What follows from a broken file, until it is fixed:

- `frozen.json`: a frozen conversation shows as closed. It can be resumed, and its entry then stays in the
  file. A manager in `hive wait` is not woken, and nothing starts its waiter again by itself: `hive children`
  does, or thaw it by hand.
- `open-windows.json`: what is open is not recorded, so after a reboot `R` has nothing to offer.
- An older hive that still runs (`hive web`, a sidebar) saves over a broken file as before.

The TUI names the first broken file in its footer when it opens, and one that breaks a change where it was
made. While it runs, `load` prints no warning: it would land on the screen (`SCREEN_TAKEN`).

## The TUI

- The Active view lists every live session, also without Claude, and never pages: a window that is not
  listed can't be reached. The 💤 screen never pages either.
- Browse is always in search mode, so letters are text: an action there needs a non-letter key. It
  matches projects and worktrees by name, since old ones have no conversation left to match.
- Mute is global, per project and per session; the per-conversation override beats all three
  (`hook::should_notify`).
- Pad with `fit_cells`: an emoji is one char and two cells.
- `hive overview` and `hive read` change nothing but the scan cache. They print other conversations'
  text: titles on one line, messages indented, control characters dropped, so it can't pass for hive's.
