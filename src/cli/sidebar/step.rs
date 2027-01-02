//! `Ctrl+n` / `Ctrl+p`: the row below or above the current conversation, in the list as the
//! sidebar draws it.
//!
//! The list is the sidebar's own ([`model::build_items`]), made from the same answers of the
//! dashboard and from what the sidebar saved ([`Prefs`]). Nothing is ordered here. With several
//! sidebars open it is the list of the one that changed last, since they share that file.

use std::collections::{HashMap, HashSet};

use super::api::{FrozenItem, ProjectItem};
use super::model::{self, Conv, Item, Projects};
use super::Prefs;
use crate::common::tmux::{self, PanePlace};
use crate::serve::web_types::SessionView;

/// What the dashboard lists, as the sidebar gets it.
pub struct Lists {
    pub active: Vec<SessionView>,
    pub frozen: Vec<FrozenItem>,
    pub projects: Vec<ProjectItem>,
}

/// Where the key was pressed, and what tmux has right now: the dashboard's list can be a
/// second old, and a window closed since then is no place to go.
pub struct Here<'a> {
    pub pane: &'a str,
    /// Where that pane is.
    pub at: &'a PanePlace,
    /// The row of another machine that it shows: its listed session and window index.
    pub remote: Option<(String, String)>,
    pub panes: &'a HashMap<String, PanePlace>,
}

impl Here<'_> {
    fn window_of(&self, c: &Conv) -> Option<&str> {
        let local = c.pane_id.as_deref().filter(|_| c.host.is_none())?;
        self.panes.get(local).map(|p| p.window_id.as_str())
    }

    /// Is `c` what this pane's window shows? A row without a Claude stands for its session.
    fn is_on(&self, c: &Conv) -> bool {
        if c.host.is_some() {
            return self.remote.as_ref().is_some_and(|(session, window)| {
                *session == c.session && c.window_index.as_ref() == Some(window)
            });
        }
        match &c.window_index {
            Some(_) => self.window_of(c) == Some(&self.at.window_id),
            None => c.session == self.at.session,
        }
    }
}

/// Where a step leads.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    /// A tmux target on this machine, by id where the row has a window.
    Local(String),
    Remote {
        host: String,
        session: String,
        window: String,
    },
}

/// The next row (the one before, when not `forward`) that can be gone to, around the end of the
/// list. `None` when there is no other. `off_limits`: sessions that are never a stop.
///
/// From a place that has no row, the step starts just above the first row of the same session,
/// else at the heading of its project, else at the top. In the Live view a skipped conversation
/// starts from where it would stand; Attention and Recent have no place for one.
pub fn step(
    prefs: &Prefs,
    lists: &Lists,
    here: &Here,
    off_limits: &HashSet<String>,
    forward: bool,
) -> Option<Stop> {
    let projects = Projects::new(lists.projects.clone());
    let mut convs = model::conv_rows(&lists.active, &projects, chrono::Utc::now());
    // Listed for its place only: `no_go` has its session.
    for c in convs.iter_mut().filter(|c| here.is_on(c)) {
        c.skipped = false;
    }
    let hidden = prefs.hidden(&convs, |c| here.is_on(c));
    let shown = model::finished_on_screen(&convs, |c| here.is_on(c));
    let list = prefs.list(&hidden, &shown);
    let items = model::build_items(&list, &convs, &lists.frozen, &projects);

    let row = |i: usize| match items[i] {
        Item::Conv { idx, .. } => Some(&convs[idx]),
        _ => None,
    };
    let find = |is: &dyn Fn(&Conv) -> bool| (0..items.len()).find(|&i| row(i).is_some_and(is));
    // Two Claudes can share a window, in a split.
    let current = find(&|c| c.host.is_none() && c.pane_id.as_deref() == Some(here.pane))
        .or_else(|| find(&|c| here.is_on(c)));

    let no_go: HashSet<&str> = lists
        .active
        .iter()
        .filter(|s| s.skipped || s.unreachable)
        .map(|s| s.name.as_str())
        .chain(off_limits.iter().map(String::as_str))
        .collect();
    let stop = |i: usize| -> Option<Stop> {
        let c = row(i).filter(|c| !no_go.contains(c.session.as_str()))?;
        if let Some(host) = &c.host {
            let window = c.window_index.clone()?;
            // Only the window can be opened from here, so two Claudes in one are one stop.
            let first = find(&|o| {
                o.host == c.host && o.session == c.session && o.window_index == c.window_index
            });
            return (first == Some(i)).then(|| Stop::Remote {
                host: host.clone(),
                session: c.session.clone(),
                window,
            });
        }
        if c.window_index.is_none() {
            let runs = here.panes.values().any(|p| p.session == c.session);
            return runs.then(|| Stop::Local(tmux::exact(&c.session)));
        }
        let window = here.window_of(c)?;
        let in_it = convs.iter().filter(|o| here.window_of(o) == Some(window));
        // The window alone leaves the pane that was used last in front. Only where that can't
        // tell two rows apart does the pane have to be named.
        Some(Stop::Local(if in_it.count() > 1 {
            c.pane_id.clone()?
        } else {
            tmux::exact_window(&c.session, window)
        }))
    };

    let start = current.or_else(|| {
        let session = here.remote.as_ref().map_or(&here.at.session, |(s, _)| s);
        // A row that the list leaves out knows its project, also on another machine.
        let key = match convs.iter().find(|c| c.session == *session) {
            Some(c) => c.place.key.clone(),
            None => model::place_of(session, &projects).key,
        };
        find(&|c| c.session == *session).or_else(|| {
            items.iter().position(|it| {
                matches!(it, Item::Group { key: k, .. } | Item::ProjectHead { key: k, .. } if *k == key)
            })
        })
    });
    let (start, n) = (start.unwrap_or(0), items.len());
    (0..n)
        .map(|k| {
            if forward {
                (start + k) % n
            } else {
                (start + n - 1 - k) % n
            }
        })
        .filter(|&i| Some(i) != current)
        .find_map(stop)
}

