# Worktrees: create, delete, prune, git probes

Code: `common/worktree.rs` (lifecycle), `cli/worktree.rs` (commands), `common/prune.rs`,
`common/worktree_health.rs`, `common/gitcmd.rs`. Hook scripts, their variables and the metadata file:
[hooks.md](hooks.md).

A registered worktree is an entry in `worktrees.json`, keyed `{project}/{branch}`. The registered branch is
a name, not a fact: another one may be checked out there. `worktree_health` says what git says.

## Create (`hive wt new`)

- **A new branch starts from a fresh base** (`fresh_start_point`): the remote's tip when the local base is
  behind it, the local base when it has commits of its own. Offline it falls back to the base as given.
  Setting `HIVE_WT_NO_FETCH` (to anything) skips the check.
- The local base branch is **not** moved: it may be checked out in the project root, and moving the ref
  under that tree desyncs its index.
- It ends by switching the tmux client there, but only inside tmux: otherwise tmux would pick some
  attached client. `--no-switch` stays, for callers that create one on someone else's behalf.
- **Not registered is not cleaned up.** With `worktrees.json` unreadable nothing is made. When it can't be
  written after the `post-copy` hook, the worktree and its session stay, and the error names both and what
  the hooks recorded. `hive wt import <project>` registers it later, with empty metadata and the default
  type; the `post-setup` hook and the startup command have not run. Any other failure removes what was made.
- A `post-copy` hook can rename the session, so use the name `run_wt_new` returns, not a derived one.

## Delete (`hive wt delete`)

The order is: checks, `pre-delete` hook, tmux session, `git worktree remove`, branch, registry entry, its
todos, `post-delete` hook.

- **A main checkout is refused first**, before the hooks and the session kill, because git's own refusal
  would come after both. It is checked by `.git`, by git, and against every project root.
- When git can't remove the tree, the registry entry stays, but the session is already gone.
- The branch goes with `-D` when every commit is on a remote (`branch_unpushed == Some(0)`), else with `-d`,
  and stays with `--keep-branch`. `-d` alone asks "merged into the current HEAD?", which refuses a branch
  started from a tip the local base lacks.
- Without `--force` it names the Claudes running there before it asks, and refuses when `HEAD` has commits
  that no branch, tag or remote names (made on a detached `HEAD`): they would go with the worktree. Also when
  its folder is gone: git's record still names them.
- `--force` skips the question and drops uncommitted changes and unpushed commits. Automatic callers check
  first (`hive close --delete-worktree`, `why_kept`): the registered branch, `HEAD`, uncommitted changes,
  submodules (their commits are not checked, so they keep it), and other Claudes in that session or directory.
- `hive wt delete` removes the registered branch only. `hive close --delete-worktree` also removes merged branches that were
  made there ([children.md](children.md#acting-on-yourself)).

## Prune (`hive wt prune`)

Background Workflows leave agent worktrees in `<checkout>/.claude/worktrees/` and branches named
`worktree-wf_*` or `wf/*`. **Nothing that exists only here is removed**:

- An agent worktree goes only when it is clean, pushed, not locked, and unused for `--idle-hours` (24).
  Idleness matters most: the tree of a *running* reviewer is clean and pushed too. A Claude running in it in
  tmux keeps it, however idle, and so does a tmux that can't be asked.
- A branch goes only when no worktree has it checked out and every commit is on a remote.
- `git worktree remove` runs without `--force`, so a tree that changed after the plan was printed stays.
  Commits, stale records and running Claudes are looked at again after the question.
- A record whose folder is gone can be all that names a commit. Then the stale records stay, all of them,
  and the commit is printed.
- Only paths under `.claude/worktrees/` are considered. hive's own worktrees need their hooks, so they go
  through `hive wt delete`.
- The idle clock is the tree's git admin directory, which a plain `git status` would reset. Read it with
  `gitcmd::read_only`, which sets `GIT_OPTIONAL_LOCKS=0`.

## Git probes

hive runs git in directories it did not make, named by a transcript.

- **`gitcmd::read_only`** switches off `core.fsmonitor` and hooks: both run programs from the tree's own
  config. Use it for every probe.
- Whether a tree may go is asked with `prune::is_clean`: `status.showUntrackedFiles=no` in a repo's config
  hides new files from a plain `git status`, and from the check of `git worktree remove`.
- **`gitcmd::run_capped`** for anything that talks to a remote: it has a timeout and never prompts.
- `worktree_health` finds the base branch from `origin/HEAD`; it is not always `main`.
- Its cache is keyed on the git dir's `index` and `HEAD`, with a time limit, because a fetch changes
  ahead / behind and touches neither.
- It is for display, never to decide a deletion (see `CLAUDE.md`).
- `has_unreviewed_work` ignores unpushed commits on the base branch itself.

## The janus agent

`.claude/agents/janus-wt-portal.md` is installed by `hive setup` for every project. It turns a mention of a
ticket or feature into `hive wt` commands.
