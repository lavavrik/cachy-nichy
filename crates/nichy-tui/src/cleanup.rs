//! The cleanup view's model: rows, selection, kept packages and the operation in flight.

use crate::run_state::DoneState;
use nichy_core::cleanup::{Candidate, CleanupFacts};
use std::collections::BTreeSet;

/// Where the view was opened from; Esc returns there.
#[derive(Debug, Clone)]
pub enum ReturnTo {
    Updates,
    /// The summary, kept as it was.
    Done(Box<DoneState>),
}

/// One row of the cleanup list, in display order. Headers can't be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Header(String),
    /// Index into `facts.orphans`.
    Orphan(usize),
    /// Index into `facts.optional_only`.
    Optional(usize),
    Cache,
    Flatpak,
    /// A package kept (marked explicit) this session.
    Kept(String),
}

impl Row {
    pub fn selectable(&self) -> bool {
        !matches!(self, Row::Header(_))
    }
}

/// Why a removal whose real `-Rs` would take the protected `pkg` is refused.
pub fn blocked_message(pkg: &str) -> String {
    format!("Removing it would also take {pkg}, which is protected.")
}

/// Why `c` can't be checked for removal (see [`blocked_message`]).
pub fn blocked_text(c: &Candidate) -> Option<String> {
    c.blocked_by.as_deref().map(blocked_message)
}

/// The helper or flatpak operation running for the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupOp {
    Remove(Vec<String>),
    Keep(Vec<String>),
    Undo(Vec<String>),
    Cache,
    Flatpak,
}

#[derive(Debug, Clone)]
pub struct CleanupState {
    /// `None` until the scan result arrives.
    pub facts: Option<CleanupFacts>,
    /// Why the last scan failed outright (no facts from it); `r` retries.
    pub scan_error: Option<String>,
    pub rows: Vec<Row>,
    /// Position within `rows`.
    pub sel: usize,
    /// Checked package names.
    pub selected: BTreeSet<String>,
    pub kept_this_session: BTreeSet<String>,
    pub op: Option<CleanupOp>,
    pub return_to: ReturnTo,
    /// A removal succeeded during this visit: the update list may be stale.
    pub removed_this_visit: bool,
}

impl CleanupState {
    pub fn new(return_to: ReturnTo) -> Self {
        Self {
            facts: None,
            scan_error: None,
            rows: Vec::new(),
            sel: 0,
            selected: BTreeSet::new(),
            kept_this_session: BTreeSet::new(),
            op: None,
            return_to,
            removed_this_visit: false,
        }
    }

