//! `hive spawn` / `ask` / `report` / `inbox` / `children` (+ the hidden `deliver`): a
//! manager conversation hands a piece of work to a FRESH conversation — in a new worktree
//! (`spawn`) or in a project's own checkout (`ask`) — and is told when it is done. The model and what was measured: `common/reports.rs`.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use crate::common::conversations::{type_in_new_window, SessionTarget};
use crate::common::fork::{launch, new_uuid, ForkSource, ForkTarget};
use crate::common::frozen::FrozenState;
use crate::common::modes::Mode;
use crate::common::projects::ProjectRegistry;
use crate::common::registry::{resolve_parent, Conversation, ConversationSidecar, SpawnInfo};
use crate::common::reports::{self, short, Gate, GitFacts, Inbox, OpenAsk, PlanVia, Report};
use crate::common::tmux::{
    cat_arg, exact_window, prompt_dir, sh_quote, write_prompt_file, TYPED_COMMAND_MAX,
};
use crate::common::worktree::WorktreeState;

/// How long a waiter keeps trying to reach a manager that sits on an open prompt.
/// Long, because the prompt is waiting on a human who may be away; the inbox holds
/// the report either way.
const DELIVER_TIMEOUT_SECS: u64 = 12 * 60 * 60;

pub struct SpawnArgs {
    pub project: String,
    pub branch: String,
    pub base: Option<String>,
    pub from: Option<String>,
    pub switch: bool,
    pub ship: bool,
    /// `--discuss`: the human talks the feature through in the child's window; the
    /// child switches itself to ship on their yes. Excludes `ship`.
    pub discuss: bool,
    /// `--model` / `--effort` for the child's `claude`. Required with `--ship`;
    /// `--discuss` defaults them (`DISCUSS_MODEL`, `DISCUSS_EFFORT`).
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub brief: Option<String>,
    /// Flags nobody asked for (`--discuss` filled them in): a project that sets its
    /// own is then not reported as overriding a request. Set by `run_spawn`.
    pub defaulted: Vec<&'static str>,
}

pub use crate::common::config::Effort;

/// Which model and effort a ship child should run on — the error that refuses a
/// spawn without them is where an orchestrator learns it, like the workflow tiering
/// hook's denial. A test holds `assets/modes/orchestrator.md` to the same pairs.
pub const SHIP_TIER_RUBRIC: &str = "\
Run a ship child on opus, high (`--model opus --effort high`), whatever the size of the
feature. It hands gathering, tool and mechanical work to subagents on sonnet, low.

The floor is sonnet: a ship child is the judgment layer (minor fix or escalate, which
review findings are real), so haiku never runs one.";

/// Below the ship floor: any haiku, alias or full id.
fn below_ship_floor(model: &str) -> bool {
    model.to_ascii_lowercase().contains("haiku")
}

/// What a `--discuss` child runs on when nothing is asked: it explores and judges, and
/// it is the ship child later, so it runs on the ship child's pair.
pub const DISCUSS_MODEL: &str = "opus";
pub const DISCUSS_EFFORT: Effort = Effort::High;

impl SpawnArgs {
    /// The mode the child starts in. clap refuses `--ship` with `--discuss`.
    pub fn mode(&self) -> Option<Mode> {
        match (self.ship, self.discuss) {
            (true, _) => Some(Mode::Ship),
            (_, true) => Some(Mode::Discuss),
            _ => None,
        }
    }

    /// Ship runs without asking, and discuss explores and tries things freely.
    fn permission(&self) -> Permission {
        match self.mode() {
            Some(_) => Permission::Auto,
            None => Permission::Unset,
        }
    }
}

fn floor_refusal(model: &str, from_project: bool) -> anyhow::Error {
    let whose = if from_project {
        format!("the project's startup command runs `--model {model}`, and ")
    } else {
        String::new()
    };
    anyhow!(
        "{whose}haiku can't run a ship child (or a discuss child, which becomes one): \
         the child is the judgment layer (it decides \
         minor vs escalate and judges review findings) — the floor is sonnet.\n\n{SHIP_TIER_RUBRIC}"
    )
}

/// The model a spawn asks for, checked (the effort is already one clap accepted):
/// `--ship` needs both and refuses haiku; `--discuss` refuses haiku too (it ships
/// later) but needs neither — `discuss_defaults` fills them in; any spawn refuses an
/// empty model or one that can't be a model name. Otherwise passed through — an alias or a full id (Bedrock and
/// Vertex ids carry `:`, `@`, `/`); `claude` decides.
pub(crate) fn check_tier(
    mode: Option<Mode>,
    model: Option<&str>,
    effort: Option<Effort>,
) -> Result<Option<String>> {
    let model = model.map(str::trim);
    if mode == Some(Mode::Ship) && (model.is_none() || effort.is_none()) {
        bail!(
            "a ship child needs an explicit model and effort — add --model <m> --effort <e>:\n\n{SHIP_TIER_RUBRIC}"
        );
    }
    let Some(m) = model else { return Ok(None) };
    if m.is_empty() {
        bail!("--model is empty — name a model `claude --model` takes (sonnet, opus, a full id)");
    }
    if !crate::common::config::is_model_name(m) {
        bail!("--model '{m}' is not a model name or id");
    }
    if floored(mode) && below_ship_floor(m) {
        return Err(floor_refusal(m, false));
    }
    Ok(Some(m.to_string()))
}

/// The sonnet floor holds for a child that ships, now or after the discussion.
fn floored(mode: Option<Mode>) -> bool {
    matches!(mode, Some(Mode::Ship | Mode::Discuss))
}

/// A discuss child's tier: what was asked, else opus + high.
fn discuss_defaults(
    model: Option<String>,
    effort: Option<Effort>,
) -> (Option<String>, Option<Effort>) {
    (
        model.or_else(|| Some(DISCUSS_MODEL.to_string())),
        effort.or(Some(DISCUSS_EFFORT)),
    )
}

pub fn run_spawn(mut args: SpawnArgs) -> Result<()> {
    // First, before anything is looked up: the refusal is the rubric, and it must reach
    // whoever wrote the command whatever else is wrong with it.
    if args.ship && args.discuss {
        bail!("--ship and --discuss exclude each other: a discuss child switches itself to ship once the human agrees on the plan");
    }
    let mode = args.mode();
    args.model = check_tier(mode, args.model.as_deref(), args.effort)?;
    if mode == Some(Mode::Discuss) {
        args.defaulted = [
            ("--model", args.model.is_none()),
            ("--effort", args.effort.is_none()),
        ]
        .into_iter()
        .filter_map(|(f, d)| d.then_some(f))
        .collect();
        (args.model, args.effort) = discuss_defaults(args.model.take(), args.effort);
    }
    let manager = resolve_manager(args.from.clone())?;
    let task = text_arg(args.brief.clone())?
        .ok_or_else(|| anyhow!("no brief — say what the work is after `--` (or `-` for stdin)"))?;
    let projects = ProjectRegistry::load();
    let config = projects.projects.get(&args.project).ok_or_else(|| {
        anyhow!(
            "no registered project '{}' (see `hive project list`)",
            args.project
        )
    })?;
    let startup = config.startup_command.clone();
    // The floor holds for what RUNS: a project whose startup command sets its own
    // `--model` wins over the one asked for. Checked before the worktree exists.
    if floored(mode) {
        if let Some(m) = resolve_tier(startup.as_deref(), tier_of(&args)).model {
            if below_ship_floor(&m) {
                return Err(floor_refusal(&m, true));
            }
        }
    }

    // Branch off what the manager has checked out when it lives in the same project:
    // the work comes back to that branch. Another project → its own default base. The
    // fallbacks are `wt new`'s own, resolved HERE so the name recorded for the report is
    // the name the worktree was actually created from.
    let base = args
        .base
        .clone()
        .or_else(|| {
            let cwd = ForkSource::locate(&manager).ok()?.cwd;
            let parent = resolve_parent(&cwd, &WorktreeState::load(), &projects)?;
            (parent.split('/').next() == Some(args.project.as_str()))
                .then(|| crate::cli::fork::current_branch(&cwd).ok())
                .flatten()
        })
        .or_else(|| config.default_base_branch.clone())
        .unwrap_or_else(|| "main".to_string());

    let session = crate::cli::worktree::run_wt_new(
        &args.project,
        &args.branch,
        Some(&base),
        false, // existing branch
        "worktree",
        None,  // prompt — ours is typed below, under the minted id
        false, // auto-approve
        true,  // no startup command
    )?;
    // The worktree exists from here on. Whatever fails next, say what was left and how
    // to remove it — a half-made spawn is otherwise a worktree nobody knows to delete.
    let id = new_uuid()?;
    let started = start_child(
        &args,
        &manager,
        &base,
        &session,
        startup.as_deref(),
        &id,
        &task,
    );
    let dst = match started {
        Ok(dst) => dst,
        Err(e) => {
            forget(&id);
            return Err(e.context(format!(
                "the worktree and its session '{session}' were created, but no conversation \
                 was started in it — remove it with `hive wt delete {} {}`",
                args.project, args.branch
            )));
        }
    };

    println!("Spawned {} → reports to {}", short(&id), short(&manager));
    println!("  running in '{}'", dst.session);
    println!("  at {}", dst.cwd);
    if args.discuss {
        println!("  discuss mode: talk the feature through in its window; it offers to switch");
        println!("  to ship mode when the plan is agreed, and ships only on your yes");
    } else if args.ship {
        println!(
            "  ship mode: it builds, opens and reviews a PR, reports, then sleeps in its window;"
        );
        println!("  questions arrive as `[hive msg]` — answer with `hive msg --reply-to <id>`");
    } else {
        println!(
            "  it will run `hive report` when finished; `hive children` shows where it stands"
        );
    }
    if args.switch && std::env::var_os("TMUX").is_some() {
        crate::common::tmux::switch_to_session(&dst.session);
    }
    Ok(())
}

/// The conversation a new child reports to. Resolved like every other id argument: the
/// 8-char form is what hive prints, and a prefix stored as `reports_to` would be a link
/// nothing can follow. manager → child → grandchild: deeper trees are where nobody reads
/// the reports, so a conversation already that far down starts nothing.
fn resolve_manager(from: Option<String>) -> Result<String> {
    let manager = resolve_id(from, "--from")?;
    // Strict: a child is recorded there before it starts, and its worktree is made before that.
    let depth = crate::cli::msg::depth(&manager, &ConversationSidecar::load_strict()?);
    if depth + 1 > crate::cli::msg::MAX_DEPTH {
        bail!(
            "{} is already {depth} level(s) below a conversation nobody spawned — hive \
             stops at {} (manager → child → grandchild). Do this part yourself, or ask \
             your parent to start it (`hive msg parent`).",
            short(&manager),
            crate::cli::msg::MAX_DEPTH
        );
    }
    Ok(manager)
}

/// Nothing was started under this minted id: drop what was recorded for it.
pub(crate) fn forget(id: &str) {
    let _ = ConversationSidecar::edit(id, |o| *o = Default::default());
}

pub struct AskArgs {
    /// A registered project, or a registered worktree of one (`project/branch`).
    pub key: String,
    pub from: Option<String>,
    pub switch: bool,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    /// The human approves a plan first, and where (`--plan`, `--plan-mode`).
    pub plan: Option<PlanVia>,
    pub brief: Option<String>,
    /// The id to start it under, minted by the machine that asked
    /// (`hive ask <project>@<remote>`), which records the child before it starts.
    pub child_id: Option<String>,
    /// How deep the manager is on the machine that asked (with `child_id`).
    pub manager_depth: Option<usize>,
}

