---
description: Hand a piece of work to a fresh conversation in a new worktree — it reports back here when done, so you can review and merge
argument-hint: "<project> <branch> [--base <branch>] [--switch] <what the work is>"
allowed-tools: Bash(hive spawn:*), Bash(hive close:*), Bash(hive children:*), Bash(hive inbox:*), Bash(hive msg:*), Bash(hive link:*)
---

Delegate work with `hive spawn`. It creates a worktree, starts a NEW conversation there
and makes it report back to this one. You are the manager: you write the brief, it does
the work, you get told when it is done.

Arguments: `$ARGUMENTS`

## What to run

```bash
hive spawn <project> <branch> [--base <branch>] [--switch] - <<'BRIEF'
<the brief>
BRIEF
```

- `<project>` is a registered hive project key (`hive project list`); `<branch>` is the
  branch and worktree to create. If the arguments name neither, use this checkout's
  project and pick a short branch name for the work.
- The base defaults to the branch checked out here (same project), so the work merges
  back into it. `--switch` moves the tmux client to the new conversation.
- `--ship` starts it in SHIP mode (auto permissions): it builds, tests, opens and reviews
  a PR, reports `PR #N`, and sleeps in its window. Use it when the arguments say
  ship / PR, or this conversation is in orchestrator mode.
- `--discuss` (never with `--ship`) starts it in DISCUSS mode (auto permissions, opus +
  high unless `--model` / `--effort`): the human talks the feature through in the child's
  window and it switches itself to ship once they agree. Use it only when asked to talk
  something through in a child; the text after `--` is just the seed of what was said so
  far. Add `--switch` so the human lands in it.
- `-` reads the brief from stdin: use the heredoc, quoted (`<<'BRIEF'`), so nothing in
  it is expanded. A one-line brief may go after `--` instead.

## Writing the brief

The new conversation is NOT a fork: it has none of this conversation's history. The
brief is everything it knows. Put in it:

- the goal, and what done looks like (how to verify it);
- the files, docs and decisions already made here that it needs — by path, not "as discussed";
- what it must not touch, and whether to push (default: commit only, no merge, no push).

hive appends the instruction to run `hive report` when finished; don't write that yourself.

## After

- Reply with the command's output in a few lines and carry on with your own work, or stop.
  Do NOT do the delegated work here.
- When the child finishes, a line starting `[hive report]` arrives as a message. Run
  `hive inbox` to read the report (branch, commits ahead, clean or not, its summary),
  review the branch, and merge if that was the plan.
- After its report it sleeps, and its row is folded away. More work goes to it with
  `hive msg <id> -- '<text>'`: it wakes with all it knows, and reports again.
- Once its work is merged, remove it in the same step: `hive close --id <id> --delete-worktree`
  (window, worktree, its branch, and merged branches made there). The human's approval of the
  merge covers that. It refuses, and closes nothing, when anything is not on a remote: after a
  local merge, push first.
- A child may ASK you something: a line starting `[hive msg]` arrives. Run `hive inbox`,
  then answer with `hive msg --reply-to <id> -- '<answer>'` (ask the human first if you
  don't know).
- When you name a conversation to the human, write it as a link: `hive link <id>` prints one.
- `hive children` lists what you spawned and where each stands — including a child that
  went idle without reporting. If the inbox says NOT CLEAN, the work isn't all committed.
- Nothing left to do until the children finish? `hive wait --all` (or `--any`) puts
  this conversation to sleep at the end of the turn and wakes it when they report (`/hive:wait`).
- For a copy of THIS conversation's context instead, use `/hive:fork`.
