//! The phone page lists what the sidebar lists: the same rows in the same order, under the same
//! headings, with the same marks. Both draw one set of data here, and the lines are compared.
//!
//! The page is run by `tests/phone_lists.js`, in node, which has the format of a line. What
//! stays different on purpose is left out of the lines, and listed in `docs/web.md`.

use std::collections::{BTreeMap, HashSet};
use std::process::Command;
use std::time::Instant;

use serde_json::{json, Value};

use super::api::FrozenItem;
use super::model::{build_items, conv_rows, to_hide, Conv, Item, ListState, Projects, Sect, View};
use crate::common::modes::Mode;
use crate::serve::server::{annotate_attention, mark_hideable, rank_recent, StateAges};
use crate::serve::web_types::SessionView;

/// The open tab of the page and the view that it is, for the two to be told apart by name.
const VIEWS: [(&str, &str, View); 4] = [
    ("active", "Live", View::Live),
    ("projects", "Projects", View::Projects),
    ("attention", "Attention", View::Attention),
    ("recent", "Recent", View::Recent),
];

/// `base` with the fields of `more` written over it.
fn with(mut base: Value, more: Value) -> Value {
    for (k, v) in more.as_object().unwrap() {
        base[k] = v.clone();
    }
    base
}

fn window(id: &str, minutes: i64, fields: Value) -> Value {
    let used = chrono::Utc::now() - chrono::TimeDelta::minutes(minutes);
    let base = json!({
        "pane_id": format!("%{id}"), "window_name": format!("the {id}"), "session_id": id,
        "status": "Waiting", "cpu": 0.0, "mem_kb": 0, "ports": [], "cwd": null,
        "last_activity": used.to_rfc3339(), "pane": null,
    });
    with(base, fields)
}

fn session(name: &str, windows: Vec<Value>, fields: Value) -> Value {
    let mut s = json!({
        "name": name, "status": null, "cpu": 0.0, "mem_kb": 0, "ports": [], "cwd": null,
        "last_activity": null, "attached": false, "pane": null, "windows": windows,
    });
    for (i, w) in s["windows"].as_array_mut().unwrap().iter_mut().enumerate() {
        w["window_index"] = json!((i + 1).to_string());
    }
    with(s, fields)
}

