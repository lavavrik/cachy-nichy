//! Pure application state: keys and events in, `Effect`s out. No I/O, no terminal.

use crate::run_state::{DoneState, RunState, finish};
use crate::split::Split;
use crate::summary::{ItemKind, ItemState};
use crate::theme::Theme;
use chrono::NaiveDate;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use nichy_alpm::Update;
use nichy_core::holds::Holds;
use nichy_core::news::{self, NewsItem};
use nichy_core::post::{
    ArchUpdateConf, PostFacts, account_db_refusal, is_account_db, is_sensitive_config,
};
use nichy_proto::{Answer, Event, PacnewAction, Planned, Question, Request, Stage};
use std::collections::BTreeSet;

/// Warning shown in the RemovePkgs question popup.
pub const REMOVE_PKGS_WARNING: &str =
    "Skipping these leaves a partial upgrade, which can break your system.";

/// Shown in the CantStop popup; the same text as the helper's refusal log line.
pub const CANT_STOP_MESSAGE: &str = nichy_proto::CANT_STOP;

#[derive(Debug, Clone)]
pub enum Screen {
    Checking,
    CheckFailed(String),
    Updates,
    Running(RunState),
    Done(DoneState),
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
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    None,
    Quit,
    Recheck,
    StartUpgrade {
        ignore: Vec<String>,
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
    /// Run `pacdiff` over every pending `.pacnew` in the terminal.
    MergePacnew,
    /// Read the diff between a `.pacnew` and its original.
    LoadDiff(String),
    Many(Vec<Effect>),
}

#[derive(Debug, Clone)]
pub struct App {
    pub screen: Screen,
    pub popup: Option<Popup>,
    pub updates: Vec<Update>,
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
    }

    pub fn set_news(&mut self, items: Vec<NewsItem>, last_update_run: Option<NaiveDate>) {
        self.unread_news = news::unread(&items, last_update_run).len();
        self.news = items;
        self.last_update_run = last_update_run;
    }

