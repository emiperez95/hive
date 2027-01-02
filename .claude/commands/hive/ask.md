---
description: Ask a project (another one, or this one) to do something — a fresh conversation in its own checkout (no branch, no worktree) does it, reports the answer back here and sleeps until it is needed again
argument-hint: "<project> [--plan | --plan-mode] [--model <m>] [--effort <e>] [--switch] <what you want>"
allowed-tools: Bash(hive ask:*), Bash(hive children:*), Bash(hive inbox:*), Bash(hive msg:*), Bash(hive link:*), Bash(hive project list:*)
---

Hand work to a project with `hive ask`: another one, or the one you are in. It opens a
NEW conversation in that project's own checkout and makes it report the answer back here.

Arguments: `$ARGUMENTS`

## What to run

```bash
hive ask <project> [--plan | --plan-mode] [--model <m>] [--effort <e>] [--switch] - <<'BRIEF'
<the brief>
BRIEF
```

- `<project>` is a registered hive project key (`hive project list`), or `project/branch`
  for a registered worktree. If the arguments name none, pick the project that owns the
  subject; ask when it isn't clear. Work no project owns goes to this one.
  `<project>@<remote>` asks a project registered on another machine (`hive remote list`),
  over ssh; its answer and questions come back here the same way.
- `--plan` when the human wants to review first: it looks, sends its plan here and does
  nothing until their yes. `--plan-mode` for risky work (clean-ups, deletions, purchases):
  Claude itself blocks it until the human approves the plan in its own window.
- It runs under that project's auth profile, in auto permission mode, on sonnet + low
  unless `--model` / `--effort` say otherwise. `--switch` moves the tmux client to it.
- Several independent requests: one `hive ask` each. Never two that edit the same files at
  once: they share the checkout. Run them one after the other.
- For a code change that should end in a branch or a PR, use `/hive:spawn` instead.
- If it refuses because Claude doesn't trust the folder yet, tell the human what it says.
  Never accept that question, or any prompt in another window, for them.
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
- A plan arrives as a message that starts with `PLAN:`. Show it to the human, whole or as a
  short version that leaves out no action and offers the full text, and ask. Never approve
  it yourself: answer with exactly what they said, changes included. `PLAN WAITING:` means
  that they approve in the child's window: tell them which.
- When you name a conversation to the human, write it as a link: `hive link <id>` prints one.
- `hive children` shows where each one stands.
- After its report it sleeps in its window, and closes by itself when it was not used for a
  day. A follow-up goes to it with `hive msg <id> -- '<text>'`: it wakes with all it knows and
  reports again. When it is closed by then, `hive msg` says that the message was only filed:
  ask anew with `/hive:ask`.
