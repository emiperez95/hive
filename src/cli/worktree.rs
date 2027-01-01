//! Worktree lifecycle commands.

use anyhow::{bail, Result};

use crate::common::persistence::{load_auto_approve_sessions, save_auto_approve_sessions};
use crate::common::projects::{activate_project, expand_tilde, ProjectRegistry};
use crate::common::tmux::{get_current_tmux_session_names, kill_tmux_session};
use crate::common::worktree::*;

/// Create a new worktree: full 12-step workflow with hooks.
///
/// Returns the final tmux session name — a `post-copy` hook can override it via the
/// metadata protocol, so the caller can't derive it — which is what lets callers
/// switch you into the worktree once it's ready.
#[allow(clippy::too_many_arguments)]
pub fn run_wt_new(
    project: &str,
    branch: &str,
    base: Option<&str>,
    existing: bool,
    wt_type: &str,
    prompt: Option<&str>,
    auto_approve: bool,
    no_startup: bool,
) -> Result<String> {
    use anyhow::Context;

    // 1. Load project config, resolve worktrees dir, build default session name
    let registry = ProjectRegistry::load();
    let config = registry
        .projects
        .get(project)
        .ok_or_else(|| anyhow::anyhow!("Project '{}' not found in registry", project))?;

    let worktrees_dir = registry
        .resolve_worktrees_dir(project, config)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No worktrees directory configured for '{}'. Set 'worktrees_dir' on the project or 'worktrees_root' globally in projects.toml.",
                project
            )
        })?;

    let project_root = expand_tilde(&config.project_root);
    let base_branch = base
        .map(|s| s.to_string())
        .or_else(|| config.default_base_branch.clone())
        .unwrap_or_else(|| "main".to_string());

    let mut session_name = build_session_name(config, project, wt_type, branch);
    let hooks_dir = resolve_hooks_dir(config, project);
    let mut metadata = serde_json::json!({});

    // Check if already registered
    // Strict: before anything is made that could then not be registered.
    if WorktreeState::load_strict()?.get(project, branch).is_some() {
        bail!(
            "Worktree '{}/{}' already exists in registry. Delete it first.",
            project,
            branch
        );
    }

    println!("Creating worktree {}/{}...", project, branch);

    // 2. pre-create hook (uses estimated worktree path since it doesn't exist yet)
    let pre_env = build_hook_env(
        project,
        branch,
        &worktrees_dir.join(branch),
        &project_root,
        &session_name,
        wt_type,
        &hooks_dir,
    );
    metadata = run_hook(&hooks_dir, "pre-create", &pre_env, &metadata)?;

    // 3. git worktree add
    let worktree_path = create_git_worktree(
        &project_root,
        &worktrees_dir,
        branch,
        &base_branch,
        existing,
    )?;
    println!("  Created worktree at {}", worktree_path.display());

    // Steps 4-12: a failure cleans up everything created so far, except one to register it (9).
    // Track what was created so cleanup knows what to tear down.
    let mut tmux_session_created = false;
    // It is all there but its record, the `post-setup` hook and the startup command: kept.
    let mut unregistered = false;

    let result = (|| -> Result<()> {
        // Build hook env once (reused for post-worktree, post-copy, post-setup)
        let mut env = build_hook_env(
            project,
            branch,
            &worktree_path,
            &project_root,
            &session_name,
            wt_type,
            &hooks_dir,
        );

        // 4. post-worktree hook
        metadata = run_hook(&hooks_dir, "post-worktree", &env, &metadata)?;

        // 5. Copy/symlink file patterns
        if !config.files.copy.is_empty() {
            copy_file_patterns(&project_root, &worktree_path, &config.files.copy)?;
            println!("  Copied {} file pattern(s)", config.files.copy.len());
        }
        if !config.files.symlink.is_empty() {
            symlink_file_patterns(&project_root, &worktree_path, &config.files.symlink)?;
            println!("  Symlinked {} file pattern(s)", config.files.symlink.len());
        }

        // 6. Seed Claude memory + pre-trust
        seed_memory(&project_root, &worktree_path)?;
        pretrust_claude_project(&worktree_path)?;
        println!("  Seeded Claude memory (trusted)");

        // 7. post-copy hook
        metadata = run_hook(&hooks_dir, "post-copy", &env, &metadata)?;

        // 8. Check metadata for session name override, create tmux session
        if let Some(name_override) = metadata.get("session_name").and_then(|v| v.as_str()) {
            session_name = name_override.to_string();
            env.insert("HIVE_SESSION_NAME".to_string(), session_name.clone());
        }

        // Build tmux new-session with env vars from project config (e.g. CLAUDE_CONFIG_DIR).
        // -e passes env to the initial shell, so the startup command (claude) inherits it.
        let env_vars = config.tmux_env();
        let env_strings: Vec<String> = env_vars
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        let mut tmux_cmd = crate::common::tmux::command();
        tmux_cmd.args(["new-session", "-d"]);
        for es in &env_strings {
            tmux_cmd.arg("-e").arg(es);
        }
        tmux_cmd.args(["-s", &session_name, "-c", &worktree_path.to_string_lossy()]);
        let tmux_output = tmux_cmd
            .output()
            .context("Failed to run tmux new-session")?;

        if !tmux_output.status.success() {
            let stderr = String::from_utf8_lossy(&tmux_output.stderr);
            bail!(
                "Failed to create tmux session '{}': {}",
                session_name,
                stderr.trim()
            );
        }
        tmux_session_created = true;
        println!("  Created tmux session '{}'", session_name);

        // 9. Register in worktrees.json, as it is now: the hooks above can take minutes.
        let entry = WorktreeEntry {
            project_key: project.to_string(),
            branch: branch.to_string(),
            worktree_type: wt_type.to_string(),
            path: worktree_path.to_string_lossy().to_string(),
            session_name: session_name.clone(),
            metadata: metadata.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        WorktreeState::edit(|s| {
            s.add(entry);
            Ok(())
        })
        .inspect_err(|_| unregistered = true)?;

        // 10. Enable auto-approve if requested
        if auto_approve {
            let mut sessions = load_auto_approve_sessions();
            sessions.insert(session_name.clone());
            save_auto_approve_sessions(&sessions);
            println!("  Enabled auto-approve for '{}'", session_name);
        }

        // 11. post-setup hook
        run_hook(&hooks_dir, "post-setup", &env, &metadata)?;

        // 12. Run startup command (append prompt as CLI argument if provided)
        //     New worktrees have no conversation to continue, so strip `-c` from claude commands.
        //     Skip if --no-startup was passed (e.g., for fork-to-worktree).
        if no_startup {
            // Don't run startup command — caller will start their own process
        } else if let Some(ref cmd) = config.startup_command {
            let base_cmd = cmd.replace("claude -c", "claude");
            let full_cmd = match prompt {
                // One shell word via `prompt_arg`: single-quoted when short, else read
                // back from a file by `"$(/bin/cat …)"` — the shell does not re-expand
                // what a substitution produced, so neither form runs a `$(…)` or
                // backtick from a todo's text. Never `{:?}`: Rust's debug quoting puts
                // the TEXT in double quotes, where the shell does expand them.
                Some(p) => format!("{} {}", base_cmd, crate::common::tmux::prompt_arg(p)),
                None => base_cmd,
            };
            let _ = crate::common::tmux::command()
                .args([
                    "send-keys",
                    "-t",
                    &crate::common::tmux::exact_active_pane(&session_name),
                    &full_cmd,
                    "Enter",
                ])
                .output();
        }

        Ok(())
    })();

    if let Err(e) = result {
        if unregistered {
            // What its hooks recorded (a database name, ports) is nowhere else.
            return Err(e.context(format!(
                "the worktree {} and its session '{session_name}' were created and stay, but \
                 could not be registered. The post-setup hook and the startup command did not \
                 run. Once this is solved, `hive wt import {project}` registers it, without what \
                 its hooks recorded: {metadata}",
                worktree_path.display()
            )));
        }
        eprintln!("  Error during worktree setup, cleaning up...");
        if tmux_session_created {
            kill_tmux_session(&session_name);
        }
        let _ = delete_git_worktree(&project_root, &worktree_path, branch, true, true);
        return Err(e);
    }

    // Branching off a project is work starting there: put it back on the Browse
    // list if it had been archived (same rule as starting a conversation in it).
    activate_project(project);

    println!("Ready: session '{}'", session_name);

    Ok(session_name)
}

