//! CLI argument parsing and subcommand dispatch.
//!
//! This module defines the CLI interface (via clap) and re-exports all
//! subcommand handlers. `main.rs` parses args and dispatches here.

pub mod conversations;
pub mod fork;
pub mod greeting;
pub mod hook;
pub mod link;
pub mod mode_picker;
pub mod msg;
pub mod new;
pub mod open;
pub mod overview;
pub mod project;
pub mod read;
pub mod relay;
pub mod remote;
pub mod session;
pub mod setup;
pub mod sidebar;
pub mod sleep;
pub mod sleep_view;
pub mod spawn;
pub mod stage;
pub mod stats;
pub mod task;
pub mod todo;
pub mod update;
pub mod worktree;

use clap::{Parser, Subcommand};

/// `hive overview --since`: ten years, well inside what a date can hold.
const MAX_SINCE_DAYS: i64 = 3650;

/// Top-level CLI arguments for hive.
#[derive(Parser, Debug)]
#[command(name = "hive")]
#[command(version)]
#[command(about = "Interactive Claude Code session dashboard for tmux")]
pub struct Args {
    /// Subcommand to run
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Filter conversations by pattern (opens Browse + search pre-filled)
    #[arg(short, long, global = true)]
    pub filter: Option<String>,

    /// Open the current window's conversation detail on startup
    #[arg(short = 'D', long, global = true)]
    pub detail: bool,

    /// Open the current window's project detail on startup
    #[arg(short = 'P', long, global = true)]
    pub project_detail: bool,

    /// Enable debug logging to ~/.cache/hive/debug.log
    #[arg(long, global = true)]
    pub debug: bool,

    /// Open directly in picker/search mode
    #[arg(long, global = true)]
    pub picker: bool,
}

