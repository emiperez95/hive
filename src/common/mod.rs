//! Common types and utilities shared between TUI and hook command.

pub mod activity;
// Put to sleep: Claude's window shows a small view of the conversation instead.
pub mod asleep;
// Is a conversation's prompt cache still warm? Read from the transcript's usage fields.
pub mod cache_warmth;
pub mod chrome;
// Closes the window of a conversation that nobody uses, or that `hive close` names.
pub mod close_unused;
// Claude's own per-process session registry — the first-party status source.
pub mod claude_sessions;
pub mod config;
// What a conversation published and linked to (artifacts, URLs), read on demand.
pub mod conv_work;
// Shared gather: builds the ConversationRegistry for both the TUI and the web.
pub mod conversations;
pub mod debug;
// The remote view: other machines' conversations, polled and merged as rows here.
pub mod federation;
// Children that reported and sleep: who they are, and what becomes of them.
pub mod finished;
// Which conversations foreman (another program) runs: listed, never opened or typed into.
pub mod foreman;
// Split a conversation in two: `--resume <id> --fork-session` in another window.
#[allow(dead_code)]
pub mod fork;
pub mod frozen;
// When the daily greeting is due, and what is on record about it.
pub mod greeting;
// How hive runs git against trees it didn't make: no fsmonitor/hooks, no locks, capped network.
pub mod gitcmd;
// Is Claude's input box empty? Read off the screen.
pub mod input_box;
// Shared multi-Claude-per-session detection (consumed by the web server; TUI next).
pub mod instances;
#[allow(dead_code)]
pub mod jsonl;

pub mod links;
pub mod machine;
// Conversation modes (orchestrator / coordinator / discuss / ship / task) and the hook that injects their protocol.
pub mod modes;
pub mod persistence;
pub mod ports;
pub mod power;
pub mod process;
pub mod projects;
// Leftover Workflow agent worktrees/branches and the rules for removing them.
pub mod prune;
// Read-only shadow model (Increment 0); wired into views in a later increment.
#[allow(dead_code)]
pub mod registry;
// The remote view, step 2: a local window attached over ssh to a conversation elsewhere.
pub mod relay;
pub mod remote;
// Manager ⇄ child: `hive spawn` / `hive report` — the inbox and the delivery rule.
pub mod reports;
// The terminal emulator around tmux (Ghostty): panes, the sidebar split.
pub mod terminal;
// What hive wants from a Ghostty config (read, never written): the sidebar launch setup.
pub mod ghostty;
// Puts conversations nobody uses to sleep, when the config says so.
pub mod auto_sleep;
// What only this run of Claude holds: Monitors, wakeups, session crons.
pub mod run_work;
// Every session's todos regrouped by the project that owns the session.
pub mod task_schema;
pub mod tasks;
pub mod timers;
pub mod tmux;
pub mod todos;
pub mod trust;
pub mod types;
// Per-conversation token usage, read incrementally from the transcript.
#[allow(dead_code)]
pub mod usage;
pub mod worktree;
// Git state of one working tree — what a conversation actually produced.
#[allow(dead_code)]
pub mod worktree_health;