/// A bit of everything the lists tell apart.
fn sessions() -> Vec<SessionView> {
    let nap = |more: Value| with(json!({"status": null, "asleep": ""}), more);
    let child = |of: &str, mode: &str| json!({"reports_to": of, "depth": 1, "mode": mode});
    let draft = json!({"why": "unsent draft", "seen_ms": 1, "draft": true});
    let done = |of: &str| json!({"manager": of, "project": "hive"});
    let none = || json!({});
    let mut asks = child("boss", "ship");
    asks["mark"] = json!("owes");
    asks["owed"] = json!(1);
    let all = json!([
        // Hand-edited: each started the other. And one that is deeper than the lists draw.
        session(
            "🌀 Loop",
            vec![
                window("egg", 100, json!({"marks": child("hen", "ship")})),
                window("hen", 101, json!({"marks": child("egg", "ship")})),
            ],
            none()
        ),
        session(
            "🐝 [hive] lower",
            vec![window("lower", 71, json!({"marks": child("leaf", "ship")}))],
            none()
        ),
        session(
            "🐝 hive",
            vec![
                window(
                    "boss",
                    50,
                    nap(
                        json!({"marks": {"mode": "orchestrator", "mark": "waiting_reply", "waiting": "all"}})
                    )
                ),
                window(
                    "note",
                    12,
                    json!({"unseen": true, "kept_awake": draft, "marks": {"mark": "unread", "unread": 1}})
                ),
                window("typed", 300, json!({"kept_awake": draft})),
            ],
            none()
        ),
        session(
            "🐝 [hive] busy",
            vec![window(
                "kid",
                0,
                json!({"status": "Working", "marks": child("boss", "ship")})
            )],
            none()
        ),
        session(
            "🐝 [hive] asks",
            vec![window(
                "asks",
                8,
                json!({"status": "QuestionAsked", "marks": asks})
            )],
            none()
        ),
        session(
            "🐝 [hive] below",
            vec![window("leaf", 70, json!({"marks": child("kid", "ship")}))],
            none()
        ),
        session(
            "🐝 [hive] two",
            vec![window("one", 500, none()), window("two", 90, nap(none()))],
            none()
        ),
        session(
            "🐝 [hive] over",
            vec![window(
                "over",
                200,
                nap(json!({"marks": child("boss", "ship"), "finished": done("boss")}))
            )],
            none()
        ),
        session(
            "🐝 [hive] deep",
            vec![window(
                "deep",
                210,
                nap(json!({"marks": child("over", "ship"), "finished": done("over")}))
            )],
            none()
        ),
        session("🐝 [hive] ended", vec![], json!({"finished": done("boss")})),
        session(
            "🐝 [hive] orphan",
            vec![window(
                "orphan",
                220,
                nap(json!({"finished": done("nobody")}))
            )],
            none()
        ),
        session(
            "📊 Avateen",
            vec![
                window("task", 30, json!({"marks": child("boss", "task")})),
                window("nap", 60 * 20, nap(none())),
                window("gone", 60 * 30, json!({"marks": child("nobody", "ship")})),
            ],
            none()
        ),
        session(
            "🧠 Brain",
            vec![
                window("old", 60 * 24 * 12, nap(none())),
                window("older", 60 * 24 * 13, nap(none()))
            ],
            none()
        ),
        session(
            "🧰 scratch",
            vec![],
            json!({"last_activity": "2026-01-01T00:00:00Z"})
        ),
        session(
            "🧪 [nowhere] try",
            vec![window("try", 60 * 24 * 3, none())],
            none()
        ),
        session(
            "🐝 hive @mini",
            vec![
                window("far", 1, json!({"status": "Working", "host": "mini"})),
                window("farnap", 45, nap(json!({"host": "mini"}))),
            ],
            json!({"host": "mini"})
        ),
        session(
            "🎧 Radio @attic",
            vec![window(
                "silent",
                60 * 24 * 3,
                json!({"status": "Working", "host": "attic"})
            )],
            json!({"host": "attic", "unreachable": true})
        ),
        session(
            "🗃 Old",
            vec![
                window("aside", 4000, none()),
                window("aside2", 4001, nap(none()))
            ],
            json!({"skipped": true})
        ),
    ]);
    let mut views: Vec<SessionView> = serde_json::from_value(all).unwrap();
    // The dashboard's own word on tiers, ranks, headings and what may be hidden.
    let mut ages = StateAges::default();
    annotate_attention(&mut views, &mut ages, &mut |_| false, Instant::now());
    mark_hideable(&mut views);
    rank_recent(&mut views, &chrono::Local::now());
    views
}

fn frozen() -> Value {
    let set_aside = |key: &str, session: &str, marks: Value| {
        json!({"key": key, "session_name": session, "window_label": key, "note": "why",
               "relative": "2d ago", "marks": marks})
    };
    let parked = json!({"reports_to": "boss", "depth": 1, "mark": "unread", "unread": 1});
    json!([
        set_aside("parked", "🐝 [hive] parked", parked),
        set_aside("idea", "🧠 Brain", json!(null)),
        // By a hive from before `hive sleep`: it wakes it, so it is not set aside.
        set_aside(
            "waits",
            "📊 Avateen",
            json!({"mark": "waiting_reply", "waiting": "any"})
        ),
    ])
}

fn projects() -> Value {
    let project = |key: &str, emoji: &str, name: &str, env: &str, archived: bool| {
        json!({"key": key, "emoji": emoji, "display_name": name, "auth_profile": env, "archived": archived,
               "session_name": format!("{emoji} {name}"), "exists": true, "worktrees": []})
    };
    let mut hive = project("hive", "🐝", "Hive", "", false);
    hive["session_name"] = json!("🐝 hive");
    hive["worktrees"] =
        json!([{"branch": "busy", "session_name": "🐝 [hive] busy", "exists": true}]);
    json!([
        project("avateen", "📊", "Avateen", "work", false),
        hive,
        project("brain", "🧠", "Brain", "", true),
        project("radio", "🎧", "Radio", "", false),
        project("attic", "📦", "Attic", "", true),
    ])
}

