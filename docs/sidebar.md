# Sidebar, attention order, Ghostty

Code: `cli/sidebar/` (`api` HTTP client, `model` rows, `render` drawing and click map, `editor` notes,
`theme`, `step` for `Ctrl+n` / `Ctrl+p`), `common/terminal.rs`, `common/ghostty.rs`. The ranking is in `serve/server.rs`.

`hive sidebar` runs in a Ghostty split **outside tmux**, so it stays put when the client changes session.

**It decides nothing.** Rows, tiers, ranks, ages, pings and marks come from the dashboard's JSON API. A
rule computed in the client would drift from `Ctrl+g` and the pages. It needs `hive web` running.

## Attention order

`tier_for` and `attention_key`, ranked once over all sessions (`rank_attention`):

1. **Blocked**: a decision is pending.
2. **Ready for review**: idle, with work in its tree.
3. **Idle**.
4. **Working**: last, because it needs nothing from you.

- Oldest first inside each tier. The order is **total** (session and window index break ties), or rows
  swap on every refresh and get mis-clicked.
- **`Ctrl+g` and the sidebar must use the same order.** The key reads `/api/active`; without a dashboard
  it must call `annotate_attention` itself, or every rank is empty and the order silently becomes
  alphabetical.
- The git probe runs **only for idle windows** of this machine. A test counts the calls.
- Unpushed commits on the base branch are not "work to review", or that project never leaves the tier.
- Skipped sessions and silent machines get no rank.
- **Held-for time** comes from `StateAges`, in the web data thread: nothing on disk records a status
  change. A first sighting is unknown, not zero, unless Claude's record says since when. A changed
  payload (another tool name) is still the same wait.
- **A ping** marks a conversation that finished a turn or began waiting on a decision, until a client
  lands on its window. Never for the window you are on, nor on a first sighting.

## Recent, and hiding what sleeps

Both answer from the server's data, so the sidebar and the phone page agree (`rank_recent`, `mark_hideable`).

- **Recent** (`R` in the header, `r`) lists one row per conversation under ACTIVE, LAST HOUR (used under 60 minutes ago,
  also when that was before midnight), LAST 24 HOURS, LAST 7 DAYS and OLDER, the last used first.
  `recent_rank` is the place and `recent_group` the heading (`RECENT_GROUPS`), by the time that
  passed: midnight moves nothing between the first three. LAST 7 DAYS ends by the dashboard machine's calendar.
- **Active is what works, or waits for something that is not a person** (`waits_for_work`): it sleeps in a `hive wait`
  or `hive msg --wait` (`⧗`), a conversation it spawned works right now, or a wakeup, a cron or a Monitor is on. One that
  waits for an answer goes by its time, whatever else it has going, and so does one with only an unsent draft.
  - **A timer counts as soon as the turn that set it ended** (`common/timers.rs`), with automatic sleep off too. `hive web`
    reads the transcript on a thread of its own, one conversation at a time, and again only after a file it read has changed. Of the subagents' files, which can be
    gigabytes, it then skips those that told nothing of a timer and are the same.
    The row leaves when the timer is cancelled, or a minute after its time if no turn began.
  - Only a timer that is **certainly** on counts. A result that can't be read keeps a Claude awake and makes nothing active, and
    so does a wakeup that was set before someone pressed Stop: that may cancel it, and no tool result says so.
  - **An active row that doesn't work says why** (`active_why`), on its second line: `1 child working`, `waiting for a report`,
    `waiting for a reply`, `wakes at 15:40`, `runs every hour at :23` (a schedule as Claude words it), `Monitor on: …`. One
    reason, the first in that order; the details have all. The server words them, and its clock gives the time. In a narrow
    split the place is cut for it.
  - Another machine's row is active only while it works: its waits are not on the wire. A child there doesn't count for an
    idle manager here either.
- Active rows are ordered by session and window alone: the `last_activity` of one that works moves with every tool call, and
  they would trade places all the time. One that works reads `now` in this view, one that waits keeps its age.
- Sleeping ones are in it by their own last use. Skipped ones are not, they keep their fold. A silent machine's
  rows go by their time, also one that was working when it was last seen.
