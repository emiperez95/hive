# Messages between conversations, and the conversation modes

Product decisions taken 2026-12-13/14 in the "Main" manager conversation. This is the
spec for the `messages` build (v1) and the list of what comes after (v2). The SDK remake
may change every implementation detail here; it should not change the product.

## Why

A manager conversation hands features to children (`hive spawn`). Today a child can only
talk back once, at the end (`hive report`). What is missing:

- a child that hits a product question, an irreversible step or a cost has no way to ask
  and wait for the answer;
- a manager cannot send a child anything after the brief;
- nothing marks which conversations run autonomously, or what they owe each other.

The answer is ONE primitive, a message with an id, rather than separate ask / answer
commands. A message can need a reply or not; a reply names the message it answers.

## The message

```json
{"id": "m_7f3a2c", "kind": "msg", "from": "<conv id | hive>", "to": "<conv id>",
 "thread": "m_7f3a2c", "reply_to": null, "reply_needed": true,
 "body": "…", "at": "RFC3339"}
```

- Stored in the existing inbox, `~/.hive/cache/inbox/<to>.jsonl`, one `O_APPEND` line per
  message. Today's report lines (`Report`) must keep loading: read them as `kind: report`
  (their git facts stay attached). Hive's own "ended without reporting" entries are
  `kind: ended`, `from: hive`.
- `thread` = the id of the first message of the exchange. A reply inherits it; a forward
  up the chain (escalation) passes `--thread` explicitly.
