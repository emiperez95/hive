//! Leftovers that Claude's background Workflows leave in a repo, and the rules for
//! deciding which are safe to remove.
//!
//! A Workflow gives each agent its own git worktree under
//! `<checkout>/.claude/worktrees/wf_*`, on a branch named `worktree-wf_*`. The harness
//! removes the folder when an agent finishes cleanly, but never the branch — and an
//! agent that ran `git checkout -b` inside its worktree leaves that branch too.
//! Measured on avateen after two months: 177 `worktree-wf_*` branches (173 merged)
//! and 3 worktree folders holding 2.7 GB.
//!
//! None of this is hive's: hive's own `wt delete` removes its worktree and branch.
//! But hive knows every project root, so it is the one place that can sweep them all.
//!
//! The rule is **nothing that exists only here is removed**. A worktree goes only
//! when it is clean, every commit it holds is on a remote, and git hasn't touched it
//! for a while (a running workflow's tree is clean and pushed too — idleness is what
//! tells the two apart), and no Claude in tmux runs in it. The record of a worktree whose
//! folder is gone goes only when something else names its commits. A branch goes only when no worktree has it checked out and
//! every commit on it is on a remote.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// `worktree-wf_*` is what the Workflow harness names its agent worktrees' branches;
/// `wf/*` is the namespace workflow agents are told to use when they truly need a
/// local branch of their own (global CLAUDE.md), so those are swept by default too.
pub const DEFAULT_BRANCH_PATTERNS: &[&str] = &["worktree-wf_*", "wf/*"];

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: String,
    /// The commit checked out.
    pub head: String,
    /// Short branch name; `None` when detached.
    pub branch: Option<String>,
    pub locked: bool,
    /// git already knows the folder is gone; `git worktree prune` drops the record.
    pub prunable: bool,
}

/// Parse `git worktree list --porcelain`: blank-line separated records of
/// `key value` lines, with `locked` / `prunable` / `detached` as bare or valued flags.
pub fn parse_worktree_porcelain(out: &str) -> Vec<GitWorktree> {
    let mut all = Vec::new();
    let mut cur: Option<GitWorktree> = None;
    for line in out.lines() {
        let (key, val) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                all.extend(cur.take());
                cur = Some(GitWorktree {
                    path: val.to_string(),
                    head: String::new(),
                    branch: None,
                    locked: false,
                    prunable: false,
                });
            }
            "HEAD" => cur.iter_mut().for_each(|w| w.head = val.to_string()),
            "branch" => {
                if let Some(w) = cur.as_mut() {
                    w.branch = Some(val.strip_prefix("refs/heads/").unwrap_or(val).to_string());
                }
            }
            "locked" => cur.iter_mut().for_each(|w| w.locked = true),
            "prunable" => cur.iter_mut().for_each(|w| w.prunable = true),
            _ => {}
        }
    }
    all.extend(cur);
    all
}

