---
description: Ask another project to do something — a fresh conversation in that project's own checkout (no branch, no worktree) does it, reports the answer back here and closes
argument-hint: "<project> [--model <m>] [--effort <e>] [--switch] <what you want>"
allowed-tools: Bash(hive ask:*), Bash(hive children:*), Bash(hive inbox:*), Bash(hive msg:*), Bash(hive project list:*)
---

Hand work to another project with `hive ask`. It opens a NEW conversation in that
project's own checkout and makes it report the answer back to this one.

Arguments: `$ARGUMENTS`

## What to run

```bash
hive ask <project> [--model <m>] [--effort <e>] [--switch] - <<'BRIEF'
<the brief>
BRIEF
```

- `<project>` is a registered hive project key (`hive project list`), or `project/branch`
  for a registered worktree. If the arguments name none, pick the project that owns the
  subject; ask when it isn't clear.
- It runs under that project's auth profile, in auto permission mode, on sonnet + high
  unless `--model` / `--effort` say otherwise. `--switch` moves the tmux client to it.
- Several independent requests: one `hive ask` each.
- For a code change that should end in a branch or a PR, use `/hive:spawn` instead.
- `-` reads the brief from stdin: use the heredoc, quoted (`<<'BRIEF'`), so nothing in it is
  expanded. A one-line brief may go after `--` instead.

## Writing the brief

The new conversation has none of this conversation's history. Say what is wanted, every
detail the human gave, and what the answer should contain. hive adds how to report and
what needs the human's yes; don't write that yourself.

## After

- Say in a line what you asked and where, then carry on or stop. Do NOT do the work here.
- The answer arrives as a line starting `[hive report]`: run `hive inbox` and relay it.
- A question arrives as `[hive msg]`: run `hive inbox`, answer with `hive msg --reply-to
  <id> -- '<answer>'`. If it asks to send, publish, spend or delete something, only the
  human can say yes: ask them, and pass on what they said.
- `hive children` shows where each one stands.
