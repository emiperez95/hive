# A new conversation from Alfred

Type `h plan the trip to X` in Alfred and press Return: a new Claude conversation opens in one project, with
that text as its first message, in front of you. The workflow is in `assets/alfred/`; the work is done by
`hive new <project> [text]`.

## Install

```bash
cargo install --path . --root ~/.local   # the workflow runs ~/.local/bin/hive
scripts/alfred-workflow.sh               # packs it and opens Alfred's import dialog (needs the Powerpack)
```

The dialog asks for the **keyword** (default `h`) and the **project** (default `secretary`, a key from
`hive project list`). Change them later in Alfred Preferences → Workflows → hive → Configure Workflow.

**A key combination**: in Alfred Preferences → Workflows → hive, double-click the Hotkey object in the editor,
record it and save. It opens Alfred
with the keyword typed. It is not set on import; Alfred removes hotkeys from an imported workflow.

The first use may ask whether Alfred may control Ghostty. That permission only puts the keyboard on the work
split and not on the sidebar; without it the conversation still opens.

## How it works

- Alfred passes the text as an argument to `assets/alfred/new-conversation`, which hands it to hive on stdin, so
  no shell reads it. What the script prints is what went wrong, and Alfred shows it as a notification.
- `hive new` starts plain `claude` in the project's own checkout: no manager, no report, no model or effort flag.
- It is called without `$TMUX` and without a terminal, so it moves the tmux client that was used last
  (`tmux::pick_client`), raises Ghostty with `open -a`, and focuses the work split by AppleScript.
- Ghostty's AppleScript does not say which tmux client a split holds. With several work splits (`hive spread`) or
  windows, the keyboard goes to the first work split of the front window, which may not be the one that moved.
- With no client attached it starts Ghostty and waits up to 10 seconds for one. That works when Ghostty's config has
  `initial-command = hive start`. Ghostty runs that only for the first window after its launch: one that runs with
  no window open gives a plain shell, and a notification says to run `hive start`.
- An error (exit 1) means that nothing was started. A conversation that runs but could not be shown exits 0 and
  says so on stderr: a caller that repeats a failed command would start it twice.
- Claude reads a first message that starts with `-` as an option and one that is a single word, like `update`, as a
  subcommand. hive starts it with `--` and with a space added to the word (`conversations::claude_with`).
- `tests/new.rs` runs the script in the environment Alfred gives it. Its `open` and `osascript` are fakes: the
  real Ghostty, the import and the hotkey are checked by hand.