#[cfg(test)]
mod tests {
    use super::super::model::View;
    use super::*;
    use serde_json::{json, Value};

    /// A window with pane `pane` at `index`. `ranks`: its place in the Attention and in the
    /// Recent view.
    fn win(pane: &str, index: &str, ranks: (u32, u32)) -> Value {
        json!({
            "pane_id": pane, "window_index": index, "window_name": format!("talk {pane}"),
            "session_id": format!("id{pane}"), "status": "Waiting", "cpu": 0.0, "mem_kb": 0,
            "ports": [], "cwd": null, "last_activity": "2026-10-19T10:00:00+00:00", "pane": null,
            "attention": 2, "attention_rank": ranks.0, "recent_rank": ranks.1, "recent_group": 2,
        })
    }

    fn asleep(mut w: Value) -> Value {
        w["status"] = Value::Null;
        w["asleep"] = json!("");
        w["hideable"] = json!(true);
        w
    }

    fn session(name: &str, windows: &[Value]) -> Value {
        json!({
            "name": name, "status": null, "cpu": 0.0, "mem_kb": 0, "ports": [], "processes": [],
            "cwd": null, "last_activity": null, "attached": false, "pane": null,
            "windows": windows,
        })
    }

    struct World {
        prefs: Prefs,
        lists: Lists,
        panes: HashMap<String, PanePlace>,
        off_limits: HashSet<String>,
        remote: Option<(String, String)>,
    }

    /// The panes of this machine's sessions are there, each in a window of its own: pane `%3`
    /// in window `@3`. A session without a conversation has one pane, `%<its name>`.
    fn world(view: View, sessions: &[Value]) -> World {
        let active: Vec<SessionView> = sessions
            .iter()
            .map(|s| serde_json::from_value(s.clone()).unwrap())
            .collect();
        let mut panes = HashMap::new();
        for s in active.iter().filter(|s| s.host.is_none()) {
            let mut add = |pane: &str, index: &str| {
                let place = PanePlace {
                    session: s.name.clone(),
                    window_index: index.into(),
                    window_id: pane.replace('%', "@"),
                };
                panes.insert(pane.to_string(), place);
            };
            if s.windows.is_empty() {
                add(&format!("%{}", s.name), "1");
            }
            for w in &s.windows {
                add(&w.pane_id, &w.window_index);
            }
        }
        let project = |key: &str| ProjectItem {
            key: key.into(),
            emoji: String::new(),
            display_name: key.into(),
            session_name: key.into(),
            archived: false,
            auth_profile: String::new(),
        };
        World {
            prefs: Prefs {
                view,
                ..Prefs::default()
            },
            lists: Lists {
                active,
                frozen: Vec::new(),
                projects: ["ant", "bee", "cat", "dog"].map(project).to_vec(),
            },
            panes,
            off_limits: HashSet::new(),
            remote: None,
        }
    }