    /// Indexes into `updates` that pass the filter.
    pub fn visible(&self) -> Vec<usize> {
        let needle = self.filter.as_deref().unwrap_or("").to_lowercase();
        self.updates
            .iter()
            .enumerate()
            .filter(|(_, u)| needle.is_empty() || u.name.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect()
    }

    /// Index into `updates` of the selected row.
    pub fn selected(&self) -> Option<usize> {
        self.visible().get(self.sel).copied()
    }

    fn clamp_sel(&mut self) {
        let n = self.visible().len();
        self.sel = self.sel.min(n.saturating_sub(1));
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
        let before = popup_id(&self.popup);
        let e = self.handle_key_inner(k);
        if popup_id(&self.popup) != before {
            self.popup_scroll = 0;
        }
        e
    }

    fn handle_key_inner(&mut self, k: KeyEvent) -> Effect {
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
                return if stage >= Stage::Install {
                    self.popup = Some(Popup::CantStop);
                    Effect::None
                } else {
                    Effect::Send(Request::Cancel)
                };
            }
        }
        if self.popup.is_some() {
            return self.popup_key(k);
        }
        if ctrl_c {
            return Effect::Quit;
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

    fn act_on_item(&mut self) -> Effect {
        if self.post_op.is_some() {
            return self.busy_toast();
        }
        let Some(p) = self.post() else {
            return Effect::None;
        };
        let Some((kind, _)) = p.items.get(p.sel) else {
            return Effect::None;
        };
        let facts_ok = |f: fn(&PostFacts) -> bool| p.facts.as_ref().is_some_and(f);
        self.popup = match kind {
            ItemKind::Reboot => Some(Popup::ConfirmReboot),
            ItemKind::Services => {
                let units = p.restartable();
                (!units.is_empty()).then(|| Popup::ServicesPick {
                    checked: vec![false; units.len()],
                    units,
                    sel: 0,
                })
            }
            ItemKind::Pacnew => facts_ok(|f| f.pacnew.as_ref().is_ok_and(|v| !v.is_empty()))
                .then_some(Popup::PacnewList { sel: 0, diff: None }),
            ItemKind::Cache => facts_ok(|f| f.cache.is_ok()).then_some(Popup::ConfirmCache),
            ItemKind::ModulesHook => Some(Popup::ConfirmModulesHook),
            ItemKind::Orphans => None,
        };
        Effect::None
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
        let n = self.visible().len();
        let last = n.saturating_sub(1);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1).min(last),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(10),
            KeyCode::PageDown => self.sel = (self.sel + 10).min(last),
            KeyCode::Char('g') | KeyCode::Home => self.sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.sel = last,
            KeyCode::Char('u') => {
                if !self.updates.is_empty() {
                    self.popup = Some(Popup::ConfirmUpdate);
                }
            }
            KeyCode::Char('h') => {
                if let Some(i) = self.selected() {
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
            }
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

    fn toggle_hold(&mut self, i: usize) -> Effect {
        let name = self.updates[i].name.clone();
        let held = self.holds.toggle(&name);
        self.updates[i].held = held;
        Effect::SaveHolds
    }

    fn popup_key(&mut self, k: KeyEvent) -> Effect {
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
                    self.popup = None;
                    self.screen = Screen::Running(RunState::new());
                    return Effect::StartUpgrade {
                        ignore: self.ignore_list(),
                    };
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
                        let last = paths.len().saturating_sub(1);
                        self.popup = Some(Popup::PacnewList {
                            sel: (sel + 1).min(last),
                            diff: None,
                        });
                    }
                    KeyCode::Char('d') => {
                        if let Some(path) = cur {
                            return Effect::LoadDiff(path);
                        }
                    }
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
                        }
                    }
                    KeyCode::Char('m') => {
                        if self.post_op.is_some() {
                            self.popup = None;
                            return self.busy_toast();
                        }
                        self.popup = None;
                        return Effect::MergePacnew;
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
            Event::Finished { ok, error, .. }
                if self.post_op.is_some() && self.post().is_some() =>
            {
                return self.finish_post_op(ok, error);
            }
            Event::Finished { ok, .. } => {
                let kernels: BTreeSet<String> = self
                    .updates
                    .iter()
                    .filter(|u| u.info.is_kernel)
                    .map(|u| u.name.clone())
                    .collect();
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
            Event::Log { line, .. } => {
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

    /// The helper finished a post-update operation: mark its item and rescan.
    fn finish_post_op(&mut self, ok: bool, error: Option<String>) -> Effect {
        let Some(kind) = self.post_op.take() else {
            return Effect::None;
        };
        let done = std::mem::take(&mut self.post_op_done);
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
        Effect::PostScan
    }

    /// Stores the post-update facts and rebuilds the items; a no-op unless on the Done screen.
    pub fn set_post_facts(&mut self, f: PostFacts) {
        let old_paths = self.pacnew_paths();
        if let Some(p) = self.post_mut() {
            p.facts = Some(f);
            p.rebuild_items();
        }
        let new_paths = self.pacnew_paths();
        let n = new_paths.len();
        let changed = old_paths != new_paths;
        match &mut self.popup {
            Some(Popup::PacnewList { .. }) if n == 0 => self.popup = None,
            Some(Popup::PacnewList { sel, diff }) => {
                *sel = (*sel).min(n - 1);
                if changed {
                    *diff = None;
                }
            }
            _ => {}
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
        if let Some(kind) = self.post_op.take()
            && let Some(p) = self.post_mut()
        {
            p.set_state(kind, ItemState::Failed(msg));
        }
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
    pub fn begin_run(&mut self) {
        self.screen = Screen::Running(RunState::new());
        self.popup = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Theme, ThemeChoice};
    use nichy_alpm::PkgInfo;
    use nichy_proto::LogLevel;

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
                ignore: vec!["b".into(), "zz-no-update".into()]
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
        assert_eq!(a.visible(), vec![0, 3]);
        assert_eq!(a.sel, 1);
        a.handle_key(ch('i'));
        assert_eq!(a.visible(), vec![3]);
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
        assert_eq!(a.handle_key(ch('m')), Effect::MergePacnew);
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

    #[test]
    fn done_keys_keep_working_with_items() {
        let mut f = facts();
        f.new_orphans = vec!["x".into()];
        let mut a = done_app(f, &[]);
        assert_eq!(a.handle_key(key(KeyCode::Enter)), Effect::None);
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
                "Refusing to replace /etc/shadow: it holds your user accounts. Use m to merge it with pacdiff."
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