/// Delete a worktree: full 7-step workflow with hooks
pub fn run_wt_delete(project: &str, branch: &str, keep_branch: bool, force: bool) -> Result<()> {
    // 1. Look up entry in worktrees.json
    let state = WorktreeState::load_strict()?;
    let entry = state
        .get(project, branch)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Worktree '{}/{}' not found in registry. Use 'hive wt list' to see registered worktrees.",
                project,
                branch
            )
        })?
        .clone();

    let registry = ProjectRegistry::load();
    let config = registry
        .projects
        .get(project)
        .ok_or_else(|| anyhow::anyhow!("Project '{}' not found in registry", project))?;

    let project_root = expand_tilde(&config.project_root);
    let worktree_path = std::path::PathBuf::from(&entry.path);

    // A project's main checkout is never a worktree to delete, whatever the registry
    // says. Before the hooks and the session kill, which git's own refusal comes after.
    if is_main_checkout(&worktree_path, &registry) {
        bail!(
            "'{project}/{branch}' points at a main checkout ({}), not a linked worktree — \
             nothing was deleted",
            entry.path
        );
    }

    // 2. Confirmation prompt
    if !force {
        println!(
            "Delete worktree '{}/{}' (session: '{}', path: {})?",
            project, branch, entry.session_name, entry.path
        );
        match crate::common::instances::claudes_at(&entry.session_name, &worktree_path) {
            Ok(running) => {
                for i in running {
                    println!(
                        "  A Claude is running there, in window {} ({}) of '{}'",
                        i.window_index, i.window_name, i.session_name
                    );
                }
            }
            Err(e) => println!("  Can't tell whether a Claude is running there: {e}"),
        }
        for key in crate::common::foreman::held_in(&worktree_path) {
            println!("  foreman runs a conversation there: {key}");
        }
        print!("[y/N] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let input = input.trim().to_lowercase();
        if input != "y" && input != "yes" {
            println!("Aborted.");
            return Ok(());
        }
        // Commits on a branch outlive the worktree; on a detached HEAD they don't. After the
        // answer: the question can stay open for long.
        let repo = project_root.to_string_lossy();
        if let Some(lost) = crate::common::prune::lost_with(&repo, &worktree_path) {
            bail!("{lost}: nothing was deleted. Put them on a branch, or use --force");
        }
    }

    let hooks_dir = resolve_hooks_dir(config, project);
    let env = build_hook_env(
        project,
        branch,
        &worktree_path,
        &project_root,
        &entry.session_name,
        &entry.worktree_type,
        &hooks_dir,
    );

    // 3. pre-delete hook (receives full metadata)
    let _ = run_hook(&hooks_dir, "pre-delete", &env, &entry.metadata)?;

    // 4. Kill tmux session
    if kill_tmux_session(&entry.session_name) {
        println!("  Killed tmux session '{}'", entry.session_name);
    }

    // 5. git worktree remove + optionally delete branch
    let git_removed =
        match delete_git_worktree(&project_root, &worktree_path, branch, keep_branch, force) {
            Ok(()) => {
                println!("  Removed git worktree");
                true
            }
            Err(e) => {
                eprintln!("  Warning: git worktree removal failed: {}", e);
                false
            }
        };

    let mut still_listed = false;
    // 6. Remove from worktrees.json only if git worktree was actually removed
    if git_removed {
        if let Err(e) = WorktreeState::edit(|s| Ok(s.remove(project, branch))) {
            still_listed = true;
            eprintln!("  The worktree is gone, but its record stays in the list: {e}");
        }
        // Its session is gone for good; its todos would otherwise linger unclaimed.
        crate::cli::project::drop_todos(std::slice::from_ref(&entry.session_name));
    } else {
        eprintln!("  Keeping registry entry (git worktree still exists on disk)");
    }

    // 7. post-delete hook
    if git_removed {
        let _ = run_hook(&hooks_dir, "post-delete", &env, &entry.metadata)?;
        println!("Deleted worktree '{}/{}'", project, branch);
    } else {
        eprintln!(
            "Partial delete: hooks ran and tmux killed, but worktree remains at {}",
            entry.path
        );
    }
    if still_listed {
        bail!("'{project}/{branch}' was deleted, but is still listed");
    }
    Ok(())
}

