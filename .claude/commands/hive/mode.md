---
description: Turn this conversation's hive mode on or off — orchestrator (hand features to shipping children), coordinator (route requests to the projects that own them), discuss (talk a feature through with the human, then offer to ship it) or ship (build to a reviewed PR, autonomously)
argument-hint: "orchestrator | coordinator | discuss | ship | off"
allowed-tools: Bash(hive mode:*)
---

Set this conversation's mode with `hive mode`.

Arguments: `$ARGUMENTS`

## What to run

Run ONE command with Bash, once:

```bash
hive mode orchestrator   # features we discuss go to `hive spawn … --ship` children
hive mode coordinator    # route each request to the project that owns it with `hive ask`
hive mode discuss        # talk the feature through here; offer ship mode when the plan is agreed
hive mode ship           # build → test → PR → review → report → remove yourself
hive mode off            # stop following a mode's protocol
```

No argument → `hive mode off` is NOT assumed: ask which mode in one line instead.

## After

- Turning a mode ON prints its protocol: read it, and follow it from now on. hive also
  reminds you of it on every prompt, and injects it again after a compact.
- Turning it OFF: stop that protocol and wait for instructions.
- Ship mode does not change Claude's permission mode by itself (that is Shift+Tab);
  `hive spawn --ship` / `--discuss` start a child in auto mode.
- In discuss mode, `hive mode ship` is run only after the human said yes to shipping.
- If it fails, show the error.