    /// `"updates"` or `"done"`.
    pub fn return_to_kind(&self) -> &'static str {
        match self.return_to {
            ReturnTo::Updates => "updates",
            ReturnTo::Done(_) => "done",
        }
    }

    /// The candidate a package row stands for.
    pub fn candidate(&self, r: &Row) -> Option<&Candidate> {
        let f = self.facts.as_ref()?;
        match r {
            Row::Orphan(i) => f.orphans.get(*i),
            Row::Optional(i) => f.optional_only.get(*i),
            _ => None,
        }
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.sel)
    }

    /// Candidate by name, over both groups.
    fn find(&self, name: &str) -> Option<&Candidate> {
        let f = self.facts.as_ref()?;
        f.orphans
            .iter()
            .chain(&f.optional_only)
            .find(|c| c.name == name)
    }

    /// Cache row shown: the dry run worked and found something.
    fn cache_row(&self) -> bool {
        matches!(self.facts.as_ref().map(|f| &f.cache), Some(Ok(c)) if c.candidates > 0)
    }

    pub fn flatpak_ids(&self) -> Vec<String> {
        match self.facts.as_ref().and_then(|f| f.flatpak_unused.as_ref()) {
            Some(Ok(v)) => v.clone(),
            _ => Vec::new(),
        }
    }

    /// Rebuilds `rows` from the facts and the kept set, keeping the selection on the
    /// same row when it is still there.
    pub fn rebuild(&mut self) {
        let before = self.rows.get(self.sel).and_then(|r| self.key(r));
        self.rebuild_keeping(before);
    }

    /// Replaces the facts (a rescan), keeping the cursor on the same row by identity.
    pub fn set_facts(&mut self, f: CleanupFacts) {
        // The key must be read against the old facts: row indices point into them.
        let before = self.rows.get(self.sel).and_then(|r| self.key(r));
        self.facts = Some(f);
        self.scan_error = None;
        self.rebuild_keeping(before);
    }

    fn rebuild_keeping(&mut self, before: Option<String>) {
        let mut rows = Vec::new();
        if let Some(f) = &self.facts {
            let visible = |c: &Candidate| !self.kept_this_session.contains(&c.name);
            let orphans: Vec<usize> = (0..f.orphans.len())
                .filter(|&i| visible(&f.orphans[i]))
                .collect();
            let optional: Vec<usize> = (0..f.optional_only.len())
                .filter(|&i| visible(&f.optional_only[i]))
                .collect();
            if !orphans.is_empty() {
                rows.push(Row::Header(format!("No longer needed ({})", orphans.len())));
                rows.extend(orphans.into_iter().map(Row::Orphan));
            }
            if !optional.is_empty() {
                rows.push(Row::Header(format!(
                    "Only optional for something ({})",
                    optional.len()
                )));
                rows.extend(optional.into_iter().map(Row::Optional));
            }
            if self.cache_row() {
                rows.push(Row::Header("Package cache".into()));
                rows.push(Row::Cache);
            }
            let ids = self.flatpak_ids();
            if !ids.is_empty() {
                rows.push(Row::Header(format!(
                    "Unused flatpak runtimes ({})",
                    ids.len()
                )));
                rows.push(Row::Flatpak);
            }
        }
        if !self.kept_this_session.is_empty() {
            rows.push(Row::Header(format!(
                "Kept this session ({})",
                self.kept_this_session.len()
            )));
            rows.extend(self.kept_this_session.iter().cloned().map(Row::Kept));
        }
        self.rows = rows;
        // Checked names that are gone from the lists are dropped.
        let names: BTreeSet<String> = self
            .selected
            .iter()
            .filter(|n| {
                self.find(n)
                    .is_some_and(|c| !c.protected && c.blocked_by.is_none())
                    && !self.kept_this_session.contains(*n)
            })
            .cloned()
            .collect();
        self.selected = names;
        self.sel = before
            .and_then(|k| {
                self.rows
                    .iter()
                    .position(|r| self.key(r).as_ref() == Some(&k))
            })
            .unwrap_or(self.sel);
        self.fix_sel();
    }

    /// Identity of a row across rebuilds.
    fn key(&self, r: &Row) -> Option<String> {
        Some(match r {
            Row::Header(_) => return None,
            Row::Orphan(_) | Row::Optional(_) => format!("p:{}", self.candidate(r)?.name),
            Row::Cache => "cache".into(),
            Row::Flatpak => "flatpak".into(),
            Row::Kept(n) => format!("k:{n}"),
        })
    }

    /// Moves `sel` to the nearest selectable row.
    fn fix_sel(&mut self) {
        let n = self.rows.len();
        self.sel = self.sel.min(n.saturating_sub(1));
        if self.rows.get(self.sel).is_some_and(Row::selectable) {
            return;
        }
        let down = (self.sel..n).find(|&i| self.rows[i].selectable());
        let up = (0..self.sel).rev().find(|&i| self.rows[i].selectable());
        self.sel = down.or(up).unwrap_or(0);
    }

    pub fn move_sel(&mut self, delta: isize) {
        let mut i = self.sel;
        loop {
            let Some(next) = i.checked_add_signed(delta).filter(|n| *n < self.rows.len()) else {
                return;
            };
            i = next;
            if self.rows[i].selectable() {
                self.sel = i;
                return;
            }
        }
    }

    /// The packages `k` acts on: the checked ones, else the highlighted package row.
    pub fn keep_targets(&self) -> Vec<String> {
        if !self.selected.is_empty() {
            return self.selected.iter().cloned().collect();
        }
        match self.selected_row().and_then(|r| self.candidate(r)) {
            Some(c) => vec![c.name.clone()],
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::app::{App, Effect, Popup, Screen};
    use crate::cleanup::*;
    use crate::theme::{Theme, ThemeChoice};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use nichy_core::cleanup::{Candidate, CleanupFacts, RemovalPlan};
    use nichy_core::holds::Holds;
    use nichy_core::post::CacheDry;
    use nichy_core::post::PostFacts;
    use nichy_proto::{Event, Request};

    fn ch(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn cand(name: &str, cascade: &[&str], protected: bool) -> Candidate {
        Candidate {
            name: name.into(),
            desc: String::new(),
            size: 100,
            cascade: cascade.iter().map(|s| s.to_string()).collect(),
            cascade_size: 10 * cascade.len() as u64,
            optional_for: vec![],
            protected,
            blocked_by: None,
        }
    }
    fn facts() -> CleanupFacts {
        CleanupFacts {
            orphans: vec![
                cand("a", &["libx", "liby"], false),
                cand("b", &["liby", "libz"], false),
                cand("linux-firmware", &[], true),
            ],
            optional_only: vec![cand("opt", &[], false)],
            cache: Ok(CacheDry {
                candidates: 3,
                bytes: 1000,
            }),
            flatpak_unused: Some(Ok(vec!["org.a.Runtime".into(), "org.b.Runtime".into()])),
            sizes: [
                ("a", 100),
                ("b", 100),
                ("opt", 100),
                ("linux-firmware", 100),
                ("libx", 10),
                ("liby", 10),
                ("libz", 10),
            ]
            .into_iter()
            .map(|(n, s)| (n.to_string(), s))
            .collect(),
        }
    }
    /// The computed set for `names` (a, b): their cascades plus "shared", which only the
    /// whole selection frees.
    fn plan(names: &[&str]) -> RemovalPlan {
        let all = ["a", "b", "libx", "liby", "libz", "shared"];
        RemovalPlan {
            names: names.iter().map(|s| s.to_string()).collect(),
            all: all.iter().map(|s| s.to_string()).collect(),
            sizes: [("shared".to_string(), 7)].into_iter().collect(),
            blocked_by: None,
            optional_for: vec![],
        }
    }
    fn app() -> App {
        let mut a = App::new(
            Theme::detect(ThemeChoice::Dark, &|_| None),
            Holds::default(),
        );
        a.set_updates(vec![]);
        a
    }
    fn open(a: &mut App) {
        assert_eq!(a.handle_key(ch('c')), Effect::CleanupScan);
        a.set_cleanup_facts(facts());
    }
    fn cs(a: &App) -> &CleanupState {
        match &a.screen {
            Screen::Cleanup(c) => c,
            s => panic!("{s:?}"),
        }
    }
    fn move_to(a: &mut App, pred: impl Fn(&Row) -> bool) {
        for _ in 0..20 {
            a.handle_key(key(KeyCode::Up));
        }
        for _ in 0..20 {
            let c = cs(a);
            if pred(&c.rows[c.sel]) {
                return;
            }
            a.handle_key(key(KeyCode::Down));
        }
        panic!("row not found");
    }
    fn name_is(n: &'static str) -> impl Fn(&Row) -> bool {
        move |r| matches!(r, Row::Orphan(_) | Row::Optional(_)) && cs_name(r) == n
    }
    // Row indices are into the facts built by `facts()`.
    fn cs_name(r: &Row) -> &'static str {
        match r {
            Row::Orphan(0) => "a",
            Row::Orphan(1) => "b",
            Row::Orphan(2) => "linux-firmware",
            Row::Optional(0) => "opt",
            _ => "",
        }
    }

    #[test]
    fn open_from_updates_and_summary() {
        let mut a = app();
        open(&mut a);
        let c = cs(&a);
        assert_eq!(c.return_to_kind(), "updates");
        assert!(matches!(&c.rows[0], Row::Header(h) if h == "No longer needed (3)"));
        assert!(
            c.rows
                .contains(&Row::Header("Only optional for something (1)".into()))
        );
        assert!(c.rows.contains(&Row::Header("Package cache".into())));
        assert!(
            c.rows
                .contains(&Row::Header("Unused flatpak runtimes (2)".into()))
        );
        assert!(
            !c.rows
                .iter()
                .any(|r| matches!(r, Row::Header(h) if h.starts_with("Kept")))
        );
        assert_eq!(c.sel, 1, "first selectable row");
        // Esc returns to Updates.
        a.handle_key(key(KeyCode::Esc));
        assert!(matches!(a.screen, Screen::Updates));

        // From the summary's Orphans item.
        let mut a = app();
        let mut d = crate::run_state::DoneState::default();
        d.post.facts = Some(PostFacts {
            kernel_reboot: false,
            hook_installed: true,
            pacnew: Ok(vec![]),
            cache: Ok(CacheDry {
                candidates: 0,
                bytes: 0,
            }),
            new_orphans: vec!["a".into()],
        });
        d.post.rebuild_items();
        assert_eq!(d.post.items.len(), 1);
        a.screen = Screen::Done(d);
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::CleanupScan);
        assert!(matches!(a.screen, Screen::Cleanup(_)));
        a.set_cleanup_facts(facts());
        assert_eq!(cs(&a).return_to_kind(), "done");
        assert_eq!(a.handle_key(ch('q')), Effect::PostScan);
        assert!(matches!(a.screen, Screen::Done(_)));
    }

    #[test]
    fn protected_not_selectable() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("linux-firmware"));
        a.handle_key(ch(' '));
        assert!(cs(&a).selected.is_empty());
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("linux-firmware is part of the protected system set.")
        );
        move_to(&mut a, name_is("a"));
        a.handle_key(ch(' '));
        assert!(cs(&a).selected.contains("a"));
        a.handle_key(ch(' '));
        assert!(cs(&a).selected.is_empty());
    }

    #[test]
    fn confirm_lists_cascade_default_no() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("a"));
        a.handle_key(ch(' '));
        move_to(&mut a, name_is("b"));
        a.handle_key(ch(' '));
        // Enter asks for the real -Rs set of the whole selection first.
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::ComputeRemoval(vec!["a".into(), "b".into()])
        );
        assert!(a.popup.is_none());
        let mut p = plan(&["a", "b"]);
        p.optional_for = vec![("liby".into(), vec!["x".into(), "y".into()])];
        a.set_removal_plan(Ok(p));
        let Some(Popup::ConfirmRemove {
            names,
            all,
            size,
            size_exact,
            optional,
        }) = a.popup.clone()
        else {
            panic!("{:?}", a.popup)
        };
        assert_eq!(names, ["a", "b"]);
        assert_eq!(
            optional,
            [("liby".to_string(), vec!["x".to_string(), "y".to_string()])]
        );
        // The computed set, shared dependency included (not the union of the cascades).
        assert_eq!(all, ["a", "b", "libx", "liby", "libz", "shared"]);
        // Exact: summed from the scan's `sizes`, then the plan's own for "shared".
        assert_eq!(size, 237);
        assert!(size_exact);
        // Default No: Enter closes without an op.
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_none());
        // y removes.
        a.handle_key(key(KeyCode::Enter));
        a.set_removal_plan(Ok(plan(&["a", "b"])));
        let e = a.handle_key(ch('y'));
        assert_eq!(
            e,
            Effect::HelperOp(Request::RemovePackages {
                names: vec!["a".into(), "b".into()]
            })
        );
        // The helper's plan opens over the view; Proceed / Abort.
        a.on_event(Event::Plan {
            install: vec![],
            remove: vec!["a".into(), "libx".into()],
            download_total: 0,
        });
        assert!(matches!(a.popup, Some(Popup::Plan { .. })));
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::Send(Request::Proceed)
        );
        // Finished goes to the cleanup view: toast then rescan.
        let e = a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(e, Effect::CleanupScan);
        assert!(matches!(a.screen, Screen::Cleanup(_)));
        assert!(cs(&a).op.is_none() && cs(&a).selected.is_empty());
        assert!(a.live_toast(std::time::Instant::now()).is_some());
    }

    #[test]
    fn removal_plan_failure_or_stale_opens_no_confirm() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("a"));
        a.handle_key(ch(' '));
        a.handle_key(key(KeyCode::Enter));
        a.set_removal_plan(Err("db is locked".into()));
        assert!(a.popup.is_none());
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Couldn't work out what the removal takes: db is locked")
        );
        // A plan for a selection that has changed since is ignored.
        a.handle_key(key(KeyCode::Enter));
        move_to(&mut a, name_is("b"));
        a.handle_key(ch(' '));
        a.set_removal_plan(Ok(plan(&["a"])));
        assert!(a.popup.is_none());
        // So is one arriving after the view was left.
        a.set_removal_plan(Ok(plan(&["a", "b"])));
        assert!(a.popup.is_some());
        a.popup = None;
        a.handle_key(key(KeyCode::Esc));
        a.set_removal_plan(Ok(plan(&["a", "b"])));
        assert!(a.popup.is_none());
    }

    #[test]
    fn blocked_candidate_is_like_protected() {
        let mut a = app();
        assert_eq!(a.handle_key(ch('c')), Effect::CleanupScan);
        let mut f = facts();
        f.orphans[1].blocked_by = Some("sudo".into());
        a.set_cleanup_facts(f);
        let blocked = "Removing it would also take sudo, which is protected.";
        move_to(&mut a, name_is("b"));
        a.handle_key(ch(' '));
        assert!(cs(&a).selected.is_empty());
        assert_eq!(a.live_toast(std::time::Instant::now()), Some(blocked));
        // The whole-selection plan is refused the same way: no confirm.
        move_to(&mut a, name_is("a"));
        a.handle_key(ch(' '));
        a.handle_key(key(KeyCode::Enter));
        a.toast = None;
        let mut p = plan(&["a"]);
        p.blocked_by = Some("sudo".into());
        a.set_removal_plan(Ok(p));
        assert!(a.popup.is_none());
        assert_eq!(a.live_toast(std::time::Instant::now()), Some(blocked));
    }

    #[test]
    fn failed_scan_is_kept_and_r_retries() {
        let mut a = app();
        assert_eq!(a.handle_key(ch('c')), Effect::CleanupScan);
        assert_eq!(a.handle_key(ch('r')), Effect::None, "nothing to retry yet");
        a.set_cleanup_scan_error("no db".into());
        assert_eq!(cs(&a).scan_error.as_deref(), Some("no db"));
        assert_eq!(a.handle_key(ch('r')), Effect::CleanupScan);
        assert_eq!(cs(&a).scan_error, None);
        a.set_cleanup_scan_error("still no db".into());
        a.set_cleanup_facts(facts());
        assert_eq!(cs(&a).scan_error, None);
    }

    #[test]
    fn leaving_after_a_removal_rechecks_updates() {
        let remove = |a: &mut App, ok: bool| {
            move_to(a, name_is("a"));
            a.handle_key(ch(' '));
            a.handle_key(key(KeyCode::Enter));
            a.set_removal_plan(Ok(plan(&["a"])));
            a.handle_key(ch('y'));
            a.on_event(Event::Finished {
                ok,
                error: None,
                upgraded: vec![],
            });
            a.set_cleanup_facts(facts());
        };
        // Nothing removed: plain return.
        let mut a = app();
        open(&mut a);
        remove(&mut a, false);
        assert_eq!(a.handle_key(key(KeyCode::Esc)), Effect::None);
        assert!(matches!(a.screen, Screen::Updates));
        // Removed something: the update list may have changed.
        open(&mut a);
        remove(&mut a, true);
        assert_eq!(a.handle_key(key(KeyCode::Esc)), Effect::Recheck);
        assert!(matches!(a.screen, Screen::Updates));
        // A new visit starts clean.
        open(&mut a);
        assert_eq!(a.handle_key(ch('q')), Effect::None);
    }

    #[test]
    fn cant_stop_remove_popup() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("a"));
        a.handle_key(ch(' '));
        a.handle_key(key(KeyCode::Enter));
        a.set_removal_plan(Ok(plan(&["a"])));
        a.handle_key(ch('y'));
        a.on_event(Event::Log {
            level: nichy_proto::LogLevel::Warning,
            line: nichy_proto::CANT_STOP_REMOVE.into(),
        });
        assert!(matches!(a.popup, Some(Popup::CantStop)));
    }

    #[test]
    fn keep_then_undo() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("a"));
        let e = a.handle_key(ch('k'));
        assert_eq!(
            e,
            Effect::HelperOp(Request::SetReason {
                names: vec!["a".into()],
                explicit: true
            })
        );
        let fin = Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        };
        assert_eq!(a.on_event(fin.clone()), Effect::CleanupScan);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Kept a; it won't show up as unneeded any more.")
        );
        assert!(cs(&a).kept_this_session.contains("a"));
        // The rescan result no longer has it; the kept section shows it.
        let mut f = facts();
        f.orphans.remove(0);
        a.set_cleanup_facts(f);
        let c = cs(&a);
        assert!(
            c.rows
                .contains(&Row::Header("Kept this session (1)".into()))
        );
        assert!(c.rows.contains(&Row::Kept("a".into())));
        move_to(&mut a, |r| matches!(r, Row::Kept(_)));
        let e = a.handle_key(ch('u'));
        assert_eq!(
            e,
            Effect::HelperOp(Request::SetReason {
                names: vec!["a".into()],
                explicit: false
            })
        );
        a.on_event(fin);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("a is back to being a dependency.")
        );
        assert!(cs(&a).kept_this_session.is_empty());
    }

    #[test]
    fn cache_and_flatpak_confirms_defaults() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, |r| matches!(r, Row::Cache));
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::ConfirmCache)));
        // Default Yes.
        assert!(matches!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::HelperOp(Request::CleanCache { .. })
        ));
        a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        move_to(&mut a, |r| matches!(r, Row::Flatpak));
        a.handle_key(key(KeyCode::Enter));
        let Some(Popup::ConfirmFlatpakUnused { ids }) = a.popup.clone() else {
            panic!("{:?}", a.popup)
        };
        assert_eq!(ids, ["org.a.Runtime", "org.b.Runtime"]);
        // Default No.
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_none() && cs(&a).op.is_none());
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.handle_key(ch('y')), Effect::RemoveUnusedFlatpaks);
        assert!(cs(&a).op.is_some());
        assert_eq!(a.cleanup_op_finished(true, None), Effect::CleanupScan);
        assert!(cs(&a).op.is_none());
    }

    #[test]
    fn one_op_at_a_time() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("a"));
        assert!(matches!(a.handle_key(ch('k')), Effect::HelperOp(_)));
        let busy = "Wait for the current action to finish.";
        assert_eq!(a.handle_key(ch('k')), Effect::None);
        assert_eq!(a.live_toast(std::time::Instant::now()), Some(busy));
        a.handle_key(ch(' '));
        a.handle_key(key(KeyCode::Enter));
        assert!(a.popup.is_none(), "no confirm while busy");
        // Leaving is blocked too.
        a.handle_key(key(KeyCode::Esc));
        assert!(matches!(a.screen, Screen::Cleanup(_)));
    }

    #[test]
    fn rescan_keeps_cursor_on_same_package() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("b"));
        let mut f = facts();
        f.orphans.remove(0); // "a", above "b"
        a.set_cleanup_facts(f);
        let c = cs(&a);
        let Row::Orphan(i) = c.rows[c.sel] else {
            panic!("{:?}", c.rows[c.sel])
        };
        assert_eq!(c.facts.as_ref().unwrap().orphans[i].name, "b");
    }

    #[test]
    fn protected_keep_and_enter_on_cache_with_checked() {
        let mut a = app();
        open(&mut a);
        move_to(&mut a, name_is("linux-firmware"));
        assert_eq!(a.handle_key(ch('k')), Effect::None);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("linux-firmware is part of the protected system set.")
        );
        move_to(&mut a, name_is("a"));
        a.handle_key(ch(' '));
        move_to(&mut a, |r| matches!(r, Row::Cache));
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::ConfirmCache)));
    }
}