/// What an asked conversation runs on when nothing is asked: it looks things up and
/// edits notes, and it has to judge what needs a human's yes.
pub const ASK_MODEL: &str = "sonnet";
pub const ASK_EFFORT: Effort = Effort::Low;

/// `hive ask`: [`run_spawn`] without the worktree. The child is a new window of the
/// project's own session, in its own checkout, in `task` mode.
pub fn run_ask(args: AskArgs) -> Result<()> {
    if let Some(target) = crate::common::relay::split_target(&args.key) {
        let (key, remote) = target?;
        return run_ask_remote(args, key, remote);
    }
    let model = check_tier(Some(Mode::Task), args.model.as_deref(), args.effort)?;
    let defaulted: Vec<&'static str> = [
        ("--model", model.is_none()),
        ("--effort", args.effort.is_none()),
    ]
    .into_iter()
    .filter_map(|(f, d)| d.then_some(f))
    .collect();
    let model = model.unwrap_or_else(|| ASK_MODEL.to_string());
    let effort = args.effort.unwrap_or(ASK_EFFORT);

    if args.manager_depth.is_some() && args.child_id.is_none() {
        bail!("--manager-depth goes with --child-id (an ask from another machine)");
    }
    let manager = resolve_manager(args.from)?;
    // Asked from another machine: the levels above the manager are there.
    let above = args.manager_depth.unwrap_or(0);
    if above + 1 > crate::cli::msg::MAX_DEPTH {
        bail!(
            "{} is already {above} level(s) below a conversation nobody spawned on the machine \
             that asked — hive stops at {} (manager → child → grandchild)",
            short(&manager),
            crate::cli::msg::MAX_DEPTH
        );
    }
    let task = text_arg(args.brief)?
        .ok_or_else(|| anyhow!("no brief — say what the work is after `--` (or `-` for stdin)"))?;
    // Its session, checkout and auth profile: the target's, never the asker's.
    let dst = ForkTarget::registered(&args.key)?;
    // tmux opens a window whose directory is gone in $HOME instead, without a word.
    if !std::path::Path::new(&dst.cwd).is_dir() {
        bail!(
            "'{}' is registered at {}, which is not a directory",
            args.key,
            dst.cwd
        );
    }
    let project = args.key.split('/').next().unwrap_or(&args.key);
    let startup = ProjectRegistry::load()
        .projects
        .get(project)
        .and_then(|c| c.startup_command.clone());
    if args.plan == Some(PlanVia::Window) && skips_permissions(startup.as_deref()) {
        bail!(
            "--plan-mode can't hold in '{}': its startup command skips all permission checks \
             (--dangerously-skip-permissions). Nothing was started.",
            args.key
        );
    }
    let trust_note = check_trust(&args.key, &dst)?;

    let id = match &args.child_id {
        Some(given) => {
            let known = ConversationSidecar::load()
                .conversations
                .contains_key(given)
                || crate::common::jsonl::find_jsonl_by_session_id_anywhere(given).is_some();
            if !crate::common::process::is_uuidish(given) || known {
                bail!("--child-id {given}: not a fresh conversation id");
            }
            given.clone()
        }
        None => new_uuid()?,
    };
    let prompt = reports::ask_brief(
        &manager,
        &dst.cwd,
        &args.key,
        &task,
        args.plan,
        &dst.session,
    );
    // Two asks into a project with no session yet would both try to create it.
    let lock = crate::common::persistence::lock_cache_file("ask.lock", Duration::from_secs(20));
    // Under the lock, so that two asks at once see each other.
    let mut others = reports::out_in_checkout(
        &dst.cwd,
        &ConversationSidecar::load(),
        crate::common::conversations::gather_conversations,
    );
    // The asker may itself be an asked child of this project.
    others.retain(|c| c.id != manager);
    if above > 0 {
        // Before it starts: a grandchild it asks for is counted from the first moment.
        ConversationSidecar::edit(&id, |o| o.depth_above = Some(above))?;
    }
    let pane = start_in(NewChild {
        id: &id,
        manager: &manager,
        dst: &dst,
        startup: startup.as_deref(),
        prompt: &prompt,
        mode: Some(Mode::Task),
        permission: match args.plan {
            Some(PlanVia::Window) => Permission::Plan,
            Some(PlanVia::Manager) => Permission::NotPlan,
            None => Permission::Auto,
        },
        tier: Tier {
            model: Some(&model),
            effort: Some(effort),
        },
        defaulted: &defaulted,
        spawn: SpawnInfo {
            cwd: dst.cwd.clone(),
            base: None,
            start: None,
        },
        shared: true,
    })
    .map_err(|e| {
        forget(&id);
        e.context(format!("no conversation was started in '{}'", args.key))
    })?;
    // Starting work in a project un-archives it, as everywhere else.
    crate::common::projects::activate_project(&args.key);
    drop(lock);

    println!(
        "Asked {} → {} reports to {}",
        args.key,
        short(&id),
        short(&manager)
    );
    // In full: the short form is looked up among transcripts, and it has none yet.
    println!("  id {id}");
    println!("  running in '{}'", dst.session);
    println!(
        "  at {} (the project's own checkout, no branch made)",
        dst.cwd
    );
    println!("  its answer arrives as `[hive report]`, its questions as `[hive msg]` — read");
    println!("  both with `hive inbox`; `hive children` shows where it stands");
    println!(
        "  after its answer it sleeps in its window, and closes when unused for a day: `hive msg \
         <id> -- …` wakes it for a follow-up"
    );
    print_plan_note(args.plan, "that window");
    if let Some(note) = trust_note {
        println!("  note: {note}");
    }
    if !others.is_empty() {
        let names: Vec<String> = others
            .iter()
            .map(|c| format!("{} ({})", short(&c.id), c.place))
            .collect();
        println!(
            "  note: still out in this same checkout: {}. If both edit the same files they \
             will overwrite each other — `hive read <id>` shows what it is doing",
            names.join(", ")
        );
    }
    if args.switch && std::env::var_os("TMUX").is_some() {
        if let Some(pane) = &pane {
            let _ = crate::common::tmux::command()
                .args(["select-window", "-t", pane])
                .output();
        }
        crate::common::tmux::switch_to_session(&dst.session);
    }
    Ok(())
}

/// `hive ask <project>@<remote>`: the remote's own `hive ask` starts the child, over ssh,
/// under an id minted and recorded here first; the relay brings its reports and questions
/// back (`common/relay.rs`). The brief travels on ssh's stdin.
fn run_ask_remote(args: AskArgs, key: String, remote: String) -> Result<()> {
    use crate::common::relay;
    if args.child_id.is_some() || args.manager_depth.is_some() {
        bail!(
            "--child-id and --manager-depth are for the machine that is asked, not with \
             <project>@<remote>"
        );
    }
    // Checked here as for a local ask, so a refusal costs no connection.
    let model = check_tier(Some(Mode::Task), args.model.as_deref(), args.effort)?
        .unwrap_or_else(|| ASK_MODEL.to_string());
    let effort = args.effort.unwrap_or(ASK_EFFORT);
    let manager = resolve_manager(args.from)?;
    let task = text_arg(args.brief)?
        .ok_or_else(|| anyhow!("no brief — say what the work is after `--` (or `-` for stdin)"))?;
    let r = crate::common::remote::find_remote(&remote)?;
    let (hello, project) = relay::check_remote(&r, &key)?;
    // The remote can't see the levels above the manager: it is told, and adds them.
    let manager_depth = crate::cli::msg::depth(&manager, &ConversationSidecar::load()).to_string();

    let id = new_uuid()?;
    // Before it starts, as for every child: a report can't come from an unknown one.
    ConversationSidecar::edit(&id, |o| {
        o.reports_to = Some(manager.clone());
        o.remote = Some(remote.clone());
        o.spawn = Some(SpawnInfo {
            cwd: project.cwd.clone(),
            base: None,
            start: None,
        });
        o.shared_checkout = true;
        o.parent = Some(key.clone());
        o.spawned_at = Some(chrono::Utc::now().to_rfc3339());
        o.model = Some(model.clone());
        o.effort = Some(effort.name().to_string());
    })?;
    let mut words = vec![
        "ask",
        key.as_str(),
        "--from",
        manager.as_str(),
        "--child-id",
        id.as_str(),
        "--manager-depth",
        manager_depth.as_str(),
        "--model",
        model.as_str(),
        "--effort",
        effort.name(),
    ];
    let knows = hello.plan_to_manager;
    let (flag, rules) = plan_words(args.plan, knows, &project.session);
    words.extend(flag);
    let task = match rules {
        Some(rules) => format!("{}\n\n{rules}", task.trim_end()),
        None => task,
    };
    words.push("-");
    let started = relay::ssh(
        &r,
        &relay::remote_line(&words),
        Some(task.as_bytes()),
        relay::SLOW,
    );
    let said = match started {
        Ok((Some(0), out, _)) => out,
        // Lost, or not finished in time: either way it may be running there.
        Ok((code @ (Some(255) | None), _, err)) => {
            // It knew the project a moment ago, so the link dropped mid-call: the child may
            // be running. Kept; the relay files it as never started if the remote doesn't
            // list it within minutes.
            relay::ensure(&manager);
            bail!(
                "{} — the ask may or may not have started there. Kept as {} for now: if \
                 @{remote} doesn't list it within 3 minutes, `hive children` shows it as \
                 never started",
                relay::explain(&remote, code, &err),
                short(&id)
            );
        }
        Ok((code, _, err)) => {
            forget(&id);
            bail!(
                "{}\nNothing was started.",
                relay::explain(&remote, code, &err)
            );
        }
        Err(e) => {
            forget(&id);
            return Err(e.context("nothing was started"));
        }
    };
    relay::ensure(&manager);

    println!(
        "Asked {key}@{remote} → {} reports to {}",
        short(&id),
        short(&manager)
    );
    println!("  id {id}");
    println!("  running on @{remote} in '{}'", project.session);
    println!(
        "  at {} there (the project's own checkout, no branch made)",
        project.cwd
    );
    println!("  a relay on this machine fetches its reports and questions over ssh; they");
    println!("  arrive as usual — `hive inbox`, `hive children`, `hive msg --reply-to`");
    print_plan_note(args.plan, &format!("its window on @{remote}"));
    if args.plan == Some(PlanVia::Manager) && !knows {
        println!(
            "  note: @{remote} runs an older hive ({}). If '{key}' starts",
            hello.version
        );
        println!("  Claude in plan mode there, or the human answers in the child's window, the");
        println!("  question stays open here until you reply to it. Better: update hive there");
    }
    if !hello.tmux_server {
        println!("  note: no tmux server was running on @{remote}; this ask started one from ssh");
        if !hello.credentials_file && cfg!(target_os = "macos") {
            println!(
                "  note: no Claude login file there: Claude keeps its login in the keychain, \
                 which a tmux started from ssh may not open — if it asks to log in, start \
                 tmux on @{remote} from its own screen and ask again"
            );
        }
    }
    // What the remote said beyond its first lines (notes: trust, others in the checkout).
    for line in said.lines().filter(|l| l.trim_start().starts_with("note:")) {
        println!("  @{remote}: {}", line.trim());
    }
    Ok(())
}