- **"Owed" is derived, never stored**: a message with `reply_needed` and no message in
  the recipient's sent replies with `reply_to` = its id, unless its own sender closed it with
  such a reply. (Where replies are looked up is
  an implementation choice: the sender's inbox holds the reply, so the recipient's
  outbox, or a scan of the sender's inbox, both work. Keep it derived.)

## Commands

```
hive msg <to> [--reply-needed] [--wait] [--thread <id>] -- <text>   # `-` = text on stdin; prints the id
hive msg --reply-to <id> [--wait] -- <text>                          # to = the original sender (your own question: whoever was asked)
hive inbox [--all] [--peek]                                          # adds "owed replies" section
hive wait --reply <id>                                               # new wait mode, beside --all / --any
hive mode <orchestrator|coordinator|discuss|ship|off> [--id <conv>]
hive ask <project[/branch]>[@remote] [--plan | --plan-mode] [--model m] [--effort e] [--from id] [--switch] -- <brief>   # see task / coordinator
hive close [--id <conv>] --delete-worktree                           # deferred like close; for another one: at once, or not at all
```

- `--wait` = `--reply-needed` plus freeze at the end of the turn until the reply lands
  (it is `hive wait --reply <id>` deferred, same two-step as `hive wait`).
- `hive report` stays, as a shorthand: a message to `parent` with the git facts. Its
  observable behaviour must not change (children report exactly as today).
- **`--reply-to` with the id of a question you sent yourself** settles it: it goes to whoever was asked, and
  they no longer owe a reply. For a child whose question the human answered in its own window.
- **Addresses** (v1): full id, short id, `parent`, `child:<branch>`, `child:<project>` (one started by `hive ask`). Resolved and
  validated like every other id (`resolve_id`); the inbox file name is only ever a full id.
- `hive close --delete-worktree`, run on itself: after the turn ends, close the window, then
  `hive wt delete` the worktree — **only if nothing exists only there and no other Claude runs there**
  (see [children.md](children.md), "Acting on yourself"), else close only and say why in
  `after-turn.log`. Refuses while the conversation has children still out. With `--id` of another conversation it
  runs at once, and closes nothing when the worktree has to stay.

## Delivery

| Recipient | v1 | v2 |
|---|---|---|
| running (busy) | today's `hive deliver`: typed pointer, gate, receipt | Stop hook (`decision: block`, reason = the pointer) — measure first |
| idle | typed pointer | same |
| frozen, waiting on this reply (`Wait::Reply`) | `wake_if_due` thaws it; pointer is its next message | same |
| frozen / closed, not waiting | filed, and `hive msg` says that nobody reads it for now (`reports::only_filed`); announced on thaw / reopen (today) | headless turn: `claude --resume <id> -p … --permission-mode auto`, never while it has a window |

- The pointer is one line, the body stays in the inbox (typed input is cut at ~1 KB):
  `[hive msg] from hive/messages (reply needed): "<first 80 chars>" — run hive inbox`.
- Same locks as reports: `<id>.lock` for the waiter, `<id>.wake.lock` for freeze / wake /
  typing. A reply wakes only an `armed` `Wait::Reply` for that id.

## Escalation

A child decides alone anything reversible and technical. It asks (`hive msg parent
--reply-needed --wait`) for: product decisions, anything that cannot be rolled back,
anything that costs money. The parent:

1. answers from what it knows (often context the brief did not carry) → `--reply-to`;
2. else, if it is the conversation the human is talking to, asks the human in its own chat;
3. else forwards up: `hive msg parent --reply-needed --wait --thread <thread> -- …`, and
   replies down when the answer comes.

v2 adds the `user` address (notification + board Waiting with the question as note).

## Modes

`mode` is a TOP-LEVEL overlay field (`orchestrator | coordinator | discuss | ship | task`, absent = none) — not nested,
since an older running hive drops unknown fields below that level (`ConversationOverlay.extra`).

- **Loaded by the hook**, for every mode, so they can be toggled: hive's
  `UserPromptSubmit` hook injects `~/.hive/modes/<mode>.md` (installed by `hive setup`,
  source in the repo) as `additionalContext` when the mode changed since last injection
  and after a compact / resume (`SessionStart` source `compact` / `resume`); other turns a
  one-line reminder. Turning a mode off injects once: "<mode> mode is off: stop that
  protocol and wait for instructions". Record what was injected
  (`mode_injected`) so the hook stays cheap. The hook must stay fast (it is on every prompt).
- `--append-system-prompt` is NOT used: it is fixed for the process, so ship could not be
  turned off.
- **A fork has no mode.** Its history holds the source's protocol, so its first message says that the
  source's mode is off in the fork (`modes::fork_notice`). Said only when the source has a mode, or was
  told one that has not been called off yet (`mode_injected`). A mode set on the fork later comes whole.
- **`/clear` keeps the mode**: the new conversation in the window gets it, with the whole protocol.
  - The old id comes from Claude: `SessionEnd` with reason `clear` leaves it in `cache/cleared/<pid>.json`,
    and `SessionStart` with source `clear` of the same process (`CLAUDE_PID`) takes it. A missing note, or
    one older than a minute, carries nothing: a wrong mode is worse than none.
  - **Orchestrator and coordinator always. Ship and discuss only when nobody spawned the conversation;
    task never.** A child's brief goes with the context and `reports_to` stays on the old id, so the
    protocol would have the new one build without a brief and report to a manager it doesn't have. An
    orchestrator's own children stay with the old id too: their reports go to the conversation left behind.
  - The conversation left behind keeps its own `mode`: it is what that one was told, and a resume brings
    the protocol back whole.
  - A mode chosen for the new conversation wins, before its first prompt too: only one with no mode and
    nothing injected takes the old one's.
- **Not told yet**: until the hook has sent a change, the views draw the mode's icon dimmed and say "not
  told yet" where the mode is spelled out; after turning a mode off, that mode's icon and "off". It is
  `modes::untold`, by the hook's own rule, sent as `mode_untold` beside `mode`. A child in its first
  minutes (`STARTING_SECS`) is not marked: its first hook delivers the mode.
- `hive spawn --ship` sets `mode: ship` before Claude starts and launches with
  `--permission-mode auto`. Turning ship off does not leave auto mode (that is Claude's
  Shift+Tab).
- `hive spawn --ship` **requires `--model` and `--effort`** (optional without `--ship`).
  Without them it refuses, and the error carries the rubric — the refusal is the
  teaching channel, as in the workflow-model-tiering hook's denial. The rubric itself
  lives in `assets/modes/orchestrator.md` (and `SHIP_TIER_RUBRIC`, which a test holds to
  it). Effort is one of `low | medium | high | xhigh | max` (clap rejects anything else);
  the model is any name `claude --model` takes, Bedrock / Vertex ids included, except
  that a ship child refuses haiku: the child is the judgment layer (minor vs escalate,
  which review findings are real), so the floor is sonnet. The floor holds for the
  model that RUNS: a project startup command that sets `--model haiku` refuses too,
  before the worktree is made. Both are passed to `claude`; a `--model` / `--effort` the
  project's startup command sets is kept (read quote-aware, so flag text inside another
  option's value doesn't count), and `hive spawn` says so. What runs is recorded as
  top-level `model` / `effort` overlay fields before Claude starts; `hive children`
  shows it, and a thaw or resume replays it (`registry::tier_flags`), so a ship child
  frozen on `hive msg --wait` comes back on the same model.