    impl World {
        fn go(&self, pane: &str, forward: bool) -> Option<Stop> {
            let here = Here {
                pane,
                at: &self.panes[pane],
                remote: self.remote.clone(),
                panes: &self.panes,
            };
            step(&self.prefs, &self.lists, &here, &self.off_limits, forward)
        }

        fn next(&self, pane: &str) -> String {
            self.short(self.go(pane, true))
        }

        fn prev(&self, pane: &str) -> String {
            self.short(self.go(pane, false))
        }

        /// The pane that a stop leads to, or the whole stop where that says more.
        fn short(&self, stop: Option<Stop>) -> String {
            match stop {
                Some(Stop::Local(t)) => match t.rsplit_once(":@") {
                    Some((_, id)) => format!("%{id}"),
                    None => t,
                },
                Some(Stop::Remote {
                    host,
                    session,
                    window,
                }) => format!("{host}|{session}|{window}"),
                None => "-".into(),
            }
        }

        /// Everything visited from `pane`, back to it: the key alone, press after press.
        fn round(&self, pane: &str, forward: bool) -> String {
            let mut seen = vec![pane.to_string()];
            loop {
                let to = self.short(self.go(seen.last().unwrap(), forward));
                if to == pane {
                    return seen.join(" ");
                }
                assert!(!seen.contains(&to), "{seen:?} goes back to {to}");
                seen.push(to);
            }
        }
    }

    /// Two windows in `ant`, one in `bee`, and one in a worktree of `ant`.
    fn three() -> Vec<Value> {
        vec![
            session("bee", &[win("%1", "1", (1, 3))]),
            session("x [ant] fix", &[win("%2", "1", (3, 0))]),
            session("ant", &[win("%3", "1", (2, 2)), win("%4", "2", (0, 1))]),
        ]
    }

    #[test]
    fn every_tab_goes_in_its_own_order_around_the_end_and_back() {
        for (view, down) in [
            (View::Live, "%3 %4 %2 %1"),
            (View::Attention, "%4 %1 %3 %2"),
            (View::Recent, "%2 %4 %3 %1"),
            (View::Projects, "%3 %4 %2 %1"),
        ] {
            let mut w = world(view, &three());
            w.prefs.expanded = ["ant", "bee", "cat"].map(String::from).into();
            let order: Vec<&str> = down.split(' ').collect();
            assert_eq!(w.round(order[0], true), down, "{view:?}");
            let mut up = order.clone();
            up[1..].reverse();
            assert_eq!(w.round(order[0], false), up.join(" "), "{view:?}");
        }
    }

    #[test]
    fn a_window_is_named_by_its_id_in_the_session_that_has_it() {
        let w = world(View::Live, &three());
        let to = Some(Stop::Local("=ant:@4".into()));
        assert_eq!(w.go("%3", true), to);
    }

    #[test]
    fn a_closed_project_is_not_visited_and_its_heading_is_where_a_step_starts() {
        let mut all = three();
        all.push(session("cat", &[win("%5", "1", (9, 9))]));
        let mut w = world(View::Projects, &all);
        w.prefs.expanded = ["ant", "cat"].map(String::from).into();
        assert_eq!(w.round("%3", true), "%3 %4 %2 %5");
        // `bee` is closed: between the two.
        assert_eq!((w.next("%1"), w.prev("%1")), ("%5".into(), "%2".into()));
        w.prefs.expanded.clear();
        assert_eq!((w.go("%1", true), w.go("%1", false)), (None, None));
    }