/// Where the row says that it lives: the whole place in a flat list and for one that works in
/// another project than its manager, else the worktree, where no heading names it.
fn place(c: &Conv, flat: bool, tree: u8, branch: Option<&String>) -> String {
    let line = |c: &Conv| match &c.place.branch {
        Some(b) => format!("{} · {b}", c.place.label),
        None => c.place.label.clone(),
    };
    let asked = c.marks.as_ref().and_then(|m| m.mode) == Some(Mode::Task);
    match tree {
        _ if flat => line(c),
        0 => branch.cloned().unwrap_or_default(),
        _ if asked => line(c),
        _ => c.place.branch.clone().unwrap_or_default(),
    }
}

fn join(parts: &[&str]) -> String {
    let parts: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    parts.join(" ")
}

fn lines(view: View, items: &[Item], convs: &[Conv], frozen: &[FrozenItem]) -> Vec<String> {
    let deep = |tree: u8| vec!["↳"; usize::from(tree)].join(" ");
    let projects = view == View::Projects;
    let one = |it: &Item| {
        Some(match it {
            // The page says how many projects are hidden below them, and heads every worktree.
            Item::Blank | Item::Worktree(_) => return None,
            Item::Note(s) if projects && s.contains(" project") => return None,
            Item::Note(s) => s.trim().to_string(),
            Item::ProjectHead {
                label,
                archived,
                count,
                asleep,
                ..
            } => {
                let count = (*count > 0).then(|| count.to_string());
                let asleep = (*asleep > 0).then(|| format!("{asleep} asleep"));
                let tail = [archived.then(|| "archived".to_string()), count, asleep];
                let tail: Vec<String> = tail.into_iter().flatten().collect();
                join(&["#", &label.to_uppercase(), &tail.join(" · ")])
            }
            Item::Asleep(n) => format!("{n} asleep"),
            Item::AsleepHere(s) => s.clone(),
            Item::When(s) => format!("# {s}"),
            Item::Tier { tier, n } => {
                let name = ["NEEDS YOU", "READY FOR REVIEW", "IDLE", "WORKING"][usize::from(*tier)];
                format!("# {name} {n}")
            }
            Item::Finished { n, open, of, .. } => {
                let of = of.as_ref().map(|p| format!(" · {p}")).unwrap_or_default();
                format!("{} {n} finished{of}", if *open { "▾" } else { "▸" })
            }
            Item::Section { sect, n, .. } => match sect {
                Sect::Skipped => format!("SKIPPED {n}"),
                Sect::Frozen => format!("FROZEN {n}"),
            },
            Item::Group { emoji, label, .. } => {
                let emoji = if emoji.is_empty() { "💻" } else { emoji };
                join(&["#", emoji, &label.to_uppercase()])
            }
            Item::Conv {
                idx,
                flat,
                branch,
                tree,
                ..
            } => {
                let c = &convs[*idx];
                let marks = c.marks.as_ref();
                let mode = marks.and_then(|m| m.mode).map_or("", |m| m.icon());
                let drafted = c.kept.as_ref().is_some_and(|k| k.draft);
                let mark = match marks.and_then(|m| m.mark) {
                    Some(m) => m.glyph(),
                    None if drafted => "❯",
                    None => "",
                };
                let by = marks
                    .and_then(|m| m.reports_to.as_deref())
                    .filter(|_| *flat);
                let by = by.map_or(String::new(), |id| {
                    let boss = convs.iter().find(|x| x.session_id.as_deref() == Some(id));
                    format!("↰ {}", boss.map_or(&id[..id.len().min(8)], |b| &b.title))
                });
                let why = c.why.first().filter(|_| view == View::Recent);
                let why = why.map(|w| format!("({w})")).unwrap_or_default();
                let ping = if c.unseen { "•" } else { "" };
                // In Projects the page has the worktree in a heading, where the row has it here.
                let place = match projects {
                    true => String::new(),
                    false => place(c, *flat, *tree, branch.as_ref()),
                };
                join(&[
                    &deep(*tree),
                    ping,
                    mode,
                    &c.title,
                    mark,
                    "|",
                    &place,
                    &by,
                    &why,
                ])
            }
            Item::Frozen { idx, tree, .. } => {
                let f = &frozen[*idx];
                let mark = f
                    .marks
                    .as_ref()
                    .and_then(|m| m.mark)
                    .map_or("", |m| m.glyph());
                join(&[&deep(*tree), &format!("~{}", f.key), mark])
            }
        })
    };
    items.iter().filter_map(one).collect()
}

