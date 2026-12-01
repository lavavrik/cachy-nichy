//! Pure application state: keys and events in, `Effect`s out. No I/O, no terminal.

use crate::cleanup::{CleanupOp, CleanupState, ReturnTo, Row as CRow};
use crate::review::ReviewState;
use crate::run_state::{DoneState, ForeignStage, RunState, finish};
use crate::split::Split;
use crate::summary::{ItemKind, ItemState};
use crate::theme::Theme;
use chrono::NaiveDate;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use nichy_alpm::Update;
use nichy_core::aur::{AurInfo, BuildSet, ReviewItem};
use nichy_core::cleanup::{CleanupFacts, RemovalPlan};
use nichy_core::foreign::ForeignLists;
use nichy_core::holds::Holds;
use nichy_core::news::{self, NewsItem};
use nichy_core::post::{
    ArchUpdateConf, FlatpakUpdate, ForeignUpdate, PostFacts, account_db_refusal, is_account_db,
    is_sensitive_config, placed_without_backup, symlink_refusal,
};
use nichy_core::runner::StageLine;
use nichy_proto::{Answer, Event, PacnewAction, Planned, Question, Request, Stage};
use std::collections::{BTreeMap, BTreeSet};

/// Warning shown in the RemovePkgs question popup.
pub const REMOVE_PKGS_WARNING: &str =
    "Skipping these leaves a partial upgrade, which can break your system.";

/// Shown on a stop request while the check after the flatpak stage runs.
pub const FLATPAK_CHECKING: &str = "flatpak has finished; checking what was updated.";
/// Shown in the CantStop popup; the same text as the helper's refusal log line.
pub const CANT_STOP_MESSAGE: &str = nichy_proto::CANT_STOP;

#[derive(Debug, Clone)]
pub enum Screen {
    Checking,
    CheckFailed(String),
    Updates,
    /// Reviewing the build files of every AUR package paru will build.
    Review(ReviewState),
    Running(RunState),
    Done(DoneState),
    /// Packages and caches that can go; opened with `c` or from the summary's Orphans item.
    Cleanup(CleanupState),
}

/// One row of the main list, in display order. Headers can't be selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    /// Index into `App::updates`.
    Repo(usize),
    AurHeader,
    /// Index into the AUR list.
    Aur(usize),
    FlatpakHeader,
    /// Index into the flatpak list.
    Flatpak(usize),
}

impl Row {
    pub fn selectable(self) -> bool {
        !matches!(self, Row::AurHeader | Row::FlatpakHeader)
    }
}

#[derive(Debug, Clone)]
pub enum Popup {
    ConfirmUpdate,
    News {
        idx: usize,
    },
    HoldWarning {
        pkg: String,
        required_by: Vec<String>,
    },
    Question {
        id: u64,
        q: Question,
        sel: usize,
    },
    Plan {
        install: Vec<Planned>,
        remove: Vec<String>,
        download_total: u64,
    },
    CantStop,
    Fallback {
        reason: String,
    },
    Help,
    /// Post-update: choose services to restart; `units` is captured when the popup opens.
    ServicesPick {
        units: Vec<String>,
        checked: Vec<bool>,
        sel: usize,
    },
    /// Post-update: the pending `.pacnew` files, with the diff of the selected one once loaded.
    PacnewList {
        sel: usize,
        diff: Option<String>,
    },
    /// Default Yes, or No when `sensitive`.
    ConfirmPacnew {
        path: String,
        action: PacnewAction,
        sensitive: bool,
    },
    ConfirmCache,
    /// Default No.
    ConfirmReboot,
    ConfirmModulesHook,
    /// Stop the running AUR or flatpak stage? Default No.
    ConfirmStop {
        stage: ForeignStage,
    },
    /// Default No. `all` is every package that goes: the `-Rs` set of the whole
    /// selection, worked out against the local db (`set_removal_plan`); `size` is their
    /// installed size, a lower bound unless `size_exact`. The helper's Plan popup shows
    /// libalpm's own list afterwards.
    ConfirmRemove {
        names: Vec<String>,
        all: Vec<String>,
        size: u64,
        size_exact: bool,
        /// Members of `all` that something staying installed optionally uses, with
        /// those users.
        optional: Vec<(String, Vec<String>)>,
    },
    /// Default No.
    ConfirmFlatpakUnused {
        ids: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    None,
    Quit,
    Recheck,
    /// Run the repo stage (if there are repo updates), then build `aur` with paru,
    /// then update the `flatpak` refs (`app//branch`).
    StartUpgrade {
        ignore: Vec<String>,
        aur: Vec<String>,
        flatpak: Vec<String>,
    },
    /// Resolve what paru will build for these picked AUR names and fetch the build files.
    /// Results carry `generation`; those for an older review are ignored.
    PrepareReview {
        generation: u64,
        names: Vec<String>,
    },
    /// Finish these AUR packages with paru in the terminal. The caller must run
    /// `verify_unchanged` on `pins` (`(base, reviewed commit)`) before starting paru,
    /// and refuse when any of them moved.
    RunParuInteractive {
        pkgs: Vec<String>,
        pins: Vec<(String, String)>,
    },
    Send(Request),
    SaveHolds,
    RunFallback,
    OpenUrl(String),
    RecordSuccess,
    /// Gather the post-update facts and the service list.
    PostScan,
    /// Run a post-update helper operation.
    HelperOp(Request),
    Reboot,
    /// The backup for a merge is made: edit this `.pacnew` (its path) against its
    /// original in the terminal, then rescan.
    RunMerge(String),
    /// Read the diff between a `.pacnew` and its original.
    LoadDiff(String),
    /// Send SIGINT to the running AUR or flatpak stage's child; it then ends through
    /// its usual `Done`.
    StopForeignStage(ForeignStage),
    /// Scan for what the cleanup view lists; the result goes to `set_cleanup_facts`.
    CleanupScan,
    /// Run `flatpak uninstall --unused` as the user; its end goes to `cleanup_op_finished`.
    RemoveUnusedFlatpaks,
    /// Work out the real `-Rs` set of these checked packages against the local db; the
    /// result goes to `set_removal_plan`, which opens the confirmation.
    ComputeRemoval(Vec<String>),
    Many(Vec<Effect>),
}

#[derive(Debug, Clone)]
pub struct App {
    pub screen: Screen,
    pub popup: Option<Popup>,
    pub updates: Vec<Update>,
    /// AUR updates with their picked flag; `None` when paru isn't installed.
    pub aur: Option<Result<Vec<(ForeignUpdate, bool)>, String>>,
    /// Flatpak updates with their picked flag; `None` when flatpak isn't installed.
    pub flatpak: Option<Result<Vec<(FlatpakUpdate, bool)>, String>>,
    /// AUR details for the detail pane, by name.
    pub aur_info: BTreeMap<String, AurInfo>,
    /// `(base, reviewed commit)` of the approved AUR packages of the current run.
    pub aur_pins: Vec<(String, String)>,
    /// Bumped by each `PrepareReview`; review results carry it.
    pub review_gen: u64,
    /// Position within `visible()`.
    pub sel: usize,
    pub filter: Option<String>,
    /// True while keystrokes are typed into the filter.
    pub filtering: bool,
    pub holds: Holds,
    pub news: Vec<NewsItem>,
    pub unread_news: usize,
    pub last_update_run: Option<NaiveDate>,
    pub checked_at: Option<std::time::SystemTime>,
    pub theme: Theme,
    pub split: Split,
    /// Running/Done: the log pane takes the whole body (toggled by `l`).
    pub log_expanded: bool,
    /// First visible row of a scrollable popup (Plan, News).
    pub popup_scroll: u16,
    /// Largest useful `popup_scroll`, set by the popup renderer each frame.
    pub popup_max_scroll: std::cell::Cell<u16>,
    /// A short message shown in the footer while younger than [`TOAST_TTL`].
    pub toast: Option<(String, std::time::Instant)>,
    /// Settings from `arch-update.conf` (cache keep counts, diff program).
    pub conf: ArchUpdateConf,
    /// The post-update item a helper operation is running for, until its `Finished`.
    pub post_op: Option<ItemKind>,
    /// The Done message for the running post-update operation.
    post_op_done: String,
    /// The original and action of the running `.pacnew` op, if any.
    post_op_target: Option<PostTarget>,
    /// The `.pacnew` to merge once the running backup op finishes ok.
    merge_after_backup: Option<String>,
    /// The running Replace found no original: the helper said so with its
    /// [`placed_without_backup`] Info line. Nothing was backed up, so nothing is undoable.
    post_op_placed: bool,
    /// What is at a `.pacnew`'s original path, checked before `m` and `r` send anything
    /// (tests swap it out). The helper checks again; this only explains a refusal early.
    pub original_probe: fn(&str) -> OriginalKind,
}

/// What is at the original path of a `.pacnew`, as far as the user can tell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OriginalKind {
    /// A file (or anything else that isn't clearly a symlink or missing; the helper decides).
    File,
    Symlink,
    Missing,
}

/// [`OriginalKind`] of `original` from `symlink_metadata` (never follows a symlink).
pub fn probe_original(original: &str) -> OriginalKind {
    match std::fs::symlink_metadata(original) {
        Ok(m) if m.file_type().is_symlink() => OriginalKind::Symlink,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OriginalKind::Missing,
        _ => OriginalKind::File,
    }
}

/// The file a running `.pacnew` or restore op acts on.
#[derive(Debug, Clone, PartialEq)]
enum PostTarget {
    /// The original path and the action on it.
    Pacnew(String, PacnewAction),
    Restore(String),
    Cleanup(CleanupOp),
}

/// How long a toast stays in the footer.
pub const TOAST_TTL: std::time::Duration = std::time::Duration::from_secs(4);

/// The default answer for a question, as the initial popup selection (the helper's
/// `default_answer` table). These are pacman's defaults except `InstallIgnorepkg`, which
/// pacman defaults to Yes; ours is No, the safer choice for a held package.
/// For yes/no questions 0 is Yes and 1 is No.
fn default_sel(q: &Question) -> usize {
    match q {
        Question::InstallIgnorepkg { .. } => 1,
        Question::Replace { .. } => 0,
        Question::Conflict { .. } => 1,
        Question::Corrupted { .. } => 0,
        Question::ImportKey { .. } => 0,
        Question::SelectProvider { .. } => 0,
        Question::RemovePkgs { .. } => 1,
    }
}

fn answer_for(q: &Question, sel: usize) -> Answer {
    match q {
        Question::SelectProvider { .. } => Answer::Choice(sel),
        _ if sel == 0 => Answer::Yes,
        _ => Answer::No,
    }
}

/// Identity of the open popup; the scroll resets when it changes.
fn popup_id(p: &Option<Popup>) -> (u8, usize) {
    match p {
        None => (0, 0),
        Some(Popup::ConfirmUpdate) => (1, 0),
        Some(Popup::News { idx }) => (2, *idx),
        Some(Popup::HoldWarning { .. }) => (3, 0),
        Some(Popup::Question { id, .. }) => (4, *id as usize),
        Some(Popup::Plan { .. }) => (5, 0),
        Some(Popup::CantStop) => (6, 0),
        Some(Popup::Fallback { .. }) => (7, 0),
        Some(Popup::Help) => (8, 0),
        Some(Popup::ServicesPick { .. }) => (9, 0),
        Some(Popup::PacnewList { .. }) => (10, 0),
        Some(Popup::ConfirmPacnew { .. }) => (11, 0),
        Some(Popup::ConfirmCache) => (12, 0),
        Some(Popup::ConfirmReboot) => (13, 0),
        Some(Popup::ConfirmModulesHook) => (14, 0),
        Some(Popup::ConfirmStop { .. }) => (15, 0),
        Some(Popup::ConfirmRemove { .. }) => (16, 0),
        Some(Popup::ConfirmFlatpakUnused { .. }) => (17, 0),
    }
}

fn option_count(q: &Question) -> usize {
    match q {
        Question::SelectProvider { providers, .. } => providers.len().max(1),
        _ => 2,
    }
}

impl App {
    pub fn new(theme: Theme, holds: Holds) -> Self {
        Self {
            screen: Screen::Checking,
            popup: None,
            updates: Vec::new(),
            aur: None,
            flatpak: None,
            aur_info: BTreeMap::new(),
            aur_pins: Vec::new(),
            review_gen: 0,
            sel: 0,
            filter: None,
            filtering: false,
            holds,
            news: Vec::new(),
            unread_news: 0,
            last_update_run: None,
            checked_at: None,
            theme,
            split: Split::default(),
            log_expanded: false,
            popup_scroll: 0,
            popup_max_scroll: std::cell::Cell::new(0),
            toast: None,
            conf: ArchUpdateConf::default(),
            post_op: None,
            post_op_done: String::new(),
            post_op_target: None,
            merge_after_backup: None,
            post_op_placed: false,
            original_probe: probe_original,
        }
    }

    /// Stores the updates (marking holds) and switches to the list.
    pub fn set_updates(&mut self, mut ups: Vec<Update>) {
        for u in &mut ups {
            u.held = self.holds.held.contains(&u.name);
        }
        self.updates = ups;
        self.sel = 0;
        self.filter = None;
        self.filtering = false;
        self.checked_at = Some(std::time::SystemTime::now());
        self.screen = Screen::Updates;
        self.fix_sel();
    }

    /// Stores the AUR and flatpak lists. Everything starts picked but held AUR names.
    pub fn set_foreign(&mut self, l: ForeignLists) {
        self.aur = l.aur.map(|r| {
            r.map(|v| {
                v.into_iter()
                    .map(|u| {
                        let held = self.holds.held.contains(&u.name);
                        (u, !held)
                    })
                    .collect()
            })
        });
        self.flatpak = l
            .flatpak
            .map(|r| r.map(|v| v.into_iter().map(|u| (u, true)).collect()));
        self.fix_sel();
    }

    pub fn aur_rows(&self) -> &[(ForeignUpdate, bool)] {
        match &self.aur {
            Some(Ok(v)) => v,
            _ => &[],
        }
    }

    pub fn flatpak_rows(&self) -> &[(FlatpakUpdate, bool)] {
        match &self.flatpak {
            Some(Ok(v)) => v,
            _ => &[],
        }
    }

    /// Repo packages the upgrade will update (held ones excluded).
    pub fn repo_count(&self) -> usize {
        self.updates.iter().filter(|u| !u.held).count()
    }

    /// Picked AUR names, in list order.
    pub fn picked_aur(&self) -> Vec<String> {
        self.aur_rows()
            .iter()
            .filter(|(_, p)| *p)
            .map(|(u, _)| u.name.clone())
            .collect()
    }

    /// Picked flatpak refs (`app//branch`), in list order.
    pub fn picked_flatpak(&self) -> Vec<String> {
        self.flatpak_rows()
            .iter()
            .filter(|(_, p)| *p)
            .map(|(u, _)| format!("{}//{}", u.app, u.branch))
            .collect()
    }

    /// Something in some section would be updated.
    fn has_work(&self) -> bool {
        self.repo_count() > 0 || !self.picked_aur().is_empty() || !self.picked_flatpak().is_empty()
    }

    /// The ConfirmUpdate question, naming each source with something to do.
    pub fn confirm_text(&self) -> String {
        let mut parts = Vec::new();
        let (r, a, f) = (
            self.repo_count(),
            self.picked_aur().len(),
            self.picked_flatpak().len(),
        );
        if r > 0 {
            parts.push(format!("{r} repo packages"));
        }
        if a > 0 {
            parts.push(format!("{a} AUR"));
        }
        if f > 0 {
            parts.push(format!("{f} flatpak"));
        }
        if parts.is_empty() {
            "Nothing to update.".into()
        } else {
            format!("Update {}?", parts.join(", "))
        }
    }

    /// The review screen, when `generation` is the current review (older results are stale).
    fn review_for(&mut self, generation: u64) -> Option<&mut ReviewState> {
        match &mut self.screen {
            Screen::Review(r) if generation == self.review_gen => Some(r),
            _ => None,
        }
    }

    /// Stores the resolved build set on the review screen.
    pub fn set_build_set(&mut self, generation: u64, bs: BuildSet) {
        if let Some(r) = self.review_for(generation) {
            r.set_build_set(bs);
        }
    }

    /// Stores the build files (or the fetch error) for every package built from `base`.
    pub fn set_review_item(
        &mut self,
        generation: u64,
        base: &str,
        item: Result<ReviewItem, String>,
    ) {
        if let Some(r) = self.review_for(generation) {
            r.set_item(base, item);
        }
    }

    /// Resolving the build set failed.
    pub fn review_failed(&mut self, generation: u64, msg: String) {
        if let Some(r) = self.review_for(generation) {
            r.error = Some(msg);
        }
    }

    pub fn set_news(&mut self, items: Vec<NewsItem>, last_update_run: Option<NaiveDate>) {
        self.unread_news = news::unread(&items, last_update_run).len();
        self.news = items;
        self.last_update_run = last_update_run;
    }

    /// The main list's rows that pass the filter: repo updates, then the AUR section,
    /// then the flatpak section. A section shows when it has matching rows, or with
    /// just its header when its check failed.
    pub fn visible(&self) -> Vec<Row> {
        let needle = self.filter.as_deref().unwrap_or("").to_lowercase();
        let hit = |s: &str| needle.is_empty() || s.to_lowercase().contains(&needle);
        let mut rows: Vec<Row> = self
            .updates
            .iter()
            .enumerate()
            .filter(|(_, u)| hit(&u.name))
            .map(|(i, _)| Row::Repo(i))
            .collect();
        let mut section = |header: Row, failed: bool, hits: Vec<Row>| {
            if failed || !hits.is_empty() {
                rows.push(header);
                rows.extend(hits);
            }
        };
        section(
            Row::AurHeader,
            matches!(self.aur, Some(Err(_))),
            self.aur_rows()
                .iter()
                .enumerate()
                .filter(|(_, (u, _))| hit(&u.name))
                .map(|(i, _)| Row::Aur(i))
                .collect(),
        );
        section(
            Row::FlatpakHeader,
            matches!(self.flatpak, Some(Err(_))),
            self.flatpak_rows()
                .iter()
                .enumerate()
                .filter(|(_, (u, _))| hit(&u.app))
                .map(|(i, _)| Row::Flatpak(i))
                .collect(),
        );
        rows
    }

    /// The selected row (never a header unless nothing is selectable).
    pub fn selected_row(&self) -> Option<Row> {
        self.visible().get(self.sel).copied()
    }

    /// Index into `updates` of the selected row, when it is a repo row.
    pub fn selected(&self) -> Option<usize> {
        match self.selected_row() {
            Some(Row::Repo(i)) => Some(i),
            _ => None,
        }
    }

    /// The selectable position nearest `pos`, searching in `dir` first.
    fn snap(vis: &[Row], pos: usize, dir: isize) -> usize {
        if vis.is_empty() {
            return 0;
        }
        let pos = pos.min(vis.len() - 1);
        let find = |d: isize| {
            let mut i = pos as isize;
            while i >= 0 && (i as usize) < vis.len() {
                if vis[i as usize].selectable() {
                    return Some(i as usize);
                }
                i += d;
            }
            None
        };
        find(dir).or_else(|| find(-dir)).unwrap_or(pos)
    }