/// What the manager must know about a child that plans first: whose yes it is.
fn print_plan_note(plan: Option<PlanVia>, window: &str) {
    match plan {
        Some(PlanVia::Manager) => {
            println!(
                "  plan first: its plan comes to you as a message (`PLAN: …`). Show it to the"
            );
            println!("  human and send back their own words; you can't approve it for them.");
            println!("  Only its instructions hold it back: --plan-mode is for clean-ups,");
            println!("  deletions and purchases");
        }
        Some(PlanVia::Window) => {
            println!("  plan mode: it does nothing until the human approves its plan in {window}.");
            println!("  It tells you when the plan is there; you can't approve it for them");
        }
        None => {}
    }
}

/// What `hive ask` was asked for. With `--child-id` another machine asks, and there `--plan`
/// keeps the only meaning it had before `--plan-mode`: a lock must not turn into a request
/// because the two builds differ.
pub fn plan_via(
    plan: bool,
    plan_mode: bool,
    plan_to_manager: bool,
    from_machine: bool,
) -> Option<PlanVia> {
    if plan_mode || (plan && from_machine) {
        Some(PlanVia::Window)
    } else if plan || plan_to_manager {
        Some(PlanVia::Manager)
    } else {
        None
    }
}

/// The flag the remote's `hive ask` gets for `plan` ([`plan_via`] reads it there), and what to
/// add to the brief when its own hive would not say it: `knows` false is one from before
/// `--plan-mode`, which tells the manager nothing.
fn plan_words(
    plan: Option<PlanVia>,
    knows: bool,
    session: &str,
) -> (Option<&'static str>, Option<String>) {
    let Some(via) = plan else {
        return (None, None);
    };
    match (via, knows) {
        (PlanVia::Manager, true) => (Some("--plan-to-manager"), None),
        (PlanVia::Window, true) => (Some("--plan"), None),
        (PlanVia::Manager, false) => (None, Some(reports::plan_rules(via, session))),
        (PlanVia::Window, false) => {
            let rule = reports::plan_waiting_rule(session);
            (Some("--plan"), Some(format!("One more thing: {rule}")))
        }
    }
}

/// Refuses a folder where the child would sit at Claude's trust dialog with nobody
/// looking. `Ok(Some(note))` when that can't be told: it starts anyway.
fn check_trust(key: &str, dst: &ForkTarget) -> Result<Option<String>> {
    use crate::common::trust::{check, Trust};
    let config_dir = dst
        .env
        .iter()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| v.as_str());
    match check(std::path::Path::new(&dst.cwd), config_dir) {
        Trust::Trusted => Ok(None),
        Trust::Unknown(why) => Ok(Some(format!(
            "couldn't tell whether Claude trusts {} ({why}). If the new window shows the \
             trust question, the human has to answer it there",
            dst.cwd
        ))),
        Trust::Untrusted => {
            let profile = config_dir
                .map(|d| format!("CLAUDE_CONFIG_DIR={} ", shell_word(d)))
                .unwrap_or_default();
            bail!(
                "Claude has never been told to trust '{key}' ({cwd}), so a conversation \
                 there would stop at that question. Nothing was started. The human has to \
                 open Claude there once and accept:\n\n    cd {dir} && {profile}claude\n\n\
                 Then ask again. Don't accept it for them.",
                cwd = dst.cwd,
                dir = shell_word(&dst.cwd),
            )
        }
        Trust::Home => bail!(
            "'{key}' is the home folder, where Claude asks whether to trust it every time, so \
             a conversation there would stop at that question. Nothing was started. Register \
             the project at a folder of its own."
        ),
    }
}

/// Everything after the worktree exists: park the brief, record the link, type the
/// command into the new session's shell.
fn start_child(
    args: &SpawnArgs,
    manager: &str,
    base: &str,
    session: &str,
    startup: Option<&str>,
    id: &str,
    task: &str,
) -> Result<ForkTarget> {
    let key = WorktreeState::make_key(&args.project, &args.branch);
    let mut dst = ForkTarget::registered(&key)?;
    dst.session = session.to_string();
    dst.fresh_session = true;

    let prompt = reports::brief(manager, &dst.cwd, &args.branch, task, args.mode());
    let start = crate::common::gitcmd::read_only(&dst.cwd, &["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    start_in(NewChild {
        id,
        manager,
        dst: &dst,
        startup,
        prompt: &prompt,
        mode: args.mode(),
        permission: args.permission(),
        tier: tier_of(args),
        defaulted: &args.defaulted,
        spawn: SpawnInfo {
            cwd: dst.cwd.clone(),
            base: Some(base.to_string()),
            start,
        },
        shared: false,
    })?;
    Ok(dst)
}

/// A child about to be started: where, as what, and what its overlay records.
struct NewChild<'a> {
    id: &'a str,
    manager: &'a str,
    dst: &'a ForkTarget,
    startup: Option<&'a str>,
    prompt: &'a str,
    mode: Option<Mode>,
    permission: Permission,
    tier: Tier<'a>,
    defaulted: &'a [&'static str],
    spawn: SpawnInfo,
    /// The checkout is not its own (`ConversationOverlay::shared_checkout`).
    shared: bool,
}

/// Park the prompt, record the child, type its command. Returns the pane when tmux
/// reported one.
fn start_in(child: NewChild) -> Result<Option<String>> {
    let NewChild { id, dst, mode, .. } = child;
    let launch_cmd = spawn_command(
        child.startup,
        id,
        &park_prompt(id, child.prompt),
        child.permission,
        child.tier,
    );
    let command = under_profile(dst, &launch_cmd.command);
    for flag in launch_cmd
        .tier
        .project_wins
        .iter()
        .filter(|f| !child.defaulted.contains(f))
    {
        println!("  the project's startup command sets {flag}: kept the project's, not the one asked for");
    }
    check_typable(&command)?;

    // Its launch dir's owner, known now: `child:<project>` and the report's heading work
    // before any gather has cached it.
    let parent = child
        .shared
        .then(|| resolve_parent(&dst.cwd, &WorktreeState::load(), &ProjectRegistry::load()))
        .flatten();
    // Before launch, like `forked_from`: the id is ours, so the link exists from the
    // child's first moment — a report can never arrive from an unknown child.
    ConversationSidecar::edit(id, |o| {
        o.reports_to = Some(child.manager.to_string());
        o.spawn = Some(child.spawn);
        o.shared_checkout = child.shared;
        if parent.is_some() {
            o.parent = parent;
        }
        o.spawned_at = Some(chrono::Utc::now().to_rfc3339());
        // Before Claude starts: its first hook injects the protocol.
        if let Some(m) = mode {
            o.mode = Some(m);
            o.mode_injected = None;
        }
        // What it actually runs on: the project's own flag when that won.
        o.model = launch_cmd.tier.model.clone();
        o.effort = launch_cmd.tier.effort.clone();
        o.permission_mode = launch_cmd.permission_mode.clone();
    })?;
    launch(dst, &command)
}

/// A conversation that nobody asked for and that reports to nobody, in a project's own checkout.
pub(crate) struct Fresh<'a> {
    pub id: &'a str,
    /// The project's key.
    pub project: &'a str,
    pub dst: &'a ForkTarget,
    pub startup: Option<&'a str>,
    /// Its title (`claude --name`), which no later title of Claude's replaces.
    pub name: &'a str,
    /// Must not start with `-`: Claude would read an option.
    pub prompt: &'a str,
    pub model: &'a str,
    pub effort: Effort,
}

/// Start it in a window of its project's session, where no client moves, in permission mode
/// `auto`. The id of its pane. An error: nothing was started, and nothing is on record.
pub(crate) fn start_fresh(c: Fresh) -> Result<String> {
    let Fresh { id, dst, .. } = c;
    let tier = Tier {
        model: Some(c.model),
        effort: Some(c.effort),
    };
    // Typed instead it would lose its lines, and nobody reads what this prints.
    let file = prompt_dir()
        .map(|d| d.join(format!("{id}.txt")))
        .ok_or_else(|| anyhow!("no cache directory to hold its prompt"))?;
    write_prompt_file(&file, c.prompt)
        .map_err(|e| anyhow!("couldn't write its prompt to {}: {e}", file.display()))?;
    let words = format!("--name {} {}", sh_quote(c.name), cat_arg(&file));
    let launch_cmd = spawn_command(c.startup, id, &words, Permission::Auto, tier);
    let command = under_profile(dst, &launch_cmd.command);
    check_typable(&command)?;
    // What a thaw or a wake gives it again.
    ConversationSidecar::edit(id, |o| {
        o.parent = dst.parent.clone();
        o.model = launch_cmd.tier.model.clone();
        o.effort = launch_cmd.tier.effort.clone();
        o.permission_mode = launch_cmd.permission_mode.clone();
    })?;
    // Not looked up by the session's name: two projects can have the same one.
    let target = SessionTarget {
        cwd: dst.cwd.clone(),
        env: dst.env.clone(),
        project: c.project.to_string(),
    };
    type_in_new_window(&dst.session, Some(target), || command, false).inspect_err(|_| forget(id))
}

/// `command`, made to run under the profile of `dst`.
fn under_profile(dst: &ForkTarget, command: &str) -> String {
    let profile = dst.env.iter().find(|(k, _)| k == "CLAUDE_CONFIG_DIR");
    let profile = profile.map(|(_, v)| v.as_str());
    crate::common::asleep::with_profile(command, profile, &dst.session)
}

/// Measured on the command itself — startup flags, id and all — not on the prompt plus a
/// guess: past the limit the line is cut and nothing runs.
fn check_typable(command: &str) -> Result<()> {
    if command.len() > TYPED_COMMAND_MAX {
        bail!(
            "the command to start the conversation is {} bytes, more than can be typed \
             ({TYPED_COMMAND_MAX}) — the brief could not be parked in a prompt file",
            command.len()
        );
    }
    Ok(())
}

/// The prompt as one shell word: read back from `prompts/<id>.txt` (typed input is cut
/// at about 1,024 bytes, and the brief's footer alone is most of that). If the file
/// can't be written the prompt is quoted inline on one line; the caller checks the
/// whole command against the typing limit either way.
fn park_prompt(id: &str, prompt: &str) -> String {
    let why = match prompt_dir().map(|d| d.join(format!("{id}.txt"))) {
        Some(f) => match write_prompt_file(&f, prompt) {
            Ok(()) => return cat_arg(&f),
            Err(e) => format!("couldn't write the brief to {}: {e}", f.display()),
        },
        None => "no hive cache directory to hold the brief".to_string(),
    };
    eprintln!("hive: {why}; typing it instead");
    // Typed by `send-keys`, where a newline is an Enter.
    sh_quote(&prompt.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Flags that would make the startup command something other than a fresh,
/// interactive conversation under OUR id: another conversation's identity, or a
/// one-shot print run.
const NOT_A_FRESH_CONVERSATION: &[&str] = &[
    "-r",
    "--resume",
    "--session-id",
    "--fork-session",
    "-p",
    "--print",
    // Everything typed after it, our own flags included, would be read as a prompt.
    "--",
];

/// The `--permission-mode` a child starts in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Permission {
    /// The project's startup command or the settings decide.
    Unset,
    /// Auto, unless the project's startup command picks a mode.
    Auto,
    /// Auto, also over a project that starts in plan mode (any other mode it picks is kept):
    /// the plan is approved through the manager, which can't end Claude's plan mode.
    NotPlan,
    /// Plan, whatever the project picks: the human asked to approve first.
    Plan,
}

/// Does the kept startup command turn every permission check off?
fn skips_permissions(startup: Option<&str>) -> bool {
    let words = usable_startup(startup).unwrap_or_default();
    sets_flag(&words, "--dangerously-skip-permissions")
}

/// The model and effort asked for (checked by `check_tier`).
#[derive(Clone, Copy, Default)]
struct Tier<'a> {
    model: Option<&'a str>,
    effort: Option<Effort>,
}