- `recent_day` stays for sidebars from before the groups, which index a fixed list with it: **never a new value there**. It is
  0 for an active row, so that their day headings stay in one piece. The other way round, a sidebar or a page that gets no
  `recent_group` draws the day headings.
- **Hide sleeping** (`Z`, `z`) works in every view and is off by default. A line at the top says how many that view
  leaves out, and a click there shows them. The Live view names the projects that are gone from it altogether, and the
  Projects view counts the hidden ones per project.
- **`hideable` is the server's word**: asleep, no ping nobody saw, no message unread or owed a reply, and not asleep
  for one (`hive msg --wait`; a question sent without waiting shows as `?` on the one that was asked). The client only keeps the conversation that is on its screen. A sleeping row of another machine is never
  hidden: its messages are not on the wire, so whether it owes a reply can't be told here.
- The rows are left out before the list is built, so the rest reads as if they were not there: a child whose manager is
  hidden stands under its own project with its branch, and takes its own children along. A frozen child of a hidden
  manager is in the Frozen fold.
- `sidebar.json` keeps Recent beside `view` (`recent_view`), which then says `live`: an older build refuses the whole
  file for a view it can't name, and would save its defaults over the rest.
- A sidebar newer than the running dashboard gets no `recent_rank` and says to restart `hive web`; until then
  nothing is hidden either.

## Finished children