    fn move_sel(&mut self, delta: isize) {
        let vis = self.visible();
        let to = self.sel.saturating_add_signed(delta);
        self.sel = Self::snap(&vis, to, if delta < 0 { -1 } else { 1 });
    }

    /// Keeps `sel` on a selectable row after the list changed.
    fn fix_sel(&mut self) {
        let vis = self.visible();
        self.sel = Self::snap(&vis, self.sel, 1);
    }

    fn clamp_sel(&mut self) {
        self.fix_sel();
    }

    fn first_unread(&self) -> Option<usize> {
        self.news
            .iter()
            .position(|i| self.last_update_run.is_none_or(|d| i.date >= d))
            .or(if self.news.is_empty() { None } else { Some(0) })
    }

    /// Held packages that have a pending update (they stay pending after a run).
    pub fn pending_held(&self) -> Vec<String> {
        self.updates
            .iter()
            .filter(|u| u.held)
            .map(|u| u.name.clone())
            .collect()
    }

    /// Every held package: what the upgrade must ignore, pending update or not.
    pub fn ignore_list(&self) -> Vec<String> {
        self.holds.held.iter().cloned().collect()
    }

    pub fn handle_key(&mut self, k: KeyEvent) -> Effect {
        self.handle_key_at(k, std::time::Instant::now())
    }

    /// [`Self::handle_key`] at `now` (the stop popups check the time since the last
    /// AUR install line).
    pub fn handle_key_at(&mut self, k: KeyEvent, now: std::time::Instant) -> Effect {
        let before = popup_id(&self.popup);
        let e = self.handle_key_inner(k, now);
        if popup_id(&self.popup) != before {
            self.popup_scroll = 0;
        }
        e
    }

    fn handle_key_inner(&mut self, k: KeyEvent, now: std::time::Instant) -> Effect {
        if k.kind == KeyEventKind::Release {
            return Effect::None;
        }
        let ctrl_c = k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c');
        if let Screen::Running(rs) = &self.screen {
            let stage = rs.stage;
            let quit_key = ctrl_c || (self.popup.is_none() && k.code == KeyCode::Char('q'));
            if quit_key {
                if self.popup.is_some() && !matches!(self.popup, Some(Popup::CantStop)) {
                    return Effect::None;
                }
                if rs.foreign_stage == Some(ForeignStage::Flatpak)
                    && rs.flatpak.as_ref().is_some_and(|p| p.checking)
                {
                    // Nothing left to stop: flatpak has exited.
                    self.show_toast(FLATPAK_CHECKING, now);
                    return Effect::None;
                }
                if let Some(fs) = rs.foreign_stage {
                    // pacman may be mid-transaction right after an AUR install line.
                    self.popup = Some(if rs.installing_recently(now) {
                        Popup::CantStop
                    } else {
                        Popup::ConfirmStop { stage: fs }
                    });
                    return Effect::None;
                }
                return if stage >= Stage::Install {
                    self.popup = Some(Popup::CantStop);
                    Effect::None
                } else {
                    Effect::Send(Request::Cancel)
                };
            }
        }
        if self.popup.is_some() {
            return self.popup_key(k, now);
        }
        if ctrl_c {
            return match &self.screen {
                Screen::Cleanup(c) if matches!(c.op, Some(CleanupOp::Remove(_))) => {
                    Effect::Send(Request::Cancel)
                }
                _ => Effect::Quit,
            };
        }
        match &self.screen {
            Screen::Checking => match k.code {
                KeyCode::Char('q') | KeyCode::Esc => Effect::Quit,
                _ => Effect::None,
            },
            Screen::CheckFailed(_) => match k.code {
                KeyCode::Char('r') => Effect::Recheck,
                KeyCode::Char('q') | KeyCode::Esc => Effect::Quit,
                _ => Effect::None,
            },
            Screen::Updates => self.updates_key(k),
            Screen::Review(_) => self.review_key(k),
            Screen::Cleanup(_) => self.cleanup_key(k),
            Screen::Running(_) => {
                if k.code == KeyCode::Char('l') {
                    self.log_expanded = !self.log_expanded;
                }
                Effect::None
            }
            Screen::Done(d) => {
                let has_items = !d.post.items.is_empty();
                match k.code {
                    KeyCode::Char('l') => {
                        self.log_expanded = !self.log_expanded;
                        Effect::None
                    }
                    KeyCode::Up if has_items => self.move_post_sel(-1),
                    KeyCode::Down if has_items => self.move_post_sel(1),
                    KeyCode::Enter if has_items => self.act_on_item(),
                    KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => Effect::Quit,
                    _ => Effect::None,
                }
            }
        }
    }

    fn move_post_sel(&mut self, delta: isize) -> Effect {
        if let Screen::Done(d) = &mut self.screen {
            let last = d.post.items.len().saturating_sub(1);
            d.post.sel = d.post.sel.saturating_add_signed(delta).min(last);
        }
        Effect::None
    }

    pub(crate) fn post(&self) -> Option<&crate::summary::PostState> {
        match &self.screen {
            Screen::Done(d) => Some(&d.post),
            _ => None,
        }
    }

    fn post_mut(&mut self) -> Option<&mut crate::summary::PostState> {
        match &mut self.screen {
            Screen::Done(d) => Some(&mut d.post),
            _ => None,
        }
    }

    /// The `.pacnew` paths from the latest facts (empty on error or before the scan).
    pub(crate) fn pacnew_paths(&self) -> Vec<String> {
        self.post()
            .and_then(|p| p.facts.as_ref())
            .and_then(|f| f.pacnew.as_ref().ok().cloned())
            .unwrap_or_default()
    }