    #[test]
    fn hidden_sleepers_are_passed_over_and_shown_ones_are_stops() {
        for view in [View::Live, View::Attention, View::Recent, View::Projects] {
            let all = [session(
                "ant",
                &[
                    win("%1", "1", (0, 0)),
                    asleep(win("%2", "2", (1, 1))),
                    asleep(win("%3", "3", (2, 2))),
                    win("%4", "4", (3, 3)),
                ],
            )];
            let mut w = world(view, &all);
            w.prefs.expanded.insert("ant".into());
            assert_eq!(w.round("%1", true), "%1 %2 %3 %4", "{view:?}");
            w.prefs.hide_asleep = true;
            assert_eq!(w.round("%1", true), "%1 %4", "{view:?}");
            // The one on screen keeps its row, so a step starts there.
            assert_eq!((w.next("%2"), w.prev("%3")), ("%4".into(), "%1".into()));
        }
    }

    #[test]
    fn finished_children_are_passed_over_and_visited_while_their_fold_is_open() {
        for view in [View::Live, View::Attention, View::Recent, View::Projects] {
            let done = |pane: &str, index: &str, ranks| {
                let mut w = asleep(win(pane, index, ranks));
                w["marks"] = json!({ "reports_to": "id%1" });
                w["finished"] = json!({ "manager": "id%1", "project": "ant" });
                w
            };
            let all = [session(
                "ant",
                &[
                    win("%1", "1", (0, 0)),
                    win("%2", "2", (1, 1)),
                    done("%3", "3", (2, 2)),
                    done("%4", "4", (3, 3)),
                ],
            )];
            let mut w = world(view, &all);
            w.prefs.expanded.insert("ant".into());
            assert_eq!(w.round("%1", true), "%1 %2", "{view:?}");
            // From one of them, which has its row while it is on the screen.
            assert_ne!(w.next("%3"), "%4", "{view:?}");
            w.prefs.finished_open.insert("id%1".into());
            assert_eq!(w.round("%1", true), "%1 %3 %4 %2", "{view:?}");
            assert_eq!(w.round("%1", false), "%1 %2 %4 %3", "{view:?}");
        }
    }

    #[test]
    fn a_row_without_a_claude_is_a_stop_by_its_session_in_the_views_that_list_it() {
        let mut all = three();
        all.push(session("cat", &[]));
        let w = world(View::Live, &all);
        assert_eq!(w.next("%1"), "=cat");
        assert_eq!((w.next("%cat"), w.prev("%cat")), ("%3".into(), "%1".into()));
        // Recent has no row for it, and no heading of its project: from the top.
        let w = world(View::Recent, &all);
        assert_eq!((w.next("%cat"), w.prev("%cat")), ("%2".into(), "%1".into()));
    }

    #[test]
    fn a_shell_beside_a_conversation_starts_above_the_first_row_of_its_session() {
        let mut w = world(View::Live, &three());
        let shell = PanePlace {
            window_id: "@9".into(),
            ..w.panes["%3"].clone()
        };
        w.panes.insert("%9".into(), shell);
        assert_eq!((w.next("%9"), w.prev("%9")), ("%3".into(), "%1".into()));
        // In the window of a conversation it is on that row.
        w.panes.get_mut("%9").unwrap().window_id = "@4".into();
        assert_eq!((w.next("%9"), w.prev("%9")), ("%2".into(), "%3".into()));
    }

    #[test]
    fn skipped_and_taken_sessions_are_passed_over_also_in_an_open_fold() {
        let mut all = three();
        all[2]["skipped"] = json!(true);
        let mut w = world(View::Live, &all);
        w.prefs.skipped_open = true;
        assert_eq!(w.round("%2", true), "%2 %1");
        // From a skipped one: where it would stand, not to its neighbour in the same session.
        assert_eq!((w.next("%3"), w.prev("%3")), ("%2".into(), "%1".into()));
        let mut w = world(View::Live, &three());
        w.off_limits.insert("x [ant] fix".into());
        assert_eq!(w.round("%3", true), "%3 %4 %1");
    }