A child that reported and sleeps ([children.md](children.md#after-the-report)) is left out of every view. Under the conversation that
started it stands one dim line, `▸ 2 finished`, and a click opens and closes it.

- **The dashboard decides who is finished** (`mark_finished`, sent as `finished`: the manager's id, and its project). Not one with an
  unread message, an owed reply, a ping nobody saw or a wait, nor one that started a listed conversation that isn't finished itself. Another
  machine's rows never are: their messages and reports are not on the wire.
- **The end of the turn that reported is no ping** (`handed_in` in `mark_pings`): it is the manager's news. With a ping, no such
  row would ever be folded.
- The client keeps the one on the screen in its usual place while the fold is closed. In an open fold it stays there: a visit must
  move no row under `Ctrl+n`.
- **Where the line goes** (`model::fold_finished`): after the manager's other children. Without a row for the manager, at the end of its
  project; without that either, at the end of the list, with the project's name. A finished child of a finished child is counted
  where the line can be seen.
- The counts of live ones, tiers, projects and `N children` leave them out. "Hide sleeping" doesn't count or hide them: their fold says
  whether they show.
- What is open is in `sidebar.json` (`finished_open`), so `Ctrl+n` / `Ctrl+p` pass a closed fold and visit an open one.
- **A worktree session whose Claude ended** is folded too (`SessionView::finished`), when that child was the last conversation there.
- With an older dashboard nothing is folded. An older sidebar lists them all, as before.
- The phone page does the same in all its lists. There an open fold is not remembered, and the line for a manager without a card ends the
  Live list.

## The list

- Counts of "one conversation in this worktree" are per list, by what that list draws: such a row sits
  under its project as `⎇ branch`, without a heading of its own.
- A manager that waits (`hive wait`) sleeps in its place, with `⧗`. So does one frozen by an older hive for its wait. One frozen by hand goes to the
  Frozen fold. Children nest under their parent in the Live view, frozen ones included.
- In the Attention and Recent views, and in all of them while sleeping ones are hidden, a refresh within 2 s of the
  pointer being over the list is held, so rows don't move under it. What is hidden is not worked out anew then either:
  a click moves the focus, and the sleeping row it leaves would go at once.
- A sleeping conversation keeps its row, place and rank; its dot is gray. A row without a Claude has a gray ring, `○`. A click goes to its window, which shows the view.
- **`❯` on a row is an unsent draft** (`kept_awake.draft`), in the column of `?` and `✉`, which go first. Not on the row that is on screen.
  The details say what keeps the focused conversation awake, and when that was seen: see [conversations.md](conversations.md#asleep).
- A mode's icon is dimmed while Claude has not been told of it, or that it is off (`mode_untold` in the marks).
- The mode selector keeps the **id** it was opened on, and the todo dialog its session and pane: a switch
  behind them must not change the target.
- Notes are saved as you type and flushed when the focused conversation changes, so text never lands on
  the wrong one. `notes` (multi-line) is not `note` (one line, drawn on rows).

## `Ctrl+n` / `Ctrl+p`: the row below, the row above

`hive cycle-next` / `cycle-prev` go through the list that the sidebar shows, in its current view (`sidebar/step.rs`).

- **The order is `build_items`'s, never one of its own.** The key reads what the sidebar reads (`/api/active`, `/api/frozen`,
  `/api/projects`) and what the sidebar saved in `sidebar.json`: the view, "hide sleeping", the folds, the open projects.
  So whatever changes the list and is only in the sidebar's memory must be saved there too, or the key goes another way
  than the screen. What is not: a refresh held back while the pointer is over the list (2 s), and lists that are a poll old.
- **Several sidebars share that file**: the one that changed something last counts. Each writes it when it opens. The view of a
  sidebar that was closed since still counts.
- **Stops**: each conversation with a window, also two in one session and one that sleeps (its view is shown, nothing wakes),
  a session without a Claude where the view lists it, and rows of other machines that answer. Never one in a skipped session, in a session that another client
  shows, frozen, or in a closed project. With no other stop it says so in the status line.
- **From a place that has no row**, the step starts just above the first row of the same session, else at the heading of its
  project, else at the top. In the Live view a skipped conversation starts where it would stand; the server ranks none for the others.
- The place of the current one is looked up by its pane at each press, and going somewhere moves no row: Attention and Recent go by states
  and times of use, Live and Projects by project, and a visit changes none of these. So pressing quickly goes on and never back. (A sleeping one that is only listed because it is on screen leaves the list behind you.)
- It goes by window id, and by pane id only where two Claudes share a window. On another machine such a window is one stop.
- **No `sidebar.json`, one that can't be read, or no dashboard (or one that has just started)**: from session to session, by project (`cycle_sessions`). Also in the Projects
  view when an older build wrote the file, which doesn't say what is open.
- `Ctrl+g` goes by the attention order whatever the view, and `Ctrl+\` by the windows of the session.

## Switching the tmux client

- Use `tmux::list_clients` → `pick_client` → `switch_client_to`. A bare `switch-client` acts on the
  caller's client, and neither the sidebar nor the detached web server has one.
- `display-message -c <tty>` does **not** report that client's position; `list_clients` does.
- Control-mode clients are never picked.

## Focus is pushed

tmux's focus hooks run `hive event focus`, which posts `/api/focus-nudge`. The sidebar holds
`/api/ambient-wait?gen=N` open, answered when the counter passes N. It is a counter, not a flag, so a
nudge between two waits is not lost. A missed nudge costs at most one wait (25 s).

## The Ghostty split

- The split is found by its **terminal title** (`SIDEBAR_TITLE`): AppleScript has no other handle.
- `resize_split` takes points and the pty reports pixels, so it resizes, measures and corrects.
- Ghostty does not forward the click that focuses a split. The sidebar tracks the pointer and treats
  focus arriving just after it as a click there.
- Clicks in the list hand the keyboard back to the work split, or the next key typed lands here.
- Drawing records the click map; a dialog clears what it covers first.
- Colours are the terminal's own palette; only surfaces are mixed, from the colours it reports.
- The terminal is detected from `$HIVE_TERMINAL`, `$TERM_PROGRAM`, then the tmux client's type: inside
  tmux `$TERM_PROGRAM` says `tmux`.
- `hive setup` reads the Ghostty config and prints what is missing. It **never writes** that file.
- An open sidebar restarts itself when the hive binary is replaced.

**A program started by the terminal gets a bare environment**: no Homebrew on PATH and maybe no UTF-8
locale, and then tmux prints emoji as `_` and no session name matches. `tmux::ensure_tmux_env` fixes
both, first thing in `main`. Panes opened by `hive spread` get the caller's PATH for the same reason.

`hive spread N` opens splits that each run `hive start`, which prefers a session nobody is attached to.
`hive collapse` closes the other splits; their tmux sessions stay alive. Both rearrange tmux windows of
two or three panes and leave the rest alone.
