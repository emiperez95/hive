# Fork, spawn, ask, report, wait

Code: `common/fork.rs`, `common/reports.rs`, `cli/spawn.rs`, `cli/stage.rs`. The messages and modes these
build on: [messages.md](messages.md).

| Command | Starts | Where | History |
|---|---|---|---|
| `hive fork` | a copy of this conversation | beside it, `--wt` or `--to` | all of it |
| `hive spawn` | a fresh child | a new worktree | only the brief |
| `hive ask` | a fresh child | the project's own checkout | only the brief |

## Starting a conversation

- **hive mints the id** (`--session-id`), so links (`forked_from`, `reports_to`) are written before
  Claude starts. Claude honours it with and without `--fork-session`.
- **Prompts are read from a file**, `cache/prompts/<id>.txt` (private, swept after a day). Typed input is
  cut at about 1,024 bytes, and a cut command runs wrong or not at all. When the file can't be
  written, a command over `TYPED_COMMAND_MAX` fails instead.
- A project's startup command is reused only if it is a fresh interactive `claude`. A `--model` or
  `--effort` it sets wins over the request, and `hive spawn` says so; its permission mode also wins.
- The default profile in a session that carries another `CLAUDE_CONFIG_DIR` needs `env -u`
  (`default_profile_prefix`): `-e` can only set a variable.
- No tmux client moves without `--switch`.

## Fork

- Claude finds the source by id anywhere in the **same profile**. Across profiles the transcript is
  copied into the target profile first.
- A conversation can fork itself mid-turn. The fork then sees the `hive fork` call without a result, so
  its opening message says it succeeded; otherwise it forks again.
- The opening message is one line, since it may have to be typed, where a newline is Enter.

## Spawn and report

- The base defaults to the manager's branch when it is the same project. Commits are counted from the
  **start commit** saved in the overlay, not from the base's name, which moves.
- Git facts in a report are read by hive, or left out. A failed `git status` must never read as "clean",
  the word a manager merges on.
- A Stop hook can't mean "finished": it fires at every turn end. "Idle, not reported" is derived by
  `hive children`.
- Depth is limited to two levels (`MAX_DEPTH`).

**A report is filed first, announced second.** It is appended to `cache/inbox/<manager>.jsonl`; then a
detached `hive deliver` types one pointer line. Losing the pointer loses nothing.

| Manager | The pointer |
|---|---|
| busy | typed; Claude queues it to the next tool call |
| on an open prompt | **held**: the Enter would approve the prompt |
| no session record yet | held: it is still starting |
| frozen or closed | not typed; announced on thaw or resume |

- **Typed is not submitted.** Only the pointer showing up in the manager's transcript counts as
  announced (`announce`) and moves `notified`. Without it Enter is pressed again, but **never when a
  prompt has opened meanwhile**, and the text is not typed twice.
- One waiter per manager (`flock` on `<id>.lock`). `<id>.wake.lock` covers freezing, waking and typing,
  so nothing is typed into a window being killed and nothing is thawed twice.
- Known gaps: a draft in the manager's input box gets the pointer appended, and a prompt that opens in
  the moment between the check and the keys is answered by them.

## Ask

- Session, directory, startup flags and profile are the **target** project's.
- The checkout is shared (`shared_checkout`, apart from `mode`, which anyone can change). So the report
  has no git facts, and `hive close --delete-worktree` always refuses.
- Parallel asks write links in the same millisecond: overlay writes go through the lock, and creating
  a session is under `ask.lock`.
- Known gap: in a project Claude never opened, its trust dialog holds the child. Open it once by hand.

## Wait

`hive wait` freezes the manager at the end of its turn, and hive thaws it when the wait is met.

- **Only a manager that asked is woken**, and only once its wait is `armed`, which the freeze step sets.
  One frozen by hand is never woken.
- The freeze step checks the wait again: a report may have landed inside the turn.
- Any thaw ends the wait. Thaw a manager to wake it by hand.
- The wake opens the window in the background; nobody's screen moves.

| Child (`reports::standing`) | For `--all` |
|---|---|
| reported, or seen ending | done |
| running, or spawned under 3 minutes ago | still out |
| **frozen** | **still out**: set aside, not finished |
| no window, nothing recorded | lost, counts as ended |

- An ending without a report is filed once as an inbox entry (`note_ended`). A kill, a crash and a
  reboot leave no trace, so such a child is noticed only at the next sibling event or `hive children`.
- `--any` counts inbox lines after the wait began, not the `read` counter, which the manager moves.

## Acting on yourself

`hive freeze`, `close`, `stage` and `wait` run inside the conversation they end. They queue
`hive wait-turn <pid> && hive … --now` with `tmux run-shell -b`, which outlives the window; the output is
in `cache/after-turn.log`. A turn has ended at `idle` or `shell`, **never at `waiting`**: an open prompt is
mid-turn. If the end can't be seen, nothing is killed.

`hive close --delete-worktree` refuses while children are out, and deletes only when every commit is
pushed and the tree is clean.