    /// The originals changed in this session, in list order, without those whose `.pacnew`
    /// is still pending: that row already stands for the file (and `u` works on it).
    pub(crate) fn changed_originals(&self) -> Vec<String> {
        let pending = self.pacnew_paths();
        self.post()
            .map(|p| {
                p.changed_this_session
                    .iter()
                    .filter(|o| !pending.contains(&format!("{o}.pacnew")))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `original` was changed (replaced or backed up for a merge) this session.
    pub(crate) fn changed_this_session(&self, original: &str) -> bool {
        self.post()
            .is_some_and(|p| p.changed_this_session.contains(original))
    }

    /// The identity of list row `sel`: a pending `.pacnew` path or a changed original.
    fn pacnew_row_key(&self, sel: usize) -> Option<(bool, String)> {
        let paths = self.pacnew_paths();
        if let Some(p) = paths.get(sel) {
            return Some((false, p.clone()));
        }
        self.changed_originals()
            .get(sel - paths.len())
            .map(|o| (true, o.clone()))
    }

    fn act_on_item(&mut self) -> Effect {
        if self.post_op.is_some() {
            return self.busy_toast();
        }
        if self
            .post()
            .and_then(|p| p.items.get(p.sel))
            .is_some_and(|(k, _)| *k == ItemKind::Orphans)
        {
            return self.open_cleanup_from_done();
        }
        let Some(p) = self.post() else {
            return Effect::None;
        };
        let Some((kind, _)) = p.items.get(p.sel) else {
            return Effect::None;
        };
        let facts_ok = |f: fn(&PostFacts) -> bool| p.facts.as_ref().is_some_and(f);
        self.popup = match kind {
            ItemKind::RunParu => {
                let pins = match &self.screen {
                    Screen::Done(d) => d.aur_pins.clone(),
                    _ => Vec::new(),
                };
                return Effect::RunParuInteractive {
                    pkgs: p.run_paru.clone().unwrap_or_default(),
                    pins,
                };
            }
            ItemKind::Reboot => Some(Popup::ConfirmReboot),
            ItemKind::Services => {
                let units = p.restartable();
                (!units.is_empty()).then(|| Popup::ServicesPick {
                    checked: vec![false; units.len()],
                    units,
                    sel: 0,
                })
            }
            ItemKind::Pacnew => (facts_ok(|f| f.pacnew.as_ref().is_ok_and(|v| !v.is_empty()))
                || !p.changed_this_session.is_empty())
            .then_some(Popup::PacnewList { sel: 0, diff: None }),
            ItemKind::Cache => facts_ok(|f| f.cache.is_ok()).then_some(Popup::ConfirmCache),
            ItemKind::ModulesHook => Some(Popup::ConfirmModulesHook),
            ItemKind::Orphans => None,
        };
        Effect::None
    }

    fn already_changed_toast(&mut self) {
        self.show_toast(
            "This file was already changed; press u to undo it.",
            std::time::Instant::now(),
        );
    }

    /// One post-update operation at a time.
    fn busy_toast(&mut self) -> Effect {
        self.show_toast(
            "Wait for the current action to finish.",
            std::time::Instant::now(),
        );
        Effect::None
    }

    /// Emits a helper operation for `kind`, marking its item Busy.
    fn start_op(&mut self, kind: ItemKind, req: Request, done: String) -> Effect {
        self.popup = None;
        if self.post_op.is_some() {
            return self.busy_toast();
        }
        self.post_op_done = done;
        self.post_op_placed = false;
        self.post_op_target = match &req {
            Request::Pacnew { path, action } => Some(PostTarget::Pacnew(
                path.strip_suffix(".pacnew").unwrap_or(path).to_string(),
                action.clone(),
            )),
            Request::RestoreConfig { original } => Some(PostTarget::Restore(original.clone())),
            _ => None,
        };
        self.post_op = Some(kind);
        if let Some(p) = self.post_mut() {
            p.set_state(kind, ItemState::Busy);
        }
        Effect::HelperOp(req)
    }

    fn updates_key(&mut self, k: KeyEvent) -> Effect {
        if self.filtering {
            match k.code {
                KeyCode::Enter => self.filtering = false,
                KeyCode::Esc => {
                    self.filtering = false;
                    self.filter = None;
                }
                KeyCode::Backspace => {
                    if let Some(f) = &mut self.filter {
                        f.pop();
                    }
                }
                KeyCode::Char(c) => self.filter.get_or_insert_with(String::new).push(c),
                _ => {}
            }
            self.clamp_sel();
            return Effect::None;
        }
        let last = self.visible().len().saturating_sub(1);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::PageUp => self.move_sel(-10),
            KeyCode::PageDown => self.move_sel(10),
            KeyCode::Char('g') | KeyCode::Home => self.sel = Self::snap(&self.visible(), 0, 1),
            KeyCode::Char('G') | KeyCode::End => {
                self.sel = Self::snap(&self.visible(), last, -1);
            }
            KeyCode::Char('u') => {
                if self.has_work() {
                    self.popup = Some(Popup::ConfirmUpdate);
                } else {
                    self.show_toast("Nothing to update.", std::time::Instant::now());
                }
            }
            KeyCode::Char(' ') => match self.selected_row() {
                Some(Row::Aur(i)) => {
                    if let Some(Ok(v)) = &mut self.aur {
                        let name = &v[i].0.name;
                        if self.holds.held.contains(name) {
                            let msg = format!("{name} is held back. Press h to release it.");
                            self.toast = Some((msg, std::time::Instant::now()));
                        } else {
                            v[i].1 = !v[i].1;
                        }
                    }
                }
                Some(Row::Flatpak(i)) => {
                    if let Some(Ok(v)) = &mut self.flatpak {
                        v[i].1 = !v[i].1;
                    }
                }
                _ => {}
            },
            KeyCode::Char('h') => match self.selected_row() {
                Some(Row::Repo(i)) => {
                    let u = &self.updates[i];
                    if !u.held && !u.info.required_by.is_empty() {
                        self.popup = Some(Popup::HoldWarning {
                            pkg: u.name.clone(),
                            required_by: u.info.required_by.clone(),
                        });
                    } else {
                        return self.toggle_hold(i);
                    }
                }
                Some(Row::Aur(i)) => {
                    if let Some(Ok(v)) = &mut self.aur {
                        // Held or unheld, it stays unpicked until picked again.
                        self.holds.toggle(&v[i].0.name);
                        v[i].1 = false;
                        return Effect::SaveHolds;
                    }
                }
                _ => {}
            },
            KeyCode::Char('/') => {
                self.filtering = true;
                self.filter.get_or_insert_with(String::new);
            }
            KeyCode::Esc => {
                if self.filter.is_some() {
                    self.filter = None;
                    self.clamp_sel();
                }
            }
            KeyCode::Char('n') => {
                if let Some(idx) = self.first_unread() {
                    self.popup = Some(Popup::News { idx });
                }
            }
            KeyCode::Char('r') => return Effect::Recheck,
            KeyCode::Char('c') => {
                self.screen = Screen::Cleanup(CleanupState::new(ReturnTo::Updates));
                return Effect::CleanupScan;
            }
            KeyCode::Char('o') => {
                if let Some(url) = self
                    .selected()
                    .and_then(|i| self.updates[i].info.url.clone())
                {
                    return Effect::OpenUrl(url);
                }
            }
            KeyCode::Char('?') => self.popup = Some(Popup::Help),
            KeyCode::Char('q') => return Effect::Quit,
            _ => {}
        }
        Effect::None
    }

    /// Switches to Running and starts the run: repo (when it has updates), `aur`,
    /// then the picked flatpaks.
    fn start_upgrade(&mut self, aur: Vec<String>) -> Effect {
        let flatpak = self.picked_flatpak();
        self.screen = Screen::Running(RunState::for_run(self.repo_count() > 0, &aur, &flatpak));
        Effect::StartUpgrade {
            ignore: self.ignore_list(),
            aur,
            flatpak,
        }
    }

    fn review_key(&mut self, k: KeyEvent) -> Effect {
        let other_work = self.repo_count() > 0 || !self.picked_flatpak().is_empty();
        let Screen::Review(r) = &mut self.screen else {
            return Effect::None;
        };
        let mut toast = None;
        match k.code {
            KeyCode::Up => r.move_sel(-1),
            KeyCode::Down => r.move_sel(1),
            KeyCode::Tab | KeyCode::Right => r.next_file(1),
            KeyCode::BackTab | KeyCode::Left => r.next_file(-1),
            KeyCode::Char('j') => r.scroll_by(1),
            KeyCode::Char('k') => r.scroll_by(-1),
            KeyCode::PageDown => r.scroll_by(10),
            KeyCode::PageUp => r.scroll_by(-10),
            KeyCode::Char('a') => toast = r.approve(r.sel).err(),
            KeyCode::Char('x') => r.drop_pkg(r.sel),
            KeyCode::Char('A') => r.approve_all(),
            KeyCode::Enter => {
                if !r.all_decided() {
                    if r.ready {
                        toast = Some("Approve or drop every package first.".into());
                    }
                } else {
                    let aur = r.approved();
                    if aur.is_empty() && !other_work {
                        toast = Some("Nothing left to update.".into());
                    } else {
                        self.aur_pins = r.pins();
                        return self.start_upgrade(aur);
                    }
                }
            }
            KeyCode::Esc => {
                self.screen = Screen::Updates;
                self.fix_sel();
            }
            _ => {}
        }
        if let Some(msg) = toast {
            self.show_toast(msg, std::time::Instant::now());
        }
        Effect::None
    }

    fn toggle_hold(&mut self, i: usize) -> Effect {
        let name = self.updates[i].name.clone();
        let held = self.holds.toggle(&name);
        self.updates[i].held = held;
        Effect::SaveHolds
    }

    fn popup_key(&mut self, k: KeyEvent, now: std::time::Instant) -> Effect {
        let Some(popup) = self.popup.clone() else {
            return Effect::None;
        };
        // A loaded .pacnew diff scrolls with the arrows; Esc then closes the diff.
        let scroll_max = matches!(
            popup,
            Popup::Plan { .. } | Popup::News { .. } | Popup::PacnewList { diff: Some(_), .. }
        )
        .then(|| self.popup_max_scroll.get());
        if let Some(max) = scroll_max {
            let delta: i32 = match k.code {
                KeyCode::Down | KeyCode::Char('j') => 1,
                KeyCode::Up | KeyCode::Char('k') => -1,
                KeyCode::PageDown => 10,
                KeyCode::PageUp => -10,
                _ => 0,
            };
            if delta != 0 {
                self.popup_scroll =
                    (i32::from(self.popup_scroll) + delta).clamp(0, i32::from(max)) as u16;
                return Effect::None;
            }
        }
        let yes = matches!(k.code, KeyCode::Enter | KeyCode::Char('y'));
        let no = matches!(k.code, KeyCode::Esc | KeyCode::Char('n'));
        match popup {
            Popup::ConfirmUpdate => {
                if yes {
                    if !self.has_work() {
                        return Effect::None;
                    }
                    self.popup = None;
                    let aur = self.picked_aur();
                    if !aur.is_empty() {
                        self.review_gen += 1;
                        self.screen = Screen::Review(ReviewState::new());
                        return Effect::PrepareReview {
                            generation: self.review_gen,
                            names: aur,
                        };
                    }
                    self.aur_pins.clear();
                    return self.start_upgrade(Vec::new());
                }
                if no {
                    self.popup = None;
                }
            }
            Popup::HoldWarning { pkg, .. } => {
                if yes {
                    self.popup = None;
                    if let Some(i) = self.updates.iter().position(|u| u.name == pkg) {
                        return self.toggle_hold(i);
                    }
                } else if no {
                    self.popup = None;
                }
            }
            Popup::Plan { .. } => {
                if yes {
                    self.popup = None;
                    return Effect::Send(Request::Proceed);
                }
                if no {
                    self.popup = None;
                    return Effect::Send(Request::Abort);
                }
            }
            Popup::Question { id, q, sel } => {
                let yn = !matches!(q, Question::SelectProvider { .. });
                let count = option_count(&q);
                let mut set = |s: usize| {
                    self.popup = Some(Popup::Question {
                        id,
                        q: q.clone(),
                        sel: s,
                    });
                };
                match k.code {
                    KeyCode::Enter => {
                        self.popup = None;
                        return Effect::Send(Request::Answer {
                            id,
                            answer: answer_for(&q, sel),
                        });
                    }
                    KeyCode::Char('y') if yn => set(0),
                    KeyCode::Char('n') if yn => set(1),
                    KeyCode::Up | KeyCode::Left | KeyCode::Char('k') | KeyCode::Char('h') => {
                        set(sel.saturating_sub(1))
                    }
                    KeyCode::Down | KeyCode::Right | KeyCode::Char('j') | KeyCode::Char('l') => {
                        set((sel + 1).min(count - 1))
                    }
                    KeyCode::Char(c) if !yn && c.is_ascii_digit() => {
                        let n = c.to_digit(10).unwrap() as usize;
                        if n >= 1 && n <= count {
                            set(n - 1);
                        }
                    }
                    _ => {}
                }
            }
            Popup::News { idx } => match k.code {
                KeyCode::Esc | KeyCode::Char('q') => self.popup = None,
                KeyCode::Right | KeyCode::Char('l') => {
                    self.popup = Some(Popup::News {
                        idx: (idx + 1).min(self.news.len().saturating_sub(1)),
                    });
                }
                KeyCode::Left | KeyCode::Char('h') => {
                    self.popup = Some(Popup::News {
                        idx: idx.saturating_sub(1),
                    });
                }
                KeyCode::Char('o') => {
                    if let Some(item) = self.news.get(idx) {
                        return Effect::OpenUrl(item.link.clone());
                    }
                }
                _ => {}
            },
            Popup::Fallback { .. } => {
                if yes {
                    self.popup = None;
                    return Effect::RunFallback;
                }
                if no {
                    self.popup = None;
                }
            }
            Popup::CantStop | Popup::Help => self.popup = None,
            Popup::ServicesPick {
                units,
                mut checked,
                sel,
            } => {
                let last = checked.len().saturating_sub(1);
                match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => self.popup = None,
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.popup = Some(Popup::ServicesPick {
                            units,
                            checked,
                            sel: sel.saturating_sub(1),
                        });
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.popup = Some(Popup::ServicesPick {
                            units,
                            checked,
                            sel: (sel + 1).min(last),
                        });
                    }
                    KeyCode::Char(' ') => {
                        if let Some(c) = checked.get_mut(sel) {
                            *c = !*c;
                        }
                        self.popup = Some(Popup::ServicesPick {
                            units,
                            checked,
                            sel,
                        });
                    }
                    KeyCode::Char('a') => {
                        let all = !checked.iter().all(|c| *c);
                        checked.iter_mut().for_each(|c| *c = all);
                        self.popup = Some(Popup::ServicesPick {
                            units,
                            checked,
                            sel,
                        });
                    }
                    KeyCode::Enter => {
                        let units: Vec<String> = units
                            .into_iter()
                            .zip(&checked)
                            .filter(|(_, c)| **c)
                            .map(|(u, _)| u)
                            .collect();
                        if !units.is_empty() {
                            if let Some(p) = self.post_mut() {
                                p.service_results.clear();
                            }
                            return self.start_op(
                                ItemKind::Services,
                                Request::RestartServices { units },
                                String::new(),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Popup::PacnewList { sel, diff } => {
                let paths = self.pacnew_paths();
                let changed_list = self.changed_originals();
                let total = paths.len() + changed_list.len();
                // Keys that do not apply to the selected row leave the list open.
                self.popup = Some(Popup::PacnewList {
                    sel,
                    diff: diff.clone(),
                });
                let cur = paths.get(sel).cloned();
                match k.code {
                    KeyCode::Esc if diff.is_some() => {
                        self.popup_scroll = 0;
                        self.popup = Some(Popup::PacnewList { sel, diff: None });
                    }
                    KeyCode::Esc | KeyCode::Char('q') => self.popup = None,
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.popup = Some(Popup::PacnewList {
                            sel: sel.saturating_sub(1),
                            diff: None,
                        });
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        let last = total.saturating_sub(1);
                        self.popup = Some(Popup::PacnewList {
                            sel: (sel + 1).min(last),
                            diff: None,
                        });
                    }
                    KeyCode::Char('d') => match cur {
                        Some(path) => return Effect::LoadDiff(path),
                        None => self.already_changed_toast(),
                    },
                    KeyCode::Char('r') | KeyCode::Char('x') => {
                        if let Some(path) = cur {
                            let orig = path.strip_suffix(".pacnew").unwrap_or(&path);
                            if k.code == KeyCode::Char('r') && is_account_db(orig) {
                                // The helper refuses it too; only merging is offered.
                                self.show_toast(
                                    account_db_refusal(orig),
                                    std::time::Instant::now(),
                                );
                                return Effect::None;
                            }
                            if k.code == KeyCode::Char('r')
                                && (self.original_probe)(orig) == OriginalKind::Symlink
                            {
                                self.show_toast(
                                    symlink_refusal(&crate::format::display_safe(orig)),
                                    std::time::Instant::now(),
                                );
                                return Effect::None;
                            }
                            if k.code == KeyCode::Char('r')
                                && let Some(reason) = self
                                    .post()
                                    .and_then(|p| p.pacnew_suggest.get(&path))
                                    .and_then(|s| s.strip_prefix("keep yours: "))
                            {
                                let msg = format!(
                                    "Refusing to replace {}: {}. Delete the .pacnew to keep yours, or merge it.",
                                    crate::format::display_safe(orig),
                                    crate::format::display_safe(reason)
                                );
                                self.show_toast(msg, std::time::Instant::now());
                                return Effect::None;
                            }
                            let (action, sensitive) = if k.code == KeyCode::Char('r') {
                                (PacnewAction::Replace, is_sensitive_config(orig))
                            } else {
                                (PacnewAction::Remove, false)
                            };
                            self.popup = Some(Popup::ConfirmPacnew {
                                path,
                                action,
                                sensitive,
                            });
                        } else {
                            self.already_changed_toast();
                        }
                    }
                    KeyCode::Char('m') => {
                        let Some(path) = cur else {
                            self.popup = Some(Popup::PacnewList { sel, diff });
                            self.already_changed_toast();
                            return Effect::None;
                        };
                        let orig = path.strip_suffix(".pacnew").unwrap_or(&path);
                        let refusal = match (self.original_probe)(orig) {
                            OriginalKind::Symlink => {
                                Some(symlink_refusal(&crate::format::display_safe(orig)))
                            }
                            // Nothing to merge with (and nothing to back up).
                            OriginalKind::Missing => Some(format!(
                                "{} doesn't exist yet. Press r to put the new version in place.",
                                crate::format::display_safe(orig)
                            )),
                            OriginalKind::File => None,
                        };
                        if let Some(msg) = refusal {
                            self.show_toast(msg, std::time::Instant::now());
                            return Effect::None;
                        }
                        self.popup = None;
                        if self.post_op.is_some() {
                            return self.busy_toast();
                        }
                        let done = format!(
                            "Backed up {}",
                            crate::format::display_safe(
                                path.strip_suffix(".pacnew").unwrap_or(&path)
                            )
                        );
                        let eff = self.start_op(
                            ItemKind::Pacnew,
                            Request::Pacnew {
                                path: path.clone(),
                                action: PacnewAction::Backup,
                            },
                            done,
                        );
                        if matches!(eff, Effect::HelperOp(_)) {
                            self.merge_after_backup = Some(path);
                        }
                        return eff;
                    }
                    KeyCode::Char('u') => {
                        let orig = match cur.as_deref() {
                            Some(p) => Some(p.strip_suffix(".pacnew").unwrap_or(p).to_string()),
                            None => changed_list.get(sel.saturating_sub(paths.len())).cloned(),
                        };
                        let changed = orig.filter(|o| {
                            self.post()
                                .is_some_and(|p| p.changed_this_session.contains(o))
                        });
                        let Some(original) = changed else {
                            self.popup = Some(Popup::PacnewList { sel, diff });
                            self.show_toast(
                                "Nothing to undo for this file.",
                                std::time::Instant::now(),
                            );
                            return Effect::None;
                        };
                        let done = format!(
                            "Restored {} from the backup.",
                            crate::format::display_safe(&original)
                        );
                        return self.start_op(
                            ItemKind::Pacnew,
                            Request::RestoreConfig { original },
                            done,
                        );
                    }
                    _ => self.popup = Some(Popup::PacnewList { sel, diff }),
                }
            }
            Popup::ConfirmPacnew {
                path,
                action,
                sensitive,
            } => {
                let go = match k.code {
                    KeyCode::Char('y') => true,
                    KeyCode::Enter => !sensitive,
                    _ => false,
                };
                if go {
                    let done = match action {
                        PacnewAction::Replace => {
                            format!("Replaced {}", path.strip_suffix(".pacnew").unwrap_or(&path))
                        }
                        PacnewAction::Remove => format!("Deleted {path}"),
                        PacnewAction::Backup => {
                            format!(
                                "Backed up {} before merging",
                                path.strip_suffix(".pacnew").unwrap_or(&path)
                            )
                        }
                    };
                    return self.start_op(ItemKind::Pacnew, Request::Pacnew { path, action }, done);
                }
                if no || k.code == KeyCode::Enter {
                    self.popup = None;
                }
            }
            Popup::ConfirmCache => {
                if yes {
                    let req = Request::CleanCache {
                        keep_old: self.conf.keep_old,
                        keep_uninstalled: self.conf.keep_uninstalled,
                    };
                    if matches!(self.screen, Screen::Cleanup(_)) {
                        return self.start_cleanup_op(
                            CleanupOp::Cache,
                            Some(req),
                            "Cache cleaned".into(),
                        );
                    }
                    return self.start_op(ItemKind::Cache, req, "Cache cleaned".into());
                }
                if no {
                    self.popup = None;
                }
            }
            Popup::ConfirmModulesHook => {
                if yes {
                    let req = Request::InstallPackages {
                        names: vec!["kernel-modules-hook".into()],
                    };
                    return self.start_op(
                        ItemKind::ModulesHook,
                        req,
                        "kernel-modules-hook installed".into(),
                    );
                }
                if no {
                    self.popup = None;
                }
            }
            Popup::ConfirmStop { stage } => {
                if k.code == KeyCode::Char('y') {
                    // An AUR install line may have come in since the popup opened.
                    if let Screen::Running(rs) = &self.screen
                        && rs.installing_recently(now)
                    {
                        self.popup = Some(Popup::CantStop);
                        return Effect::None;
                    }
                    self.popup = None;
                    return Effect::StopForeignStage(stage);
                }
                if no || k.code == KeyCode::Enter {
                    self.popup = None;
                }
            }
            Popup::ConfirmRemove { names, .. } => {
                if k.code == KeyCode::Char('y') {
                    return self.start_cleanup_op(
                        CleanupOp::Remove(names.clone()),
                        Some(Request::RemovePackages { names }),
                        "Removed the selected packages.".into(),
                    );
                }
                if no || k.code == KeyCode::Enter {
                    self.popup = None;
                }
            }
            Popup::ConfirmFlatpakUnused { .. } => {
                if k.code == KeyCode::Char('y') {
                    return self.start_cleanup_op(
                        CleanupOp::Flatpak,
                        None,
                        "Removed the unused flatpak runtimes.".into(),
                    );
                }
                if no || k.code == KeyCode::Enter {
                    self.popup = None;
                }
            }
            Popup::ConfirmReboot => {
                if k.code == KeyCode::Char('y') {
                    self.popup = None;
                    return Effect::Reboot;
                }
                if no || k.code == KeyCode::Enter {
                    self.popup = None;
                }
            }
        }
        Effect::None
    }

    pub fn on_event(&mut self, e: Event) -> Effect {
        let before = popup_id(&self.popup);
        let eff = self.on_event_inner(e);
        if popup_id(&self.popup) != before {
            self.popup_scroll = 0;
        }
        eff
    }

    fn on_event_inner(&mut self, e: Event) -> Effect {
        match e.clone() {
            Event::Plan {
                install,
                remove,
                download_total,
            } => {
                if let Screen::Running(rs) = &mut self.screen {
                    rs.apply(&e);
                }
                self.popup = Some(Popup::Plan {
                    install,
                    remove,
                    download_total,
                });
            }
            Event::Question { id, q } => {
                let sel = default_sel(&q);
                self.popup = Some(Popup::Question { id, q, sel });
            }
            Event::Services { units } => {
                // The post-upgrade scan comes before Finished; `finish` carries it over.
                if let Screen::Running(rs) = &mut self.screen {
                    rs.apply(&e);
                }
                if let Some(p) = self.post_mut() {
                    p.services = Some(units);
                    p.rebuild_items();
                }
            }
            Event::ServiceResult {
                unit,
                active,
                state,
            } => {
                if let Some(p) = self.post_mut() {
                    p.service_results.push((unit, active, state));
                }
            }
            Event::Finished { ok, error, .. } if matches!(self.screen, Screen::Cleanup(_)) => {
                // Not an upgrade: a stray one (no cleanup op running) is ignored.
                if self.post_op.is_none() {
                    return Effect::None;
                }
                self.popup = None;
                return self.finish_cleanup_op(ok, error);
            }
            Event::Finished { ok, error, .. }
                if self.post_op.is_some() && self.post().is_some() =>
            {
                return self.finish_post_op(ok, error);
            }
            Event::Finished { ok, .. } => {
                // On success the AUR and flatpak stages still run; Done waits for them.
                // The repo outcome is recorded now, not after them.
                if ok
                    && let Screen::Running(rs) = &mut self.screen
                    && rs.pending_foreign().is_some()
                {
                    rs.repo_finished = Some(e);
                    rs.stage = Stage::Done;
                    return Effect::RecordSuccess;
                }
                let kernels = self.kernels();
                let done = match &self.screen {
                    Screen::Running(rs) => finish(rs, &e, &kernels),
                    _ => finish(&RunState::new(), &e, &kernels),
                };
                self.screen = Screen::Done(done);
                self.popup = None;
                return if ok {
                    Effect::Many(vec![Effect::RecordSuccess, Effect::PostScan])
                } else {
                    Effect::None
                };
            }
            Event::Log { level, line } => {
                if level == nichy_proto::LogLevel::Info
                    && self.post_op.is_some()
                    && let Some(PostTarget::Pacnew(orig, PacnewAction::Replace)) =
                        &self.post_op_target
                    && line == placed_without_backup(&format!("{orig}.pacnew"), orig)
                {
                    self.post_op_placed = true;
                }
                if matches!(self.screen, Screen::Cleanup(_))
                    && self.post_op.is_some()
                    && line == nichy_proto::CANT_STOP_REMOVE
                    && self.popup.is_none()
                {
                    self.popup = Some(Popup::CantStop);
                }
                if let Screen::Running(rs) = &mut self.screen {
                    rs.apply(&e);
                    // The helper refused a Cancel sent before its Install stage reached us.
                    if line == CANT_STOP_MESSAGE && self.popup.is_none() {
                        self.popup = Some(Popup::CantStop);
                    }
                }
            }
            _ => {
                if let Screen::Running(rs) = &mut self.screen {
                    rs.apply(&e);
                }
            }
        }
        Effect::None
    }

    fn kernels(&self) -> BTreeSet<String> {
        self.updates
            .iter()
            .filter(|u| u.info.is_kernel)
            .map(|u| u.name.clone())
            .collect()
    }

    /// The AUR or flatpak stage running now, if any.
    pub fn active_foreign_stage(&self) -> Option<ForeignStage> {
        match &self.screen {
            Screen::Running(rs) => rs.foreign_stage,
            _ => None,
        }
    }

    /// Sets paru's targets (the approved packages the user picked) for the AUR stage.
    pub fn set_aur_targets(&mut self, targets: Vec<String>) {
        if let Screen::Running(rs) = &mut self.screen
            && let Some(p) = &mut rs.aur
        {
            p.targets = targets;
        }
    }

    /// Records which AUR packages the local db shows updated after the AUR stage
    /// (`None`: the db couldn't be read, so nothing counts and the log says so). The
    /// caller reads the db right before passing the stage's `Done`.
    pub fn set_aur_updated(&mut self, updated: Option<Vec<String>>) {
        if let Screen::Running(rs) = &mut self.screen {
            rs.set_aur_updated(updated);
        }
    }

    /// Records which flatpak refs a fresh check after the flatpak stage shows updated
    /// (`None`: that check failed, so nothing counts and the log says so). The caller
    /// runs the check right before passing the stage's `Done`.
    pub fn set_flatpak_updated(&mut self, updated: Option<Vec<String>>) {
        if let Screen::Running(rs) = &mut self.screen {
            rs.set_flatpak_updated(updated);
        }
    }

    /// flatpak has exited; the check of what it updated runs until
    /// [`Self::set_flatpak_updated`].
    pub fn begin_flatpak_check(&mut self) {
        if let Screen::Running(rs) = &mut self.screen
            && let Some(p) = &mut rs.flatpak
        {
            p.checking = true;
        }
    }

    /// Marks a foreign stage as the one running now (for the step line).
    pub fn begin_foreign_stage(&mut self, s: ForeignStage) {
        if let Screen::Running(rs) = &mut self.screen {
            rs.foreign_stage = Some(s);
        }
    }

    /// Feeds one line of the AUR or flatpak stage. When the last stage ends, the run
    /// goes to Done.
    pub fn on_stage_line(&mut self, l: StageLine) -> Effect {
        let Screen::Running(rs) = &mut self.screen else {
            return Effect::None;
        };
        let ended = rs.apply_stage_line(l);
        // pacman may now be mid-transaction: the open stop question can't be granted.
        if matches!(self.popup, Some(Popup::ConfirmStop { .. }))
            && rs.installing_recently(std::time::Instant::now())
        {
            self.popup = Some(Popup::CantStop);
        }
        if ended {
            self.close_stale_stop_popup();
            return self.finish_run();
        }
        Effect::None
    }

    /// The stop question belongs to its stage: once that stage is no longer the
    /// active one (it ended, or was refused or skipped), the question goes.
    fn close_stale_stop_popup(&mut self) {
        if let Some(Popup::ConfirmStop { stage }) = self.popup
            && self.active_foreign_stage() != Some(stage)
        {
            self.popup = None;
        }
    }

    /// A foreign stage was refused before it started (`msg` says why); the run goes on.
    pub fn foreign_stage_failed(&mut self, s: ForeignStage, msg: String) -> Effect {
        let Screen::Running(rs) = &mut self.screen else {
            return Effect::None;
        };
        rs.refuse_stage(s, msg);
        self.close_stale_stop_popup();
        self.finish_run()
    }

    /// A foreign stage has nothing to do (`msg` says why); the run goes on.
    pub fn foreign_stage_skipped(&mut self, s: ForeignStage, msg: String) -> Effect {
        let Screen::Running(rs) = &mut self.screen else {
            return Effect::None;
        };
        rs.skip_stage(s, msg);
        self.close_stale_stop_popup();
        self.finish_run()
    }

    /// Goes to Done once every stage of the run has ended. A repo stage's success was
    /// already recorded when its `Finished` arrived.
    fn finish_run(&mut self) -> Effect {
        let Screen::Running(rs) = &self.screen else {
            return Effect::None;
        };
        if !rs.all_done() {
            return Effect::None;
        }
        let fin = rs.repo_finished.clone().unwrap_or(Event::Finished {
            ok: true,
            error: None,
            upgraded: Vec::new(),
        });
        let mut done = finish(rs, &fin, &self.kernels());
        done.aur_pins = self.aur_pins.clone();
        self.screen = Screen::Done(done);
        self.popup = None;
        Effect::PostScan
    }

    /// The helper finished a post-update operation: mark its item and rescan.
    fn finish_post_op(&mut self, ok: bool, error: Option<String>) -> Effect {
        let Some(kind) = self.post_op.take() else {
            return Effect::None;
        };
        let done = std::mem::take(&mut self.post_op_done);
        let target = self.post_op_target.take();
        let merge = self.merge_after_backup.take();
        let placed = std::mem::take(&mut self.post_op_placed);
        let mut toast = None;
        match &target {
            // No original: the .pacnew was moved into place without a backup, so the
            // file isn't marked changed and no undo is offered.
            Some(PostTarget::Pacnew(orig, PacnewAction::Replace)) if ok && placed => {
                toast = Some(format!(
                    "Put {} in place.",
                    crate::format::display_safe(orig)
                ));
            }
            Some(PostTarget::Pacnew(orig, action)) => {
                // Replace swapped the file even when a later step failed ("Replaced ...").
                let changed = match action {
                    PacnewAction::Replace => {
                        ok || error.as_deref().is_some_and(|e| e.starts_with("Replaced "))
                    }
                    PacnewAction::Backup => ok,
                    PacnewAction::Remove => false,
                };
                if changed && let Some(p) = self.post_mut() {
                    p.changed_this_session.insert(orig.clone());
                }
                if ok && *action == PacnewAction::Replace {
                    toast = Some(format!(
                        "Replaced {}. Press u to undo.",
                        crate::format::display_safe(orig)
                    ));
                }
            }
            Some(PostTarget::Restore(orig)) if ok => {
                if let Some(p) = self.post_mut() {
                    p.changed_this_session.remove(orig);
                }
                toast = Some(done.clone());
            }
            _ => {}
        }
        if let Some(path) = merge.as_deref()
            && !ok
        {
            toast = Some(match &error {
                Some(e) => format!(
                    "The backup failed, so nothing was merged: {}",
                    crate::format::display_safe(e)
                ),
                None => format!(
                    "Couldn't back up {}; nothing was merged.",
                    crate::format::display_safe(path.strip_suffix(".pacnew").unwrap_or(path))
                ),
            });
        }
        if let Some(t) = toast {
            self.show_toast(t, std::time::Instant::now());
        }
        if let Some(p) = self.post_mut() {
            let st = if !ok {
                ItemState::Failed(error.unwrap_or_else(|| "The operation failed".into()))
            } else if kind == ItemKind::Services {
                let bad: Vec<&str> = p
                    .service_results
                    .iter()
                    .filter(|(_, active, _)| !active)
                    .map(|(u, _, _)| u.as_str())
                    .collect();
                if p.service_results.is_empty() {
                    ItemState::Done("No services needed restarting".into())
                } else if bad.is_empty() {
                    ItemState::Done(format!("Restarted {} service(s)", p.service_results.len()))
                } else {
                    ItemState::Failed(format!(
                        "{} didn't come back: {}",
                        bad.len(),
                        bad.join(", ")
                    ))
                }
            } else {
                ItemState::Done(done)
            };
            p.set_state(kind, st);
        }
        match merge {
            Some(path) if ok => {
                if self.pacnew_paths().contains(&path) {
                    Effect::RunMerge(path)
                } else {
                    self.show_toast(
                        format!(
                            "{} is no longer pending; nothing to merge.",
                            crate::format::display_safe(&path)
                        ),
                        std::time::Instant::now(),
                    );
                    Effect::PostScan
                }
            }
            _ => Effect::PostScan,
        }
    }

    /// Stores the post-update facts and rebuilds the items; a no-op unless on the Done screen.
    pub fn set_post_facts(&mut self, f: PostFacts) {
        let old_paths = self.pacnew_paths();
        let selected = match &self.popup {
            Some(Popup::PacnewList { sel, .. }) => self.pacnew_row_key(*sel),
            _ => None,
        };
        if let Some(p) = self.post_mut() {
            p.facts = Some(f);
            p.rebuild_items();
        }
        let new_paths = self.pacnew_paths();
        let changed_list = self.changed_originals();
        let n = new_paths.len() + changed_list.len();
        let changed = old_paths != new_paths;
        // Follow the selected row by identity; clamp only when it is gone.
        let found = selected.and_then(|(is_changed, key)| {
            if is_changed {
                changed_list
                    .iter()
                    .position(|o| *o == key)
                    .map(|i| i + new_paths.len())
            } else {
                new_paths.iter().position(|p| *p == key)
            }
        });
        match &mut self.popup {
            Some(Popup::PacnewList { .. }) if n == 0 => self.popup = None,
            Some(Popup::PacnewList { sel, diff }) => {
                *sel = found.unwrap_or((*sel).min(n - 1));
                if changed {
                    *diff = None;
                }
            }
            _ => {}
        }
    }

    /// Stores the suggested action per `.pacnew` path for the list.
    pub fn set_pacnew_suggestions(&mut self, map: std::collections::BTreeMap<String, String>) {
        if let Some(p) = self.post_mut() {
            p.pacnew_suggest = map;
        }
    }

    /// Fills the open pacnew list's diff when it is for `path`.
    pub fn set_pacnew_diff(&mut self, path: &str, text: String) {
        let paths = self.pacnew_paths();
        if let Some(Popup::PacnewList { sel, diff }) = &mut self.popup
            && paths.get(*sel).is_some_and(|p| p == path)
        {
            *diff = Some(text);
        }
    }

    /// A post-update operation could not run or died: mark its item Failed.
    pub fn post_op_failed(&mut self, msg: String) {
        self.merge_after_backup = None;
        if matches!(self.screen, Screen::Cleanup(_)) {
            if self.post_op.take().is_some() {
                self.post_op_target = None;
                if let Screen::Cleanup(c) = &mut self.screen {
                    c.op = None;
                }
                self.show_toast(msg, std::time::Instant::now());
            }
            return;
        }
        if let Some(kind) = self.post_op.take()
            && let Some(p) = self.post_mut()
        {
            p.set_state(kind, ItemState::Failed(msg));
        }
    }

    fn cleanup_mut(&mut self) -> Option<&mut CleanupState> {
        match &mut self.screen {
            Screen::Cleanup(c) => Some(c),
            _ => None,
        }
    }

    /// Opens the view from the summary's Orphans item, keeping the summary to return to.
    fn open_cleanup_from_done(&mut self) -> Effect {
        let Screen::Done(d) = std::mem::replace(&mut self.screen, Screen::Updates) else {
            return Effect::None;
        };
        self.screen = Screen::Cleanup(CleanupState::new(ReturnTo::Done(Box::new(d))));
        Effect::CleanupScan
    }

    /// Esc or `q`: back to where the view was opened from.
    fn leave_cleanup(&mut self) -> Effect {
        if !matches!(self.screen, Screen::Cleanup(_)) {
            return Effect::None;
        }
        let Screen::Cleanup(c) = std::mem::replace(&mut self.screen, Screen::Updates) else {
            return Effect::None;
        };
        match c.return_to {
            ReturnTo::Updates => {
                self.fix_sel();
                // Removed packages may have had pending updates (or been held).
                if c.removed_this_visit {
                    Effect::Recheck
                } else {
                    Effect::None
                }
            }
            ReturnTo::Done(d) => {
                self.screen = Screen::Done(*d);
                // What is orphaned may have changed.
                Effect::PostScan
            }
        }
    }

    /// The scan result for the open view; ignored on any other screen.
    pub fn set_cleanup_facts(&mut self, f: CleanupFacts) {
        if let Some(c) = self.cleanup_mut() {
            c.set_facts(f);
        }
    }

    /// The cleanup scan failed outright; shown in the view until `r` retries it.
    pub fn set_cleanup_scan_error(&mut self, e: String) {
        if let Some(c) = self.cleanup_mut() {
            c.scan_error = Some(e);
        }
    }

    /// The real removal set for the checked packages (see [`Effect::ComputeRemoval`]):
    /// opens the confirmation, unless the view, its selection or its state moved on
    /// meanwhile. A failure only toasts.
    pub fn set_removal_plan(&mut self, plan: Result<RemovalPlan, String>) {
        let now = std::time::Instant::now();
        let busy = self.post_op.is_some() || self.popup.is_some();
        let Some(c) = self.cleanup_mut() else {
            return;
        };
        let plan = match plan {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("Couldn't work out what the removal takes: {e}");
                self.show_toast(msg, now);
                return;
            }
        };
        let current: Vec<String> = c.selected.iter().cloned().collect();
        if busy || plan.names != current {
            return;
        }
        // The helper would refuse it: its real plan takes a protected package.
        if let Some(p) = &plan.blocked_by {
            self.show_toast(crate::cleanup::blocked_message(p), now);
            return;
        }
        let sizes = c.facts.as_ref().map(|f| &f.sizes);
        let size_of = |n: &String| {
            sizes
                .and_then(|s| s.get(n))
                .or_else(|| plan.sizes.get(n))
                .copied()
        };
        let size = plan.all.iter().filter_map(size_of).sum();
        let size_exact = plan.all.iter().all(|n| size_of(n).is_some());
        self.popup = Some(Popup::ConfirmRemove {
            names: plan.names,
            all: plan.all,
            size,
            size_exact,
            optional: plan.optional_for,
        });
    }

    /// Emits a cleanup operation (`req` for the helper, `None` for the flatpak removal),
    /// one at a time. Its `Finished` (or [`Self::cleanup_op_finished`]) ends it.
    fn start_cleanup_op(&mut self, op: CleanupOp, req: Option<Request>, done: String) -> Effect {
        self.popup = None;
        if self.post_op.is_some() {
            return self.busy_toast();
        }
        self.post_op_done = done;
        self.post_op_placed = false;
        self.merge_after_backup = None;
        self.post_op = Some(ItemKind::Orphans);
        self.post_op_target = Some(PostTarget::Cleanup(op.clone()));
        if let Some(c) = self.cleanup_mut() {
            c.op = Some(op);
        }
        match req {
            Some(r) => Effect::HelperOp(r),
            None => Effect::RemoveUnusedFlatpaks,
        }
    }

    /// The flatpak removal ended (`error`: why it failed).
    pub fn cleanup_op_finished(&mut self, ok: bool, error: Option<String>) -> Effect {
        if self.post_op.is_none() || !matches!(self.screen, Screen::Cleanup(_)) {
            return Effect::None;
        }
        self.finish_cleanup_op(ok, error)
    }

    /// An operation of the cleanup view ended: toast, update the kept set, rescan.
    fn finish_cleanup_op(&mut self, ok: bool, error: Option<String>) -> Effect {
        self.post_op = None;
        let done = std::mem::take(&mut self.post_op_done);
        let target = self.post_op_target.take();
        let toast = if ok {
            done
        } else {
            error.map_or_else(
                || "The operation failed.".to_string(),
                |e| crate::format::display_safe(&e).into_owned(),
            )
        };
        if let Some(c) = self.cleanup_mut() {
            c.op = None;
            if ok {
                match target {
                    Some(PostTarget::Cleanup(CleanupOp::Keep(names))) => {
                        c.selected.retain(|n| !names.contains(n));
                        c.kept_this_session.extend(names);
                    }
                    Some(PostTarget::Cleanup(CleanupOp::Undo(names))) => {
                        for n in &names {
                            c.kept_this_session.remove(n);
                        }
                    }
                    Some(PostTarget::Cleanup(CleanupOp::Remove(_))) => {
                        c.selected.clear();
                        c.removed_this_visit = true;
                    }
                    _ => {}
                }
            }
            c.rebuild();
        }
        self.show_toast(toast, std::time::Instant::now());
        Effect::CleanupScan
    }

    fn cleanup_key(&mut self, k: KeyEvent) -> Effect {
        let now = std::time::Instant::now();
        let busy = self.post_op.is_some();
        let Some(c) = self.cleanup_mut() else {
            return Effect::None;
        };
        match k.code {
            KeyCode::Up => c.move_sel(-1),
            KeyCode::Down => c.move_sel(1),
            KeyCode::Esc | KeyCode::Char('q') => {
                if matches!(c.op, Some(CleanupOp::Remove(_))) {
                    return Effect::Send(Request::Cancel);
                }
                if busy {
                    return self.busy_toast();
                }
                return self.leave_cleanup();
            }
            KeyCode::Char('r') if c.scan_error.is_some() => {
                c.scan_error = None;
                return Effect::CleanupScan;
            }
            KeyCode::Char(' ') => {
                let hit = c.selected_row().and_then(|r| c.candidate(r)).cloned();
                if let Some(cand) = hit {
                    if cand.protected {
                        let msg = format!("{} is part of the protected system set.", cand.name);
                        self.show_toast(msg, now);
                    } else if let Some(msg) = crate::cleanup::blocked_text(&cand) {
                        self.show_toast(msg, now);
                    } else if !c.selected.remove(&cand.name) {
                        c.selected.insert(cand.name);
                    }
                }
            }
            KeyCode::Char('k') => {
                let names = c.keep_targets();
                if busy {
                    return self.busy_toast();
                }
                if c.selected.is_empty()
                    && let Some(cand) = c.selected_row().and_then(|r| c.candidate(r))
                    && cand.protected
                {
                    let msg = format!("{} is part of the protected system set.", cand.name);
                    self.show_toast(msg, now);
                    return Effect::None;
                }
                if names.is_empty() {
                    return Effect::None;
                }
                let done = match names.as_slice() {
                    [n] => format!("Kept {n}; it won't show up as unneeded any more."),
                    _ => format!(
                        "Kept {} packages; they won't show up as unneeded any more.",
                        names.len()
                    ),
                };
                return self.start_cleanup_op(
                    CleanupOp::Keep(names.clone()),
                    Some(Request::SetReason {
                        names,
                        explicit: true,
                    }),
                    done,
                );
            }
            KeyCode::Char('u') => {
                let Some(CRow::Kept(name)) = c.selected_row().cloned() else {
                    return Effect::None;
                };
                if busy {
                    return self.busy_toast();
                }
                return self.start_cleanup_op(
                    CleanupOp::Undo(vec![name.clone()]),
                    Some(Request::SetReason {
                        names: vec![name.clone()],
                        explicit: false,
                    }),
                    format!("{name} is back to being a dependency."),
                );
            }
            KeyCode::Enter => {
                if busy {
                    return self.busy_toast();
                }
                let on_pkgs = matches!(
                    c.selected_row(),
                    Some(CRow::Orphan(_) | CRow::Optional(_) | CRow::Header(_))
                );
                if !c.selected.is_empty() && on_pkgs {
                    let names: Vec<String> = c.selected.iter().cloned().collect();
                    return Effect::ComputeRemoval(names);
                } else {
                    match c.selected_row() {
                        Some(CRow::Cache) => self.popup = Some(Popup::ConfirmCache),
                        Some(CRow::Flatpak) => {
                            let ids = c.flatpak_ids();
                            self.popup = Some(Popup::ConfirmFlatpakUnused { ids });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        Effect::None
    }

    /// Shows `msg` in the footer for [`TOAST_TTL`] from `now`.
    pub fn show_toast(&mut self, msg: impl Into<String>, now: std::time::Instant) {
        self.toast = Some((msg.into(), now));
    }

    /// The toast text if it is still young at `now`.
    pub fn live_toast(&self, now: std::time::Instant) -> Option<&str> {
        self.toast
            .as_ref()
            .filter(|(_, at)| now.saturating_duration_since(*at) < TOAST_TTL)
            .map(|(m, _)| m.as_str())
    }

    /// Switches to the Running screen; the main loop calls this before starting the helper.
    /// The run's stages (set up by `StartUpgrade`) carry over.
    pub fn begin_run(&mut self) {
        let mut rs = RunState::new();
        if let Screen::Running(old) = &self.screen {
            rs = RunState::for_run(
                old.repo,
                &old.aur
                    .as_ref()
                    .map(|p| p.names.clone())
                    .unwrap_or_default(),
                &old.flatpak
                    .as_ref()
                    .map(|p| p.names.clone())
                    .unwrap_or_default(),
            );
        }
        self.screen = Screen::Running(rs);
        self.popup = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Theme, ThemeChoice};
    use nichy_alpm::PkgInfo;
    use nichy_proto::LogLevel;
    use std::time::Duration;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c))
    }
    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    fn upd(name: &str, required_by: &[&str]) -> Update {
        Update {
            name: name.into(),
            old: "1".into(),
            new: "2".into(),
            repo: "core".into(),
            download_size: 10,
            info: PkgInfo {
                name: name.into(),
                version: "2".into(),
                desc: String::new(),
                url: Some(format!("https://example.org/{name}")),
                explicit: true,
                required_by: required_by.iter().map(|s| s.to_string()).collect(),
                optional_for: vec![],
                installed_size: 1,
                is_kernel: false,
            },
            held: false,
        }
    }

    fn app_with(names: &[(&str, &[&str])]) -> App {
        let theme = Theme::detect(ThemeChoice::Dark, &|_| None);
        let mut a = App::new(theme, Holds::default());
        a.set_updates(names.iter().map(|(n, r)| upd(n, r)).collect());
        a
    }

    fn running(stage: Stage) -> App {
        let mut a = app_with(&[("a", &[])]);
        let mut rs = RunState::new();
        rs.stage = stage;
        a.screen = Screen::Running(rs);
        a
    }

    #[test]
    fn enter_on_confirm_starts_upgrade_with_holds() {
        let mut a = app_with(&[("a", &[]), ("b", &[])]);
        // A hold on a package with no pending update must reach `ignore` too: the
        // sync during the upgrade may find one.
        a.holds.toggle("zz-no-update");
        a.handle_key(ch('j'));
        assert_eq!(a.handle_key(ch('h')), Effect::SaveHolds);
        assert!(a.updates[1].held);
        a.handle_key(ch('u'));
        assert!(matches!(a.popup, Some(Popup::ConfirmUpdate)));
        let e = a.handle_key(key(KeyCode::Enter));
        assert_eq!(
            e,
            Effect::StartUpgrade {
                ignore: vec!["b".into(), "zz-no-update".into()],
                aur: vec![],
                flatpak: vec![],
            }
        );
        assert_eq!(a.pending_held(), vec!["b".to_string()]);
        assert!(matches!(a.screen, Screen::Running(_)));
        assert!(a.popup.is_none());
    }

    #[test]
    fn hold_with_dependents_warns_first() {
        let mut a = app_with(&[("glibc", &["bash", "zsh"])]);
        assert_eq!(a.handle_key(ch('h')), Effect::None);
        assert!(
            matches!(&a.popup, Some(Popup::HoldWarning { pkg, required_by })
            if pkg == "glibc" && required_by.len() == 2)
        );
        assert!(!a.updates[0].held);
        assert_eq!(a.handle_key(ch('y')), Effect::SaveHolds);
        assert!(a.updates[0].held);
        assert!(a.holds.held.contains("glibc"));
        assert!(a.popup.is_none());
        let mut b = app_with(&[("glibc", &["bash"])]);
        b.handle_key(ch('h'));
        assert_eq!(b.handle_key(ch('n')), Effect::None);
        assert!(!b.updates[0].held);
    }

    #[test]
    fn question_defaults_are_pacmans_except_ignorepkg_no() {
        use Answer::*;
        let s = |x: &str| x.to_string();
        let cases: Vec<(Question, Answer)> = vec![
            (Question::InstallIgnorepkg { pkg: s("p") }, No),
            (
                Question::Replace {
                    old: s("a"),
                    new: s("b"),
                    repo: s("r"),
                },
                Yes,
            ),
            (
                Question::Conflict {
                    pkg1: s("a"),
                    pkg2: s("b"),
                    reason: s("x"),
                },
                No,
            ),
            (
                Question::Corrupted {
                    file: s("f"),
                    reason: s("x"),
                },
                Yes,
            ),
            (
                Question::ImportKey {
                    fingerprint: s("f"),
                    uid: s("u"),
                },
                Yes,
            ),
            (
                Question::SelectProvider {
                    dep: s("d"),
                    providers: vec![s("a"), s("b")],
                },
                Choice(0),
            ),
            (Question::RemovePkgs { pkgs: vec![s("a")] }, No),
        ];
        for (q, want) in cases {
            let mut a = app_with(&[("a", &[])]);
            a.on_event(Event::Question {
                id: 3,
                q: q.clone(),
            });
            let e = a.handle_key(key(KeyCode::Enter));
            assert_eq!(
                e,
                Effect::Send(Request::Answer {
                    id: 3,
                    answer: want
                }),
                "{q:?}"
            );
            assert!(a.popup.is_none());
        }
    }

    #[test]
    fn question_selection_can_change() {
        let mut a = app_with(&[("a", &[])]);
        a.on_event(Event::Question {
            id: 1,
            q: Question::SelectProvider {
                dep: "d".into(),
                providers: vec!["a".into(), "b".into()],
            },
        });
        a.handle_key(ch('j'));
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::Send(Request::Answer {
                id: 1,
                answer: Answer::Choice(1)
            })
        );
    }

    #[test]
    fn plan_popup_proceeds_or_aborts() {
        let ev = || Event::Plan {
            install: vec![],
            remove: vec![],
            download_total: 5,
        };
        let mut a = running(Stage::Prepare);
        a.on_event(ev());
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::Send(Request::Proceed)
        );
        a.on_event(ev());
        assert_eq!(
            a.handle_key(key(KeyCode::Esc)),
            Effect::Send(Request::Abort)
        );
    }

    #[test]
    fn ctrl_c_during_install_refuses() {
        let mut a = running(Stage::Install);
        assert_eq!(a.handle_key(ctrl_c()), Effect::None);
        assert!(matches!(a.popup, Some(Popup::CantStop)));
        a.handle_key(key(KeyCode::Enter));
        assert!(a.popup.is_none());
        assert_eq!(a.handle_key(ch('q')), Effect::None);
        assert!(matches!(a.popup, Some(Popup::CantStop)));
    }

    #[test]
    fn quit_during_a_foreign_stage_asks_to_stop_it() {
        for (stage, rs) in [
            (
                ForeignStage::Aur,
                RunState::for_run(false, &["a".to_string()], &[]),
            ),
            (
                ForeignStage::Flatpak,
                RunState::for_run(false, &[], &["org.x//stable".to_string()]),
            ),
        ] {
            for k in [ch('q'), ctrl_c()] {
                let mut a = running(Stage::Sync);
                a.screen = Screen::Running(rs.clone());
                assert_eq!(a.handle_key(k), Effect::None);
                assert!(
                    matches!(a.popup, Some(Popup::ConfirmStop { stage: s }) if s == stage),
                    "{:?}",
                    a.popup
                );
                // Default No: Enter, Esc and n leave it running.
                for no in [key(KeyCode::Enter), key(KeyCode::Esc), ch('n')] {
                    a.popup = Some(Popup::ConfirmStop { stage });
                    assert_eq!(a.handle_key(no), Effect::None);
                    assert!(a.popup.is_none());
                }
                // Ctrl-C again while asking doesn't stop anything.
                a.popup = Some(Popup::ConfirmStop { stage });
                assert_eq!(a.handle_key(ctrl_c()), Effect::None);
                assert!(matches!(a.popup, Some(Popup::ConfirmStop { .. })));
                assert_eq!(a.handle_key(ch('y')), Effect::StopForeignStage(stage));
                assert!(a.popup.is_none());
            }
        }
    }

    #[test]
    fn aur_install_within_30s_cannot_be_stopped() {
        let mut a = running(Stage::Sync);
        a.screen = Screen::Running(RunState::for_run(false, &["a".to_string()], &[]));
        a.on_stage_line(StageLine::Aur(
            nichy_core::post::AurLine::Installing("a".into()),
            "upgrading a...".into(),
        ));
        assert_eq!(a.handle_key(ctrl_c()), Effect::None);
        assert!(matches!(a.popup, Some(Popup::CantStop)));
        a.popup = None;
        // Over 30 s since the last install line: stopping may be asked for again.
        if let Screen::Running(rs) = &mut a.screen {
            rs.last_install = std::time::Instant::now().checked_sub(Duration::from_secs(31));
        }
        a.handle_key(ch('q'));
        assert!(matches!(
            a.popup,
            Some(Popup::ConfirmStop {
                stage: ForeignStage::Aur
            })
        ));
    }

    fn aur_running() -> App {
        let mut a = running(Stage::Sync);
        a.screen = Screen::Running(RunState::for_run(false, &["a".to_string()], &[]));
        a
    }

    #[test]
    fn an_install_line_while_asking_to_stop_turns_into_cant_stop() {
        let mut a = aur_running();
        a.handle_key(ch('q'));
        assert!(matches!(
            a.popup,
            Some(Popup::ConfirmStop {
                stage: ForeignStage::Aur
            })
        ));
        a.on_stage_line(StageLine::Aur(
            nichy_core::post::AurLine::Installing("a".into()),
            "upgrading a...".into(),
        ));
        assert!(matches!(a.popup, Some(Popup::CantStop)), "{:?}", a.popup);
        assert_eq!(a.handle_key(ch('y')), Effect::None);
    }

    #[test]
    fn yes_rechecks_the_install_window_when_pressed() {
        let mut a = aur_running();
        a.handle_key(ch('q'));
        assert!(matches!(a.popup, Some(Popup::ConfirmStop { .. })));
        // An install line reached the run state after the popup opened.
        let t0 = std::time::Instant::now();
        if let Screen::Running(rs) = &mut a.screen {
            rs.last_install = Some(t0);
        }
        assert_eq!(
            a.handle_key_at(ch('y'), t0 + Duration::from_secs(10)),
            Effect::None
        );
        assert!(matches!(a.popup, Some(Popup::CantStop)), "{:?}", a.popup);
        // Once the 30 s have passed, yes stops the stage.
        a.popup = Some(Popup::ConfirmStop {
            stage: ForeignStage::Aur,
        });
        assert_eq!(
            a.handle_key_at(ch('y'), t0 + Duration::from_secs(31)),
            Effect::StopForeignStage(ForeignStage::Aur)
        );
        assert!(a.popup.is_none());
    }

    #[test]
    fn the_stop_popup_closes_when_its_stage_ends() {
        let both = || {
            let mut a = running(Stage::Sync);
            a.screen = Screen::Running(RunState::for_run(
                false,
                &["a".to_string()],
                &["org.x//stable".to_string()],
            ));
            a.handle_key(ch('q'));
            assert!(matches!(
                a.popup,
                Some(Popup::ConfirmStop {
                    stage: ForeignStage::Aur
                })
            ));
            a
        };
        // The AUR stage ends and the flatpak stage begins: yes stops nothing.
        let mut a = both();
        a.on_stage_line(StageLine::Done {
            ok: true,
            code: Some(0),
        });
        assert!(a.popup.is_none(), "{:?}", a.popup);
        a.begin_foreign_stage(ForeignStage::Flatpak);
        assert_eq!(a.handle_key(ch('y')), Effect::None);
        assert!(a.popup.is_none());
        // Refused or skipped: the popup goes too.
        let mut a = both();
        a.foreign_stage_failed(ForeignStage::Aur, "no".into());
        assert!(a.popup.is_none(), "{:?}", a.popup);
        let mut a = both();
        a.foreign_stage_skipped(ForeignStage::Aur, "nothing".into());
        assert!(a.popup.is_none(), "{:?}", a.popup);
    }

    #[test]
    fn quit_during_the_flatpak_check_explains_instead_of_asking() {
        let mut a = running(Stage::Sync);
        a.screen = Screen::Running(RunState::for_run(
            false,
            &[],
            &["org.x//stable".to_string()],
        ));
        a.begin_flatpak_check();
        for k in [ch('q'), ctrl_c()] {
            assert_eq!(a.handle_key(k), Effect::None);
            assert!(a.popup.is_none(), "{:?}", a.popup);
            assert_eq!(
                a.toast.as_ref().map(|t| t.0.as_str()),
                Some("flatpak has finished; checking what was updated.")
            );
        }
        // The check's result ends the checking state.
        a.set_flatpak_updated(Some(vec![]));
        let Screen::Running(rs) = &a.screen else {
            panic!()
        };
        assert!(!rs.flatpak.as_ref().unwrap().checking);
    }

    #[test]
    fn helpers_cant_stop_line_opens_the_popup() {
        // A Cancel sent during the lag before the helper's Install stage is refused
        // by the helper with this log line.
        let mut a = running(Stage::Download);
        let refusal = Event::Log {
            level: LogLevel::Warning,
            line: CANT_STOP_MESSAGE.into(),
        };
        assert_eq!(a.on_event(refusal.clone()), Effect::None);
        assert!(matches!(a.popup, Some(Popup::CantStop)));
        let Screen::Running(rs) = &a.screen else {
            panic!()
        };
        assert_eq!(rs.log.back().map(String::as_str), Some(CANT_STOP_MESSAGE));
        // An open question is not replaced.
        let mut a = running(Stage::Download);
        a.on_event(Event::Question {
            id: 1,
            q: Question::RemovePkgs {
                pkgs: vec!["x".into()],
            },
        });
        a.on_event(refusal);
        assert!(matches!(a.popup, Some(Popup::Question { .. })));
        // Other lines don't open it.
        let mut a = running(Stage::Download);
        a.on_event(Event::Log {
            level: LogLevel::Warning,
            line: "something".into(),
        });
        assert!(a.popup.is_none());
    }

    #[test]
    fn ctrl_c_during_download_cancels() {
        let mut a = running(Stage::Download);
        assert_eq!(a.handle_key(ctrl_c()), Effect::Send(Request::Cancel));
        assert!(a.popup.is_none());
        assert_eq!(
            running(Stage::Sync).handle_key(ch('q')),
            Effect::Send(Request::Cancel)
        );
    }

    #[test]
    fn filter_narrows_and_clamps_selection() {
        let mut a = app_with(&[
            ("alpha", &[]),
            ("beta", &[]),
            ("gamma", &[]),
            ("alpine", &[]),
        ]);
        a.handle_key(ch('G'));
        assert_eq!(a.sel, 3);
        a.handle_key(ch('/'));
        a.handle_key(ch('a'));
        a.handle_key(ch('l'));
        a.handle_key(ch('p'));
        assert_eq!(a.visible(), vec![Row::Repo(0), Row::Repo(3)]);
        assert_eq!(a.sel, 1);
        a.handle_key(ch('i'));
        assert_eq!(a.visible(), vec![Row::Repo(3)]);
        assert_eq!(a.sel, 0);
        a.handle_key(key(KeyCode::Esc));
        assert!(a.filter.is_none());
        assert_eq!(a.visible().len(), 4);
    }

    #[test]
    fn set_updates_marks_holds_and_news_counts_unread() {
        let theme = Theme::detect(ThemeChoice::Dark, &|_| None);
        let mut holds = Holds::default();
        holds.toggle("b");
        let mut a = App::new(theme, holds);
        assert!(matches!(a.screen, Screen::Checking));
        a.set_updates(vec![upd("a", &[]), upd("b", &[])]);
        assert!(!a.updates[0].held && a.updates[1].held);
        let d = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        let item = |date| NewsItem {
            title: "t".into(),
            link: "l".into(),
            date,
            body_text: String::new(),
        };
        a.set_news(
            vec![item(d(1, 1)), item(d(6, 1)), item(d(7, 1))],
            Some(d(6, 1)),
        );
        assert_eq!(a.unread_news, 2);
        a.handle_key(ch('n'));
        assert!(matches!(a.popup, Some(Popup::News { idx: 1 })));
    }

    #[test]
    fn l_toggles_log_on_running_and_done() {
        let mut a = running(Stage::Download);
        assert!(!a.log_expanded);
        a.handle_key(ch('l'));
        assert!(a.log_expanded);
        a.handle_key(ch('l'));
        assert!(!a.log_expanded);
        a.screen = Screen::Done(DoneState::default());
        a.handle_key(ch('l'));
        assert!(a.log_expanded);
    }

    #[test]
    fn plan_popup_scrolls_and_resets() {
        let mut a = app_with(&[("a", &[])]);
        a.popup = Some(Popup::Plan {
            install: vec![],
            remove: vec![],
            download_total: 0,
        });
        a.popup_max_scroll.set(8);
        a.handle_key(ch('j'));
        a.handle_key(key(KeyCode::PageDown));
        assert_eq!(a.popup_scroll, 8);
        a.handle_key(ch('k'));
        assert_eq!(a.popup_scroll, 7);
        a.popup_scroll = 0;
        a.popup = None;
        a.handle_key(ch('?'));
        assert_eq!(a.popup_scroll, 0);
    }

    #[test]
    fn events_route_into_run_state() {
        let mut a = running(Stage::Sync);
        a.on_event(Event::Stage {
            stage: Stage::Download,
        });
        a.on_event(Event::Download {
            file: "x".into(),
            done: 5,
            total: 9,
        });
        a.on_event(Event::Log {
            level: nichy_proto::LogLevel::Info,
            line: "hi".into(),
        });
        a.on_event(Event::Plan {
            install: vec![],
            remove: vec![],
            download_total: 9,
        });
        let Screen::Running(rs) = &a.screen else {
            panic!()
        };
        assert_eq!(rs.stage, Stage::Download);
        assert_eq!(rs.downloaded, 5);
        assert_eq!(rs.log.len(), 1);
        assert_eq!(rs.plan.as_ref().map(|p| p.1), Some(9));
        assert!(matches!(a.popup, Some(Popup::Plan { .. })));
    }

    #[test]
    fn finished_ok_goes_to_done_and_records_success() {
        let mut a = running(Stage::Done);
        a.updates[0].info.is_kernel = true;
        a.popup = Some(Popup::Help);
        let up = Planned {
            name: "a".into(),
            old: None,
            new: "2".into(),
            download_size: 1,
        };
        let e = a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![up],
        });
        assert_eq!(
            e,
            Effect::Many(vec![Effect::RecordSuccess, Effect::PostScan])
        );
        assert!(a.popup.is_none());
        let Screen::Done(d) = &a.screen else { panic!() };
        assert!(d.ok && d.kernel_updated);
    }

    #[test]
    fn finished_failure_does_not_record_success() {
        let mut a = running(Stage::Install);
        let e = a.on_event(Event::Finished {
            ok: false,
            error: Some("The helper stopped unexpectedly (exit status 1)".into()),
            upgraded: vec![],
        });
        assert_eq!(e, Effect::None);
        let Screen::Done(d) = &a.screen else { panic!() };
        assert!(!d.ok);
    }

    #[test]
    fn begin_run_resets_screen_and_popup() {
        let mut a = app_with(&[("a", &[])]);
        a.popup = Some(Popup::Help);
        a.begin_run();
        assert!(matches!(a.screen, Screen::Running(_)));
        assert!(a.popup.is_none());
    }

    #[test]
    fn remove_pkgs_warning_text() {
        assert_eq!(
            REMOVE_PKGS_WARNING,
            "Skipping these leaves a partial upgrade, which can break your system."
        );
    }

    // ---- post-update summary ----

    use crate::summary::{ItemKind, ItemState};
    use nichy_core::post::{CacheDry, PostFacts};
    use nichy_proto::PacnewAction;

    fn facts() -> PostFacts {
        PostFacts {
            kernel_reboot: false,
            hook_installed: true,
            pacnew: Ok(vec![]),
            cache: Ok(CacheDry::default()),
            new_orphans: vec![],
        }
    }

    fn done_app(f: PostFacts, services: &[&str]) -> App {
        let mut a = app_with(&[]);
        let mut d = DoneState {
            ok: true,
            ..Default::default()
        };
        d.post.services = Some(services.iter().map(|s| s.to_string()).collect());
        a.screen = Screen::Done(d);
        a.set_post_facts(f);
        a
    }

    fn post(a: &App) -> &crate::summary::PostState {
        let Screen::Done(d) = &a.screen else { panic!() };
        &d.post
    }

    fn select(a: &mut App, kind: ItemKind) {
        let Screen::Done(d) = &mut a.screen else {
            panic!()
        };
        d.post.sel = d.post.items.iter().position(|(k, _)| *k == kind).unwrap();
    }

    #[test]
    fn services_pick_defaults_to_none_and_sends_selected() {
        let mut a = done_app(
            facts(),
            &["a.service", "b.service", "NetworkManager.service"],
        );
        select(&mut a, ItemKind::Services);
        a.handle_key(key(KeyCode::Enter));
        let Some(Popup::ServicesPick { checked, .. }) = &a.popup else {
            panic!()
        };
        assert_eq!(checked, &vec![false, false]);
        // Enter with nothing checked does nothing.
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_some());
        a.handle_key(key(KeyCode::Down));
        a.handle_key(ch(' '));
        let e = a.handle_key(key(KeyCode::Enter));
        assert_eq!(
            e,
            Effect::HelperOp(Request::RestartServices {
                units: vec!["b.service".into()]
            })
        );
        assert!(a.popup.is_none());
        assert_eq!(a.post_op, Some(ItemKind::Services));
        assert_eq!(post(&a).items[0].1, ItemState::Busy);
        // `a` toggles all.
        select(&mut a, ItemKind::Services);
        a.popup = Some(Popup::ServicesPick {
            units: vec!["a.service".into(), "b.service".into()],
            checked: vec![false, false],
            sel: 0,
        });
        a.handle_key(ch('a'));
        let Some(Popup::ServicesPick { checked, .. }) = &a.popup else {
            panic!()
        };
        assert_eq!(checked, &vec![true, true]);
    }