/// What [`run_wt_delete`] refuses before it does anything, for a caller that does something
/// else first.
pub fn check_deletable(wt: &crate::common::worktree::WorktreeEntry) -> Result<()> {
    let registry = ProjectRegistry::load_strict()?;
    if !registry.projects.contains_key(&wt.project_key) {
        bail!(
            "nothing was closed or deleted: project '{}' is not registered",
            wt.project_key
        );
    }
    if is_main_checkout(std::path::Path::new(&wt.path), &registry) {
        bail!(
            "nothing was closed or deleted: {} is a main checkout, not a linked worktree",
            wt.path
        );
    }
    Ok(())
}

/// Is `path` a repository's main working tree, or the root of any registered project? A
/// linked worktree's `.git` is a file; a main checkout's is a directory.
fn is_main_checkout(path: &std::path::Path, projects: &ProjectRegistry) -> bool {
    let real = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    // Asked of git too: a submodule's or a `--separate-git-dir` checkout's `.git` is a
    // file as well, but only a linked worktree has a git dir apart from the common one.
    let git_dirs = crate::common::gitcmd::read_only(
        &path.to_string_lossy(),
        &["rev-parse", "--git-dir", "--git-common-dir"],
    )
    .output()
    .ok()
    .filter(|o| path.join(".git").exists() && o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let own_git_dir = git_dirs.is_some_and(|s| {
        let mut l = s.lines().map(|l| real(&path.join(l)));
        l.next() == l.next()
    });
    own_git_dir
        || path.join(".git").is_dir()
        || projects
            .projects
            .values()
            .any(|c| real(&expand_tilde(&c.project_root)) == real(path))
}

/// List worktrees with tmux session status
pub fn run_wt_list(project: Option<&str>) -> Result<()> {
    let state = WorktreeState::load();
    let tmux_sessions = get_current_tmux_session_names();

    let mut entries: Vec<_> = if let Some(proj) = project {
        state
            .worktrees
            .values()
            .filter(|e| e.project_key == proj)
            .collect()
    } else {
        state.worktrees.values().collect()
    };

    if entries.is_empty() {
        if let Some(proj) = project {
            println!("No worktrees registered for project '{}'.", proj);
        } else {
            println!("No worktrees registered. Use 'hive wt new' to create one.");
        }
        return Ok(());
    }

    // Sort by project then branch
    entries.sort_by(|a, b| {
        a.project_key
            .cmp(&b.project_key)
            .then(a.branch.cmp(&b.branch))
    });

    // Calculate column widths
    let max_key = entries
        .iter()
        .map(|e| WorktreeState::make_key(&e.project_key, &e.branch).len())
        .max()
        .unwrap_or(0);
    let max_session = entries
        .iter()
        .map(|e| e.session_name.len())
        .max()
        .unwrap_or(0);

    println!(
        "{:<width_k$}  {:<width_s$}  STATUS  PATH",
        "WORKTREE",
        "SESSION",
        width_k = max_key,
        width_s = max_session
    );
    println!(
        "{:<width_k$}  {:<width_s$}  ------  ----",
        "-".repeat(max_key),
        "-".repeat(max_session),
        width_k = max_key,
        width_s = max_session
    );

    for entry in &entries {
        let wt_key = WorktreeState::make_key(&entry.project_key, &entry.branch);
        let status = if tmux_sessions.contains(&entry.session_name) {
            "active"
        } else {
            "dead"
        };
        println!(
            "{:<width_k$}  {:<width_s$}  {:<6}  {}",
            wt_key,
            entry.session_name,
            status,
            entry.path,
            width_k = max_key,
            width_s = max_session
        );
    }

    println!("\n{} worktree(s)", entries.len());
    Ok(())
}

/// Import existing git worktrees into worktrees.json
pub fn run_wt_import(project: &str) -> Result<()> {
    let registry = ProjectRegistry::load();
    let config = registry
        .projects
        .get(project)
        .ok_or_else(|| anyhow::anyhow!("Project '{}' not found in registry", project))?;

    let worktrees_dir = registry
        .resolve_worktrees_dir(project, config)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No worktrees directory configured for '{}'. Set 'worktrees_dir' on the project or 'worktrees_root' globally.",
                project
            )
        })?;

    let tmux_sessions = get_current_tmux_session_names();

    println!("Scanning git worktrees for '{}'...", project);
    let imported = import_worktrees(project, config, &worktrees_dir, &tmux_sessions)?;

    if imported.is_empty() {
        println!("No new worktrees found to import.");
    } else {
        for entry in &imported {
            println!(
                "  + {}/{} → session '{}'",
                entry.project_key, entry.branch, entry.session_name
            );
        }
        println!("\nImported {} worktree(s)", imported.len());
    }

    Ok(())
}

