//! hive: Interactive Claude Code session dashboard for tmux.

mod cli;
mod common;
mod daemon;
mod ipc;
mod serve;

use anyhow::{bail, Result};
use clap::Parser;

use crate::cli::conversations::ConvOptions;
use crate::cli::{Args, Command, ProjectCommand};
use crate::common::debug::init_debug;

/// Build conversation-TUI options from the shared global CLI flags.
fn conv_opts(args: &Args, list: bool) -> ConvOptions {
    ConvOptions {
        list,
        detail: args.detail,
        project_detail: args.project_detail,
        picker: args.picker,
        filter: args.filter.clone(),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    init_debug(args.debug);
    common::tmux::ensure_tmux_env();

    match args.command {
        Some(Command::Hook { event }) => cli::hook::run_hook(&event),
        Some(Command::Setup { yes }) => cli::setup::run_setup(yes),
        Some(Command::Update) => cli::update::run_update(),
        Some(Command::Uninstall { yes }) => cli::setup::run_uninstall(yes),
        Some(Command::CycleNext { pane }) => cli::session::run_cycle(true, pane.as_deref()),
        Some(Command::CyclePrev { pane }) => cli::session::run_cycle(false, pane.as_deref()),
        Some(Command::CycleFree { pane }) => cli::session::run_cycle_free(pane.as_deref()),
        Some(Command::WindowNext { pane }) => cli::session::run_window_cycle(true, pane.as_deref()),
        Some(Command::WindowPrev { pane }) => {
            cli::session::run_window_cycle(false, pane.as_deref())
        }
        Some(Command::New {
            project,
            no_switch,
            prompt,
        }) => cli::new::run_new(
            &project,
            (!prompt.is_empty()).then(|| prompt.join(" ")),
            no_switch,
        ),
        Some(Command::Greeting {
            project,
            no_switch,
            dry_run,
        }) => match dry_run {
            true => cli::greeting::run_dry_run(project),
            false => cli::greeting::run_greeting(project, no_switch),
        },
        Some(Command::Connect { key }) => cli::session::run_connect(&key),
        Some(Command::Fork {
            wt,
            base,
            to,
            id,
            switch,
            directive,
        }) => cli::fork::run_fork(cli::fork::ForkArgs {
            id,
            wt,
            base,
            to,
            switch,
            directive: (!directive.is_empty()).then(|| directive.join(" ")),
        }),
        Some(Command::Spawn {
            project,
            branch,
            base,
            from,
            switch,
            ship,
            discuss,
            model,
            effort,
            brief,
        }) => cli::spawn::run_spawn(cli::spawn::SpawnArgs {
            project,
            branch,
            base,
            from,
            switch,
            ship,
            discuss,
            model,
            effort,
            brief: (!brief.is_empty()).then(|| brief.join(" ")),
            defaulted: Vec::new(),
        }),
        Some(Command::Ask {
            project,
            from,
            switch,
            model,
            effort,
            plan,
            plan_mode,
            plan_to_manager,
            child_id,
            manager_depth,
            brief,
        }) => cli::spawn::run_ask(cli::spawn::AskArgs {
            key: project,
            from,
            switch,
            model,
            effort,
            plan: cli::spawn::plan_via(plan, plan_mode, plan_to_manager, child_id.is_some()),
            brief: (!brief.is_empty()).then(|| brief.join(" ")),
            child_id,
            manager_depth,
        }),
        Some(Command::Relay { command }) => cli::relay::run(command),
        Some(Command::Report { id, summary }) => {
            cli::spawn::run_report(id, (!summary.is_empty()).then(|| summary.join(" ")))
        }
        Some(Command::Msg {
            to,
            reply_to,
            reply_needed,
            wait,
            thread,
            id,
            text,
        }) => {
            // With --reply-to there is no address: the first word is text.
            let (to, text) = match (&reply_to, to) {
                (Some(_), Some(first)) => (None, std::iter::once(first).chain(text).collect()),
                (_, to) => (to, text),
            };
            cli::msg::run_msg(cli::msg::MsgArgs {
                to,
                reply_to,
                reply_needed,
                wait,
                thread,
                id,
                text: (!text.is_empty()).then(|| text.join(" ")),
            })
        }
        Some(Command::Mode { mode, id }) => cli::msg::run_mode(&mode, id),
        Some(Command::Inbox { id, all, peek }) => cli::spawn::run_inbox(id, all, peek),
        Some(Command::Children { id }) => cli::spawn::run_children(id),
        Some(Command::Wait {
            all,
            reply,
            id,
            now,
            ..
        }) => cli::stage::run_wait(
            if reply.is_some() {
                common::reports::WaitMode::Reply
            } else if all {
                common::reports::WaitMode::All
            } else {
                common::reports::WaitMode::Any
            },
            reply,
            id,
            now,
        ),
        Some(Command::Deliver {
            manager,
            appear,
            timeout,
        }) => cli::spawn::run_deliver(&manager, appear, timeout),
        Some(Command::Stage {
            stage,
            id,
            now,
            reason,
        }) => cli::stage::run_stage(
            &stage,
            (!reason.is_empty()).then(|| reason.join(" ")),
            id,
            now,
        ),
        Some(Command::Freeze { id, now, note }) => {
            cli::stage::run_freeze((!note.is_empty()).then(|| note.join(" ")), id, now)
        }
        Some(Command::Close {
            id,
            now,
            delete_worktree,
        }) => cli::stage::run_close(id, now, delete_worktree),
        Some(Command::Sleep { dry_run: true, .. }) => cli::sleep::run_dry_run(),
        Some(Command::Sleep {
            id, now, reported, ..
        }) => cli::sleep::run_sleep(id, now, reported),
        Some(Command::Wake { id }) => cli::sleep::run_wake(&id),
        Some(Command::SleepView { id, ended, peek }) => {
            cli::sleep_view::run_sleep_view(&id, ended, peek)
        }
        Some(Command::Link { ids }) => cli::link::run_link(ids),
        Some(Command::LinkClick { client, address }) => {
            cli::link::run_link_click(&client, &address)
        }
        Some(Command::LinkOpen { client, id }) => cli::link::run_link_open(&client, &id),
        Some(Command::LinkBack { client }) => cli::link::run_link_back(&client),
        Some(Command::WaitTurn { pid, timeout }) => cli::stage::run_wait_turn(pid, timeout),
        Some(Command::Project { command }) => match *command {
            cmd @ ProjectCommand::Add { .. } => cli::project::run_project_add(cmd),
            ProjectCommand::Remove { key } => cli::project::run_project_remove(&key),
            ProjectCommand::Archive { key } => cli::project::run_project_set_archived(&key, true),
            ProjectCommand::Unarchive { key } => {
                cli::project::run_project_set_archived(&key, false)
            }
            ProjectCommand::List { all } => cli::project::run_project_list(all),
        },
        Some(Command::Todo { command }) => cli::todo::run_todo(command),
        Some(Command::Task { command }) => cli::task::run_task(command),
        Some(Command::Spread { count }) => cli::session::run_spread(count),
        Some(Command::Collapse) => cli::session::run_collapse(),
        Some(Command::Open {
            urls,
            dry_run,
            dedupe,
        }) => cli::open::run_open(&urls, dry_run, dedupe),
        Some(Command::Overview {
            project,
            profile,
            since,
            json,
        }) => cli::overview::run_overview(cli::overview::OverviewArgs {
            projects: project,
            profile,
            since,
            json,
        }),
        Some(Command::Read { id, last, full }) => cli::read::run_read(&id, last, full),
        Some(Command::Stats { days }) => cli::stats::run_stats(days),
        Some(Command::Conversations { list }) => {
            cli::conversations::run_conversations(conv_opts(&args, list))
        }
        Some(Command::Event {
            kind,
            session,
            window,
        }) => cli::session::run_event(&kind, session.as_deref(), window.as_deref()),
        Some(Command::Web {
            port,
            dev,
            tts_host,
            bind,
        }) => crate::serve::web::run_web_server(port, dev, tts_host, bind),
        Some(Command::Remote { command }) => match command {
            cli::RemoteCommand::Add {
                name,
                ssh,
                api,
                hive_path,
            } => cli::remote::run_remote_add(&name, ssh, api, hive_path),
            cli::RemoteCommand::List => cli::remote::run_remote_list(),
            cli::RemoteCommand::Remove { name } => cli::remote::run_remote_remove(&name),
        },
        Some(Command::Sidebar { split, fit }) => cli::sidebar::run_sidebar(split, fit),
        Some(Command::Start { sidebar }) => {
            if sidebar {
                // Best-effort: outside Ghostty there is nothing to split.
                cli::sidebar::open_split_on_start();
            }
            if let Some(target) = cli::session::run_start()? {
                use std::os::unix::process::CommandExt;
                let err = common::tmux::command()
                    .args(["attach-session", "-t", &common::tmux::exact(&target)])
                    .exec();
                bail!("exec failed: {}", err);
            }
            // No available session — open the conversations picker (Browse + search).
            // A `hive start` invocation is outside tmux, so selecting/creating a
            // session there exec's `tmux attach` (see conversations::attach_or_switch).
            cli::conversations::run_conversations(ConvOptions {
                picker: true,
                ..Default::default()
            })
        }
        Some(Command::Wt { command }) => {
            use crate::cli::WtCommand;
            match command {
                WtCommand::New {
                    project,
                    branch,
                    base,
                    existing,
                    wt_type,
                    prompt,
                    no_startup,
                    auto_approve,
                    no_switch,
                } => {
                    let session = cli::worktree::run_wt_new(
                        &project,
                        &branch,
                        base.as_deref(),
                        existing,
                        &wt_type,
                        prompt.as_deref(),
                        auto_approve,
                        no_startup,
                    )?;
                    // Branching off is choosing to work there, so land in it. Only when
                    // we're inside tmux: `switch-client` with no current client falls back
                    // to tmux's best guess, and yanking a client we aren't sitting at
                    // (a script, a CI run, a bare terminal) is action at a distance.
                    if !no_switch && std::env::var_os("TMUX").is_some() {
                        crate::common::tmux::switch_to_session(&session);
                    }
                    Ok(())
                }
                WtCommand::Delete {
                    project,
                    branch,
                    keep_branch,
                    force,
                } => cli::worktree::run_wt_delete(&project, &branch, keep_branch, force),
                WtCommand::List { project } => cli::worktree::run_wt_list(project.as_deref()),
                WtCommand::Import { project } => cli::worktree::run_wt_import(&project),
                WtCommand::Prune {
                    project,
                    branches,
                    idle_hours,
                    dry_run,
                    yes,
                } => cli::worktree::run_wt_prune(
                    project.as_deref(),
                    &branches,
                    idle_hours,
                    dry_run,
                    yes,
                ),
            }
        }
        // Default view is now the conversation-first TUI. The classic session-first
        // TUI stays available via `hive classic` during the migration.
        Some(Command::Tui) | None => cli::conversations::run_conversations(conv_opts(&args, false)),
    }
}