    #[test]
    fn a_window_closed_since_the_list_was_made_is_passed_over() {
        let mut w = world(View::Live, &three());
        w.panes.remove("%4");
        assert_eq!(w.next("%3"), "%2");
        for p in ["%1", "%2"] {
            w.panes.remove(p);
        }
        assert_eq!(w.go("%3", true), None, "there is no other");
        w.lists.active.clear();
        assert_eq!(w.go("%3", true), None, "an empty list");
    }

    #[test]
    fn two_claudes_in_one_window_are_two_stops_by_their_panes() {
        let mut w = world(View::Live, &three());
        w.panes.get_mut("%4").unwrap().window_id = "@3".into();
        assert_eq!(w.round("%3", true), "%3 %4 %2 %1");
        assert_eq!(w.go("%3", true), Some(Stop::Local("%4".into())));
    }

    #[test]
    fn rows_of_other_machines_are_stops_while_they_answer() {
        let mut all = three();
        for (name, host, gone) in [("bee @pc", "pc", false), ("cat @nas", "nas", true)] {
            // The pane ids of another machine name other panes here.
            let mut s = session(name, &[win("%3", "1", (7, 7)), win("%4", "2", (8, 8))]);
            s["host"] = json!(host);
            s["unreachable"] = json!(gone);
            all.push(s);
        }
        let mut w = world(View::Live, &all);
        assert_eq!(w.next("%1"), "pc|bee @pc|1");
        let attach = PanePlace {
            session: crate::common::config::REMOTE_SESSION.into(),
            window_index: "5".into(),
            window_id: "@8".into(),
        };
        w.panes.insert("%8".into(), attach);
        w.remote = Some(("bee @pc".into(), "1".into()));
        assert_eq!(
            (w.next("%8"), w.prev("%8")),
            ("pc|bee @pc|2".into(), "%1".into())
        );
        w.remote = Some(("bee @pc".into(), "2".into()));
        assert_eq!(w.next("%8"), "%3");
        // Not listed, since its project is closed: from there, not from the top.
        w.prefs.view = View::Projects;
        w.prefs.expanded = ["ant", "bee"].map(String::from).into();
        assert_eq!((w.next("%8"), w.prev("%8")), ("%3".into(), "%1".into()));
    }

    #[test]
    fn two_rows_of_one_window_elsewhere_are_one_stop() {
        let mut far = session("far @pc", &[win("%1", "1", (9, 1)), win("%2", "1", (9, 3))]);
        far["host"] = json!("pc");
        let near = session("ant", &[win("%3", "1", (9, 0)), win("%4", "2", (9, 2))]);
        let mut w = world(View::Recent, &[far, near]);
        assert_eq!(w.next("%3"), "pc|far @pc|1");
        let attach = PanePlace {
            session: crate::common::config::REMOTE_SESSION.into(),
            window_index: "5".into(),
            window_id: "@8".into(),
        };
        w.panes.insert("%8".into(), attach);
        w.remote = Some(("far @pc".into(), "1".into()));
        assert_eq!((w.next("%8"), w.prev("%8")), ("%4".into(), "%3".into()));
        assert_eq!(w.next("%4"), "%3", "not back to that window");
    }

    #[test]
    fn a_frozen_row_is_no_stop_and_its_child_is_visited_where_it_is_drawn() {
        let mut all = three();
        all[0]["windows"][0]["marks"] = json!({ "reports_to": "waits" });
        let mut w = world(View::Live, &all);
        w.prefs.frozen_open = true;
        w.lists.frozen = serde_json::from_value(json!([
            { "key": "waits", "session_name": "ant", "marks": { "waiting": "all" } },
            { "key": "later", "session_name": "ant" },
        ]))
        .unwrap();
        assert!(w.lists.frozen[0].waiting());
        assert_eq!(w.round("%3", true), "%3 %4 %1 %2");
        assert_eq!(w.round("%3", false), "%3 %2 %1 %4");
    }

    #[test]
    fn a_child_is_visited_under_its_manager_as_it_is_drawn() {
        let mut all = three();
        all[0]["windows"][0]["marks"] = json!({ "reports_to": "id%3" });
        let w = world(View::Live, &all);
        assert_eq!(w.round("%3", true), "%3 %1 %4 %2");
    }
}
