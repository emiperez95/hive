---
description: Stop running until the conversations you spawned are done — this one sleeps from the end of the turn and is woken when they report
argument-hint: "[all | any]"
allowed-tools: Bash(hive wait:*), Bash(hive children:*), Bash(hive inbox:*)
---

Wait for spawned conversations with `hive wait`. This conversation is put to
sleep once this turn ends (its window stays, with no Claude process) and is woken, with a
`[hive report]` line telling you to run `hive inbox`, when the wait is met.

Arguments: `$ARGUMENTS`

## What to run

Run ONE command with Bash, once:

```bash
hive wait --all     # wake when EVERY child has reported or ended
hive wait --any     # wake as soon as ONE reports or ends
hive wait --reply <m_id>   # wake when the reply to a message you sent arrives
```

(`hive msg <to> --wait -- …` already waits for its own reply; no second command.)

No argument, or anything that doesn't say "any" → `--all`.

- A child that reported is done, also while it sleeps in its window.
- A child that ends without reporting (closed, exited, discarded, killed) counts as
  done; the inbox says it ended WITHOUT a report. A FROZEN child counts as still out.
- `--all` also wakes when a child asks something and waits for the answer: answer it, then
  wait again. It refuses while such a question is open.
- It refuses when there are unread reports (run `hive inbox` first), and does nothing
  when nothing is left to wait for. Show what it says.

## Rules

- Run it LAST: finish everything else you meant to do this turn first.
- After it succeeds reply with ONE short line and stop. Claude ends as soon as
  your reply does; anything after is cut off.
- If something would be lost with this process (work in the background, a draft), it stays
  awake and does not wait. Reports then reach you as usual.
- When you are woken, run `hive inbox`, then carry on (review, merge if that was the plan).
- If it fails, show the error. `hive wait --help` lists the flags.
