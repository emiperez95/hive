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
  `--effort` it sets wins over the request, and `hive spawn` says so; its permission mode also wins
  (except over `--plan-mode`, and `--plan` replaces plan mode with auto). One with a bare `--` is replaced by plain
  `claude`: flags added after it would be read as a prompt.
- The default profile in a session that carries another `CLAUDE_CONFIG_DIR` needs `env -u`
  (`default_profile_prefix`): `-e` can only set a variable.
- No tmux client moves without `--switch`.

## Fork

- Claude finds the source by id anywhere in the **same profile**. Across profiles the transcript is
  copied into the target profile first.
- A conversation can fork itself mid-turn. The fork then sees the `hive fork` call without a result, so
  its opening message says it succeeded; otherwise it forks again.
- A fork starts with no mode, and its opening message calls off the source's ([messages.md](messages.md#modes)).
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
| [asleep](conversations.md#asleep) | woken in its window, then typed. When it can't be woken, the message stays in the inbox and the view says that one waits |
| [in foreman](conversations.md#in-foreman) | not typed, and a waiting one is not woken; announced in its window once foreman has let it go |

- **Typed is not submitted.** Only the pointer showing up in the manager's transcript counts as
  announced (`announce`) and moves `notified`. Without it Enter is pressed again, but **never when a
  prompt has opened meanwhile**, and the text is not typed twice.
- One waiter per manager (`flock` on `<id>.lock`). `<id>.wake.lock` covers freezing, waking and typing,
  so nothing is typed into a window being killed and nothing is thawed twice.
- Known gaps: a draft in the manager's input box gets the pointer appended, and a prompt that opens in
  the moment between the check and the keys is answered by them.

## After the report

Four of six children got more work after their first report, so a child stays, and sleeps.

- **The end of the report's turn puts it to sleep**, after every report, `hive ask` and `hive spawn` alike
  (`hive sleep --now --reported`, deferred like `hive wait`; `finished::sleep_after_report`). Only when `hive report`
  runs inside the child: with `--id` from elsewhere there is no turn to wait for.
- By the conditions of `hive sleep` ([conversations.md](conversations.md#asleep)), and not while it is pinned or its
  window is on a screen. Then it stays awake, the reason is in `after-turn.log`, and automatic sleep takes it later.
- A `hive msg --wait` or `hive wait` of the same turn goes first: its own step puts it to sleep, with what wakes it.
- A message wakes it, in its window and with its context. So does Enter.
- It needs no `hive close` any more. A brief can still ask for one: both steps run at the end of that turn, in any order, and
  the window goes (`close_unused::close_asked` waits for a view that is just coming up, `run_wait_turn` takes "put to sleep" as
  the end of the turn).

**Finished** (`common/finished.rs`) = it reported, nothing came to it since, and it sleeps. Lists fold such rows away
([sidebar.md](sidebar.md#finished-children)).

- "Nothing since" is read from its inbox (no line later than `reported_at`) and its transcript (no prompt later than that: a
  typed one, a message's pointer, a notice of background work), never recorded. So it also holds for a child that an older hive
  started. What can't be read counts as something that came.
- The transcript is read from its end back to the report, and again only after it changed (`finished::Turns`).
- A wake and a sleep without a turn change nothing. A turn does, until the next report.

**How they go:**

| Child | Goes |
|---|---|
| with a worktree | when its manager runs `hive close --id <child> --delete-worktree`, in the step that merges. The human's approval of the merge covers it (`orchestrator.md`, `coordinator.md`) |
| without one (`hive ask`) | by itself, 24 h after its last turn and its last sleep (`finished::Watch`, in `hive web`, every 5 minutes; `cache/finished.log`) |

- Only a window closes by itself: never a worktree, a branch or a file. By the rules of an earlier greeting (`close_unused::close_one`):
  it stays when it is pinned, its window is split, it was on a screen in the last 10 minutes, a message is on its way, or a child of its own is
  out. The transcript stays, and a link opens it again.

## Ask

- Session, directory, startup flags and profile are the **target** project's.
- The checkout is shared (`shared_checkout`, apart from `mode`, which anyone can change). So the report
  has no git facts, and `hive close --delete-worktree` always refuses.
- Parallel asks write links in the same millisecond: overlay writes go through the lock, and creating
  a session is under `ask.lock`.
- The project may be the asker's own: that is where a coordinator sends work no area owns. A coordinator
  never runs `hive spawn`; worktrees and PRs are used only when a project's CLAUDE.md asks for them.
- Two children editing the same files is the coordinator's to avoid. `hive ask` only prints a note, naming
  who is still out in that checkout (`reports::out_in_checkout`, read under `ask.lock`).
- **An untrusted folder is refused before anything starts** (`common/trust.rs`): the child would sit at
  Claude's trust dialog. The record is `projects[<real path>].hasTrustDialogAccepted` in the target
  profile's `.claude.json`. A trusted parent counts only up to the repository root; a worktree also
  counts its main checkout. Unreadable → it starts, with a note. hive never writes trust.

- **`<project>@<remote>` asks a project registered on another machine**, over ssh: the remote's own
  `hive ask` starts the child under an id minted (and recorded) here, and a relay brings its reports
  and questions into this inbox. How, and what is not verified: [remote-view.md](remote-view.md#asking-a-project-there).

**Two ways to approve first.** In both, the approval covers exactly what the plan lists.

| | `--plan` | `--plan-mode` |
|---|---|---|
| For | the human wants to review first | risky work: clean-ups, deletions, purchases |
| Permission mode | `auto` | `plan` |
| What holds the child back | its instructions only | Claude blocks it |
| The plan goes to | the manager, as a message | the child's window |
| The human answers | to the manager, or in the child's window | in the child's window |

**`--plan`**: the plan is an ordinary question (`hive msg parent --wait`), so the window freezes and wakes
with the answer, and the text goes over stdin: only its first words are typed into the manager's window.

- Its first line starts with `PLAN:` (`Report::is_plan`). That is a word in the text and not a field, so
  an older hive on either side carries it. `hive inbox` then adds that only the human can approve it, and
  `hive children` and `hive overview` say that it waits for the human's answer to its plan. Without the word
  it reads as any other question.
- **The manager never approves.** That is in its protocol, in `hive ask`'s output and in `hive inbox`;
  nothing checks it.
- **Answered in the child's window**: opening it ends its wait, but the manager still owes a reply. The child
  closes its own question, `hive msg --reply-to <its own message id>`, which `reports::owed` counts as settled.
- A project whose startup command starts Claude in plan mode is overridden with `auto`: a yes that comes
  through the manager can't end Claude's plan mode. Any other mode the project picks is kept.
- `hive ask --plan` meant Claude's plan mode up to 0.1.162. A child started then keeps its mode through a freeze
  (it is on its overlay), and `task.md` still says what to do in it.

**`--plan-mode`**: just before it presents the plan, the child tells the manager that one waits and in which
tmux session (`PLAN WAITING: …`, no reply needed). Measured with a real Claude (2.1.348/349):

- `hive msg --wait`, `inbox`, `report` and `close` run in plan mode without a prompt.
- "Yes, and use auto mode" continues in `auto`, "manually approve edits" in `default`. The hook payload is
  the only outside sign, so `registry::note_permission_mode` copies it to the overlay, and a thaw replays
  the **current** mode. Without that a child wakes in the default mode and stops at the first prompt. It
  never records `bypassPermissions`: such a child wakes in `auto`.
- Of two `--permission-mode` flags the last wins, so here ours goes after the project's. A startup command
  with `--dangerously-skip-permissions` refuses `--plan-mode`.
- A plan waits longer than hook state lives (10 minutes), so `hive children` and `hive overview` also read
  an open plan or question off the transcript.
- Known gap, not measured: clearing the context on approval probably gives a new conversation id, which
  hive would not link to the manager.

## Wait

`hive wait` puts the manager to [sleep](conversations.md#asleep) at the end of its turn: its tab stays, and hive loads
its Claude again when the wait is met. (Until 0.1.186 it froze it. One frozen that way is still thawed.)

- **The wait decides which messages wake it** (`reports::wake_if_due`), once it is `armed`, which the second step
  sets. The others stay in its inbox until then. A sleeper without a wait is woken by any message.
- The second step checks the wait again: a report may have landed inside the turn.
- **When something would be lost with its Claude it stays awake** (`asleep::ready`: background work, a draft), and the wait
  is taken back: reports are typed into it as usual. The reason is in `cache/after-turn.log`.
- Whatever ends the sleep ends the wait: a wake (Enter in its window), a close, a freeze by hand.

| Child (`reports::standing`) | For `--all` |
|---|---|
| reported (also while it sleeps, or works on something since), or seen ending | done |
| running, or spawned under 3 minutes ago | still out |
| **frozen** | **still out**: set aside, not finished |
| asleep, with or without its view | **still out** |
| no window, nothing recorded | lost, counts as ended |
| on another machine (`remote`), no report or ended entry yet | **still out** (its machine files the ending) |

- An ending without a report is filed once as an inbox entry (`note_ended`). A kill, a crash and a
  reboot leave no trace, so such a child is noticed only at the next sibling event or `hive children`.
- `--all` also wakes on a question from a child that is out and waits for the answer (`Assessment::asks`): it
  can't report before it has one, so both would sleep for ever. `hive wait` refuses to start while such a
  question is open.
- **A child that sleeps without having reported** files nothing by itself. Automatic sleep tells a waiting manager of it,
  once for each time it sleeps (`auto_sleep::gone_quiet`), and `--all` wakes on that too. The entry reads like an ending to an
  older hive, but the child is still out. Not told: a child that waits itself, asks something, or has a child
  that can still report. For a child on another machine the relay brings since when it sleeps (`Feed::quiet`).
- `--any` counts inbox lines after the wait began, not the `read` counter, which the manager moves.

## Acting on yourself

`hive freeze`, `close`, `sleep`, `stage` and `wait` run inside the conversation they end. They queue
`hive wait-turn <pid> && hive … --now` with `tmux run-shell -b`, which outlives the window; the output is
in `cache/after-turn.log`. A turn has ended at `idle` or `shell`, **never at `waiting`**: an open prompt is
mid-turn. If the end can't be seen, nothing is killed.

`hive close --delete-worktree` refuses while children are out, and deletes only when every commit is
pushed, on its branch and on whatever is checked out there, the tree is clean, and no other Claude runs in
its session or directory.

- **Run on another conversation** (`--id`, without `--now`) it is all or nothing: those checks come before the close, and it
  refuses while that one works, waits for an answer or has work in the background. It also takes one that sleeps without a view, or was closed before.
- **Run on itself** it closes in any case, and the worktree stays when something would be lost.
- **Other branches that were made in the worktree go too, once merged** (`prune::branches_made_in`, `Merged`). Made there =
  by the worktree's own reflog, its first checkout is the moment it was created. Merged = every commit is on a remote, and a
  remote's base or main branch has them all; it fetches once when that isn't so yet. One that is only pushed, squash-merged or local stays,
  and the output names it.