/// One repo's share of a prune: what was found and what will happen to each.
struct PrunePlan {
    label: String,
    repo: String,
    worktrees: Vec<(
        crate::common::prune::GitWorktree,
        crate::common::prune::Verdict,
    )>,
    branches: Vec<(String, crate::common::prune::Verdict)>,
    /// Worktree records whose folder is already gone (`git worktree prune` drops them).
    stale: usize,
    stale_verdict: crate::common::prune::Verdict,
}

/// Remove what Claude's background Workflows leave behind — agent worktrees under
/// `.claude/worktrees/` and their `worktree-wf_*` branches — across every registered
/// project (or one). See `common::prune` for the rules; nothing that exists only
/// locally is ever removed.
pub fn run_wt_prune(
    project: Option<&str>,
    extra_patterns: &[String],
    idle_hours: u64,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    use crate::common::instances;
    use crate::common::prune::*;
    use std::collections::HashSet;
    use std::time::{Duration, SystemTime};

    let registry = ProjectRegistry::load();
    let mut keys: Vec<&String> = match project {
        Some(p) => vec![
            registry
                .projects
                .get_key_value(p)
                .ok_or_else(|| anyhow::anyhow!("Project '{}' not found in registry", p))?
                .0,
        ],
        None => registry.projects.keys().collect(),
    };
    keys.sort();

    let patterns: Vec<String> = DEFAULT_BRANCH_PATTERNS
        .iter()
        .map(|s| s.to_string())
        .chain(extra_patterns.iter().cloned())
        .collect();
    let now = SystemTime::now();
    let min_idle = Duration::from_secs(idle_hours * 3600);

    // A `claude --worktree` left open is as clean and idle as a finished agent's.
    let list_claudes = || {
        let claudes = instances::detect_all_checked();
        if let Err(e) = &claudes {
            eprintln!("Can't tell where Claudes run, so no worktree is removed: {e}");
        }
        claudes.ok()
    };
    let in_use = |w: &GitWorktree, claudes: &Option<Vec<instances::ClaudeInstance>>| {
        let dir = std::path::Path::new(&w.path);
        let claudes = claudes.as_ref()?;
        let here = |i: &instances::ClaudeInstance| instances::is_inside(&i.cwd, dir);
        // One that sleeps without its view is in no window.
        let sleeping = crate::common::asleep::sleeping_in(dir).ok()?;
        let held = !crate::common::foreman::held_in(dir).is_empty();
        Some(claudes.iter().any(here) || held || !sleeping.is_empty())
    };
    let claudes = list_claudes();

    // Several projects can share one repo (a project registered at a subdirectory),
    // so plans are per git common dir, not per project.
    let mut seen = HashSet::new();
    let mut plans = Vec::new();
    for key in keys {
        let config = &registry.projects[key];
        let repo = expand_tilde(&config.project_root)
            .to_string_lossy()
            .to_string();
        let Some(common) = common_dir(&repo) else {
            continue;
        };
        if !seen.insert(common) {
            continue;
        }

        let all = list_worktrees(&repo);
        let stale = all.iter().filter(|w| w.prunable).count();
        let stale_verdict = stale_verdict(&repo, &all);
        let worktrees: Vec<_> = all
            .iter()
            .filter(|w| !w.prunable && is_agent_worktree(&w.path))
            .map(|w| {
                (
                    w.clone(),
                    worktree_verdict(&worktree_facts(w, in_use(w, &claudes), now), min_idle),
                )
            })
            .collect();
        // Branches still checked out once the planned removals are done: to git, also those
        // of a stale record that stays.
        let checked_out: HashSet<&str> = all
            .iter()
            .filter(|w| !w.prunable || stale_verdict != Verdict::Remove)
            .filter(|w| {
                !worktrees
                    .iter()
                    .any(|(r, v)| r.path == w.path && *v == Verdict::Remove)
            })
            .filter_map(|w| w.branch.as_deref())
            .collect();
        let branches: Vec<_> = matching_branches(&repo, &patterns)
            .into_iter()
            .map(|b| {
                let v =
                    branch_verdict(checked_out.contains(b.as_str()), branch_unpushed(&repo, &b));
                (b, v)
            })
            .collect();

        if worktrees.is_empty() && branches.is_empty() && stale == 0 {
            continue;
        }
        plans.push(PrunePlan {
            label: format!("{} {}", config.emoji, key),
            repo,
            worktrees,
            branches,
            stale,
            stale_verdict,
        });
    }

    let removable = |v: &Verdict| *v == Verdict::Remove;
    let (mut n_wt, mut n_br, mut n_stale) = (0, 0, 0);
    for p in &plans {
        println!("{}  ({})", p.label, p.repo);
        for (w, v) in &p.worktrees {
            let rel = w
                .path
                .strip_prefix(&format!("{}/", p.repo))
                .unwrap_or(&w.path);
            match v {
                Verdict::Remove => println!("  remove  {}", rel),
                Verdict::Keep(why) => println!("  keep    {}  — {}", rel, why),
            }
        }
        let doomed: Vec<_> = p.branches.iter().filter(|(_, v)| removable(v)).collect();
        if !p.branches.is_empty() {
            println!(
                "  {} branch(es) matching {} — {} to delete",
                p.branches.len(),
                patterns.join(", "),
                doomed.len()
            );
        }
        // Listing 170 deletions helps no one; the kept ones and their reasons do.
        if doomed.len() <= 10 {
            for (b, _) in &doomed {
                println!("  delete  {}", b);
            }
        }
        for (b, v) in &p.branches {
            if let Verdict::Keep(why) = v {
                println!("  keep    {}  — {}", b, why);
            }
        }
        if p.stale > 0 {
            println!(
                "  {} stale worktree record(s) (folder already gone)",
                p.stale
            );
        }
        if let Verdict::Keep(why) = &p.stale_verdict {
            println!("  keep    the stale record(s)  — {why}");
        }
        println!();
        n_wt += p.worktrees.iter().filter(|(_, v)| removable(v)).count();
        n_br += doomed.len();
        if removable(&p.stale_verdict) {
            n_stale += p.stale;
        }
    }

    if n_wt + n_br + n_stale == 0 {
        println!("Nothing to prune.");
        return Ok(());
    }
    println!(
        "Will remove {} agent worktree(s), delete {} branch(es) and drop {} stale record(s).",
        n_wt, n_br, n_stale
    );
    if dry_run {
        println!("(dry run — nothing changed)");
        return Ok(());
    }
    if !yes {
        print!("Proceed? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !matches!(input.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }
    }

    // Everything is looked at again: the question can stay open for long.
    let claudes = list_claudes();
    let mut failures = 0;
    for p in &plans {
        let mut fail = |what: &str, e: anyhow::Error| {
            eprintln!("  {}: {} — {}", p.label, what, e);
            failures += 1;
        };
        if p.stale > 0 && removable(&p.stale_verdict) {
            let pruned = match stale_verdict(&p.repo, &list_worktrees(&p.repo)) {
                Verdict::Keep(why) => Err(anyhow::anyhow!(why)),
                Verdict::Remove => git_run(&p.repo, &["worktree", "prune"]),
            };
            if let Err(e) = pruned {
                fail("worktree prune", e);
            }
        }
        for (w, v) in &p.worktrees {
            // No --force: if the tree changed since the plan, git refuses, and we keep it.
            // It does not look at commits, nor at who runs there.
            if removable(v) {
                let facts = worktree_facts(w, in_use(w, &claudes), SystemTime::now());
                if let Verdict::Keep(why) = worktree_verdict(&facts, min_idle) {
                    fail(&w.path, anyhow::anyhow!(why));
                    continue;
                }
                if let Err(e) = git_run(&p.repo, &[&REMOVE_WORKTREE[..], &[&w.path]].concat()) {
                    fail(&w.path, e);
                }
            }
        }
        for (b, v) in &p.branches {
            // -D, not -d: -d judges "merged" against the current HEAD, while the
            // check that matters is this one: every commit is on a remote.
            if removable(v) {
                if let Verdict::Keep(why) = branch_verdict(false, branch_unpushed(&p.repo, b)) {
                    fail(b, anyhow::anyhow!(why));
                    continue;
                }
                if let Err(e) = git_run(&p.repo, &["branch", "-D", b]) {
                    fail(b, e);
                }
            }
        }
    }
    if failures == 0 {
        println!("Done.");
    } else {
        println!("Done, with {} failure(s) left in place.", failures);
    }
    Ok(())
}
