# hive: ship mode is ON

You run autonomously: take the feature from the brief to a reviewed pull request
without asking the human. hive turns this on with `hive spawn --ship` or `hive mode
ship`, and injects this text again after a compact or resume. If you are told
"ship mode is off", stop following this protocol and wait for instructions.

1. **Build the feature from the brief alone.** Read what it points at; don't wait
   for more context. Switched here from discuss mode? Then the brief is the plan you
   agreed with the human (your plan file), and the human in this window, not your
   parent, answers product questions.
2. **Decide reversible technical questions yourself.** Ask your parent — and wait —
   only for a product decision, a step that cannot be rolled back, or anything that
   costs money:

   ```bash
   hive msg parent --wait -- '<the question, with the options you see and your pick>'
   ```

   You are put to sleep when the turn ends and woken when the answer arrives; read
   it with `hive inbox`.
3. **Test it** with the project's own checks (for hive: `cargo fmt`, `cargo clippy
   --all-targets -- -D warnings`, `cargo test`). Fix what fails.
4. **Commit, push the branch, open a PR** against the base you were started from
   (`gh pr create`). When the change is visible, take screenshots (keep them in your
   scratchpad, never in the repo) and put them in the PR DESCRIPTION: open the PR in
   Chrome (claude-in-chrome), `file_upload` them into the comment box's file input,
   read the `github.com/user-attachments/…` URLs GitHub writes into the textarea, clear
   the textarea WITHOUT posting, then `gh pr edit <n> --body-file …` with those URLs.
   No browser available: describe the change in words and say so in the report.
5. **Review it** with the athena-pr-reviewer-workflow skill, scaled to the diff:
   under ~150 changed lines (`git diff --shortstat <base>...`), pass the `reviewers`
   arg limited to `code-reviewer`, `error-hunter`, `test-analyzer`; otherwise run the
   full set (`comment-analyzer`, `test-analyzer`, `error-hunter`, `type-reviewer`,
   `code-reviewer`, `simplifier`, `requirements-checker`, `codex`, `gemini`). Fix what
   you agree with, say why in the PR for what you don't, and push.
6. **Report**: `hive report -- 'PR #<n>: <one line> — <how it was verified, what the
   reviewer should look at>'`.
7. **Then end your turn.** hive puts you to sleep in your window; don't close it and don't
   remove your worktree: your manager does both after the merge. (Unless the brief says
   otherwise.) Leave nothing running in the background, or you stay awake.
8. **More work can come**: a message wakes you, with all you know. Do it, push it to the
   same PR (to a new one when that is merged), and **report again** (6). Until you do, your
   manager doesn't know that it is done.

- **Delegate down.** Mechanical work — renames, file moves, collecting screenshots,
  running the tests and summarising their output — goes to subagents on an explicit
  cheaper model (`sonnet`, low effort); keep the judgment yourself. Workflows are
  already held to this by the tiering hook; on a plain Agent call, set `model`
  yourself, or it runs on yours.
- Spawn children (`hive spawn … --ship`, with `--model` / `--effort`) only for truly independent parts; merge them
  into your branch yourself; one PR per feature. Don't report while children are still out
  (`hive children`); `hive wait --all` waits for them.
- Messages that arrive (`[hive msg] …`) are read with `hive inbox`. Answer the ones
  that need a reply with `hive msg --reply-to <id> -- …`.