fn tier_of(args: &SpawnArgs) -> Tier<'_> {
    Tier {
        model: args.model.as_deref(),
        effort: args.effort,
    }
}

/// What the child will run on, and which of the asked-for flags the project's own
/// startup command overrode (to be said out loud).
#[derive(Debug, Default, PartialEq)]
struct ResolvedTier {
    model: Option<String>,
    effort: Option<String>,
    project_wins: Vec<&'static str>,
}

/// The command typed into the shell, and the tier it runs on.
struct SpawnCommand {
    command: String,
    tier: ResolvedTier,
    /// The `--permission-mode` in it, the project's or ours; replayed on a resume.
    permission_mode: Option<String>,
}

/// A command line split the way a shell would split it: single and double quotes and
/// backslashes respected, so `--append-system-prompt 'use --model x'` is two words,
/// not five. Enough for the flags hive reads — no expansion is done.
fn shell_split(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut word) = (Vec::new(), String::new(), false);
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                word = true;
                cur.extend(chars.by_ref().take_while(|&c| c != '\''));
            }
            '"' => {
                word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => cur.extend(chars.next()),
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                word = true;
                cur.extend(chars.next());
            }
            c if c.is_whitespace() => {
                if word {
                    out.push(std::mem::take(&mut cur));
                    word = false;
                }
            }
            c => {
                word = true;
                cur.push(c);
            }
        }
    }
    if word {
        out.push(cur);
    }
    out
}

/// The value `words` give `flag` (`--flag v` or `--flag=v`), only where a word IS that
/// option — never text inside another option's quoted value.
fn flag_value(words: &[String], flag: &str) -> Option<String> {
    let mut it = words.iter();
    let mut value = None;
    while let Some(w) = it.next() {
        if w == flag {
            value = it.next().cloned();
        } else if let Some(v) = w.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            value = Some(v.to_string());
        }
    }
    value
}

fn sets_flag(words: &[String], flag: &str) -> bool {
    words
        .iter()
        .any(|w| w == flag || w.starts_with(&format!("{flag}=")))
}

/// The project's startup command as words, when it is kept: a fresh interactive
/// `claude` (see `NOT_A_FRESH_CONVERSATION`). `None` → the child runs plain `claude`.
fn usable_startup(startup: Option<&str>) -> Option<Vec<String>> {
    let words = shell_split(startup.unwrap_or(""));
    let flag_of = |w: &str| w.split('=').next().unwrap_or(w).to_string();
    (words.first().map(String::as_str) == Some("claude")
        && !words
            .iter()
            .any(|w| NOT_A_FRESH_CONVERSATION.contains(&flag_of(w).as_str())))
    .then_some(words)
}

/// The model and effort the child runs on: the project's own flag when its kept
/// startup command sets one, else the one asked for.
fn resolve_tier(startup: Option<&str>, tier: Tier) -> ResolvedTier {
    let words = usable_startup(startup).unwrap_or_default();
    let mut r = ResolvedTier::default();
    for (flag, asked) in [
        ("--model", tier.model.map(str::to_string)),
        ("--effort", tier.effort.map(|e| e.name().to_string())),
    ] {
        let value = if sets_flag(&words, flag) {
            if asked.is_some() {
                r.project_wins.push(flag);
            }
            flag_value(&words, flag)
        } else {
            asked
        };
        match flag {
            "--model" => r.model = value,
            _ => r.effort = value,
        }
    }
    r
}

/// The command typed into the new worktree's shell. The project's startup command is
/// kept when it is a `claude` invocation (its flags are how that project runs Claude),
/// minus `-c` / `--continue` — there is nothing to continue. One that names another
/// conversation or runs non-interactively is not kept at all, and neither is anything
/// that isn't `claude` (an editor, a server): a spawned conversation is plain `claude`.
/// `--model` / `--effort` are added when asked for, unless the kept command already
/// sets them (`ResolvedTier::project_wins`).
fn spawn_command(
    startup: Option<&str>,
    id: &str,
    prompt_word: &str,
    permission: Permission,
    tier: Tier,
) -> SpawnCommand {
    let words = usable_startup(startup);
    // Typed as the project wrote it (its quoting intact), minus `-c` / `--continue`.
    let mut claude = match &words {
        Some(_) => startup
            .unwrap_or("")
            .split_whitespace()
            .filter(|t| !["-c", "--continue"].contains(t))
            .collect::<Vec<_>>()
            .join(" "),
        None => "claude".to_string(),
    };
    let words = words.unwrap_or_default();
    let mut permission_mode = flag_value(&words, "--permission-mode");
    let ours = match permission {
        Permission::Auto if !sets_flag(&words, "--permission-mode") => Some("auto"),
        // After the project's own flag, if any: Claude takes the last one (measured).
        Permission::NotPlan
            if !sets_flag(&words, "--permission-mode")
                || permission_mode.as_deref() == Some("plan") =>
        {
            Some("auto")
        }
        Permission::Plan => Some("plan"),
        _ => None,
    };
    if let Some(mode) = ours {
        claude.push_str(&format!(" --permission-mode {mode}"));
        permission_mode = Some(mode.into());
    }
    let resolved = resolve_tier(startup, tier);
    for (flag, asked) in [
        ("--model", tier.model.map(str::to_string)),
        ("--effort", tier.effort.map(|e| e.name().to_string())),
    ] {
        if let Some(v) = asked.filter(|_| !resolved.project_wins.contains(&flag)) {
            claude.push_str(&format!(" {flag} {}", shell_word(&v)));
        }
    }
    SpawnCommand {
        command: format!("{claude} --session-id {id} {prompt_word}"),
        tier: resolved,
        permission_mode,
    }
}

/// A checked model or effort, or a path, as a shell word: quoted only when it has to be (`[1m]`
/// is a glob to zsh).
fn shell_word(v: &str) -> String {
    if v.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-._/".contains(c))
    {
        v.to_string()
    } else {
        sh_quote(v)
    }
}

pub fn run_report(id: Option<String>, summary: Option<String>) -> Result<()> {
    let explicit = id.is_some();
    let child = resolve_id(id, "--id")?;
    let summary = text_arg(summary)?.ok_or_else(|| {
        anyhow!("no summary — say what was done after `--` (or `-` to read it from stdin)")
    })?;
    // Strict: "reports to no one" must not be the answer of a file that can't be read.
    let overlay = ConversationSidecar::load_strict()?
        .conversations
        .get(&child)
        .cloned()
        .unwrap_or_default();
    let manager = overlay.reports_to.clone().ok_or_else(|| {
        anyhow!(
            "conversation {} reports to no one — only one started by `hive spawn` or `hive ask` does",
            short(&child)
        )
    })?;
    // Where the work is: what spawn recorded, else the transcript's launch dir. This
    // shell's own directory only when it IS the child's shell — with `--id` it belongs
    // to whoever is asking, and its branch would be reported as the child's.
    let cwd = overlay
        .spawn
        .as_ref()
        .map(|s| s.cwd.clone())
        .or_else(|| ForkSource::locate(&child).ok().map(|s| s.cwd))
        .or_else(|| {
            (!explicit)
                .then(|| std::env::current_dir().ok())
                .flatten()
                .map(|p| p.to_string_lossy().into_owned())
        });
    let report = Report {
        id: Some(reports::new_msg_id()),
        kind: Some(reports::Kind::Report),
        to: Some(manager.clone()),
        thread: None,
        reply_to: None,
        reply_needed: false,
        child: child.clone(),
        at: chrono::Utc::now().to_rfc3339(),
        summary,
        parent: cwd
            .as_deref()
            .and_then(|c| resolve_parent(c, &WorktreeState::load(), &ProjectRegistry::load())),
        git: cwd
            .as_deref()
            .filter(|_| !overlay.shared_checkout)
            .and_then(|c| GitFacts::probe(c, overlay.spawn.as_ref())),
        shared: overlay.shared_checkout,
        cwd: cwd.unwrap_or_else(|| "(unknown)".to_string()),
        ended: None,
        host: None,
    };
    let inbox = Inbox::of(&manager)?;
    inbox.append(&report)?;
    // The report is filed; failing here would tell the child it wasn't, and it would
    // report twice. `hive children` just shows it as unreported until the next one.
    if let Err(e) = ConversationSidecar::edit(&child, |o| {
        o.reported_at = Some(report.at.clone());
        o.ended_at = None;
    }) {
        eprintln!("hive report: filed, but couldn't record it on this conversation ({e})");
    }

    println!("Reported to manager {}.", short(&manager));
    match &report.git {
        Some(g) => {
            println!("  {}", g.line());
            if g.dirty + g.untracked > 0 {
                println!("  ! uncommitted work is not on the branch — commit it and report again");
            }
        }
        None if report.shared => println!(
            "  without git facts: this checkout is shared, so its changes may not be yours"
        ),
        None => println!("  ! the worktree's git state could not be read — the report says so"),
    }
    if crate::common::foreman::where_held(&manager).is_some() {
        println!(
            "  it is in foreman, which does not read this inbox: it is told in a window of hive's, \
             once foreman has let it go"
        );
    }
    // Only from inside: there is a turn to wait for. Its step looks at everything again, so a
    // child that can't go stays awake.
    let inside = crate::cli::fork::running_conversation_id().as_deref() == Some(child.as_str());
    let sleeps = inside
        && crate::cli::stage::defer(&["sleep", "--now", "--reported", &child])
            .inspect_err(|e| {
                crate::common::debug::debug_log(&format!("report {child}: stays awake: {e}"))
            })
            .is_ok();
    // The pointer is a nudge; the report is already safe in the inbox.
    match reports::spawn_detached(&["deliver", &manager]) {
        Ok(()) => println!("  the manager is being told; your part is done — end your turn"),
        Err(e) => println!("  saved to its inbox, but the nudge couldn't start ({e})"),
    }
    if sleeps {
        println!(
            "  You sleep once it ends, and a message wakes you with all you know. Don't close"
        );
        println!("  yourself. After any further work, report again.");
    }
    Ok(())
}