/// A worktree the Workflow harness created — the only kind prune ever removes.
/// Hive's own worktrees are left to `hive wt delete`, which runs their hooks.
pub fn is_agent_worktree(path: &str) -> bool {
    path.contains("/.claude/worktrees/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Remove,
    Keep(String),
}

/// What the worktree holds, gathered from git.
#[derive(Debug, Clone, Default)]
pub struct WorktreeFacts {
    pub locked: bool,
    /// A Claude runs in it, however long ago git last did; `None` when tmux couldn't say.
    pub in_use: Option<bool>,
    /// Tracked changes or untracked files (ignored files don't count).
    pub dirty: bool,
    /// Commits on HEAD that no remote has; `None` when git couldn't say.
    pub unpushed: Option<usize>,
    /// Time since git last touched this worktree; `None` when it can't be read,
    /// which is treated as recent.
    pub idle: Option<Duration>,
}

pub fn worktree_verdict(f: &WorktreeFacts, min_idle: Duration) -> Verdict {
    if f.locked {
        return Verdict::Keep("locked".into());
    }
    match f.in_use {
        Some(false) => {}
        Some(true) => return Verdict::Keep("a Claude is running in it".into()),
        None => return Verdict::Keep("can't tell whether a Claude runs in it".into()),
    }
    if f.dirty {
        return Verdict::Keep("uncommitted changes".into());
    }
    if let Some(reason) = unpushed_reason(f.unpushed) {
        return Verdict::Keep(reason);
    }
    match f.idle {
        Some(idle) if idle >= min_idle => Verdict::Remove,
        Some(idle) => Verdict::Keep(format!("used {} ago — may be running", human(idle))),
        None => Verdict::Keep("can't tell when it was last used".into()),
    }
}

/// A branch is removable when nothing has it checked out and no commit on it is
/// missing from every remote — then deleting it loses nothing that can't be fetched.
pub fn branch_verdict(checked_out: bool, unpushed: Option<usize>) -> Verdict {
    if checked_out {
        return Verdict::Keep("checked out in a worktree".into());
    }
    match unpushed_reason(unpushed) {
        Some(reason) => Verdict::Keep(reason),
        None => Verdict::Remove,
    }
}

/// Unreadable counts as having unpushed work — the safe direction.
fn unpushed_reason(unpushed: Option<usize>) -> Option<String> {
    match unpushed {
        Some(0) => None,
        Some(n) => Some(format!("{} commit(s) not on any remote", n)),
        None => Some("can't tell whether its commits are pushed".into()),
    }
}

pub fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

// ── git ─────────────────────────────────────────────────────────────────────

/// `GIT_OPTIONAL_LOCKS=0` so inspecting a tree doesn't refresh its index — that
/// would reset the very idle clock this module reads, and contend with an agent
/// working there. Same reason as `worktree_health::git_cmd`.
fn git(dir: &str, args: &[&str]) -> Option<String> {
    let out = crate::common::gitcmd::read_only(dir, args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Run a mutating git command; the error carries git's own message.
pub fn git_run(dir: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if out.status.success() {
        Ok(())
    } else {
        anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim())
    }
}

/// The repo's shared git dir — two project roots in one repo resolve to the same one.
pub fn common_dir(dir: &str) -> Option<PathBuf> {
    let p = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    std::fs::canonicalize(p).ok()
}

pub fn list_worktrees(repo: &str) -> Vec<GitWorktree> {
    git(repo, &["worktree", "list", "--porcelain"])
        .map(|o| parse_worktree_porcelain(&o))
        .unwrap_or_default()
}

/// Commits reachable from `rev` that none of the refs in `not` (`--remotes`, …) contains.
fn count_commits(dir: &str, rev: &str, not: &[&str]) -> Option<usize> {
    let mut args = vec!["rev-list", "--count", rev, "--not"];
    args.extend(not);
    git(dir, &args)?.trim().parse().ok()
}

/// Commits reachable from `rev` that no remote-tracking ref contains.
fn unpushed(dir: &str, rev: &str) -> Option<usize> {
    count_commits(dir, rev, &["--remotes"])
}

/// Newest mtime among the files git rewrites on every operation in this worktree.
/// Its admin dir (`.git/worktrees/<name>`), not the folder, so editing files
/// without committing doesn't look idle — that shows up as `dirty` instead.
fn last_git_activity(path: &str) -> Option<SystemTime> {
    let admin = git(path, &["rev-parse", "--absolute-git-dir"])?;
    ["HEAD", "index", "logs/HEAD"]
        .iter()
        .filter_map(|f| {
            std::fs::metadata(Path::new(&admin).join(f))
                .ok()?
                .modified()
                .ok()
        })
        .max()
}

/// No tracked change and no untracked file; `false` too when git couldn't say. Untracked files
/// are asked for by name: `status.showUntrackedFiles=no` hides them, and they would be lost.
pub fn is_clean(dir: &str) -> bool {
    let status = git(dir, &["status", "--porcelain", "--untracked-files=normal"]);
    status.is_some_and(|s| s.trim().is_empty())
}

/// Whether the worktree at `dir` has submodules checked out. Their repositories are inside
/// its own git directory and go with it, and none of the counts here looks into them.
pub fn has_submodules(dir: &str) -> bool {
    git(dir, &["rev-parse", "--absolute-git-dir"])
        .is_some_and(|d| Path::new(&d).join("modules").exists())
}

/// `git worktree remove` without `--force`, made to refuse untracked files whatever the
/// repo's `status.showUntrackedFiles` says.
pub const REMOVE_WORKTREE: [&str; 4] = [
    "-c",
    "status.showUntrackedFiles=normal",
    "worktree",
    "remove",
];

/// `in_use`: whether a Claude runs in it, which git can't say.
pub fn worktree_facts(w: &GitWorktree, in_use: Option<bool>, now: SystemTime) -> WorktreeFacts {
    let dirty = !is_clean(&w.path);
    WorktreeFacts {
        locked: w.locked,
        in_use,
        dirty,
        unpushed: head_unpushed(&w.path),
        idle: last_git_activity(&w.path).and_then(|t| now.duration_since(t).ok()),
    }
}

/// Local branches matching any of `patterns` (git's own ref globbing).
pub fn matching_branches(repo: &str, patterns: &[String]) -> Vec<String> {
    let refs: Vec<String> = patterns
        .iter()
        .map(|p| format!("refs/heads/{}", p))
        .collect();
    let mut args = vec!["for-each-ref", "--format=%(refname:short)"];
    args.extend(refs.iter().map(String::as_str));
    git(repo, &args)
        .map(|o| {
            o.lines()
                .map(str::to_string)
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn branch_unpushed(repo: &str, branch: &str) -> Option<usize> {
    unpushed(repo, &format!("refs/heads/{}", branch))
}

/// [`branch_unpushed`] of what the worktree at `dir` has checked out: its registered branch,
/// another one, or none.
pub fn head_unpushed(dir: &str) -> Option<usize> {
    unpushed(dir, "HEAD")
}

/// The local branches that were made in the worktree at `dir`, newest first, whatever is checked
/// out now. Asked before it is removed: what tells them is its own record of checkouts.
///
/// Made there = its first checkout there is the moment it was created (`git checkout -b`). One
/// that was only checked out there is someone else's, and so is one that can't be told. The
/// worktree's own branch, made with it, can be among them.
pub fn branches_made_in(dir: &str) -> Vec<String> {
    // (when, what), newest first.
    let log = |of: &str| -> Vec<(i64, String)> {
        let args = [
            "reflog",
            "show",
            "--date=unix",
            "--format=%gd%x09%gs",
            of,
            "--",
        ];
        let out = git(dir, &args).unwrap_or_default();
        let entry = |l: &str| {
            let (at, what) = l.split_once('\t')?;
            let at = at.rsplit_once("@{")?.1.strip_suffix('}')?;
            Some((at.parse().ok()?, what.to_string()))
        };
        out.lines().filter_map(entry).collect()
    };
    // Each with its first checkout there, the last one met.
    let mut used: Vec<(String, i64)> = Vec::new();
    for (at, what) in log("HEAD") {
        let moved = what.strip_prefix("checkout: moving from ");
        let Some((_, name)) = moved.and_then(|m| m.split_once(" to ")) else {
            continue;
        };
        match used.iter_mut().find(|(n, _)| n == name) {
            Some((_, first)) => *first = at,
            None => used.push((name.to_string(), at)),
        }
    }
    used.retain(|(name, at)| {
        // Empty for a commit, and for a branch that is gone.
        let first = log(&format!("refs/heads/{name}")).pop();
        first.is_some_and(|(created, how)| {
            how.starts_with("branch: Created from") && (at - created).abs() <= 2
        })
    });
    used.into_iter().map(|(name, _)| name).collect()
}

/// Which local branches may go because their work is merged into `base`.
pub struct Merged<'a> {
    repo: &'a str,
    base: &'a str,
    /// The fetch that is made at most once, and whether every remote answered.
    fetched: Option<bool>,
}

impl<'a> Merged<'a> {
    pub fn into(repo: &'a str, base: &'a str) -> Self {
        Merged {
            repo,
            base,
            fetched: None,
        }
    }

    /// May local `branch` go? Nothing has it checked out, every commit is on a remote, and `base`
    /// or the main branch of a remote holds them all. What was merged a moment ago on the server
    /// is fetched to see that.
    pub fn verdict(&mut self, branch: &str) -> Verdict {
        let repo = self.repo;
        let all = list_worktrees(repo);
        // The main checkout is always listed.
        if all.is_empty() {
            return Verdict::Keep("can't list the worktrees".into());
        }
        let out = all.iter().any(|w| w.branch.as_deref() == Some(branch));
        if let keep @ Verdict::Keep(_) = branch_verdict(out, branch_unpushed(repo, branch)) {
            return keep;
        }
        let Some(remotes) = git(repo, &["remote"]) else {
            return Verdict::Keep("can't tell whether its work is merged".into());
        };
        if self.held(&remotes, branch) {
            return Verdict::Remove;
        }
        let fetched = match self.fetched {
            Some(done) => done,
            None => {
                let done = fetch_all(repo, &remotes);
                self.fetched = Some(done);
                if self.held(&remotes, branch) {
                    return Verdict::Remove;
                }
                done
            }
        };
        Verdict::Keep(match fetched {
            true => "its work is not merged".into(),
            false => "can't tell whether its work is merged: the remote was not asked".into(),
        })
    }

    fn held(&self, remotes: &str, branch: &str) -> bool {
        remotes.lines().any(|r| {
            // A base can be given as `origin/main` too.
            let base = self
                .base
                .strip_prefix(&format!("{r}/"))
                .unwrap_or(self.base);
            [base, "HEAD"].iter().any(|into| {
                let into = format!("refs/remotes/{r}/{into}");
                let tip = format!("refs/heads/{branch}");
                git(self.repo, &["merge-base", "--is-ancestor", &tip, &into]).is_some()
            })
        })
    }
}

/// Fetch every remote. `false` when one didn't answer, or none may be asked.
fn fetch_all(repo: &str, remotes: &str) -> bool {
    std::env::var_os(crate::common::worktree::NO_FETCH_ENV).is_none()
        && remotes.lines().fold(true, |all, r| {
            let fetch = crate::common::gitcmd::read_only(repo, &["fetch", "--quiet", r]);
            crate::common::gitcmd::run_capped(fetch, Duration::from_secs(20)).is_some() && all
        })
}

/// Why the commits checked out in `w` would be lost with its record: no branch, tag or remote
/// names them (made on a detached `HEAD`), or git couldn't say. Works with the folder gone.
fn sole_commits(repo: &str, w: &GitWorktree) -> Option<String> {
    if w.head.chars().all(|c| c == '0') && !w.head.is_empty() {
        return None; // a branch with no commit yet
    }
    match count_commits(repo, &w.head, &["--branches", "--tags", "--remotes"]) {
        Some(0) => None,
        Some(n) => Some(format!(
            "{n} commit(s) of {} are on no branch and no remote (`git branch <name> {}` keeps them)",
            w.path, w.head
        )),
        None => Some(format!(
            "can't tell whether the commits of {} exist anywhere else",
            w.path
        )),
    }
}

/// What would be lost with the worktree at `path`, whose folder may be gone already.
pub fn lost_with(repo: &str, path: &Path) -> Option<String> {
    let all = list_worktrees(repo);
    let path = real_path(path);
    match all.iter().find(|w| real_path(Path::new(&w.path)) == path) {
        Some(w) => sole_commits(repo, w),
        // No folder and no record: nothing is left to lose.
        None if !all.is_empty() && !path.exists() => None,
        None => Some("can't tell whether its commits exist anywhere else".into()),
    }
}

/// Whether `git worktree prune` may drop the records whose folder is gone. It drops them only
/// together, so one that is all that names a commit keeps them all.
pub fn stale_verdict(repo: &str, all: &[GitWorktree]) -> Verdict {
    // The main checkout is always listed.
    if all.is_empty() {
        return Verdict::Keep("can't list the worktrees".into());
    }
    let lost = |w: &GitWorktree| sole_commits(repo, w);
    match all.iter().filter(|w| w.prunable).find_map(lost) {
        Some(why) => Verdict::Keep(why),
        None => Verdict::Remove,
    }
}

/// `p` with its links resolved, also when it, or a directory above it, is gone.
pub fn real_path(p: &Path) -> PathBuf {
    p.canonicalize()
        .unwrap_or_else(|_| match (p.parent(), p.file_name()) {
            (Some(dir), Some(name)) => real_path(dir).join(name),
            _ => p.to_path_buf(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORCELAIN: &str = "worktree /u/avateen
HEAD 417c656f
branch refs/heads/production

worktree /u/avateen/.claude/worktrees/wf_3b950d55-4e8-2
HEAD 495bfca5
branch refs/heads/worktree-wf_3b950d55-4e8-2

worktree /u/avateen/.claude/worktrees/wf_d17756a6-2c5-1
HEAD 7cb2baf2
detached
locked agent running

worktree /u/gone
HEAD 1234
branch refs/heads/feat/x
prunable gitdir file points to non-existent location
";

    #[test]
    fn porcelain_records_carry_branch_and_flags() {
        let w = parse_worktree_porcelain(PORCELAIN);
        assert_eq!(w.len(), 4);
        assert_eq!(w[0].branch.as_deref(), Some("production"));
        assert_eq!(w[2].head, "7cb2baf2");
        assert_eq!(w[1].branch.as_deref(), Some("worktree-wf_3b950d55-4e8-2"));
        assert_eq!(w[2].branch, None, "detached has no branch");
        assert!(w[2].locked, "a valued `locked <reason>` still locks");
        assert!(w[3].prunable && !w[3].locked);
        assert_eq!(w[3].branch.as_deref(), Some("feat/x"), "slashes survive");
    }

    /// A repo with a remote, and worktree `w` on its branch `feat`.
    fn with_worktree(tag: &str) -> (PathBuf, impl Fn(&str, &[&str]) -> String) {
        let root = std::env::temp_dir().join(format!("hive-made-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let at = root.clone();
        let git = move |dir: &str, args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(at.join(dir))
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(".", &["init", "-q", "--bare", "-b", "main", "remote"]);
        git(".", &["clone", "-q", "remote", "repo"]);
        git("repo", &["checkout", "-q", "-B", "main"]);
        git("repo", &["commit", "-q", "--allow-empty", "-m", "one"]);
        git("repo", &["push", "-q", "-u", "origin", "main"]);
        git("repo", &["branch", "older"]);
        git("repo", &["worktree", "add", "-q", "-b", "feat", "../w"]);
        (root, git)
    }

    #[test]
    fn a_branch_made_in_a_worktree_is_told_from_one_that_was_only_used_there() {
        let (root, git) = with_worktree("told");
        // Created long before it is checked out here.
        let log = root.join("repo/.git/logs/refs/heads/older");
        let text = std::fs::read_to_string(&log).unwrap();
        let (who, rest) = text.split_once("> ").unwrap();
        let (_, rest) = rest.split_once(' ').unwrap();
        std::fs::write(&log, format!("{who}> 1700000000 {rest}")).unwrap();
        git("w", &["checkout", "-q", "older"]);
        git("w", &["checkout", "-q", "-b", "second"]);
        git("w", &["commit", "-q", "--allow-empty", "-m", "two"]);
        git("w", &["switch", "-q", "-c", "fix/third", "main"]);
        git("w", &["checkout", "-q", "-b", "gone"]);
        // Used again long after it was made.
        let log = root.join("repo/.git/worktrees/w/logs/HEAD");
        let text = std::fs::read_to_string(&log).unwrap();
        let (line, zero) = (text.lines().last().unwrap(), "0".repeat(40));
        let (who, _) = line.split_once("> ").unwrap();
        let who = who.split_once(" <").unwrap().1;
        let again = format!(
            "{zero} {zero} t <{who}> 4000000000 +0000\tcheckout: moving from gone to second\n"
        );
        std::fs::write(&log, text.clone() + &again).unwrap();
        git("w", &["checkout", "-q", "feat"]);
        git("w", &["branch", "-q", "-D", "gone"]);
        git("repo", &["checkout", "-q", "-b", "elsewhere"]);
        let w = root.join("w");
        let mut made = branches_made_in(w.to_str().unwrap());
        made.retain(|b| b != "feat");
        std::fs::remove_dir_all(&root).unwrap();
        made.sort();
        assert_eq!(made, ["fix/third", "second"]);
    }

    #[test]
    fn a_branch_goes_when_it_is_on_the_remote_and_merged_there() {
        let (root, git) = with_worktree("merged");
        let repo = root.join("repo");
        let verdict = |b: &str| Merged::into(repo.to_str().unwrap(), "main").verdict(b);
        let kept = |b: &str, why: &str| match verdict(b) {
            Verdict::Keep(said) => assert!(said.contains(why), "{b}: {said}"),
            Verdict::Remove => panic!("{b} would go"),
        };
        git("w", &["checkout", "-q", "-b", "second"]);
        kept("second", "checked out");
        git("w", &["commit", "-q", "--allow-empty", "-m", "two"]);
        git("w", &["checkout", "-q", "feat"]);
        kept("second", "not on any remote");
        git("w", &["push", "-q", "origin", "second"]);
        kept("second", "not merged");
        // Merged on the server: this clone hears of it from the fetch.
        git(".", &["clone", "-q", "remote", "other"]);
        git(
            "other",
            &["merge", "-q", "--no-ff", "-m", "pr", "origin/second"],
        );
        git("other", &["push", "-q", "origin", "main"]);
        let remote = root.join("remote");
        std::fs::rename(&remote, root.join("away")).unwrap();
        kept("second", "the remote was not asked");
        std::fs::rename(root.join("away"), &remote).unwrap();
        assert_eq!(verdict("second"), Verdict::Remove);
        kept("no-such", "can't tell");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_harness_worktrees_are_agent_worktrees() {
        assert!(is_agent_worktree("/u/avateen/.claude/worktrees/wf_1-2"));
        // A hive worktree — removed by `hive wt delete`, which runs its hooks.
        assert!(!is_agent_worktree("/u/worktrees/avateen/live-avatar"));
        assert!(!is_agent_worktree("/u/avateen"));
    }

    fn idle_clean(hours: u64) -> WorktreeFacts {
        WorktreeFacts {
            in_use: Some(false),
            unpushed: Some(0),
            idle: Some(Duration::from_secs(hours * 3600)),
            ..Default::default()
        }
    }

    #[test]
    fn a_clean_pushed_idle_worktree_is_removed() {
        let day = Duration::from_secs(86_400);
        assert_eq!(worktree_verdict(&idle_clean(48), day), Verdict::Remove);
    }

    #[test]
    fn anything_that_exists_only_here_keeps_the_worktree() {
        let day = Duration::from_secs(86_400);
        // The avateen case: three month-old agent trees with staged, uncommitted work.
        let dirty = WorktreeFacts {
            dirty: true,
            ..idle_clean(700)
        };
        assert!(
            matches!(worktree_verdict(&dirty, day), Verdict::Keep(r) if r.contains("uncommitted"))
        );
        let ahead = WorktreeFacts {
            unpushed: Some(2),
            ..idle_clean(700)
        };
        assert!(
            matches!(worktree_verdict(&ahead, day), Verdict::Keep(r) if r.contains("2 commit"))
        );
        for in_use in [Some(true), None] {
            let open = WorktreeFacts {
                in_use,
                ..idle_clean(700)
            };
            let verdict = worktree_verdict(&open, day);
            assert!(matches!(verdict, Verdict::Keep(r) if r.contains("Claude")));
        }
        let unread = WorktreeFacts {
            unpushed: None,
            ..idle_clean(700)
        };
        assert!(matches!(worktree_verdict(&unread, day), Verdict::Keep(_)));
        let locked = WorktreeFacts {
            locked: true,
            ..idle_clean(700)
        };
        assert_eq!(
            worktree_verdict(&locked, day),
            Verdict::Keep("locked".into())
        );
    }

    #[test]
    fn a_recent_or_unreadable_worktree_may_be_running() {
        let day = Duration::from_secs(86_400);
        // A running reviewer's tree is clean and pushed too; only idleness separates them.
        assert!(
            matches!(worktree_verdict(&idle_clean(2), day), Verdict::Keep(r) if r.contains("2h ago"))
        );
        let unknown = WorktreeFacts {
            idle: None,
            ..idle_clean(0)
        };
        assert!(matches!(worktree_verdict(&unknown, day), Verdict::Keep(_)));
    }

    #[test]
    fn a_branch_goes_only_when_free_and_fully_on_a_remote() {
        assert_eq!(branch_verdict(false, Some(0)), Verdict::Remove);
        assert!(
            matches!(branch_verdict(true, Some(0)), Verdict::Keep(r) if r.contains("checked out"))
        );
        assert!(
            matches!(branch_verdict(false, Some(3)), Verdict::Keep(r) if r.contains("3 commit"))
        );
        assert!(
            matches!(branch_verdict(false, None), Verdict::Keep(_)),
            "unreadable is kept"
        );
    }

    #[test]
    fn a_path_that_is_gone_is_resolved_as_far_as_it_exists() {
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let gone = std::env::temp_dir().join("hive-no-such/feat/x");
        assert_eq!(real_path(&gone), tmp.join("hive-no-such/feat/x"));
    }

    #[test]
    fn human_durations() {
        assert_eq!(human(Duration::from_secs(300)), "5m");
        assert_eq!(human(Duration::from_secs(7200)), "2h");
        assert_eq!(human(Duration::from_secs(3 * 86_400)), "3d");
    }
}