#[test]
fn the_phone_page_lists_what_the_sidebar_lists() {
    if Command::new("node").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "node is not installed: CI must have it"
        );
        eprintln!("skipped: node is not installed");
        return;
    }
    let sessions = sessions();
    let set_aside: Vec<FrozenItem> = serde_json::from_value(frozen()).unwrap();
    let registry = Projects::new(serde_json::from_value(projects()).unwrap());
    let convs = conv_rows(&sessions, &registry, chrono::Utc::now());
    // What the board knows a conversation by is the page's title for it.
    let cards: BTreeMap<&str, Value> = sessions
        .iter()
        .flat_map(|s| &s.windows)
        .filter_map(|w| Some((w.session_id.as_deref()?, json!({"title": w.window_name}))))
        .collect();

    let all = ["hive", "avateen", "brain", "hive @mini", "nowhere", "radio"];
    let folds = [&[][..], &["boss"], &["boss", "over", "p:hive"]];
    for (open, expanded) in folds.into_iter().zip([&[][..], &["hive"], &all]) {
        let expanded_keys: HashSet<String> = expanded.iter().map(|k| k.to_string()).collect();
        let finished_open: HashSet<String> = open.iter().map(|k| k.to_string()).collect();
        let mut ours: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (_, name, view) in VIEWS {
            for hide in [false, true] {
                let hidden = match hide {
                    true => to_hide(&convs, |_| false),
                    false => HashSet::new(),
                };
                let st = ListState {
                    view,
                    skipped_open: false,
                    frozen_open: false,
                    show_archived: false,
                    expanded: &expanded_keys,
                    hidden: &hidden,
                    finished_open: &finished_open,
                    finished_shown: &HashSet::new(),
                };
                let items = build_items(&st, &convs, &set_aside, &registry);
                let name = format!("{name}{}", if hide { ", sleeping hidden" } else { "" });
                ours.insert(name, lines(view, &items, &convs, &set_aside));
            }
        }
        let data = json!({
            "sessions": sessions, "frozen": frozen(), "projects": projects(), "cards": cards,
            "views": VIEWS.iter().map(|(tab, name, _)| (*tab, *name)).collect::<BTreeMap<_, _>>(),
            "expanded": expanded, "finished_open": open,
        });
        let file = std::env::temp_dir().join(format!("hive-lists-{}.json", std::process::id()));
        std::fs::write(&file, data.to_string()).unwrap();
        let root = env!("CARGO_MANIFEST_DIR");
        let out = Command::new("node")
            .arg(format!("{root}/tests/phone_lists.js"))
            .arg(format!("{root}/src/serve/web.html"))
            .arg(&file)
            .output()
            .unwrap();
        std::fs::remove_file(&file).unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        let theirs: BTreeMap<String, Vec<String>> = serde_json::from_slice(&out.stdout).unwrap();
        for (name, ours) in &ours {
            assert!(ours.len() > 8, "{name} lists next to nothing: {ours:#?}");
            let theirs = &theirs[name];
            let at = ours.iter().zip(theirs).position(|(a, b)| a != b);
            let at = at.unwrap_or(ours.len().min(theirs.len()));
            assert!(
                ours == theirs,
                "{name}, open folds {open:?}, line {at}: the sidebar has {:?}, the page {:?}\n{ours:#?}\n{theirs:#?}",
                ours.get(at),
                theirs.get(at)
            );
        }
    }
}