/// `hive deliver <manager>` (hidden): type ONE pointer line for everything in the
/// manager's inbox it hasn't been told about — as soon as that is safe. Idempotent:
/// with nothing unannounced it does nothing. `appear`: for this many seconds a manager
/// with no window is "not up yet" (just thawed) rather than gone.
pub fn run_deliver(manager: &str, appear_secs: u64, timeout_secs: Option<u64>) -> Result<()> {
    let inbox = Inbox::of(manager)?;
    // A manager that is not up yet, with a `frozen.json` that can't be read: it may still come.
    let woken = |reg: &_, waited: Duration| match reports::wake_if_due(manager, reg) {
        Err(_) if waited < Duration::from_secs(appear_secs) => Ok(false),
        woken => woken,
    };
    let timeout = Duration::from_secs(timeout_secs.unwrap_or(DELIVER_TIMEOUT_SECS));
    let appear = Duration::from_secs(appear_secs);
    let start = Instant::now();
    // The pointer is sitting in the manager's input box, typed by us and not yet
    // submitted: the next pass presses Enter instead of typing it a second time.
    let mut typed = false;
    let mut tries = 0;
    // A waiting manager can be due with nothing new in its inbox: its last child was
    // killed, and nothing recorded that. Checked once, before the early return below.
    if inbox.unannounced() == 0 && waits(manager) {
        // A wake without it could start a second Claude.
        let _wake = crate::common::asleep::locked(manager)?;
        let reg = crate::common::conversations::gather_conversations();
        if reports::wake_if_due(manager, &reg)? {
            return Ok(());
        }
    }
    loop {
        if inbox.unannounced() == 0 {
            println!("deliver {}: nothing unannounced", short(manager));
            return Ok(());
        }
        // No lock → another waiter is on this manager; it re-reads the inbox every
        // pass, so it will see our report. Stay until that is true.
        if let Some(_lock) = inbox.try_lock() {
            // Held for the whole pass: the freeze `hive wait` ends in takes it too, so
            // the window we are about to type into is not killed under the keys, and a
            // manager frozen meanwhile is seen as frozen (see `Inbox::wake_lock`).
            let _wake = inbox.wake_lock();
            let reg = crate::common::conversations::gather_conversations();
            let conv = reg.conversations.get(manager);
            // Loaded again first, in its window, where nobody's screen moves. It starts a
            // waiter of its own for the pointer. When it can't be, the message stays in the
            // inbox, and the view says that one waits.
            if conv.is_some_and(|c| c.is_asleep()) {
                if _wake.is_none() {
                    bail!(
                        "deliver {}: its lock can't be taken, so it still sleeps",
                        short(manager)
                    );
                }
                if crate::common::asleep::held_after_reboot(manager, &reg) {
                    println!(
                        "deliver {}: no Claude runs here, as after a reboot — kept in its inbox \
                         until its window is back",
                        short(manager)
                    );
                    return Ok(());
                }
                // Its own wait says what wakes it. The wake announces all that came by then.
                if sleeps_for_wait(manager) {
                    if !reports::wake_if_due(manager, &reg)? {
                        println!("deliver {}: kept for when its wait is met", short(manager));
                    }
                    return Ok(());
                }
                let woken = crate::common::asleep::wake_locked(manager, &reg)?;
                println!(
                    "deliver {}: woke it in '{}'",
                    short(manager),
                    woken.session()
                );
                return Ok(());
            }
            let placed = conv.and_then(|c| c.placement.as_ref());
            // Claude's own record must exist: a window whose Claude is still loading
            // reads as idle from the transcript, and its startup dialogs eat keys.
            let up = crate::common::claude_sessions::load_all()
                .iter()
                .any(|s| s.session_id.as_deref() == Some(manager) && s.status.is_some());
            // Open in a window while foreman holds it: not now, as if it were still starting.
            let up = up && crate::common::foreman::where_held(manager).is_none();
            let status = conv.and_then(|c| c.status.as_ref()).filter(|_| up);
            match (reports::gate(placed.is_some(), status), placed) {
                // It asked to wait and its freeze is still to come: a line typed now
                // starts a turn in a window about to be killed. Met → it is typed, and
                // the freeze step sees the same and leaves the window alone.
                (Gate::Send, Some(_)) if held_for_wait(manager, &reg) => {}
                (Gate::Send, Some(p)) => {
                    let all = inbox.load();
                    let state = inbox.state();
                    let from = state.notified.max(state.read).min(all.len());
                    let new: Vec<&Report> = all[from..].iter().flatten().collect();
                    let target = p
                        .pane_id
                        .clone()
                        .unwrap_or_else(|| exact_window(&p.session_name, &p.window_index));
                    let outcome = if new.is_empty() {
                        // Only unreadable lines: nothing to say, but they are accounted for.
                        Announced::Submitted
                    } else {
                        announce(manager, &target, &reports::pointer(&new), typed)?
                    };
                    match outcome {
                        // The ONLY path that moves the cursor: a report is "announced"
                        // when the manager's transcript holds the pointer, not when we
                        // pressed keys.
                        Announced::Submitted => {
                            let n = all.len();
                            inbox.update_state(|s| s.notified = s.notified.max(n))?;
                            typed = false;
                            tries = 0;
                            println!(
                                "deliver {}: announced {} report(s) in {target} after {:.0}s",
                                short(manager),
                                new.len(),
                                start.elapsed().as_secs_f32()
                            );
                            continue;
                        }
                        Announced::PromptOpened => {
                            typed = true;
                            println!(
                                "deliver {}: a prompt opened in {target}; holding",
                                short(manager)
                            );
                        }
                        Announced::NoReceipt => {
                            tries += 1;
                            // After an Enter-only pass found nothing, the text is not
                            // there any more (a dialog can clear the box): type it again.
                            typed = !typed;
                            if tries >= MAX_ANNOUNCE_TRIES {
                                bail!(
                                    "deliver {}: typed into {target} {tries} times and the \
                                     transcript never showed it — the reports stay unannounced \
                                     in its inbox",
                                    short(manager)
                                );
                            }
                        }
                    }
                }
                (Gate::Gone, _) if woken(&reg, start.elapsed())? => {
                    // The thaw started its own waiter for the pointer.
                    return Ok(());
                }
                (Gate::Gone, _) if start.elapsed() >= appear => {
                    println!(
                        "deliver {}: no window — kept in its inbox until it is thawed or resumed",
                        short(manager)
                    );
                    return Ok(());
                }
                _ => {}
            }
        }
        if start.elapsed() >= timeout {
            bail!(
                "deliver {}: still not safe to type after {}s — the reports stay in its inbox",
                short(manager),
                timeout.as_secs()
            );
        }
        // Quick at first (a prompt is usually answered soon, a thawed Claude is up in
        // seconds), then slow: each pass is a registry gather.
        let nap = if start.elapsed() < Duration::from_secs(120) {
            2
        } else {
            15
        };
        std::thread::sleep(Duration::from_secs(nap));
    }
}

/// Has `manager` a `hive wait` on record? One overlay read.
fn waits(manager: &str) -> bool {
    ConversationSidecar::load()
        .conversations
        .get(manager)
        .is_some_and(|o| o.wait.is_some())
}

/// Did it stop for a `hive wait`? A wait that is only asked for does not count.
fn sleeps_for_wait(manager: &str) -> bool {
    ConversationSidecar::load()
        .conversations
        .get(manager)
        .and_then(|o| o.wait.as_ref())
        .is_some_and(|w| w.armed)
}

/// [`reports::hold_for_unarmed`] with its facts read.
fn held_for_wait(manager: &str, reg: &crate::common::registry::ConversationRegistry) -> bool {
    let sidecar = ConversationSidecar::load();
    let Some(wait) = sidecar
        .conversations
        .get(manager)
        .and_then(|o| o.wait.clone())
    else {
        return false;
    };
    let age = chrono::DateTime::parse_from_rfc3339(&wait.at)
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds())
        .unwrap_or(i64::MAX);
    let met = reports::assess(manager, &wait, &sidecar, reg, &FrozenState::load()).met;
    reports::hold_for_unarmed(Some(&wait), met, age)
}

/// The marker a report pointer starts with — what [`announce`] looks for in the
/// manager's transcript to know the line was submitted. A message's pointer starts
/// with `[hive msg]` instead ([`pointer_mark`]).
const POINTER_MARK: &str = "[hive report]";

/// The `[hive …]` tag a pointer starts with: its receipt in the transcript.
fn pointer_mark(text: &str) -> &str {
    match text.find(']') {
        Some(i) if text.starts_with("[hive ") => &text[..=i],
        _ => POINTER_MARK,
    }
}

/// Passes that end with no receipt before a waiter gives up (the reports stay
/// unannounced; the next report, thaw or resume starts a new waiter).
const MAX_ANNOUNCE_TRIES: u32 = 4;

/// What became of one attempt to put the pointer in front of the manager.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Announced {
    /// The manager's transcript holds the pointer.
    Submitted,
    /// A prompt opened before Enter could be pressed: the text is typed, unsent.
    PromptOpened,
    /// Typed and entered, and the transcript shows nothing.
    NoReceipt,
}

/// Type the pointer and make sure it was SUBMITTED. Measured: typed the moment a
/// prompt closed, the text reached the input box and the Enter did not submit it — the
/// pointer sat there unsent. A submitted line is in the transcript at once (as a user
/// message, or a `queue-operation` when mid-turn), so that is the receipt: no receipt,
/// press Enter again — unless a prompt has opened meanwhile, where Enter is an answer.
/// `already_typed`: an earlier pass left the text in the box; only Enter is needed.
///
/// `manager` is the conversation that is typed into. `text` is one line that starts with a
/// `[hive …]` tag, which the receipt is looked up by. The caller has checked that this is a
/// moment to type: the text is typed before the first look at the status here.
pub(crate) fn announce(
    manager: &str,
    target: &str,
    text: &str,
    already_typed: bool,
) -> Result<Announced> {
    // No transcript, no receipt to look for — and typing blind is how a report gets
    // marked delivered when it wasn't.
    let transcript = crate::common::jsonl::find_jsonl_by_session_id_anywhere(manager)
        .ok_or_else(|| anyhow!("no transcript for {manager}: can't confirm a delivery"))?;
    let before = std::fs::metadata(&transcript).map(|m| m.len()).unwrap_or(0);
    let key = |args: &[&str]| {
        crate::common::tmux::command()
            .arg("send-keys")
            .args(["-t", target])
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    // `-l`: nothing in the text is read as a key name. Enter is its own key, after a
    // beat — sent on the heels of the text it can be taken as part of a paste.
    if !already_typed && !key(&["-l", text]) {
        bail!("couldn't type into {target}");
    }
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(200));
        let blocked = crate::common::claude_sessions::load_all().iter().any(|s| {
            s.session_id.as_deref() == Some(manager)
                && s.status == Some(crate::common::claude_sessions::ClaudeSessionStatus::Waiting)
        });
        if blocked {
            return Ok(Announced::PromptOpened);
        }
        if !key(&["Enter"]) {
            bail!("couldn't press Enter in {target}");
        }
        std::thread::sleep(Duration::from_millis(1500));
        if grew_with(&transcript, before, pointer_mark(text)) {
            return Ok(Announced::Submitted);
        }
    }
    Ok(Announced::NoReceipt)
}

/// Does what was appended to `path` after byte `from` contain `needle`?
fn grew_with(path: &std::path::Path, from: u64, needle: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_err() || f.read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf).contains(needle)
}