### discuss — talk it through in the child, then ship (added after v1)

An orchestrator hands work to a ship child through a brief, and whatever the brief
leaves out is lost. `discuss` is for a feature the human wants to TALK through first:
they discuss it in the child's own window, and the child, which then holds the whole
context, becomes the ship child.

- `hive spawn <project> <branch> --discuss -- <seed>` sets `mode: discuss` before Claude
  starts and launches with `--permission-mode auto` (same rule as ship: unless the
  project's startup command picks a mode) — auto so it can explore and try things
  freely while discussing. `--ship` and `--discuss` exclude each other (clap).
- **No tier needed**: it defaults to opus + high (`DISCUSS_MODEL` / `DISCUSS_EFFORT`);
  `--model` / `--effort` override, with ship's validation, ship's floor (haiku refused,
  also when the project's startup sets it — the child ships later) and the same
  `model` / `effort` overlay fields.
- **The switch is the child running `hive mode ship` itself**, which prints the ship
  protocol and records it injected. It must OFFER it ("Plan's agreed — want me to
  switch to ship mode and take it to a PR?") and wait for an explicit yes; on a no it
  stays in discuss. The human may also close it without shipping: the manager gets the
  usual "ended without a report" entry.
- `discuss.md`: ask the human in this window, not the parent; explore and prototype in
  the worktree (commits fine, no PR, no push needed); keep a written plan and restate
  it when settled; offer the switch; the model and permission mode can't be changed by
  the child (the human can `/model` it down before saying yes to a small plan).
- The brief's footer for a discuss child says the same in short, and that the text
  above it is a seed, not a brief to build from.
- **On disk, `discuss` is written as `mode_ext`, not `mode`.** A build from before it
  (an old `hive web` still running) fails the whole of `conversations.json` on a
  variant it can't name, reads it as empty, and saves that. Such a build carries
  `mode_ext` through `extra` untouched and simply sees no mode. `load_from` folds it
  back into `mode`, `save_to` moves it out, and from this build on an unknown mode
  reads as none (`lenient_mode`, on the wire's `ConvMarks` too) and an unknown
  `mode_ext` is kept as read. A future mode goes the same way
  (`Mode::read_by_older_builds`). Not covered, so restart them on upgrade: a sidebar
  from before discuss fails `/api/active` once a discuss conversation is listed, and
  an old `hive web` setting a discuss conversation's mode off leaves `mode_ext`
  behind (it reads as discuss again).
- Leaving for ship: the plan file is never committed and is deleted before the report
  (an untracked file keeps the worktree after the merge), and `ship.md` says
  that a conversation that came from discuss builds from the agreed plan and asks
  the human in its window.
- Icon `✎` (one cell; magenta in the sidebar, purple on the pages). In the selector it
  comes before ship, the way a conversation moves.

### coordinator and task — asking a project (`hive ask`)

A manager conversation sends a request to the project that owns the subject and gets an
answer back, with no branch or worktree: for areas that are files and notes, not code.

- `hive ask <project>` starts a fresh conversation in the project's own checkout, in `task`
  mode, reporting to the asker. It runs under the TARGET's auth profile (crossing profiles is
  allowed on purpose), sonnet + low by default, `--permission-mode auto`.
- `task.md`: read the project's docs, do the brief, save what lasts in the project's files,
  report with the answer itself. Then it sleeps, and closes after a day without use
  ([children.md](children.md#after-the-report)). Code is changed right there too; a
  worktree and a ship child only when that project's CLAUDE.md asks for that flow.
- `--plan`: it sends its plan to the manager as a question that starts with `PLAN:`, the manager
  shows it to the human and passes their words back. `--plan-mode`: Claude's own plan mode, for
  risky work; the human approves in the child's window, and the manager is told that a plan waits
  there (`PLAN WAITING:`). Either yes is for exactly what the plan lists
  ([children.md](children.md#ask)).
- A folder Claude doesn't trust yet under the target's profile: nothing starts, and the human
  is told to open Claude there once. Another asked child still out in the same checkout: a note.
- `coordinator.md`: route by the map in its own project's CLAUDE.md; answer from an area's
  files when they already hold it; else `hive ask` (never `hive spawn`; its own project for
  work no area owns), fresh by default, never two on the same files, in parallel when
  independent; one combined answer; `hive wait` only when nothing is open with the human.
- **The permission limits are in both**: free to look things up and edit the area's own files;
  the human's yes, through the manager, for what leaves the machine, spends money or deletes.
  The manager never gives that yes itself, nor the yes to a plan.
- **The report has no git facts**: the checkout is shared and what is dirty there may be
  someone else's. The inbox says so instead.
- `hive close --delete-worktree` refuses for such a child, whatever its mode.
- Icons `❖` coordinator, `⚑` task. `task` is not a choice in the mode selector, which lists it
  only for a conversation already in it. Both are written as `mode_ext`, like discuss.

### ship.md — the protocol (draft; the build writes the final text)

1. Build the feature from the brief alone.
2. Decide reversible technical questions yourself. Ask the parent (`--reply-needed
   --wait`) for product decisions, irreversible steps and anything with a cost.
3. Test it (`cargo test`, clippy, fmt for hive; the project's own checks elsewhere).
4. Commit, push the branch, open a PR. Screenshots when the change is visible go in
   the PR description, never in the repo: uploaded through the PR page's comment box in
   Chrome (claude-in-chrome `file_upload`), the `user-attachments` URLs copied into the
   body with `gh pr edit`, the comment box cleared unposted.
5. Review with the athena-pr-reviewer-workflow skill, scaled to the diff: under ~150
   changed lines, `reviewers` limited to code-reviewer, error-hunter, test-analyzer;
   otherwise the full set. Fix what you agree with, say why for what you don't; push.
6. `hive report -- PR #N: <one line> …`.
7. End the turn: hive puts it to sleep. More work wakes it, and it reports again. (Until 0.1.210 it removed itself with
   `hive close --delete-worktree`; now its manager does, with the merge.)
- Delegate down: mechanical work (renames, file moves, screenshots, running and
  summarising tests) goes to subagents with an explicit cheaper `model` (sonnet, low);
  the judgment stays with the child.
- Spawn children only for truly independent parts; merge them into your branch yourself;
  one PR per feature. Never report while your children are out.

### orchestrator.md (draft)

Features we have discussed go to `hive spawn <project> <branch> --ship --model <m>
--effort <e> -- <brief>`, the model and effort picked from the rubric above; the
brief carries everything from the discussion the child needs. Answer children's questions
from what you know; ask the human when you can't. Use `hive wait --any` ONLY when every
topic the human raised here is settled or handed off and no question to them is open;
when unsure, stay. Review and merge reported PRs only when the human says so; that yes also covers
`hive close --id <child> --delete-worktree` right after the merge.
`--discuss` instead of `--ship` only when the human asks to talk a feature through in a
child; that child needs no brief beyond the seed of what was said so far.

### Toggles

| Surface | How |
|---|---|
| inside | `/hive:mode orchestrator`, `/hive:mode coordinator`, `/hive:mode discuss`, `/hive:mode off` (command installed by `hive setup`) |
| CLI | `hive mode <m> [--id]` |
| TUI | `o` opens the mode selector (not in Browse: letters are query text) |
| sidebar | click the mode in Details, or `o` on a row (same selector) |
| web / board | info sheet, Mode row (same choices); card menu "Mode ▸" |

## Nesting

- Children may spawn children. **Depth cap 2** (manager → child → grandchild): `hive
  spawn` refuses beyond it and says why. A grandchild's base is its parent's branch
  (already the default).

## Marks (sidebar first; TUI, web, board follow)

```
🐝 hive
 ◆ Main                       ?   2m ●
   ↳ ⇡ messages               ✉  now ●
   ↳ ⇡ wake-docs                  5m ●
   ↳ ⇡ remote-auth  v1 API?   ⧗  12m
   Fix sidebar width              1h ●
   ⎇ old-experiment               3d ●
```

- **`↳` = spawned by the row above** (`reports_to`). A child stays under its parent
  whatever its state — frozen ones too, out of the Frozen fold. Grandchildren indent once
  more; deeper is drawn at level 2 with `↰ <parent>` on the detail line. A child in
  another project nests under its manager with its project icon, and its own project
  lists it with `↰ <parent>`.
- **Child rows have no `⎇`**: the arrow implies the worktree; the branch is the title.
  `⎇` stays for one-conversation worktrees nobody spawned.
- **Left icon = mode**: `◆` orchestrator, `❖` coordinator, `✎` discuss (magenta), `⇡` ship (blue),
  `⚑` task (dim), blank otherwise.
- **One message mark, fixed column before the age**, priority `?` > `✉` > `⧗`:
  `?` yellow owes a reply · `✉` unread · `⧗` dim frozen by its own armed wait (`--reply`, `--any` or `--all`). A frozen
  waiting child shows its question as the note.
- **A conversation frozen by its own wait stays where it was** (`marks.waiting`: `any` /
  `all` / `reply`, armed waits only): in the Live list, in its project group, children
  still under it, not in the Frozen fold. `⧗` replaces the 💤, the row is dimmed, and a
  second line says what it waits for. Click thaws it, which ends the wait. Frozen by
  hand → the fold, as before.
- An owed reply puts the row in the BLOCKED attention tier only when it is owed to the
  human (v2 `user` address). A child's question to its manager is the manager agent's job.
- Attention view has no tree: the detail line gets `↰ <parent>`.
- Details: `Mode ◆ orchestrator [change]`, owed / unread messages with the first owed
  question quoted, children count and how many wait on a reply.
- The sidebar decides nothing: mode, marks, parent and depth come from the API
  (`/api/active` rows), computed in Rust.

## Measured during the build (Claude Code 2.1.346, isolated tmux server)

**Stop hook `decision: block` with a reason** — a project-local Stop hook that blocks
once (`stop_hook_active` false) with `[hive msg] test pointer: reply with the word PONG`.

- The reason is delivered as the model's **next input in the same turn** (same
  `prompt_id`); it answered PONG. The model sees it as hook output wrapped in a system
  reminder, not as a user message.
- **In the transcript** three times: a `type:"user"` row with `isMeta:true`,
  `hookText:true` and content `Stop hook feedback:\n<reason>`; an `attachment` row
  (`hook_blocking_error`) with the reason and the command; a `system` row
  (`stop_hook_summary`, `hookErrors: [<reason>]`). A receipt can look for the reason.
- **No loop** when the hook checks `stop_hook_active`: the second Stop arrives with it
  `true` (and `last_assistant_message`), and is allowed. A hook that ALWAYS blocks ran
  13 times in one turn; Claude Code then ended the turn itself: "A hook blocked the turn
  from ending 9 consecutive times — overriding and ending turn" (cap:
  `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP`).
- Stop's stdin also carries `background_tasks` and `transcript_path`.
- → v2 Stop-hook delivery is viable for a BUSY recipient: block once with the pointer
  when the inbox has something unannounced, never when `stop_hook_active`.

**Claude Code's own `SendMessage` / `ListAgents` between local sessions** — the tools
exist in an interactive session (`CLAUDE_CODE_MESSAGING_SOCKET` per process).

- `ListAgents` lists the live interactive sessions **of the same profile** on this
  machine (rows like `name [ref] · idle · tmux m1:@1.%1`); the `~/.claude-work` ones
  were not listed.
- To an **idle** recipient: `success:true`, and the recipient started a turn by itself
  within about a second. Its transcript row is `type:"user"`, `isMeta:true`,
  `turnOrigin:"peer"`, with a verified `origin` (peer pid, name) and the text wrapped
  in a `cross-session-message` tag.
- To a **closed** recipient (frozen is the same: no process): `success:false`, "No
  agent named … is reachable" — by name or by session UUID. Nothing is queued, nothing
  resumed.
- → Not hive's transport: live-to-live only, one profile, a hard failure for anything
  frozen or closed, addressed by an auto-generated name. hive keeps its own inbox; the
  peer socket could at most replace the TYPED pointer for a live same-profile recipient.

**`claude --resume <id> -p …`** — `-p "remember the word kiwi" --output-format json`
gave session `ae7fd980-…`; `--resume ae7fd980-… -p "…the word?" --output-format json`
returned the **same session_id**, answered "kiwi", and appended to the **same .jsonl**
(39 → 60 lines, every row with that sessionId). No new conversation without
`--fork-session`. → a v2 headless reply lands in the conversation itself.

## What v1 built, and where it differs from the text above

- **One inbox line type** (`reports::Report`): reports, ended entries and messages, so
  the `notified` / `read` counters keep indexing lines. New lines are written with the
  spec's names (`from`, `body`, `kind`, `id`); old lines (`child`, `summary`, no kind)
  read as `kind: report` (or `ended` when they carry `ended`).
- **An `ended` entry keeps the CHILD as `from`** rather than `hive`: the entry is about
  that child, and the pointer and `hive inbox` name it.
- **"Owed" is read from an outbox**: every message sent is also appended to
  `inbox/<sender>.sent.jsonl`. Owed = a `reply_needed` message in my inbox with no line
  in my outbox whose `reply_to` is its id, and none from its own sender in my inbox. `hive wait --reply <id>` checks the id is in
  the outbox, and is met when my inbox holds a line with `reply_to` = id.
- Message ids are `m_` + 8 hex characters.
- **The ship child's brief** says it runs in ship mode and names `ship.md`; the
  protocol itself arrives through the hook (`SessionStart` at startup, then the first
  prompt). A plain child's brief now also says how to ask (`hive msg parent --wait`).
- **TUI `o`** is on the Active list (and footer); in the conversation detail `o` already
  focuses Chrome tabs, so it is not rebound there.
- **Web / board**: both set the mode through `POST /api/mode` (an overlay write: the
  gate refuses it for a conversation on another machine, like `/api/stage`). The phone
  page's info sheet has a `Mode  None | ◆ Orchestrator | ✎ Discuss | ⇡ Ship` row; for a remote row
  it is disabled and marks no choice, since another machine's mode is not on the wire
  (its marks are computed there, and `/api/board` gives a remote card none). The board card's menu has `Mode ▸`, which opens the choices in
  place of the menu, the current one checked. `/api/board` cards carry `mode`.
- **The mode icon** (`◆` / `✎` / `⇡`) is drawn before the title on every surface but the TUI:
  the sidebar, the board card, and the phone's Attention, Live (conversation
  rows, frozen items) and Projects rows. The other marks (`↳`, `? ✉ ⧗`) come with `/api/active` and
  `/api/frozen` too (`marks`): the sidebar and the phone page draw them ([web.md](web.md#the-pages)), the board doesn't.
- **Sidebar**: children nest in the Live view (frozen children pulled out of the Frozen
  fold); the Projects view does not nest, and a child in another project is drawn under
  its manager without `↰ <parent>` on its own project's list.

## v2 (noted, not built)

Stop-hook delivery · headless replies · `user` address · messages between ANY two
conversations on different machines (a manager and the child it asked on another machine
already talk, over ssh: [remote-view.md](remote-view.md#asking-a-project-there)) · any process as sender · cap / cost guard on headless
wakes · SDK: native `msg` tool, permission callback for escalation, one shared MCP host
instead of one per conversation (memory).