    #[test]
    fn sensitive_pacnew_replace_defaults_to_no() {
        let mut f = facts();
        f.pacnew = Ok(vec![
            "/etc/resolv.conf.pacnew".into(),
            "/etc/foo.conf.pacnew".into(),
        ]);
        let mut a = done_app(f, &[]);
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::PacnewList { sel: 0, .. })));
        assert_eq!(
            a.handle_key(ch('d')),
            Effect::LoadDiff("/etc/resolv.conf.pacnew".into())
        );
        a.set_pacnew_diff("/etc/resolv.conf.pacnew", "diff!".into());
        assert!(matches!(&a.popup, Some(Popup::PacnewList { diff: Some(d), .. }) if d == "diff!"));
        a.handle_key(ch('r'));
        assert!(matches!(
            &a.popup,
            Some(Popup::ConfirmPacnew {
                sensitive: true,
                ..
            })
        ));
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_none());
        // A non-sensitive file defaults to yes.
        a.popup = Some(Popup::PacnewList { sel: 1, diff: None });
        a.handle_key(ch('r'));
        let e = a.handle_key(key(KeyCode::Enter));
        assert_eq!(
            e,
            Effect::HelperOp(Request::Pacnew {
                path: "/etc/foo.conf.pacnew".into(),
                action: PacnewAction::Replace
            })
        );
        assert_eq!(a.post_op, Some(ItemKind::Pacnew));
        // Merge is refused while the op runs.
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        assert_eq!(a.handle_key(ch('m')), Effect::None);
        a.post_op = None;
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        assert_eq!(
            a.handle_key(ch('m')),
            Effect::HelperOp(Request::Pacnew {
                path: "/etc/resolv.conf.pacnew".into(),
                action: PacnewAction::Backup
            })
        );
    }

    fn pacnew_app(paths: &[&str]) -> App {
        let mut f = facts();
        f.pacnew = Ok(paths.iter().map(|s| s.to_string()).collect());
        let mut a = done_app(f, &[]);
        // Test paths don't exist: treat every original as a regular file.
        a.original_probe = |_| OriginalKind::File;
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        a
    }

    #[test]
    fn symlinked_original_is_refused_locally() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.conf");
        let orig = dir.path().join("a.conf");
        std::fs::write(&target, "t").unwrap();
        std::os::unix::fs::symlink(&target, &orig).unwrap();
        let o = orig.to_str().unwrap().to_string();
        let p = format!("{o}.pacnew");
        std::fs::write(&p, "n").unwrap();
        for k in ['m', 'r'] {
            let mut a = pacnew_app(&[&p]);
            // The real check, on the real (temp) file.
            a.original_probe = probe_original;
            assert_eq!(a.handle_key(ch(k)), Effect::None, "{k}");
            assert!(matches!(a.popup, Some(Popup::PacnewList { .. })), "{k}");
            assert_eq!(a.post_op, None, "{k}");
            assert_eq!(
                a.live_toast(std::time::Instant::now()),
                Some(
                    format!(
                        "Refusing to replace {o}: it's a symlink. Delete the .pacnew to keep yours, or edit the file it points to."
                    )
                    .as_str()
                ),
                "{k}"
            );
        }
    }

    #[test]
    fn merge_with_a_missing_original_points_to_replace() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.original_probe = |_| OriginalKind::Missing;
        assert_eq!(a.handle_key(ch('m')), Effect::None);
        assert!(matches!(a.popup, Some(Popup::PacnewList { .. })));
        assert_eq!(a.post_op, None);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("/etc/a doesn't exist yet. Press r to put the new version in place.")
        );
        // r still offers to put it in place.
        a.handle_key(ch('r'));
        assert!(matches!(a.popup, Some(Popup::ConfirmPacnew { .. })));
    }

    #[test]
    fn risky_replace_is_refused_locally() {
        let mut a = pacnew_app(&["/etc/pacman.d/mirrorlist.pacnew"]);
        a.set_pacnew_suggestions(
            [(
                "/etc/pacman.d/mirrorlist.pacnew".to_string(),
                "keep yours: the new version has no active servers, so its repositories would have no mirrors".to_string(),
            )]
            .into(),
        );
        assert_eq!(a.handle_key(ch('r')), Effect::None);
        assert!(matches!(a.popup, Some(Popup::PacnewList { .. })));
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some(
                "Refusing to replace /etc/pacman.d/mirrorlist: the new version has no active servers, so its repositories would have no mirrors. Delete the .pacnew to keep yours, or merge it."
            )
        );
    }

    #[test]
    fn merge_targets_selected_file() {
        let mut a = pacnew_app(&["/etc/a.pacnew", "/etc/b.pacnew"]);
        a.handle_key(ch('j'));
        assert_eq!(
            a.handle_key(ch('m')),
            Effect::HelperOp(Request::Pacnew {
                path: "/etc/b.pacnew".into(),
                action: PacnewAction::Backup
            })
        );
    }

    fn fin(ok: bool, error: Option<&str>) -> Event {
        Event::Finished {
            ok,
            error: error.map(Into::into),
            upgraded: Vec::new(),
        }
    }

    #[test]
    fn merge_waits_for_backup_before_editing() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        // The key only starts the backup: nothing edits yet.
        let e = a.handle_key(ch('m'));
        assert!(matches!(
            e,
            Effect::HelperOp(Request::Pacnew {
                action: PacnewAction::Backup,
                ..
            })
        ));
        assert_eq!(a.post_op, Some(ItemKind::Pacnew));
        // Only the backup's successful end releases the merge.
        assert_eq!(
            a.on_event(fin(true, None)),
            Effect::RunMerge("/etc/a.pacnew".into())
        );
        assert!(post(&a).changed_this_session.contains("/etc/a"));
    }

    #[test]
    fn merge_skipped_when_file_no_longer_pending() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.handle_key(ch('m'));
        let mut f = facts();
        f.pacnew = Ok(vec![]);
        a.set_post_facts(f);
        assert_eq!(a.on_event(fin(true, None)), Effect::PostScan);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("/etc/a.pacnew is no longer pending; nothing to merge.")
        );
    }

    #[test]
    fn failed_backup_without_error_names_the_file() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.handle_key(ch('m'));
        assert_eq!(a.on_event(fin(false, None)), Effect::PostScan);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Couldn't back up /etc/a; nothing was merged.")
        );
    }

    #[test]
    fn keys_on_a_changed_row_explain_themselves() {
        for k in ['d', 'r', 'x', 'm'] {
            let mut a = pacnew_app(&[]);
            post_mut_changed(&mut a, "/etc/a");
            a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
            assert_eq!(a.handle_key(ch(k)), Effect::None, "{k}");
            assert_eq!(
                a.live_toast(std::time::Instant::now()),
                Some("This file was already changed; press u to undo it."),
                "{k}"
            );
        }
    }

    #[test]
    fn failed_backup_does_not_merge() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.handle_key(ch('m'));
        assert_eq!(a.on_event(fin(false, Some("disk full"))), Effect::PostScan);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("The backup failed, so nothing was merged: disk full")
        );
        // The marker is spent: a later op doesn't merge.
        a.post_op = Some(ItemKind::Pacnew);
        assert_eq!(a.on_event(fin(true, None)), Effect::PostScan);
    }

    #[test]
    fn undo_only_for_changed_files() {
        let mut a = pacnew_app(&["/etc/a.pacnew", "/etc/b.pacnew"]);
        assert_eq!(a.handle_key(ch('u')), Effect::None);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Nothing to undo for this file.")
        );
        // A finished Replace marks the file.
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        a.handle_key(ch('r'));
        a.handle_key(key(KeyCode::Enter));
        a.on_event(Event::Finished {
            ok: false,
            error: Some("Replaced /etc/a, but the cleanup failed".into()),
            upgraded: vec![],
        });
        assert!(post(&a).changed_this_session.contains("/etc/a"));
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        assert_eq!(
            a.handle_key(ch('u')),
            Effect::HelperOp(Request::RestoreConfig {
                original: "/etc/a".into()
            })
        );
        // The other file is untouched.
        a.post_op = None;
        a.popup = Some(Popup::PacnewList { sel: 1, diff: None });
        assert_eq!(a.handle_key(ch('u')), Effect::None);
    }

    #[test]
    fn restore_success_toast() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        post_mut_changed(&mut a, "/etc/a");
        a.handle_key(ch('u'));
        a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Restored /etc/a from the backup.")
        );
        assert!(!post(&a).changed_this_session.contains("/etc/a"));
    }

    fn finish_ok(a: &mut App) {
        a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
    }

    #[test]
    fn changed_file_still_pending_is_listed_once() {
        // Merged (so backed up and marked), but the .pacnew is still there.
        let mut a = pacnew_app(&["/etc/a.pacnew", "/etc/b.pacnew"]);
        post_mut_changed(&mut a, "/etc/a");
        post_mut_changed(&mut a, "/etc/c");
        assert_eq!(a.changed_originals(), vec!["/etc/c".to_string()]);
        // Rows: a.pacnew, b.pacnew, then /etc/c only.
        a.handle_key(ch('j'));
        a.handle_key(ch('j'));
        a.handle_key(ch('j'));
        assert!(matches!(a.popup, Some(Popup::PacnewList { sel: 2, .. })));
        // u still works on the pending row of a changed file.
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        assert_eq!(
            a.handle_key(ch('u')),
            Effect::HelperOp(Request::RestoreConfig {
                original: "/etc/a".into()
            })
        );
    }

    #[test]
    fn replace_without_an_original_offers_no_undo() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.handle_key(ch('r'));
        a.handle_key(key(KeyCode::Enter));
        a.on_event(Event::Log {
            level: nichy_proto::LogLevel::Info,
            line: "Put /etc/a.pacnew in place as /etc/a (there was no file to back up).".into(),
        });
        finish_ok(&mut a);
        assert!(!post(&a).changed_this_session.contains("/etc/a"));
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Put /etc/a in place.")
        );
        // The note is spent: the next Replace is marked as usual.
        let mut f = facts();
        f.pacnew = Ok(vec!["/etc/b.pacnew".into()]);
        a.set_post_facts(f);
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        a.handle_key(ch('r'));
        a.handle_key(key(KeyCode::Enter));
        finish_ok(&mut a);
        assert!(post(&a).changed_this_session.contains("/etc/b"));
    }

    #[test]
    fn replace_ok_then_rescan_keeps_undo_reachable() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.handle_key(ch('r'));
        a.handle_key(key(KeyCode::Enter));
        finish_ok(&mut a);
        assert!(post(&a).changed_this_session.contains("/etc/a"));
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("Replaced /etc/a. Press u to undo.")
        );
        // The rescan no longer lists the .pacnew.
        a.popup = Some(Popup::PacnewList { sel: 0, diff: None });
        a.set_post_facts(facts());
        assert!(matches!(a.popup, Some(Popup::PacnewList { sel: 0, .. })));
        assert!(post(&a).items.iter().any(|(k, _)| *k == ItemKind::Pacnew));
        assert_eq!(
            a.handle_key(ch('u')),
            Effect::HelperOp(Request::RestoreConfig {
                original: "/etc/a".into()
            })
        );
        // Closing and reopening the item still works.
        a.post_op = None;
        select(&mut a, ItemKind::Pacnew);
        a.popup = None;
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::PacnewList { .. })));
    }

    #[test]
    fn selection_follows_the_path_across_a_rescan() {
        let mut a = pacnew_app(&["/etc/a.pacnew", "/etc/b.pacnew"]);
        a.handle_key(ch('j'));
        let mut f = facts();
        f.pacnew = Ok(vec!["/etc/b.pacnew".into()]);
        a.set_pacnew_diff("/etc/b.pacnew", "x".into());
        a.set_post_facts(f);
        assert_eq!(
            a.handle_key(ch('d')),
            Effect::LoadDiff("/etc/b.pacnew".into())
        );
        // A gone path clamps.
        let mut f = facts();
        f.pacnew = Ok(vec!["/etc/c.pacnew".into()]);
        a.set_post_facts(f);
        assert!(matches!(a.popup, Some(Popup::PacnewList { sel: 0, .. })));
    }

    #[test]
    fn backup_ok_marks_changed() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.start_op(
            ItemKind::Pacnew,
            Request::Pacnew {
                path: "/etc/a.pacnew".into(),
                action: PacnewAction::Backup,
            },
            String::new(),
        );
        finish_ok(&mut a);
        assert!(post(&a).changed_this_session.contains("/etc/a"));
    }

    #[test]
    fn failed_restore_keeps_it_changed() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        post_mut_changed(&mut a, "/etc/a");
        a.handle_key(ch('u'));
        a.on_event(Event::Finished {
            ok: false,
            error: Some("no backup".into()),
            upgraded: vec![],
        });
        assert!(post(&a).changed_this_session.contains("/etc/a"));
    }

    #[test]
    fn failed_replace_without_replaced_prefix_is_not_changed() {
        let mut a = pacnew_app(&["/etc/a.pacnew"]);
        a.handle_key(ch('r'));
        a.handle_key(key(KeyCode::Enter));
        a.on_event(Event::Finished {
            ok: false,
            error: Some("Refusing".into()),
            upgraded: vec![],
        });
        assert!(post(&a).changed_this_session.is_empty());
    }

    fn post_mut_changed(a: &mut App, orig: &str) {
        let Screen::Done(d) = &mut a.screen else {
            panic!()
        };
        d.post.changed_this_session.insert(orig.into());
    }

    #[test]
    fn cache_confirm_defaults_yes_with_conf_counts() {
        let mut f = facts();
        f.cache = Ok(CacheDry {
            candidates: 3,
            bytes: 9,
        });
        let mut a = done_app(f, &[]);
        a.conf.keep_old = 5;
        a.conf.keep_uninstalled = 1;
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::ConfirmCache)));
        let e = a.handle_key(key(KeyCode::Enter));
        assert_eq!(
            e,
            Effect::HelperOp(Request::CleanCache {
                keep_old: 5,
                keep_uninstalled: 1
            })
        );
        assert_eq!(a.post_op, Some(ItemKind::Cache));
    }

    #[test]
    fn modules_hook_confirm_installs_only_that_package() {
        let mut f = facts();
        f.kernel_reboot = true;
        f.hook_installed = false;
        let mut a = done_app(f, &[]);
        select(&mut a, ItemKind::ModulesHook);
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::ConfirmModulesHook)));
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::HelperOp(Request::InstallPackages {
                names: vec!["kernel-modules-hook".into()]
            })
        );
    }

    #[test]
    fn reboot_defaults_no() {
        let mut f = facts();
        f.kernel_reboot = true;
        let mut a = done_app(f, &[]);
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::ConfirmReboot)));
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_none());
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.handle_key(ch('y')), Effect::Reboot);
    }

    fn facts_with_orphan() -> PostFacts {
        let mut f = facts();
        f.new_orphans = vec!["x".into()];
        f
    }

    #[test]
    fn done_keys_keep_working_with_items() {
        let mut f = facts();
        f.new_orphans = vec!["x".into()];
        let mut a = done_app(f, &[]);
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::CleanupScan);
        assert!(matches!(a.screen, Screen::Cleanup(_)));
        let mut a = done_app(facts_with_orphan(), &[]);
        a.handle_key(ch('l'));
        assert!(a.log_expanded);
        assert_eq!(a.handle_key(ch('q')), Effect::Quit);
        assert_eq!(a.handle_key(ctrl_c()), Effect::Quit);
    }

    #[test]
    fn failed_restart_keeps_item_failed() {
        let mut a = done_app(facts(), &["a.service", "b.service"]);
        a.popup = Some(Popup::ServicesPick {
            units: vec!["a.service".into(), "b.service".into()],
            checked: vec![true, true],
            sel: 0,
        });
        a.handle_key(key(KeyCode::Enter));
        a.on_event(Event::ServiceResult {
            unit: "a.service".into(),
            active: true,
            state: "active".into(),
        });
        a.on_event(Event::ServiceResult {
            unit: "b.service".into(),
            active: false,
            state: "failed".into(),
        });
        let e = a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(e, Effect::PostScan);
        assert!(a.post_op.is_none());
        assert_eq!(
            post(&a).items[0].1,
            ItemState::Failed("1 didn't come back: b.service".into())
        );
        // A rescan keeps the Failed state.
        a.on_event(Event::Services {
            units: vec!["a.service".into(), "b.service".into()],
        });
        assert!(matches!(post(&a).items[0].1, ItemState::Failed(_)));
    }

    #[test]
    fn successful_op_marks_done_and_op_error_marks_failed() {
        let mut f = facts();
        f.cache = Ok(CacheDry {
            candidates: 3,
            bytes: 9,
        });
        let mut a = done_app(f, &[]);
        a.handle_key(key(KeyCode::Enter));
        a.handle_key(key(KeyCode::Enter));
        let e = a.on_event(Event::Finished {
            ok: false,
            error: Some("nope".into()),
            upgraded: vec![],
        });
        assert_eq!(e, Effect::PostScan);
        assert_eq!(post(&a).items[0].1, ItemState::Failed("nope".into()));
        a.handle_key(key(KeyCode::Enter));
        a.handle_key(key(KeyCode::Enter));
        a.post_op_failed("helper died".into());
        assert_eq!(post(&a).items[0].1, ItemState::Failed("helper died".into()));
        assert!(a.post_op.is_none());
    }

    #[test]
    fn upgrade_ok_triggers_post_scan_and_record_success() {
        let mut a = running(Stage::Done);
        let e = a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(
            e,
            Effect::Many(vec![Effect::RecordSuccess, Effect::PostScan])
        );
        let mut b = running(Stage::Install);
        let e = b.on_event(Event::Finished {
            ok: false,
            error: Some("x".into()),
            upgraded: vec![],
        });
        assert_eq!(e, Effect::None);
    }

    #[test]
    fn second_op_is_refused_while_one_runs() {
        let mut f = facts();
        f.cache = Ok(CacheDry {
            candidates: 3,
            bytes: 9,
        });
        f.new_orphans = vec!["x".into()];
        f.kernel_reboot = true;
        let mut a = done_app(f, &[]);
        select(&mut a, ItemKind::Cache);
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::HelperOp(_)
        ));
        select(&mut a, ItemKind::Reboot);
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_none());
        assert_eq!(a.post_op, Some(ItemKind::Cache));
        let now = std::time::Instant::now();
        assert_eq!(
            a.live_toast(now),
            Some("Wait for the current action to finish.")
        );
    }

    #[test]
    fn y_on_sensitive_confirm_sends_the_op() {
        let mut a = done_app(facts(), &[]);
        a.popup = Some(Popup::ConfirmPacnew {
            path: "/etc/fstab.pacnew".into(),
            action: PacnewAction::Replace,
            sensitive: true,
        });
        assert_eq!(
            a.handle_key(ch('y')),
            Effect::HelperOp(Request::Pacnew {
                path: "/etc/fstab.pacnew".into(),
                action: PacnewAction::Replace
            })
        );
    }

    #[test]
    fn enter_on_errored_pacnew_item_does_nothing() {
        let mut f = facts();
        f.pacnew = Err("pacman-contrib isn't installed".into());
        let mut a = done_app(f, &[]);
        assert_eq!(post(&a).items[0].0, ItemKind::Pacnew);
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(a.popup.is_none());
    }

    #[test]
    fn done_messages_are_specific() {
        let mut f = facts();
        f.pacnew = Ok(vec!["/etc/foo.conf.pacnew".into()]);
        let mut a = done_app(f, &[]);
        a.handle_key(key(KeyCode::Enter));
        a.handle_key(ch('r'));
        a.handle_key(key(KeyCode::Enter));
        a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(
            post(&a).items[0].1,
            ItemState::Done("Replaced /etc/foo.conf".into())
        );
        // A restart with no results.
        let mut b = done_app(facts(), &["a.service"]);
        b.popup = Some(Popup::ServicesPick {
            units: vec!["a.service".into()],
            checked: vec![true],
            sel: 0,
        });
        b.handle_key(key(KeyCode::Enter));
        b.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(
            post(&b).items[0].1,
            ItemState::Done("No services needed restarting".into())
        );
    }

    #[test]
    fn services_before_finished_reach_the_summary() {
        // The helper scans right after the upgrade, before its Finished: still Running.
        let mut a = running(Stage::Done);
        a.on_event(Event::Services {
            units: vec!["cups.service".into()],
        });
        a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        a.set_post_facts(facts());
        assert!(
            post(&a).items.iter().any(|(k, _)| *k == ItemKind::Services),
            "{:?}",
            post(&a).items
        );
        assert_eq!(post(&a).restartable(), vec!["cups.service".to_string()]);
    }

    #[test]
    fn rescan_after_restart_keeps_results_and_drops_restarted_units() {
        // Some units left: the restarted one is no longer offered.
        let mut a = done_app(facts(), &["a.service", "b.service"]);
        a.popup = Some(Popup::ServicesPick {
            units: vec!["a.service".into(), "b.service".into()],
            checked: vec![true, false],
            sel: 0,
        });
        a.handle_key(key(KeyCode::Enter));
        a.on_event(Event::ServiceResult {
            unit: "a.service".into(),
            active: true,
            state: "active".into(),
        });
        a.on_event(Event::Services {
            units: vec!["b.service".into()],
        });
        a.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(post(&a).restartable(), vec!["b.service".to_string()]);
        assert_eq!(
            post(&a).items[0],
            (
                ItemKind::Services,
                ItemState::Done("Restarted 1 service(s)".into())
            )
        );
        assert_eq!(post(&a).service_results.len(), 1);
        // Nothing left: the item stays while it has results, and offers nothing.
        let mut b = done_app(facts(), &["a.service"]);
        b.popup = Some(Popup::ServicesPick {
            units: vec!["a.service".into()],
            checked: vec![true],
            sel: 0,
        });
        b.handle_key(key(KeyCode::Enter));
        b.on_event(Event::ServiceResult {
            unit: "a.service".into(),
            active: true,
            state: "active".into(),
        });
        b.on_event(Event::Services { units: vec![] });
        b.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        });
        assert_eq!(
            post(&b).items,
            vec![(
                ItemKind::Services,
                ItemState::Done("Restarted 1 service(s)".into())
            )]
        );
        assert!(post(&b).restartable().is_empty());
        assert_eq!(b.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(b.popup.is_none());
    }

    #[test]
    fn replace_on_an_account_db_is_refused_with_a_toast() {
        let mut f = facts();
        f.pacnew = Ok(vec!["/etc/shadow.pacnew".into()]);
        let mut a = done_app(f, &[]);
        a.handle_key(key(KeyCode::Enter));
        assert!(matches!(a.popup, Some(Popup::PacnewList { .. })));
        assert_eq!(a.handle_key(ch('r')), Effect::None);
        assert!(
            matches!(a.popup, Some(Popup::PacnewList { .. })),
            "{:?}",
            a.popup
        );
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some(
                "Refusing to replace /etc/shadow: it holds your user accounts. Use m to merge it."
            )
        );
        // Delete still asks.
        a.handle_key(ch('x'));
        assert!(matches!(
            a.popup,
            Some(Popup::ConfirmPacnew {
                action: PacnewAction::Remove,
                ..
            })
        ));
    }

    #[test]
    fn pacnew_diff_cleared_when_list_changes() {
        let mut f = facts();
        f.pacnew = Ok(vec!["/etc/a.pacnew".into(), "/etc/b.pacnew".into()]);
        let mut a = done_app(f.clone(), &[]);
        a.popup = Some(Popup::PacnewList {
            sel: 0,
            diff: Some("d".into()),
        });
        a.set_post_facts(f.clone());
        assert!(matches!(
            &a.popup,
            Some(Popup::PacnewList { diff: Some(_), .. })
        ));
        f.pacnew = Ok(vec!["/etc/b.pacnew".into()]);
        a.set_post_facts(f);
        assert!(matches!(
            &a.popup,
            Some(Popup::PacnewList { diff: None, .. })
        ));
    }
}