pub fn run_inbox(id: Option<String>, all: bool, peek: bool) -> Result<()> {
    let manager = resolve_id(id, "--id")?;
    // Children on other machines: what they filed there, brought in now.
    crate::common::relay::pull_now(&manager);
    let inbox = Inbox::of(&manager)?;
    let entries = inbox.load();
    let state = inbox.state();
    let from = if all {
        0
    } else {
        state.read.min(entries.len())
    };
    let shown: Vec<&Report> = entries[from..].iter().flatten().collect();
    if shown.is_empty() {
        match entries.len() {
            0 => println!("Nothing in the inbox of {}.", short(&manager)),
            n => println!(
                "Nothing new for {} ({n} read — `--all` shows them).",
                short(&manager)
            ),
        }
    }
    let sent = inbox.load_sent();
    let owed = reports::owed(&entries, &sent);
    for r in &shown {
        println!("{}", render(r, owed.iter().any(|o| o.id == r.id)));
    }
    if !owed.is_empty() {
        println!("Owed replies ({}):", owed.len());
        for m in &owed {
            println!(
                "  {} from {} ({}): \"{}\"{}",
                m.id.as_deref().unwrap_or("?"),
                short(&m.child),
                m.parent.as_deref().unwrap_or("no project"),
                m.gist(80),
                if m.is_plan() {
                    " — only the human can approve it"
                } else {
                    ""
                }
            );
        }
        println!("  answer with `hive msg --reply-to <id> -- <text>`");
    }
    if !peek && state.read < entries.len() {
        let n = entries.len();
        inbox.update_state(|s| s.read = s.read.max(n))?;
    }
    Ok(())
}

/// `owed`: it still waits for this conversation's reply.
fn render(r: &Report, owed: bool) -> String {
    if r.is_msg() {
        return render_msg(r, owed);
    }
    let mut s = format!(
        "── {} {} · {} · {}\n",
        if r.ended.is_some() {
            "NO REPORT from"
        } else {
            "report from"
        },
        short(&r.child),
        place(r),
        crate::common::frozen::relative_time(&r.at),
    );
    match &r.git {
        Some(g) => s.push_str(&format!("   {}\n", g.line())),
        None if r.shared => {}
        None => s.push_str("   (git state could not be read)\n"),
    }
    if r.shared {
        s.push_str(&format!(
            "   in {} (a shared checkout: changes there may be someone else's)\n\n",
            r.cwd
        ));
    } else {
        s.push_str(&format!("   worktree {}\n\n", r.cwd));
    }
    for line in r.summary.trim().lines() {
        s.push_str(&format!("   {line}\n"));
    }
    s
}

/// Where an entry's sender works: `hive/feature-x`, or `argus@homeserver` for one the
/// relay brought from another machine.
fn place(r: &Report) -> String {
    let p = r.parent.as_deref().unwrap_or("(no project)");
    match &r.host {
        Some(h) => format!("{p}@{h}"),
        None => p.to_string(),
    }
}

/// `── msg m_7f3a2c1d from 1234abcd · hive/messages · 2m ago · REPLY NEEDED`
fn render_msg(r: &Report, owed: bool) -> String {
    let id = r.id.as_deref().unwrap_or("?");
    let mut s = format!(
        "── msg {id} from {} · {} · {}{}\n",
        short(&r.child),
        place(r),
        crate::common::frozen::relative_time(&r.at).trim(),
        match (r.reply_needed, owed) {
            (true, true) => " · REPLY NEEDED",
            (true, false) => " · answered",
            _ => "",
        },
    );
    if let Some(to) = &r.reply_to {
        s.push_str(&format!("   in reply to {to}\n"));
    }
    if let Some(t) = r.thread.as_ref().filter(|t| Some(*t) != r.id.as_ref()) {
        s.push_str(&format!("   thread {t}\n"));
    }
    s.push('\n');
    for line in r.summary.trim().lines() {
        s.push_str(&format!("   {line}\n"));
    }
    if owed {
        s.push_str(&format!(
            "\n   answer: hive msg --reply-to {id} -- '<your answer>'\n"
        ));
        if r.is_plan() {
            s.push_str(
                "   It is a plan, and only the human can approve it: show it to them, ask, and \
                 answer with\n   exactly what they say. Their yes covers what it lists, nothing \
                 more.\n",
            );
        }
    }
    s
}

/// What `hive children` needs to know about one child, lifted out of the registry so
/// the wording below is testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildRun {
    /// No transcript hive can see.
    Gone,
    Frozen,
    /// Put to sleep, whether or not a window shows its view.
    Asleep,
    Closed,
    /// In a window, waiting on a human decision.
    Blocked,
    /// In a window, its plan waiting for the human's approval (`hive ask --plan-mode`).
    PlanWaiting,
    /// In a window, turn ended.
    Idle,
    /// In a window, mid-turn or with background work running.
    Working,
}

fn child_run(conv: Option<&Conversation>) -> ChildRun {
    use crate::ipc::messages::SessionStatus;
    let Some(c) = conv else {
        return ChildRun::Gone;
    };
    if c.is_asleep() {
        return ChildRun::Asleep;
    }
    if c.placement.is_none() {
        return if c.is_frozen() {
            ChildRun::Frozen
        } else {
            ChildRun::Closed
        };
    }
    match c.status.as_ref().map(|s| &s.status) {
        Some(SessionStatus::PlanReview) => ChildRun::PlanWaiting,
        Some(s) if s.blocks_human() => ChildRun::Blocked,
        Some(SessionStatus::Waiting) | None => ChildRun::Idle,
        Some(_) => ChildRun::Working,
    }
}

/// Where a spawned conversation stands, for `hive children`. A Stop hook can't say
/// "finished" (it fires at every turn end), so the one state worth a name is the gap:
/// not working, and no report. `reported`: how long ago, when it has. `ask`: the question it
/// rests on.
fn child_state(run: ChildRun, reported: Option<&str>, ask: Option<&OpenAsk>) -> String {
    let resting = match run {
        ChildRun::Blocked => return "blocked — needs a human".into(),
        ChildRun::PlanWaiting => {
            return "waiting for the human to approve its plan, in its window".into()
        }
        ChildRun::Working => {
            return match reported {
                Some(ago) => format!("working (last reported {ago})"),
                None => "working".into(),
            }
        }
        ChildRun::Gone => {
            return match reported {
                Some(ago) => format!("reported {ago}"),
                None => "gone — never reported".into(),
            }
        }
        ChildRun::Idle => "idle",
        ChildRun::Frozen => "frozen",
        ChildRun::Asleep if ask.is_some() => "asleep",
        ChildRun::Asleep => "asleep (a message wakes it)",
        ChildRun::Closed => "closed",
    };
    // A closed one waits for nothing.
    let ask = ask
        .filter(|_| run != ChildRun::Closed)
        .map(OpenAsk::describe);
    match (reported, ask) {
        (Some(ago), Some(ask)) => format!("reported {ago} · {resting}, {ask}"),
        (Some(ago), None) => format!("reported {ago} · {resting}"),
        (None, Some(ask)) => format!("{resting}, {ask}"),
        (None, None) => format!("{resting} — NOT reported"),
    }
}

/// [`child_state`], and which window when the human has to go there.
fn child_line(
    run: ChildRun,
    reported: Option<&str>,
    ask: Option<&OpenAsk>,
    window: Option<&str>,
) -> String {
    let state = child_state(run, reported, ask);
    match (run, window) {
        (ChildRun::PlanWaiting, Some(w)) => format!("{state} ({w})"),
        _ => state,
    }
}

/// A child on another machine: what its machine sent. `plan_up`: how long ago its last word
/// was that a plan waits in its window.
fn remote_child_line(
    reported: Option<&str>,
    ended: bool,
    ask: Option<&OpenAsk>,
    plan_up: Option<&str>,
) -> String {
    let state = match (reported, ended) {
        (Some(ago), _) => format!("reported {ago}"),
        (None, true) => return "ended — NOT reported".into(),
        (None, false) => "out".into(),
    };
    match (ask, plan_up) {
        (Some(ask), _) => format!("{state} — {}", ask.describe()),
        (None, Some(ago)) => {
            format!("{state} — said {ago} that its plan waits for the human, in its window there")
        }
        (None, None) if reported.is_some() => state,
        (None, None) => "out — no report yet".into(),
    }
}

/// The line `hive children` ends with for a manager that ran `hive wait`.
fn wait_line(wait: &reports::Wait, a: &reports::Assessment) -> String {
    let out: Vec<&str> = a.out().iter().map(|c| c.place.as_str()).collect();
    let mode = wait.mode.flag();
    match (wait.armed, a.met) {
        (true, true) => format!("waiting ({mode}) — met: it is being woken"),
        (true, false) => format!(
            "stopped, waiting ({mode}) for: {} — Enter in its window wakes it by hand",
            out.join(", ")
        ),
        (false, _) => format!("asked to wait ({mode}) — still awake"),
    }
}

pub fn run_children(id: Option<String>) -> Result<()> {
    let manager = resolve_id(id, "--id")?;
    // Strict: an agent acts on "has spawned nothing".
    let sidecar = ConversationSidecar::load_strict()?;
    let mut kids: Vec<_> = sidecar
        .conversations
        .iter()
        .filter(|(_, o)| o.reports_to.as_deref() == Some(manager.as_str()))
        .collect();
    if kids.is_empty() {
        println!("{} has spawned nothing.", short(&manager));
        return Ok(());
    }
    // A relay that died with this machine (a reboot) starts again from here.
    crate::common::relay::ensure(&manager);
    let reg = crate::common::conversations::gather_conversations();
    kids.sort_by_key(|(id, o)| (o.parent.clone(), (*id).clone()));
    let (entries, sent) =
        Inbox::of(&manager).map_or_else(|_| Default::default(), |i| (i.load(), i.load_sent()));
    let asks = reports::open_asks(&entries, &sent);
    let ago = |at: &str| crate::common::frozen::relative_time(at).trim().to_string();
    for (id, o) in kids {
        let reported = o.reported_at.as_deref().map(ago);
        let ask = asks.get(id);
        if let Some(host) = &o.remote {
            // Nothing here runs under its id: its state is what its machine sent.
            let last = entries.iter().flatten().rfind(|r| r.child == **id);
            let plan_up = last.filter(|r| r.says_plan_waits()).map(|r| ago(&r.at));
            let state = remote_child_line(
                reported.as_deref(),
                o.ended_at.is_some(),
                ask,
                plan_up.as_deref(),
            );
            println!(
                "{}  {:<28}  {:<12}  {state}",
                short(id),
                format!("{}@{host}", o.parent.as_deref().unwrap_or("(no project)")),
                tier_label(o.model.as_deref(), o.effort.as_deref()),
            );
            continue;
        }
        let conv = reg.conversations.get(id.as_str());
        let place = conv
            .and_then(|c| c.parent.clone())
            .or_else(|| o.parent.clone())
            .unwrap_or_else(|| "(no project)".into());
        let window = conv
            .and_then(|c| c.placement.as_ref())
            .map(|p| format!("'{}' window {}", p.session_name, p.window_index));
        let line = match conv.and_then(Conversation::in_foreman) {
            Some(there) => there,
            None => child_line(child_run(conv), reported.as_deref(), ask, window.as_deref()),
        };
        println!(
            "{}  {:<28}  {:<12}  {line}",
            short(id),
            place,
            tier_label(o.model.as_deref(), o.effort.as_deref()),
        );
    }
    let unread = Inbox::of(&manager).map_or(0, |i| entries.len().saturating_sub(i.state().read));
    if unread > 0 {
        println!("\n{unread} unread report(s) — `hive inbox`");
    }
    if let Some(wait) = sidecar
        .conversations
        .get(&manager)
        .and_then(|o| o.wait.clone())
    {
        match FrozenState::load_strict() {
            Ok(frozen) => {
                let a = reports::assess(&manager, &wait, &sidecar, &reg, &frozen);
                println!("\n{}", wait_line(&wait, &a));
            }
            Err(e) => println!(
                "\nwaiting ({}), and not woken before this is solved: {e}\n  A child listed as \
                 closed may be frozen.",
                wait.mode.flag()
            ),
        }
        // Asking is also the way to have the wait checked by hand: a child lost to a
        // kill or a reboot is only noticed when something looks.
        if wait.armed {
            let _ = reports::spawn_detached(&["deliver", &manager]);
        }
    }
    Ok(())
}