/// Available subcommands.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Open the TUI (default behavior — the conversation-first view)
    Tui,
    /// Process a Claude Code hook event (reads JSON from stdin)
    Hook {
        /// Hook event type (Stop, PreToolUse, PostToolUse, PermissionRequest, UserPromptSubmit, Notification, SessionEnd)
        event: String,
    },
    /// Register hooks in ~/.claude/settings.json and tmux keybinding
    Setup {
        /// Auto-accept all prompts (for scripted installs)
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Remove hive hooks from ~/.claude/settings.json and tmux keybinding
    Uninstall {
        /// Auto-accept all prompts
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Go to the conversation below the current one, as the sidebar lists them
    CycleNext {
        /// Triggering pane id (#{pane_id}) used to locate the current conversation
        #[arg(long)]
        pane: Option<String>,
    },
    /// Go to the conversation above the current one, as the sidebar lists them
    CyclePrev {
        /// Triggering pane id (#{pane_id}) used to locate the current conversation
        #[arg(long)]
        pane: Option<String>,
    },
    /// Jump to the next non-busy Claude window (current session first, then others)
    CycleFree {
        /// Triggering pane id (#{pane_id}) used to locate the current window
        #[arg(long)]
        pane: Option<String>,
    },
    /// Cycle to next tmux window in the current session
    WindowNext {
        /// Triggering pane id (#{pane_id}) used to locate the current session
        #[arg(long)]
        pane: Option<String>,
    },
    /// Cycle to previous tmux window in the current session
    WindowPrev {
        /// Triggering pane id (#{pane_id}) used to locate the current session
        #[arg(long)]
        pane: Option<String>,
    },
    /// Start a new conversation in a registered project's own checkout and bring it to the
    /// front: the tmux client moves to it and Ghostty is raised. It has no manager and
    /// reports to nobody (that is `hive ask`). Works outside tmux and without a terminal,
    /// as Alfred calls it (docs/alfred.md).
    New {
        /// Registered project
        project: String,
        /// Start it without moving the tmux client or raising Ghostty
        #[arg(long)]
        no_switch: bool,
        /// The first message, last on the line; one that starts with `-` goes after `--`
        /// (`-` alone reads stdin). None: an empty conversation
        #[arg(trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// Go to today's greeting, or open it now: the conversation that hive opens once a day
    /// where `[greeting]` in ~/.hive/config.toml says so (docs/greeting.md)
    Greeting {
        /// Its project (needed when several greetings are set up)
        project: Option<String>,
        /// Don't move the tmux client or raise Ghostty
        #[arg(long)]
        no_switch: bool,
        /// Open nothing: say when the next one is due, and why there is none yet
        #[arg(long, conflicts_with = "no_switch")]
        dry_run: bool,
    },
    /// Create/attach to a tmux session for a registered project
    Connect {
        /// Project key from the registry
        key: String,
    },
    /// Other machines running hive, whose conversations are listed here
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Manage the project registry
    Project {
        #[command(subcommand)]
        command: Box<ProjectCommand>,
    },
    /// Update hive to the latest version from GitHub
    Update,
    /// Manage git worktrees for registered projects
    Wt {
        #[command(subcommand)]
        command: WtCommand,
    },
    /// Manage per-session todos
    Todo {
        #[command(subcommand)]
        command: TodoCommand,
    },
    /// A project's task board (Apple Reminders): list, add, move, complete. The
    /// project defaults to the one this directory belongs to (worktrees included).
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Spread tmux sessions into N side-by-side terminal panes (Ghostty)
    Spread {
        /// Number of panes (1-9)
        count: usize,
    },
    /// Collapse terminal panes back to a single pane
    Collapse,
    /// Auto-attach to the first available tmux session
    Start {
        /// In Ghostty, first open the hive sidebar as a split of this tab (if it has none)
        #[arg(long)]
        sidebar: bool,
    },
    /// Attention list as a terminal UI — meant for a Ghostty split beside tmux
    Sidebar {
        /// Open it as a split on the right of the current Ghostty tab instead
        #[arg(long)]
        split: bool,
        /// Shrink this split to the sidebar's width on startup (used by --split)
        #[arg(long, hide = true)]
        fit: bool,
    },
    /// Split a conversation in two: the fork continues the same history in another
    /// window — beside it, in a new worktree, or in another project. Run from inside
    /// Claude (`/hive:fork`) it forks the conversation running it.
    Fork {
        /// Fork into a NEW worktree of the conversation's project, branched off the
        /// branch it has checked out
        #[arg(long, value_name = "BRANCH", conflicts_with = "to")]
        wt: Option<String>,
        /// Base branch for --wt (default: the source's checked-out branch)
        #[arg(long, requires = "wt")]
        base: Option<String>,
        /// Fork into a registered project or worktree (`project` or `project/branch`)
        #[arg(long, value_name = "KEY")]
        to: Option<String>,
        /// Conversation to fork (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// Switch the tmux client to the fork (default: stay — the original carries on)
        #[arg(long)]
        switch: bool,
        /// What the fork should do — sent as its first message
        #[arg(trailing_var_arg = true)]
        directive: Vec<String>,
    },
    /// Hand a piece of work to a FRESH conversation in a new worktree that reports
    /// back to this one when done (`/hive:spawn`). Unlike a fork it carries no history:
    /// the brief is all it knows.
    Spawn {
        /// Registered project to create the worktree in
        project: String,
        /// Branch (and worktree) to create
        branch: String,
        /// Base branch (default: the manager's checked-out branch when it is in the
        /// same project, else the project's default)
        #[arg(long)]
        base: Option<String>,
        /// The manager the work reports to (default: the Claude conversation running this)
        #[arg(long, value_name = "ID")]
        from: Option<String>,
        /// Switch the tmux client to the new conversation (default: stay)
        #[arg(long)]
        switch: bool,
        /// Ship mode: the child builds, tests, opens and reviews a PR, reports and sleeps in its
        /// window, asking only for product / irreversible / costly decisions. After the merge:
        /// `hive close --id <child> --delete-worktree`.
        /// Started with `--permission-mode auto`. Needs --model and --effort.
        #[arg(long, conflicts_with = "discuss")]
        ship: bool,
        /// Discuss mode: the human talks the feature through in the child's window
        /// (the text after `--` is only the seed). The child explores and keeps a plan,
        /// and switches itself to ship mode once the human says yes. Started with
        /// `--permission-mode auto`; opus + high unless --model / --effort say otherwise.
        #[arg(long)]
        discuss: bool,
        /// Model the child's `claude` runs on (an alias like sonnet / opus, or a full
        /// id). Required with --ship; haiku is refused there and with --discuss: the
        /// floor is sonnet.
        /// A model the project's startup command already sets is kept.
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Effort for the child's `claude`. Required with --ship (--discuss: high)
        #[arg(long, value_enum, ignore_case = true)]
        effort: Option<crate::cli::spawn::Effort>,
        /// The brief — the new conversation's first message (`-` reads stdin)
        #[arg(trailing_var_arg = true)]
        brief: Vec<String>,
    },
    /// Hand a piece of work to a FRESH conversation in a project's own checkout, another
    /// project's or this one's — no worktree, no branch — and get its answer back as a
    /// report (`/hive:ask`). It runs under that project's auth profile, in auto permission
    /// mode (but see --plan-mode), sonnet + low unless told otherwise. Moves no tmux client.
    /// Refused when Claude was never told to trust that folder.
    Ask {
        /// Registered project (the asking one is fine), or a registered worktree of one
        /// (`project/branch`). `<project>@<remote>` asks a project registered on another
        /// machine (`hive remote list`), over ssh
        project: String,
        /// Plan first: it looks, sends its plan to the manager as a message, and does
        /// nothing until the human's yes comes back. Its instructions hold it to that, not
        /// a lock: see --plan-mode for risky work
        #[arg(long, conflicts_with = "plan_mode")]
        plan: bool,
        /// Start it in Claude's own plan mode, for risky work (clean-ups, deletions,
        /// purchases): Claude blocks it until the human approves the plan in the child's
        /// window. It tells the manager when the plan is there
        #[arg(long)]
        plan_mode: bool,
        /// The manager it reports to (default: the Claude conversation running this)
        #[arg(long, value_name = "ID")]
        from: Option<String>,
        /// Switch the tmux client to the new conversation (default: stay)
        #[arg(long)]
        switch: bool,
        /// Model it runs on (default: sonnet). A model the project's startup command
        /// already sets is kept.
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Effort it runs on (default: low)
        #[arg(long, value_enum, ignore_case = true)]
        effort: Option<crate::cli::spawn::Effort>,
        /// The id to start it under — set by the machine that asks over ssh
        #[arg(long, value_name = "UUID", hide = true)]
        child_id: Option<String>,
        /// --plan, as the machine that asks over ssh says it: there a bare --plan is
        /// --plan-mode, which is all it meant to older builds
        #[arg(long, hide = true, requires = "child_id", conflicts_with_all = ["plan", "plan_mode"])]
        plan_to_manager: bool,
        /// How deep the manager is on the machine that asks over ssh
        #[arg(long, value_name = "N", hide = true)]
        manager_depth: Option<usize>,
        /// The brief — the new conversation's first message (`-` reads stdin)
        #[arg(trailing_var_arg = true)]
        brief: Vec<String>,
    },
    /// Report finished work back to the manager that spawned this conversation. hive
    /// attaches the branch, commits ahead and whether the tree is clean (not after
    /// `hive ask`, whose checkout is shared). At the end of that turn the conversation goes to
    /// sleep in its window, if nothing would be lost; a message wakes it, and it reports again.
    Report {
        /// Reporting conversation (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// What was done, how it was verified, what the manager must know (`-` reads stdin)
        #[arg(trailing_var_arg = true)]
        summary: Vec<String>,
    },
    /// Send a message to another conversation: its id (or 8-char prefix), `parent`
    /// or `child:<branch>`. It lands in that conversation's inbox and a pointer is
    /// typed into its window when that is safe; a sleeping one is woken. Prints the message id,
    /// and says so when it is closed or frozen and nobody reads the message for now.
    Msg {
        /// Who to: a conversation id, `parent` or `child:<branch>` (not with --reply-to)
        to: Option<String>,
        /// Answer message <ID> (from your inbox); goes to whoever sent it. With the id of a
        /// question you sent: it is settled, and no longer waits for a reply
        #[arg(long, value_name = "ID")]
        reply_to: Option<String>,
        /// The recipient owes a reply
        #[arg(long)]
        reply_needed: bool,
        /// --reply-needed, then freeze this window at the end of the turn until the
        /// reply arrives (`hive wait --reply <id>`)
        #[arg(long)]
        wait: bool,
        /// Thread to file it under (a message id) — when forwarding a question up
        #[arg(long, value_name = "ID", conflicts_with = "reply_to")]
        thread: Option<String>,
        /// Sending conversation (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// The text, after `--` (`-` reads stdin)
        #[arg(trailing_var_arg = true)]
        text: Vec<String>,
    },
    /// Set a conversation's mode: orchestrator, coordinator, discuss, ship or off. hive's prompt hook
    /// injects the mode's protocol (~/.hive/modes/<mode>.md) at its next prompt.
    Mode {
        /// orchestrator | coordinator | discuss | ship | off (`task` is set by `hive ask`)
        mode: String,
        /// Conversation (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
    },
    /// Read the reports and messages sent to this conversation, and what it owes
    Inbox {
        /// Manager conversation (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// Show every report, not only the unread ones
        #[arg(long)]
        all: bool,
        /// Don't mark them read
        #[arg(long)]
        peek: bool,
    },
    /// List the conversations this one spawned and where each stands — including the
    /// ones that went idle without reporting
    Children {
        /// Manager conversation (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
    },
    /// Stop running until the conversations this one spawned are done: put this one to
    /// sleep at the end of the turn (its window stays), and wake it with a pointer to the
    /// inbox when they report. A child that ends without reporting counts as done; a
    /// frozen child does not. Waking it by hand cancels the wait.
    Wait {
        /// Wake when EVERY spawned conversation has reported or ended
        #[arg(long, conflicts_with_all = ["any", "reply"], required_unless_present_any = ["any", "reply"])]
        all: bool,
        /// Wake as soon as ONE reports or ends
        #[arg(long, conflicts_with = "reply")]
        any: bool,
        /// Wake when the reply to message <ID> (sent with `hive msg`) arrives
        #[arg(long, value_name = "ID")]
        reply: Option<String>,
        /// Manager conversation (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// Go to sleep right away instead of at the end of the turn
        #[arg(long)]
        now: bool,
    },
    /// Carry an asked child's reports and messages between two machines over ssh
    /// (`hive ask <project>@<remote>`)
    #[command(hide = true)]
    Relay {
        #[command(subcommand)]
        command: RelayCommand,
    },
    /// Type a pointer to unannounced reports into a manager's pane once that is safe
    /// (started by `hive report` and on thaw)
    #[command(hide = true)]
    Deliver {
        manager: String,
        /// Treat a manager with no window as "not up yet" for this many seconds
        #[arg(long, default_value = "0")]
        appear: u64,
        /// Give up after this many seconds (default 12h)
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Move a conversation on the board (`/board`): now, waiting, later or done.
    /// Waiting and later freeze its window, done closes it — at the end of the turn
    /// when run from inside it (`/hive:stage`).
    Stage {
        /// now | waiting | later | done
        stage: String,
        /// Conversation to move (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// Freeze or close right away instead of at the end of the turn
        #[arg(long)]
        now: bool,
        /// What it's waiting on (kept only for `waiting`)
        #[arg(trailing_var_arg = true)]
        reason: Vec<String>,
    },
    /// Freeze a conversation's window: close it, keeping the conversation to thaw
    /// later. From inside Claude (`/hive:freeze`) it waits for the turn to end.
    Freeze {
        /// Conversation to freeze (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// Act right away — from inside, this cuts the reply off
        #[arg(long)]
        now: bool,
        /// Why it's parked — shown on its frozen card
        #[arg(trailing_var_arg = true)]
        note: Vec<String>,
    },
    /// Close a conversation's window. The transcript stays on disk and it can be
    /// resumed. From inside Claude (`/hive:close`) it waits for the turn to end.
    Close {
        /// Conversation to close (default: the Claude conversation running this command)
        #[arg(long)]
        id: Option<String>,
        /// Act right away — from inside, this cuts the reply off
        #[arg(long)]
        now: bool,
        /// Then `hive wt delete` its worktree — only when every commit, on its branch and
        /// on what is checked out, is on a remote, nothing is uncommitted and no other
        /// Claude runs there. Refused while it has children out. Merged branches that were
        /// made in the worktree go too. With the --id of another conversation nothing is
        /// closed when the worktree has to stay (--now closes it in any case).
        #[arg(long)]
        delete_worktree: bool,
    },
    /// Put an idle conversation to sleep: Claude ends and frees its memory, and its window
    /// stays and shows a quick view of the conversation
    ///
    /// Enter there loads Claude again, and so does a message to it. Refused, with the reason,
    /// while it works, waits for you, has something running or scheduled, or holds a draft.
    /// "Allow for this session" answers are lost, and hive can't see them: Claude asks again.
    /// From inside Claude it waits for the turn to end.
    Sleep {
        /// Conversation to put to sleep (default: the Claude conversation running this command)
        id: Option<String>,
        /// Try right away instead of at the end of the turn
        #[arg(long)]
        now: bool,
        /// Put nothing to sleep: say which conversations automatic sleep would, and why the
        /// others stay awake (`[sleep]` in ~/.hive/config.toml: auto = "off", "log" or "on")
        #[arg(long, conflicts_with_all = ["id", "now"])]
        dry_run: bool,
        /// The step `hive report` leaves for the end of its turn: not one on a screen or pinned
        #[arg(long, hide = true, requires = "now")]
        reported: bool,
    },
    /// Load Claude for a sleeping conversation, in its window (nobody's screen moves)
    Wake { id: String },
    /// Draw the view of a sleeping conversation (its window runs this)
    #[command(hide = true)]
    SleepView {
        id: String,
        /// Say what this window was: the view ended by itself
        #[arg(long)]
        ended: bool,
        /// Shown in a popup to the person at this tmux client, who followed a link to it: Esc
        /// closes it, Enter reopens the conversation and goes there
        #[arg(long, conflicts_with = "ended")]
        peek: Option<String>,
    },
    /// Print a Markdown link to a conversation: a click on it in tmux, or a tap on the phone
    /// page, goes there (no id: this conversation)
    Link {
        /// Conversation ids, full or a prefix
        ids: Vec<String>,
    },
    /// Follow the link under the mouse (the tmux binding of a click runs this)
    #[command(hide = true)]
    LinkClick {
        /// The tmux client (its tty) where the click was
        #[arg(long)]
        client: String,
        address: String,
    },
    /// Reopen a conversation and bring a client there (Enter in the popup runs this)
    #[command(hide = true)]
    LinkOpen {
        #[arg(long)]
        client: String,
        id: String,
    },
    /// Go back to where the last link was followed (prefix+b runs this)
    #[command(hide = true)]
    LinkBack {
        #[arg(long)]
        client: String,
    },
    /// Block until Claude process <pid> ends its turn (used by deferred freeze/close)
    #[command(hide = true)]
    WaitTurn {
        pid: u32,
        /// Give up after this many seconds (default 1800)
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Open a URL in the Chrome tab that already has it, else in a new one
    ///
    /// An open Artifact tab is reloaded. A new tab goes to the Chrome profile
    /// matching CLAUDE_CONFIG_DIR (CHROME_PROFILE overrides).
    Open {
        /// The URLs to open
        #[arg(required = true)]
        urls: Vec<String>,
        /// Print what would happen instead of doing it
        #[arg(long)]
        dry_run: bool,
        /// Only collapse duplicate tabs of the URL (used by the publish hook)
        #[arg(long, hide = true, conflicts_with = "dry_run")]
        dedupe: bool,
    },
    /// What every conversation is doing and what is left to do, per project: compact text
    /// for a conversation to read. Changes nothing.
    Overview {
        /// Only this project (repeatable)
        #[arg(short, long)]
        project: Vec<String>,
        /// Only this auth profile: `default`, or the name in `~/.claude-<name>`
        #[arg(long)]
        profile: Option<String>,
        /// List closed conversations used in the last N days
        #[arg(long, default_value = "7", value_name = "DAYS",
              value_parser = clap::value_parser!(u32).range(..=MAX_SINCE_DAYS))]
        since: u32,
        /// The same as JSON
        #[arg(long)]
        json: bool,
    },
    /// The recent messages of one conversation as plain text, running or not. Opens and
    /// wakes nothing.
    Read {
        /// Conversation id, or a prefix of one
        id: String,
        /// How many exchanges, counted from the end
        #[arg(long, default_value = "10", value_name = "N")]
        last: usize,
        /// Don't cut long messages, runs of tool calls, or the whole
        #[arg(long)]
        full: bool,
    },
    /// Show usage stats from the activity log
    Stats {
        /// How many days back to summarize (default: 7)
        #[arg(long, default_value = "7")]
        days: i64,
    },
    /// Browse Claude conversations (live + closed) grouped by project/worktree;
    /// interactive TUI, or `--list` for a plain listing.
    Conversations {
        /// Print a plain listing instead of the interactive TUI
        #[arg(long)]
        list: bool,
    },
    /// Append an activity event (invoked by tmux focus hooks). Hidden from help.
    #[command(hide = true)]
    Event {
        /// Event kind: focus | blur
        kind: String,
        /// Session name (for focus events)
        session: Option<String>,
        /// Window index (for focus events)
        window: Option<String>,
    },
    /// Start web dashboard for mobile access
    Web {
        /// Port to listen on
        #[arg(long, default_value = "8375")]
        port: u16,
        /// Dev mode: serve web.html from disk (live reload on browser refresh)
        #[arg(long)]
        dev: bool,
        /// TTS service URL (e.g. http://10.18.1.2:9800)
        #[arg(long)]
        tts_host: Option<String>,
        /// Address to listen on (default 0.0.0.0, or `[web] bind`). 127.0.0.1 takes the
        /// dashboard off the network: reach it through an ssh forward instead
        #[arg(long)]
        bind: Option<String>,
    },
}

/// `hive relay …`: `hello`, `feed` and `post` are what a machine is asked over ssh; `pull`
/// is the asking machine's relay (`common/relay.rs`).
#[derive(Subcommand, Debug)]
pub enum RelayCommand {
    /// JSON: this hive's version and relay protocol, and whether it knows <project>
    Hello {
        #[arg(long)]
        project: Option<String>,
    },
    /// JSON: a manager's inbox lines here from line <after> on, and its children here
    Feed {
        #[arg(long)]
        manager: String,
        #[arg(long, default_value = "0")]
        after: usize,
    },
    /// Messages (JSON lines on stdin) from a manager elsewhere to its children here
    Post,
    /// The relay: fetch from <remote> for <manager> until nothing is left to fetch
    Pull { remote: String, manager: String },
}

#[derive(Subcommand, Debug)]
pub enum RemoteCommand {
    /// Register another machine running hive: its conversations are listed here
    Add {
        /// Short name, shown as @name on its rows (letters, digits, - and _)
        name: String,
        /// ssh target (user@host) — what opening one of its conversations connects to
        #[arg(long)]
        ssh: Option<String>,
        /// Its dashboard, http://host:8375 (`hive web` must be running there)
        #[arg(long)]
        api: Option<String>,
        /// Recorded, and not used by this build (kept so an older config and command line still work)
        #[arg(long)]
        hive_path: Option<String>,
    },
    /// List the remotes, whether each answers, and what it reports
    List,
    /// Remove a remote: its rows leave every list
    Remove {
        /// The remote's name
        name: String,
    },
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ProjectCommand {
    /// Add a project to the registry
    Add {
        /// Project key (used as identifier)
        key: String,
        /// Emoji identifier for session names
        #[arg(short, long)]
        emoji: String,
        /// Project root path (defaults to current directory)
        #[arg(short, long)]
        path: Option<String>,
        /// Display name override (defaults to key)
        #[arg(short = 'd', long)]
        display_name: Option<String>,
        /// Command to run on session startup
        #[arg(short = 's', long)]
        startup: Option<String>,
        /// Directory for worktrees
        #[arg(long)]
        worktrees_dir: Option<String>,
        /// Default git base branch for worktrees
        #[arg(long)]
        base_branch: Option<String>,
        /// Package manager (npm, pnpm, yarn, etc.)
        #[arg(long)]
        package_manager: Option<String>,
        /// Enable port management
        #[arg(long)]
        ports_enabled: bool,
        /// Base port number
        #[arg(long)]
        base_port: Option<u16>,
        /// Port increment between worktrees
        #[arg(long)]
        port_increment: Option<u16>,
        /// Enable database management
        #[arg(long)]
        db_enabled: bool,
        /// Database name prefix
        #[arg(long)]
        db_prefix: Option<String>,
        /// Files to copy into worktrees (repeatable)
        #[arg(long = "copy")]
        copy_files: Vec<String>,
        /// Files to symlink into worktrees (repeatable)
        #[arg(long = "symlink")]
        symlink_files: Vec<String>,
        /// Custom hooks directory (defaults to ~/.hive/projects/{key}/hooks/)
        #[arg(long)]
        hooks_dir: Option<String>,
        /// Claude auth profile (sets CLAUDE_CONFIG_DIR to ~/.claude-{name})
        #[arg(long)]
        auth_profile: Option<String>,
    },
    /// Remove a project from the registry
    Remove {
        /// Project key to remove
        key: String,
    },
    /// Archive a project (hide from picker and default list)
    Archive {
        /// Project key to archive
        key: String,
    },
    /// Unarchive a project
    Unarchive {
        /// Project key to unarchive
        key: String,
    },
    /// List all configured projects
    List {
        /// Include archived projects
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum WtCommand {
    /// Create a new worktree for a registered project
    New {
        /// Project key from the registry
        project: String,
        /// Branch name for the worktree
        branch: String,
        /// Base branch to create from (defaults to project's default_base_branch or "main")
        #[arg(long)]
        base: Option<String>,
        /// Attach to an existing branch instead of creating a new one
        #[arg(long)]
        existing: bool,
        /// Worktree type label (defaults to "worktree")
        #[arg(long = "type", default_value = "worktree")]
        wt_type: String,
        /// Send a prompt to Claude after startup
        #[arg(long)]
        prompt: Option<String>,
        /// Skip the project's startup command (create session without launching claude)
        #[arg(long)]
        no_startup: bool,
        /// Enable auto-approve for the new session
        #[arg(long)]
        auto_approve: bool,
        /// Stay where you are instead of switching the tmux client to the new session
        #[arg(long)]
        no_switch: bool,
    },
    /// Delete a worktree and its associated resources
    Delete {
        /// Project key from the registry
        project: String,
        /// Branch name of the worktree to delete
        branch: String,
        /// Keep the git branch after removing the worktree
        #[arg(long)]
        keep_branch: bool,
        /// Skip the question and the checks: uncommitted changes, unpushed commits and
        /// the Claudes running there go too
        #[arg(long)]
        force: bool,
    },
    /// List worktrees (all or for a specific project)
    List {
        /// Optional project key to filter by
        project: Option<String>,
    },
    /// Import existing git worktrees into worktrees.json
    Import {
        /// Project key to import worktrees for
        project: String,
    },
    /// Remove what Claude's Workflows leave behind: agent worktrees under
    /// .claude/worktrees/ and their worktree-wf_* / wf/* branches. Only removes what is
    /// clean and fully on a remote; shows the plan and asks first.
    Prune {
        /// Only this project (default: every registered project)
        project: Option<String>,
        /// Also prune local branches matching this glob, e.g. 'review-*' (repeatable)
        #[arg(long = "branches", value_name = "GLOB")]
        branches: Vec<String>,
        /// Leave agent worktrees git has touched within this many hours
        #[arg(long, default_value_t = 24)]
        idle_hours: u64,
        /// Show the plan without removing anything
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum TaskCommand {
    /// Projects that have a task board
    Boards,
    /// The board, by column
    List {
        /// Project key (default: the project of the current directory)
        #[arg(short, long)]
        project: Option<String>,
        /// Only this column
        #[arg(short, long)]
        column: Option<String>,
        /// Full JSON (id, status, header fields, body, linked conversation)
        #[arg(long)]
        json: bool,
    },
    /// One task in full: header fields and body
    Show {
        /// Task id — the 8 characters `list` prints are enough
        id: String,
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Add a task (to the first column unless --column)
    Add {
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short, long)]
        column: Option<String>,
        /// Header field, repeatable: --field area=infra
        #[arg(long, value_name = "KEY=VALUE")]
        field: Vec<String>,
        /// Markdown body under the header
        #[arg(long)]
        body: Option<String>,
        /// ISO date or datetime
        #[arg(long)]
        due: Option<String>,
        /// none | low | medium | high
        #[arg(long)]
        priority: Option<String>,
        /// The task title
        #[arg(required = true, trailing_var_arg = true)]
        title: Vec<String>,
    },
    /// Move a task to a column (rewrites its `status:`; `done` completes it)
    Move {
        id: String,
        column: String,
        #[arg(short, long)]
        project: Option<String>,
        /// What a task moved to `blocked` waits on (required there on a strict board)
        #[arg(long, value_name = "REASON")]
        by: Option<String>,
    },
    /// Set header fields (`key=value`; `key=` removes), the Reminders fields
    /// `priority=` (none|low|medium|high), `due=` (ISO date; empty clears) and `title=`,
    /// and the markdown body (`--append` adds to it, `--body` rewrites it)
    Set {
        id: String,
        #[arg(
            required_unless_present_any = ["body", "append"],
            value_name = "KEY=VALUE"
        )]
        fields: Vec<String>,
        /// Replace the body. `-` reads it from stdin; an empty value clears it. The old
        /// text is not kept anywhere — it is echoed to stderr, and that is the only copy
        #[arg(long, conflicts_with = "append", allow_hyphen_values = true)]
        body: Option<String>,
        /// Add to the end of the body, after a blank line. `-` reads it from stdin
        #[arg(long, allow_hyphen_values = true)]
        append: Option<String>,
        #[arg(short, long)]
        project: Option<String>,
    },
    /// The board's schema: every header field, its type, allowed values, what is required
    Schema {
        #[arg(short, long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Report tasks that break the board's schema (read-only)
    Lint {
        #[arg(short, long)]
        project: Option<String>,
        /// Include cosmetic issues (field order)
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Complete a task (move it to `done`)
    Done {
        id: String,
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Record that a conversation is working on a task (`conversation:` in its header)
    Link {
        id: String,
        #[arg(short, long)]
        project: Option<String>,
        /// Conversation (default: the Claude conversation running this command)
        #[arg(long)]
        conv: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TodoCommand {
    /// List todos (active by default, --done for completed)
    List {
        #[arg(short, long)]
        session: Option<String>,
        /// Show completed todos instead of active
        #[arg(long)]
        done: bool,
        /// Every session's todos, grouped by project
        #[arg(long, conflicts_with_all = ["session", "done"])]
        all: bool,
    },
    /// Print the first active todo (exit 1 if none)
    Next {
        #[arg(short, long)]
        session: Option<String>,
    },
    /// Add a todo
    Add {
        text: String,
        #[arg(short, long)]
        session: Option<String>,
    },
    /// Mark a todo as done (moves to completed list)
    Done {
        /// 1-based index (default: 1)
        index: Option<usize>,
        #[arg(short, long)]
        session: Option<String>,
    },
    /// Clear completed todos
    Clear {
        #[arg(short, long)]
        session: Option<String>,
    },
}