#[cfg(test)]
mod foreign_tests {
    use super::*;
    use crate::review::ReviewState;
    use crate::run_state::{ForeignStage, StageProg};
    use crate::summary::ItemKind;
    use crate::theme::{Theme, ThemeChoice};
    use nichy_alpm::PkgInfo;
    use nichy_core::aur::{AurInfo, BuildSet, ReviewItem, ReviewKind};
    use nichy_core::foreign::ForeignLists;
    use nichy_core::post::{AurLine, FlatpakLine, FlatpakUpdate, ForeignUpdate};
    use nichy_core::runner::StageLine;
    use std::collections::BTreeMap;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c))
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn upd(name: &str) -> Update {
        Update {
            name: name.into(),
            old: "1".into(),
            new: "2".into(),
            repo: "core".into(),
            download_size: 10,
            info: PkgInfo {
                name: name.into(),
                version: "2".into(),
                desc: String::new(),
                url: None,
                explicit: true,
                required_by: vec![],
                optional_for: vec![],
                installed_size: 1,
                is_kernel: false,
            },
            held: false,
        }
    }
    fn fu(name: &str) -> ForeignUpdate {
        ForeignUpdate {
            name: name.into(),
            old: "1".into(),
            new: "2".into(),
        }
    }
    fn fp(app: &str) -> FlatpakUpdate {
        FlatpakUpdate {
            app: app.into(),
            branch: "stable".into(),
            origin: "flathub".into(),
            old: "1".into(),
            new: "2".into(),
            installation: "system".into(),
        }
    }
    fn info(name: &str) -> AurInfo {
        AurInfo {
            name: name.into(),
            base: name.into(),
            version: "2-1".into(),
            desc: None,
            url: None,
            depends: vec![],
            make_depends: vec![],
            check_depends: vec![],
            maintainer: None,
            last_modified: 0,
        }
    }
    fn ritem(base: &str) -> ReviewItem {
        ReviewItem {
            base: base.into(),
            commit: format!("c-{base}"),
            kind: ReviewKind::Full,
            files: vec![
                ("PKGBUILD".into(), "pkgname=x".into()),
                ("x.install".into(), "post_install() { :; }".into()),
            ],
            warning: None,
        }
    }

    fn app(holds: Holds, repo: &[&str], aur: &[&str], flatpak: &[&str]) -> App {
        let theme = Theme::detect(ThemeChoice::Dark, &|_| None);
        let mut a = App::new(theme, holds);
        a.set_updates(repo.iter().map(|n| upd(n)).collect());
        a.set_foreign(ForeignLists {
            aur: Some(Ok(aur.iter().map(|n| fu(n)).collect())),
            flatpak: Some(Ok(flatpak.iter().map(|n| fp(n)).collect())),
        });
        a
    }
    fn plain(repo: &[&str], aur: &[&str], flatpak: &[&str]) -> App {
        app(Holds::default(), repo, aur, flatpak)
    }
    fn aur_picked(a: &App) -> Vec<bool> {
        a.aur
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .map(|(_, p)| *p)
            .collect()
    }
    fn flatpak_picked(a: &App) -> Vec<bool> {
        a.flatpak
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .map(|(_, p)| *p)
            .collect()
    }
    fn review(a: &App) -> &ReviewState {
        let Screen::Review(r) = &a.screen else {
            panic!("not on the review screen")
        };
        r
    }
    fn select_pkg(a: &mut App, name: &str) {
        let Screen::Review(r) = &mut a.screen else {
            panic!()
        };
        r.sel = r.items.iter().position(|e| e.info.name == name).unwrap();
    }
    fn entry<'a>(a: &'a App, name: &str) -> &'a crate::review::ReviewEntry {
        review(a)
            .items
            .iter()
            .find(|e| e.info.name == name)
            .unwrap()
    }
    fn run(a: &App) -> &RunState {
        let Screen::Running(rs) = &a.screen else {
            panic!("not running")
        };
        rs
    }
    fn to_review(a: &mut App) -> Effect {
        a.handle_key(ch('u'));
        a.handle_key(key(KeyCode::Enter))
    }

    #[test]
    fn sections_and_picking() {
        let mut a = plain(&["r1"], &["aa", "ab"], &["org.x.App"]);
        assert_eq!(
            a.visible(),
            vec![
                Row::Repo(0),
                Row::AurHeader,
                Row::Aur(0),
                Row::Aur(1),
                Row::FlatpakHeader,
                Row::Flatpak(0),
            ]
        );
        assert_eq!(aur_picked(&a), vec![true, true]);
        assert_eq!(flatpak_picked(&a), vec![true]);
        // Down skips the header.
        a.handle_key(ch('j'));
        assert_eq!(a.selected_row(), Some(Row::Aur(0)));
        assert_eq!(a.selected(), None);
        a.handle_key(ch(' '));
        assert_eq!(aur_picked(&a), vec![false, true]);
        a.handle_key(ch(' '));
        assert_eq!(aur_picked(&a), vec![true, true]);
        a.handle_key(ch('j'));
        a.handle_key(ch('j'));
        assert_eq!(a.selected_row(), Some(Row::Flatpak(0)));
        a.handle_key(ch(' '));
        assert_eq!(flatpak_picked(&a), vec![false]);
        // Up skips the flatpak header back to the last AUR row.
        a.handle_key(ch('k'));
        assert_eq!(a.selected_row(), Some(Row::Aur(1)));
        a.handle_key(ch('G'));
        assert_eq!(a.selected_row(), Some(Row::Flatpak(0)));
        a.handle_key(ch('g'));
        assert_eq!(a.selected_row(), Some(Row::Repo(0)));
        assert_eq!(a.selected(), Some(0));
        // Space on a repo row picks nothing: repo packages aren't pickable.
        a.handle_key(ch(' '));
        assert_eq!(aur_picked(&a), vec![true, true]);

        // No repo updates: the first selectable row is past the header, and Up can't
        // land on it.
        let mut b = plain(&[], &["aa"], &[]);
        assert_eq!(b.visible(), vec![Row::AurHeader, Row::Aur(0)]);
        assert_eq!(b.selected_row(), Some(Row::Aur(0)));
        b.handle_key(ch('k'));
        b.handle_key(key(KeyCode::PageUp));
        assert_eq!(b.selected_row(), Some(Row::Aur(0)));

        // A failed check keeps its header (it carries the error); an empty list has none.
        let theme = Theme::detect(ThemeChoice::Dark, &|_| None);
        let mut c = App::new(theme, Holds::default());
        c.set_updates(vec![upd("r1")]);
        c.set_foreign(ForeignLists {
            aur: Some(Err("boom".into())),
            flatpak: Some(Ok(vec![])),
        });
        assert_eq!(c.visible(), vec![Row::Repo(0), Row::AurHeader]);
        c.handle_key(ch('G'));
        assert_eq!(c.selected_row(), Some(Row::Repo(0)));

        // The filter covers every section; a section with no match loses its header.
        let mut d = plain(&["alpha"], &["alpine-aur", "zed"], &["org.alps.App"]);
        d.handle_key(ch('/'));
        for c in "alp".chars() {
            d.handle_key(ch(c));
        }
        d.handle_key(key(KeyCode::Enter));
        assert_eq!(
            d.visible(),
            vec![
                Row::Repo(0),
                Row::AurHeader,
                Row::Aur(0),
                Row::FlatpakHeader,
                Row::Flatpak(0),
            ]
        );
    }

    #[test]
    fn held_aur_unpicked() {
        let mut holds = Holds::default();
        holds.toggle("ab");
        let mut a = app(holds, &["r1"], &["aa", "ab"], &[]);
        assert_eq!(aur_picked(&a), vec![true, false]);
        // Space can't pick a held package.
        a.handle_key(ch('G'));
        assert_eq!(a.selected_row(), Some(Row::Aur(1)));
        a.handle_key(ch(' '));
        assert_eq!(aur_picked(&a), vec![true, false]);
        assert_eq!(
            a.live_toast(std::time::Instant::now()),
            Some("ab is held back. Press h to release it.")
        );
        // `h` holds and unpicks, saved like repo holds.
        a.handle_key(ch('k'));
        assert_eq!(a.selected_row(), Some(Row::Aur(0)));
        assert_eq!(a.handle_key(ch('h')), Effect::SaveHolds);
        assert!(a.holds.held.contains("aa"));
        assert_eq!(aur_picked(&a), vec![false, false]);
        // Unholding saves too; it stays unpicked until picked.
        assert_eq!(a.handle_key(ch('h')), Effect::SaveHolds);
        assert!(!a.holds.held.contains("aa"));
        assert_eq!(aur_picked(&a), vec![false, false]);
        a.handle_key(ch(' '));
        assert_eq!(aur_picked(&a), vec![true, false]);
        // Held AUR names never reach the review.
        assert_eq!(
            to_review(&mut a),
            Effect::PrepareReview {
                generation: 1,
                names: s(&["aa"])
            }
        );
    }

    #[test]
    fn confirm_with_aur_goes_to_review() {
        let mut a = plain(&["r1", "r2"], &["aa", "ab"], &["org.x.App", "org.y.App"]);
        a.handle_key(ch('j'));
        a.handle_key(ch('j'));
        a.handle_key(ch('j'));
        a.handle_key(ch(' ')); // unpick ab
        a.handle_key(ch('u'));
        assert!(matches!(a.popup, Some(Popup::ConfirmUpdate)));
        assert_eq!(
            a.confirm_text(),
            "Update 2 repo packages, 1 AUR, 2 flatpak?"
        );
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::PrepareReview {
                generation: 1,
                names: s(&["aa"])
            }
        );
        assert!(a.popup.is_none());
        assert!(!review(&a).ready);
        // Esc goes back to the list with the picks kept.
        a.handle_key(key(KeyCode::Esc));
        assert!(matches!(a.screen, Screen::Updates));
        assert_eq!(aur_picked(&a), vec![true, false]);

        // No AUR picked: straight to the upgrade, flatpak refs included.
        let mut b = plain(&["r1"], &["aa"], &["org.x.App"]);
        b.handle_key(ch('j'));
        b.handle_key(ch(' '));
        b.handle_key(ch('u'));
        assert_eq!(b.confirm_text(), "Update 1 repo packages, 1 flatpak?");
        assert_eq!(
            b.handle_key(key(KeyCode::Enter)),
            Effect::StartUpgrade {
                ignore: vec![],
                aur: vec![],
                flatpak: s(&["org.x.App//stable"]),
            }
        );
        let rs = run(&b);
        assert!(rs.repo);
        assert!(rs.aur.is_none());
        assert_eq!(rs.flatpak.as_ref().map(|p| p.total), Some(1));

        // Nothing to do anywhere: `u` says so instead of asking.
        let mut c = plain(&[], &["aa"], &[]);
        c.handle_key(ch(' '));
        c.handle_key(ch('u'));
        assert!(c.popup.is_none());
        assert_eq!(
            c.live_toast(std::time::Instant::now()),
            Some("Nothing to update.")
        );
        // A confirm left open with nothing to do: Enter does nothing.
        c.popup = Some(Popup::ConfirmUpdate);
        assert_eq!(c.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(matches!(c.popup, Some(Popup::ConfirmUpdate)));
        assert!(matches!(c.screen, Screen::Updates));
    }

    #[test]
    fn enter_needs_every_decision() {
        let mut a = plain(&[], &["aa", "ab"], &[]);
        to_review(&mut a);
        // Before the build set arrives there is nothing to decide, and nothing starts.
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("aa"), info("ab")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        assert!(review(&a).ready);
        a.set_review_item(a.review_gen, "aa", Ok(ritem("aa")));
        select_pkg(&mut a, "aa");
        a.handle_key(ch('a'));
        assert_eq!(entry(&a, "aa").decision, Some(true));
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(matches!(a.screen, Screen::Review(_)));
        // Material still loading: can't be approved.
        select_pkg(&mut a, "ab");
        a.handle_key(ch('a'));
        assert_eq!(entry(&a, "ab").decision, None);
        // A fetch error: can only be dropped.
        a.set_review_item(a.review_gen, "ab", Err("network down".into()));
        a.handle_key(ch('a'));
        assert_eq!(entry(&a, "ab").decision, None);
        a.handle_key(ch('x'));
        assert_eq!(entry(&a, "ab").decision, Some(false));
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::StartUpgrade {
                ignore: vec![],
                aur: s(&["aa"]),
                flatpak: vec![],
            }
        );
        assert_eq!(a.aur_pins, vec![("aa".to_string(), "c-aa".to_string())]);

        // Everything dropped and nothing else to do: Enter does nothing.
        let mut b = plain(&[], &["aa"], &[]);
        to_review(&mut b);
        b.set_build_set(
            b.review_gen,
            BuildSet {
                targets: vec![info("aa")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        b.handle_key(ch('x'));
        assert_eq!(b.handle_key(key(KeyCode::Enter)), Effect::None);
        assert!(matches!(b.screen, Screen::Review(_)));
    }

    #[test]
    fn review_keys_move_and_scroll() {
        let mut a = plain(&[], &["aa", "ab"], &[]);
        to_review(&mut a);
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("aa"), info("ab")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        a.set_review_item(a.review_gen, "aa", Ok(ritem("aa")));
        a.handle_key(key(KeyCode::Tab));
        assert_eq!(review(&a).file_idx, 1);
        a.handle_key(key(KeyCode::Tab));
        assert_eq!(review(&a).file_idx, 0);
        a.handle_key(key(KeyCode::Left));
        assert_eq!(review(&a).file_idx, 1);
        a.handle_key(ch('j'));
        a.handle_key(key(KeyCode::PageDown));
        assert_eq!(review(&a).scroll, 11);
        a.handle_key(ch('k'));
        assert_eq!(review(&a).scroll, 10);
        // Another package starts at its first file, at the top.
        a.handle_key(key(KeyCode::Down));
        assert_eq!(review(&a).sel, 1);
        assert_eq!((review(&a).file_idx, review(&a).scroll), (0, 0));
        a.handle_key(key(KeyCode::Down));
        assert_eq!(review(&a).sel, 1);
    }

    #[test]
    fn dropping_a_dependency_drops_its_dependents() {
        let mut a = plain(&[], &["app1", "app2"], &[]);
        to_review(&mut a);
        // app1 -> libA -> libB; app2 stands alone.
        let mut needed_by = BTreeMap::new();
        needed_by.insert("libA".to_string(), s(&["app1"]));
        needed_by.insert("libB".to_string(), s(&["libA"]));
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("app1"), info("app2")],
                new_deps: vec![info("libA"), info("libB")],
                needed_by,
                missing: vec![],
            },
        );
        assert!(entry(&a, "libA").is_dep);
        assert_eq!(entry(&a, "libA").needed_by, s(&["app1"]));
        assert!(!entry(&a, "app1").is_dep);
        for n in ["app1", "app2", "libA", "libB"] {
            a.set_review_item(a.review_gen, n, Ok(ritem(n)));
        }
        select_pkg(&mut a, "libB");
        a.handle_key(ch('x'));
        assert_eq!(entry(&a, "libB").decision, Some(false));
        assert_eq!(entry(&a, "libB").reason, None);
        assert_eq!(entry(&a, "libA").decision, Some(false));
        assert_eq!(entry(&a, "libA").reason.as_deref(), Some("needs libB"));
        assert_eq!(entry(&a, "app1").decision, Some(false));
        assert_eq!(entry(&a, "app1").reason.as_deref(), Some("needs libA"));
        assert_eq!(entry(&a, "app2").decision, None);
        // A dependent of a dropped dependency can't be approved on its own.
        select_pkg(&mut a, "app1");
        a.handle_key(ch('a'));
        assert_eq!(entry(&a, "app1").decision, Some(false));
        // Re-approving the dependency approves nothing else.
        select_pkg(&mut a, "libB");
        a.handle_key(ch('a'));
        assert_eq!(entry(&a, "libB").decision, Some(true));
        assert_eq!(entry(&a, "libA").decision, Some(false));
        assert_eq!(entry(&a, "app1").decision, Some(false));
        // Approve all leaves the dropped ones dropped.
        a.handle_key(ch('A'));
        assert_eq!(entry(&a, "app2").decision, Some(true));
        assert_eq!(entry(&a, "libA").decision, Some(false));
        // Once libA is approved again, app1 can be.
        select_pkg(&mut a, "libA");
        a.handle_key(ch('a'));
        select_pkg(&mut a, "app1");
        a.handle_key(ch('a'));
        assert_eq!(entry(&a, "app1").decision, Some(true));
        assert_eq!(entry(&a, "app1").reason, None);
    }

    #[test]
    fn approved_set_reaches_start_upgrade() {
        let mut holds = Holds::default();
        holds.toggle("r2");
        let mut a = app(
            holds,
            &["r1", "r2"],
            &["aa", "gone"],
            &["org.x.App", "org.y.App"],
        );
        a.handle_key(ch('G'));
        a.handle_key(ch(' ')); // unpick org.y.App
        to_review(&mut a);
        let mut needed_by = BTreeMap::new();
        needed_by.insert("libx".to_string(), s(&["aa"]));
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("aa")],
                new_deps: vec![info("libx")],
                needed_by,
                missing: s(&["gone"]),
            },
        );
        // A picked package the AUR no longer has: listed, already dropped.
        let g = entry(&a, "gone");
        assert_eq!(g.decision, Some(false));
        assert_eq!(g.reason.as_deref(), Some("no longer on the AUR"));
        // Approve all only takes loaded material.
        a.set_review_item(a.review_gen, "aa", Ok(ritem("aa")));
        a.handle_key(ch('A'));
        assert_eq!(entry(&a, "aa").decision, Some(true));
        assert_eq!(entry(&a, "libx").decision, None);
        a.set_review_item(a.review_gen, "libx", Ok(ritem("libx")));
        a.handle_key(ch('A'));
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::StartUpgrade {
                ignore: s(&["r2"]),
                aur: s(&["aa", "libx"]),
                flatpak: s(&["org.x.App//stable"]),
            }
        );
        assert_eq!(
            a.aur_pins,
            vec![
                ("aa".to_string(), "c-aa".to_string()),
                ("libx".to_string(), "c-libx".to_string())
            ]
        );
        let rs = run(&a);
        assert!(rs.repo);
        assert_eq!(rs.aur.as_ref().map(|p| p.total), Some(2));
        assert_eq!(rs.flatpak.as_ref().map(|p| p.total), Some(1));
    }

    #[test]
    fn stage_lines_drive_progress() {
        let mut a = plain(&["r1"], &[], &[]);
        a.screen = Screen::Running(RunState::for_run(
            true,
            &s(&["aa", "ab"]),
            &s(&["org.x.App//stable"]),
        ));
        // The repo stage finishing doesn't end the run while foreign stages remain,
        // but its success is recorded at once.
        let fin = Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        };
        assert_eq!(a.on_event(fin), Effect::RecordSuccess);
        assert_eq!(run(&a).pending_foreign(), Some(ForeignStage::Aur));
        a.begin_foreign_stage(ForeignStage::Aur);
        assert_eq!(run(&a).foreign_stage, Some(ForeignStage::Aur));
        let aur = |l: AurLine| StageLine::Aur(l, "line".into());
        a.on_stage_line(aur(AurLine::Building("aa".into())));
        assert_eq!(run(&a).aur.as_ref().unwrap().current.as_deref(), Some("aa"));
        a.on_stage_line(aur(AurLine::Built("aa".into())));
        a.on_stage_line(aur(AurLine::Building("ab".into())));
        a.on_stage_line(aur(AurLine::Built("ab".into())));
        a.on_stage_line(aur(AurLine::Installing("ab".into())));
        assert_eq!(
            a.on_stage_line(StageLine::Done {
                ok: true,
                code: Some(0)
            }),
            Effect::None
        );
        let p: &StageProg = run(&a).aur.as_ref().unwrap();
        assert_eq!(p.done, s(&["aa", "ab"]));
        assert_eq!((p.ok, p.current.clone()), (Some(true), None));
        assert_eq!(run(&a).pending_foreign(), Some(ForeignStage::Flatpak));
        assert_eq!(run(&a).log.back().map(String::as_str), Some("line"));

        a.on_stage_line(StageLine::Flatpak(
            FlatpakLine::Updating("org.x.App".into()),
            "Updating org.x.App".into(),
        ));
        assert_eq!(run(&a).foreign_stage, Some(ForeignStage::Flatpak));
        assert_eq!(ForeignStage::Aur.step(), (5, "building AUR packages"));
        assert_eq!(ForeignStage::Flatpak.step(), (6, "updating flatpaks"));
        // What counts as updated comes from a fresh flatpak check, not the output.
        a.set_flatpak_updated(Some(s(&["org.x.App//stable"])));
        let e = a.on_stage_line(StageLine::Done {
            ok: true,
            code: Some(0),
        });
        // Recorded when the repo stage finished; not again.
        assert_eq!(e, Effect::PostScan);
        let Screen::Done(d) = &a.screen else { panic!() };
        assert!(d.ok);
        assert_eq!(d.aur_failed, None);
        assert_eq!(d.flatpak.as_ref().unwrap().done, s(&["org.x.App//stable"]));
        assert!(!d.post.items.iter().any(|(k, _)| *k == ItemKind::RunParu));

        // No repo stage: the run starts at the foreign stage, and a repo outcome
        // isn't recorded.
        let mut b = plain(&[], &[], &["org.x.App"]);
        b.screen = Screen::Running(RunState::for_run(false, &[], &s(&["org.x.App//stable"])));
        assert_eq!(run(&b).foreign_stage, Some(ForeignStage::Flatpak));
        // A stop request asks to stop the flatpak stage, never a helper Cancel.
        assert_eq!(b.handle_key(ch('q')), Effect::None);
        assert!(matches!(b.popup, Some(Popup::ConfirmStop { .. })));
        b.popup = None;
        assert_eq!(
            b.on_stage_line(StageLine::Done {
                ok: false,
                code: Some(1)
            }),
            Effect::PostScan
        );
        let Screen::Done(d) = &b.screen else { panic!() };
        assert_eq!(d.flatpak.as_ref().unwrap().ok, Some(false));

        // A failed repo stage ends the run at once.
        let mut c = plain(&["r1"], &[], &[]);
        c.screen = Screen::Running(RunState::for_run(true, &s(&["aa"]), &[]));
        c.on_event(Event::Finished {
            ok: false,
            error: Some("boom".into()),
            upgraded: vec![],
        });
        let Screen::Done(d) = &c.screen else { panic!() };
        assert!(!d.ok);
        assert_eq!(d.aur_failed, None);
    }

    #[test]
    fn flatpak_output_never_counts_as_updated() {
        let refs = s(&["org.a//stable", "org.b//stable", "org.c//stable"]);
        let fresh = || {
            let mut a = plain(&[], &[], &[]);
            a.screen = Screen::Running(RunState::for_run(false, &[], &refs));
            for app in ["org.a", "org.b", "org.c"] {
                a.on_stage_line(StageLine::Flatpak(
                    FlatpakLine::Updating(format!("{app}//stable")),
                    format!(" 1. {app} stable u flathub 1 MB"),
                ));
            }
            // Table rows are display only.
            let p = run(&a).flatpak.clone().unwrap();
            assert!(p.done.is_empty(), "{:?}", p.done);
            assert_eq!(p.installed.len(), 3);
            a
        };
        // The fresh check still lists two: only one counts.
        let mut a = fresh();
        a.set_flatpak_updated(Some(s(&["org.a//stable"])));
        a.on_stage_line(StageLine::Done {
            ok: false,
            code: Some(1),
        });
        let Screen::Done(d) = &a.screen else { panic!() };
        let p = d.flatpak.as_ref().unwrap();
        assert_eq!(p.updated, s(&["org.a//stable"]));
        assert_eq!(p.done, s(&["org.a//stable"]));
        // The re-check failed: nothing counts, and the log says so.
        let mut a = fresh();
        a.set_flatpak_updated(None);
        a.on_stage_line(StageLine::Done {
            ok: true,
            code: Some(0),
        });
        let Screen::Done(d) = &a.screen else { panic!() };
        let p = d.flatpak.as_ref().unwrap();
        assert!(p.updated.is_empty() && p.done.is_empty());
        assert!(
            d.log_tail.iter().any(|l| l
                == "Couldn't confirm which flatpaks were updated; they stay listed until the next check."),
            "{:?}",
            d.log_tail
        );
    }

    #[test]
    fn an_unreadable_db_after_the_aur_stage_is_logged() {
        let mut a = plain(&[], &[], &[]);
        a.screen = Screen::Running(RunState::for_run(false, &s(&["aa"]), &[]));
        a.set_aur_targets(s(&["aa"]));
        a.set_aur_updated(None);
        a.on_stage_line(StageLine::Done {
            ok: true,
            code: Some(0),
        });
        let Screen::Done(d) = &a.screen else { panic!() };
        assert!(d.aur.as_ref().unwrap().updated.is_empty());
        assert!(
            d.log_tail.iter().any(|l| l
                == "Couldn't read the package database; AUR updates stay listed until the next check."),
            "{:?}",
            d.log_tail
        );
    }

    #[test]
    fn aur_failure_offers_terminal_handoff() {
        let mut a = plain(&[], &[], &[]);
        a.aur_pins = vec![("aa".into(), "c-aa".into()), ("ab".into(), "c-ab".into())];
        a.screen = Screen::Running(RunState::for_run(false, &s(&["aa", "ab", "dep"]), &[]));
        // paru's targets: the picked packages; `dep` is only built because they need it.
        a.set_aur_targets(s(&["aa", "ab"]));
        let aur = |l: AurLine| StageLine::Aur(l, "x".into());
        a.on_stage_line(aur(AurLine::Building("aa".into())));
        a.on_stage_line(aur(AurLine::Built("aa".into())));
        a.on_stage_line(aur(AurLine::Installing("aa".into())));
        a.on_stage_line(aur(AurLine::Building("ab".into())));
        a.on_stage_line(aur(AurLine::Built("ab".into())));
        // After the stage the local db says only `aa` is at its new version: `ab`
        // was built but never installed.
        a.set_aur_updated(Some(s(&["aa"])));
        assert_eq!(
            a.on_stage_line(StageLine::Done {
                ok: false,
                code: Some(1)
            }),
            Effect::PostScan
        );
        let Screen::Done(d) = &a.screen else { panic!() };
        assert_eq!(d.aur_failed, Some(s(&["ab"])));
        assert_eq!(d.post.items[0].0, ItemKind::RunParu);
        assert_eq!(d.post.run_paru, Some(s(&["ab"])));
        assert_eq!(
            a.handle_key(key(KeyCode::Enter)),
            Effect::RunParuInteractive {
                pkgs: s(&["ab"]),
                pins: vec![("aa".into(), "c-aa".into()), ("ab".into(), "c-ab".into())],
            }
        );

        // Refused before it started (a package changed after review): reported, no hand-off.
        let mut b = plain(&[], &[], &[]);
        b.screen = Screen::Running(RunState::for_run(false, &s(&["aa"]), &[]));
        let msg = "aa changed on the AUR after you reviewed it. Review it again before building.";
        assert_eq!(
            b.foreign_stage_failed(ForeignStage::Aur, msg.into()),
            Effect::PostScan
        );
        let Screen::Done(d) = &b.screen else { panic!() };
        assert_eq!(d.aur_failed, None);
        assert_eq!(d.aur.as_ref().unwrap().error.as_deref(), Some(msg));
        assert!(d.post.items.is_empty());
    }

    /// Pick `a`; `d` is its new dependency; approve `d`, drop `a`. The run carries `d`
    /// as approved, but with no picked target the AUR stage is skipped: an Info note,
    /// not a failure, and no hand-off.
    #[test]
    fn approved_dependency_without_its_target_skips_the_aur_stage() {
        let mut a = plain(&[], &["a"], &[]);
        to_review(&mut a);
        let mut needed_by = BTreeMap::new();
        needed_by.insert("d".to_string(), s(&["a"]));
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("a")],
                new_deps: vec![info("d")],
                needed_by,
                missing: vec![],
            },
        );
        a.set_review_item(a.review_gen, "a", Ok(ritem("a")));
        a.set_review_item(a.review_gen, "d", Ok(ritem("d")));
        select_pkg(&mut a, "d");
        a.handle_key(ch('a'));
        select_pkg(&mut a, "a");
        a.handle_key(ch('x'));
        let Effect::StartUpgrade { aur, .. } = a.handle_key(key(KeyCode::Enter)) else {
            panic!("no run")
        };
        assert_eq!(aur, s(&["d"]));
        assert_eq!(a.picked_aur(), s(&["a"]));
        let msg = "Nothing left to build: every picked AUR package was dropped.";
        a.begin_foreign_stage(ForeignStage::Aur);
        assert_eq!(
            a.foreign_stage_skipped(ForeignStage::Aur, msg.into()),
            Effect::PostScan
        );
        let Screen::Done(d) = &a.screen else { panic!() };
        assert!(d.ok);
        assert_eq!(d.notes, s(&[msg]));
        let p = d.aur.as_ref().unwrap();
        assert_eq!(p.skipped.as_deref(), Some(msg));
        assert_ne!(p.ok, Some(false));
        assert_eq!(d.aur_failed, None);
        assert!(!d.post.items.iter().any(|(k, _)| *k == ItemKind::RunParu));
    }

    #[test]
    fn loaded_material_is_never_replaced() {
        let mut a = plain(&[], &["aa", "ab"], &[]);
        to_review(&mut a);
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("aa"), info("ab")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        a.set_review_item(a.review_gen, "aa", Ok(ritem("aa")));
        select_pkg(&mut a, "aa");
        a.handle_key(ch('a'));
        // A later result with a different commit is ignored: the shown one is pinned.
        let mut moved = ritem("aa");
        moved.commit = "c-moved".into();
        a.set_review_item(a.review_gen, "aa", Ok(moved));
        // So is a later error for an approved entry.
        a.set_review_item(a.review_gen, "aa", Err("network down".into()));
        let e = entry(&a, "aa");
        assert_eq!(e.decision, Some(true));
        assert_eq!(e.item, Some(Ok(ritem("aa"))));
        // An error may be replaced by material, and the user's drop resets.
        a.set_review_item(a.review_gen, "ab", Err("network down".into()));
        select_pkg(&mut a, "ab");
        a.handle_key(ch('x'));
        a.set_review_item(a.review_gen, "ab", Ok(ritem("ab")));
        assert_eq!(entry(&a, "ab").decision, None);
        assert_eq!(entry(&a, "ab").item, Some(Ok(ritem("ab"))));
        a.handle_key(ch('a'));
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(
            a.aur_pins,
            vec![
                ("aa".to_string(), "c-aa".to_string()),
                ("ab".to_string(), "c-ab".to_string())
            ]
        );
    }

    #[test]
    fn stale_review_results_are_ignored() {
        let mut a = plain(&["r1"], &["aa"], &[]);
        to_review(&mut a);
        let old = a.review_gen;
        a.handle_key(key(KeyCode::Esc));
        // Off the review screen: results are dropped.
        a.set_build_set(
            old,
            BuildSet {
                targets: vec![info("aa")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        assert!(matches!(a.screen, Screen::Updates));
        assert_eq!(
            to_review(&mut a),
            Effect::PrepareReview {
                generation: old + 1,
                names: s(&["aa"])
            }
        );
        // The first review's results arrive late: ignored.
        a.set_build_set(
            old,
            BuildSet {
                targets: vec![info("stale")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        assert!(!review(&a).ready);
        a.set_build_set(
            a.review_gen,
            BuildSet {
                targets: vec![info("aa")],
                new_deps: vec![],
                needed_by: BTreeMap::new(),
                missing: vec![],
            },
        );
        a.set_review_item(old, "aa", Ok(ritem("aa")));
        assert_eq!(entry(&a, "aa").item, None);
        a.review_failed(old, "boom".into());
        assert_eq!(review(&a).error, None);
        a.set_review_item(a.review_gen, "aa", Ok(ritem("aa")));
        assert!(entry(&a, "aa").item.is_some());
    }

    #[test]
    fn stray_done_never_closes_the_next_stage() {
        let mut a = plain(&["r1"], &[], &[]);
        a.screen = Screen::Running(RunState::for_run(
            true,
            &s(&["aa"]),
            &s(&["org.x.App//stable"]),
        ));
        let done = |ok| StageLine::Done { ok, code: Some(0) };
        assert_eq!(
            a.on_event(Event::Finished {
                ok: true,
                error: None,
                upgraded: vec![],
            }),
            Effect::RecordSuccess
        );
        // No stage active yet: ignored.
        assert_eq!(a.on_stage_line(done(true)), Effect::None);
        assert_eq!(run(&a).aur.as_ref().unwrap().ok, None);
        a.begin_foreign_stage(ForeignStage::Aur);
        a.on_stage_line(done(false));
        assert_eq!(run(&a).aur.as_ref().unwrap().ok, Some(false));
        assert_eq!(run(&a).foreign_stage, None);
        // A second Done for the closed AUR stage must not end the flatpak stage.
        assert_eq!(a.on_stage_line(done(true)), Effect::None);
        assert_eq!(run(&a).flatpak.as_ref().unwrap().ok, None);
        // Nor when the closed stage is somehow still marked active.
        let Screen::Running(rs) = &mut a.screen else {
            panic!()
        };
        rs.foreign_stage = Some(ForeignStage::Aur);
        assert_eq!(a.on_stage_line(done(true)), Effect::None);
        assert_eq!(run(&a).flatpak.as_ref().unwrap().ok, None);
        assert_eq!(run(&a).aur.as_ref().unwrap().ok, Some(false));
        a.begin_foreign_stage(ForeignStage::Flatpak);
        assert_eq!(a.on_stage_line(done(true)), Effect::PostScan);
    }
}