/// `fable/low` for `hive children`; `-` when it was started on the defaults.
fn tier_label(model: Option<&str>, effort: Option<&str>) -> String {
    match (model, effort) {
        (None, None) => "-".into(),
        (m, e) => format!("{}/{}", m.unwrap_or("default"), e.unwrap_or("default")),
    }
}

/// The conversation a command is about: the id given with `flag` (full, or a prefix of
/// one hive can see), else the one running this. Always a full conversation id — it
/// becomes an overlay key and an inbox file name.
pub(crate) fn resolve_id(id: Option<String>, flag: &str) -> Result<String> {
    use crate::common::process::is_uuidish;
    let Some(wanted) = id.map(|w| w.trim().to_string()) else {
        return crate::cli::fork::running_conversation_id()
            .filter(|r| is_uuidish(r))
            .ok_or_else(|| anyhow!("not inside a Claude conversation — pass {flag} <uuid>"));
    };
    if is_uuidish(&wanted) {
        return Ok(wanted);
    }
    if wanted.is_empty() || !wanted.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        bail!("'{wanted}' is not a conversation id ({flag} takes a uuid or a prefix of one)");
    }
    let reg = crate::common::conversations::gather_conversations();
    let mut hits = reg
        .conversations
        .keys()
        .filter(|k| k.starts_with(&wanted) && is_uuidish(k));
    match (hits.next(), hits.next()) {
        (Some(k), None) => Ok(k.clone()),
        (Some(_), Some(_)) => bail!("'{wanted}' matches several conversations"),
        _ => bail!("no conversation '{wanted}' that hive can see"),
    }
}

