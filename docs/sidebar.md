# Sidebar, attention order, Ghostty

Code: `cli/sidebar/` (`api` HTTP client, `model` rows, `render` drawing and click map, `editor` notes,
`theme`), `common/terminal.rs`, `common/ghostty.rs`. The ranking is in `serve/server.rs`.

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

## The list

- Counts of "one conversation in this worktree" are per list, by what that list draws: such a row sits
  under its project as `⎇ branch`, without a heading of its own.
- A manager that waits (`hive wait`) sleeps in its place, with `⧗`. So does one frozen by an older hive for its wait. One frozen by hand goes to the
  Frozen fold. Children nest under their parent in the Live view, frozen ones included.
- In the Attention view, a refresh within 2 s of the pointer being over the list is held, so rows don't
  move under it.
- A sleeping conversation keeps its row, place and rank; its dot is gray. A row without a Claude has a gray ring, `○`. A click goes to its window, which shows the view.
- A mode's icon is dimmed while Claude has not been told of it, or that it is off (`mode_untold` in the marks).
- The mode selector keeps the **id** it was opened on, and the todo dialog its session and pane: a switch
  behind them must not change the target.
- Notes are saved as you type and flushed when the focused conversation changes, so text never lands on
  the wrong one. `notes` (multi-line) is not `note` (one line, drawn on rows).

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