/// A trailing free-text argument; `-` reads stdin (a brief or a summary is often long
/// and multi-line). Blank is `None`.
pub(crate) fn text_arg(arg: Option<String>) -> Result<Option<String>> {
    let text = match arg.as_deref().map(str::trim) {
        Some("-") => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            s
        }
        Some(t) => t.to_string(),
        None => return Ok(None),
    };
    Ok(Some(text.trim().to_string()).filter(|t| !t.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "38139292-442c-47ff-8169-51a81aae73fa";

    #[test]
    fn a_spawn_starts_a_fresh_conversation_under_the_minted_id() {
        let cmd = spawn_command(None, ID, "'do it'", Permission::Unset, Tier::default()).command;
        assert_eq!(cmd, format!("claude --session-id {ID} 'do it'"));
        // Not a fork: nothing is resumed.
        assert!(!cmd.contains("--resume") && !cmd.contains("--fork-session"));
        // …and the window is attributed to that id even with no session record yet.
        assert_eq!(
            crate::common::process::parse_resume_id(&cmd).as_deref(),
            Some(ID)
        );
    }

    #[test]
    fn a_ship_child_runs_in_auto_mode_unless_the_project_picks_one() {
        assert_eq!(
            spawn_command(None, ID, "'x'", Permission::Auto, Tier::default()).command,
            format!("claude --permission-mode auto --session-id {ID} 'x'")
        );
        assert_eq!(
            spawn_command(
                Some("claude --permission-mode plan"),
                ID,
                "'x'",
                Permission::Auto,
                Tier::default()
            )
            .command,
            format!("claude --permission-mode plan --session-id {ID} 'x'")
        );
    }

    #[test]
    fn a_startup_command_that_ends_its_options_is_not_kept() {
        let c = spawn_command(
            Some("claude --chrome --"),
            ID,
            "'x'",
            Permission::Plan,
            Tier::default(),
        );
        assert_eq!(
            c.command,
            format!("claude --permission-mode plan --session-id {ID} 'x'")
        );
    }

    #[test]
    fn plan_wins_over_the_mode_the_project_picks() {
        let c = spawn_command(None, ID, "'x'", Permission::Plan, Tier::default());
        assert_eq!(
            c.command,
            format!("claude --permission-mode plan --session-id {ID} 'x'")
        );
        assert_eq!(c.permission_mode.as_deref(), Some("plan"));
        // The last one wins in Claude.
        let own = Some("claude --permission-mode auto --chrome");
        let c = spawn_command(own, ID, "'x'", Permission::Plan, Tier::default());
        assert_eq!(
            c.command,
            format!(
                "claude --permission-mode auto --chrome --permission-mode plan --session-id {ID} 'x'"
            )
        );
        assert_eq!(c.permission_mode.as_deref(), Some("plan"));
        // One approved through the manager is never in it; another mode the project picks stays.
        for (own, want) in [
            (None, "auto"),
            (Some("claude --permission-mode plan"), "auto"),
            (Some("claude --permission-mode=plan"), "auto"),
            (Some("claude --permission-mode acceptEdits"), "acceptEdits"),
            // The last one is the one Claude takes.
            (
                Some("claude --permission-mode auto --permission-mode plan"),
                "auto",
            ),
            (
                Some("claude --permission-mode plan --permission-mode default"),
                "default",
            ),
        ] {
            let c = spawn_command(own, ID, "'x'", Permission::NotPlan, Tier::default());
            assert_eq!(c.permission_mode.as_deref(), Some(want), "{own:?}");
            let last = format!("--permission-mode {want} --session-id {ID} 'x'");
            assert!(c.command.ends_with(&last), "{}", c.command);
        }
        assert!(skips_permissions(Some(
            "claude --dangerously-skip-permissions"
        )));
        assert!(!skips_permissions(own) && !skips_permissions(None));
    }

    const FABLE_LOW: Tier = Tier {
        model: Some("fable"),
        effort: Some(Effort::Low),
    };

    #[test]
    fn model_and_effort_are_passed_unless_the_project_sets_them() {
        let c = spawn_command(None, ID, "'x'", Permission::Auto, FABLE_LOW);
        assert_eq!(
            c.command,
            format!(
                "claude --permission-mode auto --model fable --effort low --session-id {ID} 'x'"
            )
        );
        assert_eq!(
            c.tier,
            ResolvedTier {
                model: Some("fable".into()),
                effort: Some("low".into()),
                project_wins: vec![],
            }
        );

        // The project's own flags win, in either spelling and either quoting, are
        // named, and are what gets recorded.
        let c = spawn_command(
            Some(r#"claude --model="opus" --effort 'high'"#),
            ID,
            "'x'",
            Permission::Unset,
            FABLE_LOW,
        );
        assert_eq!(
            c.command,
            format!(r#"claude --model="opus" --effort 'high' --session-id {ID} 'x'"#)
        );
        assert_eq!(c.tier.project_wins, vec!["--model", "--effort"]);
        assert_eq!(c.tier.model.as_deref(), Some("opus"));
        assert_eq!(c.tier.effort.as_deref(), Some("high"));

        // Flag text inside another option's quoted value is not that flag.
        let c = spawn_command(
            Some("claude --append-system-prompt 'Explain when --model is useful'"),
            ID,
            "'x'",
            Permission::Unset,
            FABLE_LOW,
        );
        assert!(c
            .command
            .contains("useful' --model fable --effort low --session-id"));
        assert!(c.tier.project_wins.is_empty());
        assert_eq!(c.tier.model.as_deref(), Some("fable"));

        // A startup that isn't reused doesn't block them.
        let c = spawn_command(
            Some("claude --model x -p"),
            ID,
            "'x'",
            Permission::Unset,
            FABLE_LOW,
        );
        assert!(c
            .command
            .starts_with("claude --model fable --effort low --session-id"));
        assert!(c.tier.project_wins.is_empty());

        // Nothing asked: the project's value is still what runs, and nothing is "won".
        let c = spawn_command(
            Some("claude --model sonnet"),
            ID,
            "'x'",
            Permission::Unset,
            Tier::default(),
        );
        assert_eq!(c.tier.model.as_deref(), Some("sonnet"));
        assert!(c.tier.project_wins.is_empty());

        // A model with shell characters is quoted.
        let c = spawn_command(
            None,
            ID,
            "'x'",
            Permission::Unset,
            Tier {
                model: Some("claude-opus-5-5[1m]"),
                effort: None,
            },
        );
        assert!(c
            .command
            .contains("--model 'claude-opus-5-5[1m]' --session-id"));
        assert_eq!(c.tier.model.as_deref(), Some("claude-opus-5-5[1m]"));
    }

    #[test]
    fn the_shell_split_follows_quotes() {
        assert_eq!(
            shell_split(r#"claude  --a 'b c' --d="e f" g\ h 'it'"'"'s'"#),
            vec!["claude", "--a", "b c", "--d=e f", "g h", "it's"]
        );
        assert_eq!(shell_split(""), Vec::<String>::new());
        assert_eq!(shell_split("''"), vec![""]);
    }

    #[test]
    fn the_floor_holds_for_a_haiku_the_project_sets() {
        let r = resolve_tier(
            Some("claude --model haiku"),
            Tier {
                model: Some("sonnet"),
                effort: Some(Effort::High),
            },
        );
        assert_eq!(r.model.as_deref(), Some("haiku"));
        assert!(below_ship_floor(r.model.as_deref().unwrap()));
        assert!(floor_refusal("haiku", true)
            .to_string()
            .contains("the project's startup command runs `--model haiku`"));
    }

    #[test]
    fn a_ship_spawn_needs_a_model_and_effort_and_teaches_the_rubric() {
        for (m, e) in [
            (None, None),
            (Some("sonnet"), None),
            (None, Some(Effort::High)),
        ] {
            let err = check_tier(Some(Mode::Ship), m, e).unwrap_err().to_string();
            assert!(err.contains("--model") && err.contains("--effort"), "{err}");
            assert!(
                err.contains("opus, high") && err.contains("sonnet, low"),
                "{err}"
            );
        }
        // Not ship: both optional.
        assert_eq!(check_tier(None, None, None).unwrap(), None);
        assert_eq!(
            check_tier(Some(Mode::Ship), Some(" fable "), Some(Effort::High)).unwrap(),
            Some("fable".into())
        );
        // Bedrock / Vertex ids.
        for m in [
            "claude-sonnet-5-5",
            "us.anthropic.claude-sonnet-5-5:0",
            "claude-sonnet-5-5@20260101",
            "arn:aws:bedrock:us-east-1::foundation-model/x",
        ] {
            assert!(
                check_tier(Some(Mode::Ship), Some(m), Some(Effort::Xhigh)).is_ok(),
                "{m}"
            );
        }
    }

    #[test]
    fn haiku_is_below_the_ship_floor_and_bad_values_are_refused() {
        for m in ["haiku", "claude-haiku-5-5", "Haiku"] {
            let err = check_tier(Some(Mode::Ship), Some(m), Some(Effort::Low))
                .unwrap_err()
                .to_string();
            assert!(err.contains("floor is sonnet"), "{err}");
        }
        // Haiku is fine for a child that isn't shipping.
        assert!(check_tier(None, Some("haiku"), Some(Effort::Low)).is_ok());
        assert!(check_tier(None, Some(""), None).is_err());
        assert!(check_tier(Some(Mode::Ship), Some("  "), Some(Effort::Low)).is_err());
        assert!(check_tier(None, Some("x; rm -rf ~"), None).is_err());
        // Read by `claude` as an option.
        assert!(check_tier(None, Some("-p"), None).is_err());
    }

    #[test]
    fn a_discuss_child_runs_in_auto_mode_on_opus_high_unless_told_otherwise() {
        // Neither flag is needed, and what was asked wins over the default.
        assert_eq!(check_tier(Some(Mode::Discuss), None, None).unwrap(), None);
        let (m, e) = discuss_defaults(None, None);
        assert_eq!((m.as_deref(), e), (Some("opus"), Some(Effort::High)));
        let (m, e) = discuss_defaults(Some("sonnet".into()), None);
        assert_eq!((m.as_deref(), e), (Some("sonnet"), Some(Effort::High)));
        let (m, e) = discuss_defaults(None, Some(Effort::Low));
        assert_eq!((m.as_deref(), e), (Some("opus"), Some(Effort::Low)));

        let args = |ship, discuss| SpawnArgs {
            project: "hive".into(),
            branch: "x".into(),
            base: None,
            from: None,
            switch: false,
            ship,
            discuss,
            model: None,
            effort: None,
            brief: None,
            defaulted: Vec::new(),
        };
        assert_eq!(args(false, true).mode(), Some(Mode::Discuss));
        assert_eq!(args(true, false).mode(), Some(Mode::Ship));
        assert_eq!(args(false, false).mode(), None);

        let (m, e) = discuss_defaults(None, None);
        let c = spawn_command(
            None,
            ID,
            "'x'",
            args(false, true).permission(),
            Tier {
                model: m.as_deref(),
                effort: e,
            },
        );
        assert_eq!(
            c.command,
            format!(
                "claude --permission-mode auto --model opus --effort high --session-id {ID} 'x'"
            )
        );
        // Recorded for `hive children` and replayed on resume, like a ship child's.
        assert_eq!(c.tier.model.as_deref(), Some("opus"));
        assert_eq!(c.tier.effort.as_deref(), Some("high"));
        // The project's permission mode is kept.
        assert_eq!(
            spawn_command(
                Some("claude --permission-mode plan"),
                ID,
                "'x'",
                Permission::Auto,
                Tier::default()
            )
            .command,
            format!("claude --permission-mode plan --session-id {ID} 'x'")
        );
    }

    #[test]
    fn the_ship_floor_holds_for_a_discuss_child() {
        for m in ["haiku", "claude-haiku-5-5"] {
            let err = check_tier(Some(Mode::Discuss), Some(m), None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("floor is sonnet"), "{m}: {err}");
            assert!(err.contains("discuss child"), "{m}: {err}");
        }
        assert!(check_tier(Some(Mode::Discuss), Some("sonnet"), None).is_ok());
        // …and for what RUNS: the project's own haiku beats the opus default.
        let (m, e) = discuss_defaults(None, None);
        let r = resolve_tier(
            Some("claude --model haiku"),
            Tier {
                model: m.as_deref(),
                effort: e,
            },
        );
        assert!(floored(Some(Mode::Discuss)) && below_ship_floor(r.model.as_deref().unwrap()));
        assert!(!floored(None) && !floored(Some(Mode::Orchestrator)));
        assert!(check_tier(Some(Mode::Discuss), Some("x; rm -rf ~"), None).is_err());
    }

    #[test]
    fn the_orchestrator_protocol_carries_the_same_rubric() {
        let md = crate::common::modes::ORCHESTRATOR_MD;
        for rubric in [SHIP_TIER_RUBRIC, md] {
            assert!(rubric.contains("--model opus --effort high"), "{rubric}");
            assert!(rubric.contains("sonnet, low"), "{rubric}");
        }
        assert!(md.contains("floor is sonnet"));
    }

    #[test]
    fn the_children_row_names_the_tier() {
        assert_eq!(tier_label(None, None), "-");
        assert_eq!(tier_label(Some("fable"), Some("low")), "fable/low");
        assert_eq!(tier_label(Some("fable"), None), "fable/default");
        assert_eq!(tier_label(None, Some("high")), "default/high");
    }

    #[test]
    fn the_projects_claude_flags_are_kept_and_a_non_claude_startup_is_not() {
        let with =
            |s| spawn_command(Some(s), ID, "'x'", Permission::Unset, Tier::default()).command;
        assert_eq!(
            with("claude -c --permission-mode auto"),
            format!("claude --permission-mode auto --session-id {ID} 'x'")
        );
        // `-c` is dropped wherever it sits, long form too.
        assert_eq!(
            with("claude --permission-mode auto -c"),
            format!("claude --permission-mode auto --session-id {ID} 'x'")
        );
        assert!(with("claude --continue").starts_with("claude --session-id"));
        assert!(with("nvim .").starts_with("claude --session-id"));
    }

    #[test]
    fn a_startup_that_is_another_conversation_or_a_print_run_is_not_reused() {
        for bad in [
            "claude --resume abc",
            "claude --resume=abc",
            "claude --model x -r",
            "claude --session-id 41ba8d5c-93d7-4545-9b49-784a401ec8d6",
            "claude --fork-session",
            "claude -p",
            "claude --print --model x",
        ] {
            let cmd =
                spawn_command(Some(bad), ID, "'x'", Permission::Unset, Tier::default()).command;
            assert_eq!(cmd, format!("claude --session-id {ID} 'x'"), "{bad}");
        }
    }

    #[test]
    fn a_brief_mentioning_resume_does_not_steal_the_windows_identity() {
        let cmd = spawn_command(
            None,
            ID,
            "'never run claude --resume 41ba8d5c-93d7-4545-9b49-784a401ec8d6 here'",
            Permission::Unset,
            Tier::default(),
        )
        .command;
        assert_eq!(
            crate::common::process::parse_resume_id(&cmd).as_deref(),
            Some(ID)
        );
    }

    #[test]
    fn the_receipt_is_only_what_was_appended_after_typing() {
        let f = std::env::temp_dir().join(format!("hive-receipt-{}", std::process::id()));
        // An OLDER pointer already in the transcript is not a receipt for this one.
        std::fs::write(&f, "old [hive report] line\n").unwrap();
        let before = std::fs::metadata(&f).unwrap().len();
        assert!(!grew_with(&f, before, POINTER_MARK));
        let mut text = std::fs::read_to_string(&f).unwrap();
        text.push_str("{\"content\":\"[hive report] a spawned…\"}\n");
        std::fs::write(&f, text).unwrap();
        assert!(grew_with(&f, before, POINTER_MARK));
        assert!(reports::pointer(&[]).starts_with(POINTER_MARK));
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn a_child_that_stopped_without_reporting_is_called_out_in_every_resting_state() {
        use ChildRun::*;
        for (run, word) in [(Idle, "idle"), (Frozen, "frozen"), (Closed, "closed")] {
            assert_eq!(
                child_state(run, None, None),
                format!("{word} — NOT reported")
            );
            assert_eq!(
                child_state(run, Some("2m ago"), None),
                format!("reported 2m ago · {word}")
            );
        }
        assert_eq!(child_state(Gone, None, None), "gone — never reported");
        assert_eq!(child_state(Gone, Some("1d ago"), None), "reported 1d ago");
    }

    #[test]
    fn a_child_still_at_it_is_not_accused_of_anything() {
        use ChildRun::*;
        assert_eq!(child_state(Working, None, None), "working");
        // It reported and was sent back in: the old report must not read as "done".
        assert_eq!(
            child_state(Working, Some("5m ago"), None),
            "working (last reported 5m ago)"
        );
        // Blocked wins over everything: it is the one state that needs someone.
        assert_eq!(child_state(Blocked, None, None), "blocked — needs a human");
        assert_eq!(
            child_state(PlanWaiting, None, None),
            "waiting for the human to approve its plan, in its window"
        );
        assert_eq!(
            child_state(Blocked, Some("5m ago"), None),
            "blocked — needs a human"
        );
        assert_eq!(child_run(None), Gone);
    }

    #[test]
    fn a_child_that_waits_for_an_answer_says_for_what() {
        use ChildRun::*;
        let ask = |plan| OpenAsk {
            id: "m_1".into(),
            plan,
        };
        let line = |run, ask: Option<&OpenAsk>| child_line(run, None, ask, Some("'F' window 2"));
        assert_eq!(
            line(Frozen, Some(&ask(true))),
            "frozen, waiting for the human's answer to its plan (m_1)"
        );
        // Opened by hand: the question is still there.
        assert_eq!(
            line(Idle, Some(&ask(false))),
            "idle, waiting for a reply (m_1)"
        );
        assert_eq!(
            child_line(Frozen, Some("2m ago"), Some(&ask(false)), None),
            "reported 2m ago · frozen, waiting for a reply (m_1)"
        );
        assert_eq!(
            line(PlanWaiting, None),
            "waiting for the human to approve its plan, in its window ('F' window 2)"
        );
        // At work, or over: the state says more than an old question.
        assert_eq!(line(Working, Some(&ask(true))), "working");
        assert_eq!(line(Closed, Some(&ask(true))), "closed — NOT reported");

        assert_eq!(
            remote_child_line(None, false, None, None),
            "out — no report yet"
        );
        assert_eq!(
            remote_child_line(None, false, Some(&ask(true)), None),
            "out — waiting for the human's answer to its plan (m_1)"
        );
        assert_eq!(
            remote_child_line(None, false, None, Some("5m ago")),
            "out — said 5m ago that its plan waits for the human, in its window there"
        );
        assert_eq!(
            remote_child_line(Some("1h ago"), false, None, None),
            "reported 1h ago"
        );
        assert_eq!(
            remote_child_line(None, true, Some(&ask(true)), None),
            "ended — NOT reported"
        );
    }

    /// `--plan` meant Claude's plan mode before `--plan-mode` existed, and that hive says
    /// nothing to the manager: the rules travel in the brief instead.
    #[test]
    fn an_older_remote_is_asked_for_the_same_plan() {
        use PlanVia::*;
        assert_eq!(plan_words(None, false, "S"), (None, None));
        assert_eq!(
            plan_words(Some(Manager), true, "S"),
            (Some("--plan-to-manager"), None)
        );
        assert_eq!(plan_words(Some(Window), true, "S"), (Some("--plan"), None));
        let (flag, rules) = plan_words(Some(Manager), false, "S");
        assert_eq!(flag, None);
        assert!(rules.unwrap().starts_with("PLAN FIRST"));
        let (flag, rules) = plan_words(Some(Window), false, "S");
        assert_eq!(flag, Some("--plan"));
        assert!(rules.unwrap().contains("in tmux session S'"));

        // The other way round: `--plan` from another machine is always the lock.
        assert_eq!(plan_via(true, false, false, true), Some(Window));
        assert_eq!(plan_via(false, false, true, true), Some(Manager));
        assert_eq!(plan_via(true, false, false, false), Some(Manager));
        assert_eq!(plan_via(false, true, false, false), Some(Window));
        assert_eq!(plan_via(false, false, false, true), None);
    }
}
