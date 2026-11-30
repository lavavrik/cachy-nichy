//! Data and reducer for the Running and Done screens.

use crate::summary::PostState;
use nichy_core::post::{AurLine, FlatpakLine};
use nichy_core::runner::StageLine;
use nichy_proto::{Event, Op, Planned, Stage};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

const LOG_CAP: usize = 2000;
const TAIL_LEN: usize = 20;
const METER_WINDOW: Duration = Duration::from_secs(3);
/// After an AUR install line, pacman may be mid-transaction for this long: the AUR
/// stage can't be stopped then.
pub const INSTALL_GRACE: Duration = Duration::from_secs(30);
/// Logged when the local db can't be read after the AUR stage.
pub const AUR_DB_UNREADABLE: &str =
    "Couldn't read the package database; AUR updates stay listed until the next check.";
/// Logged when the check after the flatpak stage failed.
pub const FLATPAK_UNCONFIRMED: &str =
    "Couldn't confirm which flatpaks were updated; they stay listed until the next check.";

/// Moving average of download bytes over the last 3 seconds.
#[derive(Debug, Clone, Default)]
pub struct Meter {
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    pub fn record(&mut self, now: Instant, bytes: u64) {
        self.samples.push_back((now, bytes));
        while let Some(&(t, _)) = self.samples.front() {
            if now.saturating_duration_since(t) > METER_WINDOW {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Bytes per second averaged over the 3 s window ending at `now`.
    pub fn rate(&self, now: Instant) -> f64 {
        let total: u64 = self
            .samples
            .iter()
            .filter(|(t, _)| now.saturating_duration_since(*t) <= METER_WINDOW)
            .map(|(_, b)| *b)
            .sum();
        total as f64 / METER_WINDOW.as_secs_f64()
    }
}

#[derive(Debug, Clone)]
pub struct RunState {
    pub stage: Stage,
    pub started: Instant,
    pub dbs: Vec<(String, u64, u64)>,
    pub plan: Option<(Vec<Planned>, u64)>,
    pub downloads: BTreeMap<String, (u64, u64)>,
    pub downloaded: u64,
    pub speed: Meter,
    pub pkgs_done: usize,
    pub pkgs_total: usize,
    pub current: Option<(Op, String, u8)>,
    pub hook: Option<(String, usize, usize)>,
    pub log: VecDeque<String>,
    /// The post-upgrade service scan; it arrives before `Finished`.
    pub services: Option<Vec<String>>,
    /// Whether the repo stage is part of this run (false: nothing from the repos).
    pub repo: bool,
    /// The AUR stage, when this run builds AUR packages.
    pub aur: Option<StageProg>,
    /// The flatpak stage, when this run updates flatpaks.
    pub flatpak: Option<StageProg>,
    /// The foreign stage running now, for the step line.
    pub foreign_stage: Option<ForeignStage>,
    /// The repo stage's `Finished`, held while foreign stages still run.
    pub repo_finished: Option<Event>,
    /// When the AUR stage last printed an install line (pacman may be mid-transaction).
    pub last_install: Option<Instant>,
}

/// The stages that run after the repo upgrade, outside the helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignStage {
    Aur,
    Flatpak,
}

impl ForeignStage {
    /// The 1-based step (of 6) and its label for the step line.
    pub fn step(self) -> (usize, &'static str) {
        match self {
            ForeignStage::Aur => (5, "building AUR packages"),
            ForeignStage::Flatpak => (6, "updating flatpaks"),
        }
    }
}

/// Progress of an AUR or flatpak stage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageProg {
    pub total: usize,
    /// Built AUR packages, or the flatpak refs a fresh check showed updated after the
    /// stage (empty until then).
    pub done: Vec<String>,
    pub current: Option<String>,
    /// `None` until the stage ends.
    pub ok: Option<bool>,
    /// What the stage was asked for: AUR names or flatpak refs.
    pub names: Vec<String>,
    /// AUR packages seen installing, or flatpak refs seen queued or updating in
    /// flatpak's output: progress display only. What counts as updated is `updated`.
    pub installed: Vec<String>,
    /// AUR: paru's targets, the approved packages the user picked. Approved
    /// dependencies are built only because a target needs them.
    pub targets: Vec<String>,
    /// AUR: the packages the local db shows at (or above) their new version once the
    /// stage ended. Flatpak: the picked refs a fresh update check no longer lists.
    /// Empty until then, and when that check failed.
    pub updated: Vec<String>,
    /// Why the stage was refused before it started.
    pub error: Option<String>,
    /// Why the stage was skipped (nothing to do): shown as Info, not a failure.
    /// `ok` is then `Some(true)`.
    pub skipped: Option<String>,
    /// The stage's last output lines.
    pub tail: VecDeque<String>,
    /// Flatpak: flatpak has exited and the fresh check of what was updated runs; the
    /// stage ends when it is done.
    pub checking: bool,
}

impl StageProg {
    fn new(names: &[String]) -> Self {
        Self {
            total: names.len(),
            names: names.to_vec(),
            ..Default::default()
        }
    }

    fn push_done(&mut self, name: String) {
        if !self.done.contains(&name) {
            self.done.push(name);
        }
    }

    fn push_tail(&mut self, line: String) {
        if self.tail.len() >= TAIL_LEN {
            self.tail.pop_front();
        }
        self.tail.push_back(line);
    }
}

impl RunState {
    pub fn new() -> Self {
        Self {
            stage: Stage::Sync,
            started: Instant::now(),
            dbs: Vec::new(),
            plan: None,
            downloads: BTreeMap::new(),
            downloaded: 0,
            speed: Meter::default(),
            pkgs_done: 0,
            pkgs_total: 0,
            current: None,
            hook: None,
            log: VecDeque::new(),
            services: None,
            repo: true,
            aur: None,
            flatpak: None,
            foreign_stage: None,
            repo_finished: None,
            last_install: None,
        }
    }

    /// A run of the repo stage (when `repo`), then the AUR and flatpak stages for
    /// the non-empty lists. Without a repo stage it starts at the first foreign stage.
    pub fn for_run(repo: bool, aur: &[String], flatpak: &[String]) -> Self {
        let mut rs = Self::new();
        rs.repo = repo;
        rs.aur = (!aur.is_empty()).then(|| StageProg::new(aur));
        rs.flatpak = (!flatpak.is_empty()).then(|| StageProg::new(flatpak));
        if !repo {
            // No helper runs: nothing to cancel, and the repo steps count as passed.
            // The first foreign stage is the active one from the start.
            rs.stage = Stage::Done;
            rs.foreign_stage = rs.pending_foreign();
        }
        rs
    }

    /// What the "can't stop" popup says: the stage running now decides.
    pub fn cant_stop_text(&self) -> String {
        match self.foreign_stage {
            Some(ForeignStage::Aur) => {
                "Can't stop now: AUR packages are being built. Wait for this step to finish.".into()
            }
            Some(ForeignStage::Flatpak) => {
                "Can't stop now: flatpaks are being updated. Wait for this step to finish.".into()
            }
            None => crate::app::CANT_STOP_MESSAGE.into(),
        }
    }

    /// True while the AUR stage may be inside a pacman transaction: an install line
    /// came less than [`INSTALL_GRACE`] before `now`.
    pub fn installing_recently(&self, now: Instant) -> bool {
        self.foreign_stage == Some(ForeignStage::Aur)
            && self
                .last_install
                .is_some_and(|t| now.saturating_duration_since(t) < INSTALL_GRACE)
    }

    pub fn prog(&self, s: ForeignStage) -> Option<&StageProg> {
        match s {
            ForeignStage::Aur => self.aur.as_ref(),
            ForeignStage::Flatpak => self.flatpak.as_ref(),
        }
    }

    pub fn prog_mut(&mut self, s: ForeignStage) -> Option<&mut StageProg> {
        match s {
            ForeignStage::Aur => self.aur.as_mut(),
            ForeignStage::Flatpak => self.flatpak.as_mut(),
        }
    }

    /// The next foreign stage of this run that hasn't ended, in run order.
    pub fn pending_foreign(&self) -> Option<ForeignStage> {
        [ForeignStage::Aur, ForeignStage::Flatpak]
            .into_iter()
            .find(|s| self.prog(*s).is_some_and(|p| p.ok.is_none()))
    }

    fn push_log(&mut self, line: String) {
        if self.log.len() >= LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }

    /// Applies one line of the AUR or flatpak stage. Returns true when it ended the stage.
    pub fn apply_stage_line(&mut self, l: StageLine) -> bool {
        match l {
            StageLine::Aur(line, text) => {
                self.foreign_stage = Some(ForeignStage::Aur);
                self.push_log(text.clone());
                if let Some(p) = &mut self.aur {
                    p.push_tail(text);
                    match line {
                        AurLine::Building(n) => p.current = Some(n),
                        AurLine::Installing(n) => {
                            self.last_install = Some(Instant::now());
                            if !p.installed.contains(&n) {
                                p.installed.push(n.clone());
                            }
                            p.current = Some(n);
                        }
                        AurLine::Built(n) => {
                            p.push_done(n);
                            p.current = None;
                        }
                        AurLine::Other => {}
                    }
                }
                false
            }
            StageLine::Flatpak(line, text) => {
                self.foreign_stage = Some(ForeignStage::Flatpak);
                self.push_log(text.clone());
                if let Some(p) = &mut self.flatpak {
                    p.push_tail(text);
                    // Display only: a ref named in the output may still fail.
                    if let FlatpakLine::Updating(r) = line {
                        if !p.installed.contains(&r) {
                            p.installed.push(r.clone());
                        }
                        p.current = Some(r);
                    }
                }
                false
            }
            StageLine::Done { ok, .. } => {
                // Only the active stage closes, once: a stray Done must never end the
                // next pending stage.
                let Some(s) = self.foreign_stage else {
                    return false;
                };
                if self.prog(s).is_none_or(|p| p.ok.is_some()) {
                    return false;
                }
                self.foreign_stage = None;
                if let Some(p) = self.prog_mut(s) {
                    p.current = None;
                    p.ok = Some(ok);
                }
                true
            }
        }
    }

    /// See [`crate::app::App::set_aur_updated`].
    pub fn set_aur_updated(&mut self, updated: Option<Vec<String>>) {
        match updated {
            Some(v) => {
                if let Some(p) = &mut self.aur {
                    p.updated = v;
                }
            }
            None => self.push_log(AUR_DB_UNREADABLE.into()),
        }
    }

    /// See [`crate::app::App::set_flatpak_updated`].
    pub fn set_flatpak_updated(&mut self, updated: Option<Vec<String>>) {
        match updated {
            Some(v) => {
                if let Some(p) = &mut self.flatpak {
                    p.done = v.clone();
                    p.updated = v;
                }
            }
            None => self.push_log(FLATPAK_UNCONFIRMED.into()),
        }
        if let Some(p) = &mut self.flatpak {
            p.checking = false;
        }
    }

    /// Ends a foreign stage that was refused before it started.
    pub fn refuse_stage(&mut self, s: ForeignStage, msg: String) {
        if let Some(p) = self.prog_mut(s) {
            p.ok = Some(false);
            p.current = None;
            p.error = Some(msg.clone());
        }
        self.push_log(msg);
        if self.foreign_stage == Some(s) {
            self.foreign_stage = None;
        }
    }

    /// Ends a foreign stage that has nothing to do; not a failure.
    pub fn skip_stage(&mut self, s: ForeignStage, msg: String) {
        if let Some(p) = self.prog_mut(s) {
            p.ok = Some(true);
            p.current = None;
            p.skipped = Some(msg.clone());
        }
        self.push_log(msg);
        if self.foreign_stage == Some(s) {
            self.foreign_stage = None;
        }
    }

    /// True once the repo stage (if any) and every foreign stage have ended.
    pub fn all_done(&self) -> bool {
        (!self.repo || self.repo_finished.is_some()) && self.pending_foreign().is_none()
    }
}

impl RunState {
    pub fn apply(&mut self, e: &Event) {
        self.apply_at(e, Instant::now());
    }

    pub fn apply_at(&mut self, e: &Event, now: Instant) {
        match e {
            Event::Stage { stage } => self.stage = *stage,
            Event::DbSync { repo, done, total } => {
                if let Some(d) = self.dbs.iter_mut().find(|d| d.0 == *repo) {
                    d.1 = *done;
                    d.2 = *total;
                } else {
                    self.dbs.push((repo.clone(), *done, *total));
                }
            }
            Event::Plan {
                install,
                download_total,
                ..
            } => {
                self.plan = Some((install.clone(), *download_total));
            }
            Event::Download { file, done, total } => {
                let prev = self
                    .downloads
                    .insert(file.clone(), (*done, *total))
                    .map_or(0, |p| p.0);
                self.speed.record(now, done.saturating_sub(prev));
                self.downloaded = self.downloads.values().map(|d| d.0).sum();
            }
            Event::DownloadDone { file, ok } => {
                if *ok {
                    if let Some(d) = self.downloads.get_mut(file)
                        && d.1 > d.0
                    {
                        self.speed.record(now, d.1 - d.0);
                        d.0 = d.1;
                    }
                    self.downloaded = self.downloads.values().map(|d| d.0).sum();
                }
            }
            Event::Progress {
                op,
                pkg,
                percent,
                current,
                howmany,
            } => {
                self.current = Some((op.clone(), pkg.clone(), *percent));
                // Checks (conflicts, integrity, keys, …) count their own steps: only
                // package operations move the package count.
                if matches!(
                    op,
                    Op::Install | Op::Upgrade | Op::Downgrade | Op::Reinstall | Op::Remove
                ) {
                    self.pkgs_total = *howmany;
                    self.pkgs_done = if *percent >= 100 {
                        *current
                    } else {
                        current.saturating_sub(1)
                    };
                }
            }
            // The stage comes only from `Stage` events: the helper sends `Hooks` for
            // PostTransaction hooks; PreTransaction hooks run within Install.
            Event::Hook {
                name, pos, total, ..
            } => {
                self.hook = Some((name.clone(), *pos, *total));
            }
            Event::Log { line, .. } => self.push_log(line.clone()),
            Event::Hello { .. } | Event::Question { .. } | Event::Finished { .. } => {}
            Event::Services { units } => self.services = Some(units.clone()),
            // Restart results only come on the Done screen (routed by `App::on_event`).
            Event::ServiceResult { .. } => {}
        }
    }
}

/// Builds the Done state from a `Finished` event. `kernels` holds the names of kernel packages.
pub fn finish(rs: &RunState, e: &Event, kernels: &BTreeSet<String>) -> DoneState {
    let (ok, error, upgraded) = match e {
        Event::Finished {
            ok,
            error,
            upgraded,
        } => (*ok, error.clone(), upgraded.clone()),
        _ => (
            false,
            Some("Unexpected end of update".to_string()),
            Vec::new(),
        ),
    };
    let kernel_updated = upgraded.iter().any(|p| kernels.contains(&p.name));
    let skip = rs.log.len().saturating_sub(TAIL_LEN);
    let aur_failed = rs.aur.as_ref().and_then(aur_handoff);
    let mut post = PostState {
        services: rs.services.clone(),
        run_paru: aur_failed.clone(),
        ..Default::default()
    };
    post.rebuild_items();
    DoneState {
        ok,
        error,
        upgraded,
        kernel_updated,
        log_tail: rs.log.iter().skip(skip).cloned().collect(),
        post,
        aur_failed,
        aur: rs.aur.clone(),
        flatpak: rs.flatpak.clone(),
        aur_pins: Vec::new(),
        notes: [&rs.aur, &rs.flatpak]
            .into_iter()
            .filter_map(|p| p.as_ref().and_then(|p| p.skipped.clone()))
            .collect(),
    }
}

/// The packages to finish in the terminal after paru failed: the picked targets the
/// local db doesn't show updated. None when paru didn't fail, when the stage was
/// refused before it started (they must be reviewed again), or when every target is
/// updated.
fn aur_handoff(p: &StageProg) -> Option<Vec<String>> {
    if p.ok != Some(false) || p.error.is_some() {
        return None;
    }
    let rest: Vec<String> = p
        .targets
        .iter()
        .filter(|n| !p.updated.contains(n))
        .cloned()
        .collect();
    (!rest.is_empty()).then_some(rest)
}

impl Default for RunState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default)]
pub struct DoneState {
    pub ok: bool,
    pub error: Option<String>,
    pub upgraded: Vec<Planned>,
    pub kernel_updated: bool,
    pub log_tail: Vec<String>,
    pub post: PostState,
    /// Set when paru failed: the packages the summary offers to finish in the terminal.
    pub aur_failed: Option<Vec<String>>,
    /// How the AUR and flatpak stages ended, when they were part of the run.
    pub aur: Option<StageProg>,
    pub flatpak: Option<StageProg>,
    /// `(base, reviewed commit)` of the run's approved AUR packages, for re-verifying
    /// before the terminal hand-off.
    pub aur_pins: Vec<(String, String)>,
    /// Informational lines under the result (a skipped stage, say).
    pub notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use nichy_proto::LogLevel;

    fn dl(file: &str, done: u64, total: u64) -> Event {
        Event::Download {
            file: file.into(),
            done,
            total,
        }
    }
    fn planned(name: &str) -> Planned {
        Planned {
            name: name.into(),
            old: Some("1".into()),
            new: "2".into(),
            download_size: 1,
        }
    }
    fn log(n: usize) -> Event {
        Event::Log {
            level: LogLevel::Info,
            line: format!("line {n}"),
        }
    }

    #[test]
    fn download_progress_accumulates() {
        let mut rs = RunState::new();
        rs.apply(&dl("a", 10, 100));
        rs.apply(&dl("b", 5, 50));
        rs.apply(&dl("a", 40, 100));
        assert_eq!(rs.downloaded, 45);
        rs.apply(&Event::DownloadDone {
            file: "b".into(),
            ok: true,
        });
        assert_eq!(rs.downloaded, 90);
    }

    #[test]
    fn meter_averages_over_three_seconds() {
        let t0 = Instant::now();
        let mut m = Meter::default();
        m.record(t0, 3000);
        assert_eq!(m.rate(t0 + Duration::from_secs(1)), 1000.0);
        m.record(t0 + Duration::from_secs(5), 600);
        assert_eq!(m.rate(t0 + Duration::from_secs(5)), 200.0);
    }

    #[test]
    fn install_progress_tracks_current_and_count() {
        let mut rs = RunState::new();
        let p = |percent, current| Event::Progress {
            op: Op::Upgrade,
            pkg: "foo".into(),
            percent,
            current,
            howmany: 5,
        };
        rs.apply(&p(40, 2));
        assert_eq!(rs.current, Some((Op::Upgrade, "foo".into(), 40)));
        assert_eq!((rs.pkgs_done, rs.pkgs_total), (1, 5));
        rs.apply(&p(100, 2));
        assert_eq!(rs.pkgs_done, 2);
    }

    #[test]
    fn only_stage_events_set_the_stage() {
        let mut rs = RunState::new();
        rs.apply(&Event::Stage {
            stage: Stage::Install,
        });
        // A PreTransaction hook runs during Install: the hook shows, the stage stays.
        rs.apply(&Event::Hook {
            name: "systemd".into(),
            desc: None,
            pos: 2,
            total: 9,
        });
        assert_eq!(rs.stage, Stage::Install);
        assert_eq!(rs.hook, Some(("systemd".into(), 2, 9)));
        rs.apply(&Event::Stage {
            stage: Stage::Hooks,
        });
        assert_eq!(rs.stage, Stage::Hooks);
    }

    #[test]
    fn only_package_ops_count_packages() {
        let mut rs = RunState::new();
        let p = |op, percent, current, howmany| Event::Progress {
            op,
            pkg: "foo".into(),
            percent,
            current,
            howmany,
        };
        rs.apply(&p(Op::Upgrade, 40, 2, 5));
        assert_eq!((rs.pkgs_done, rs.pkgs_total), (1, 5));
        // Integrity (and other checks) count their own steps, not packages.
        rs.apply(&p(Op::Integrity, 100, 7, 7));
        assert_eq!((rs.pkgs_done, rs.pkgs_total), (1, 5));
        assert_eq!(rs.current, Some((Op::Integrity, "foo".into(), 100)));
        rs.apply(&p(Op::Remove, 100, 3, 5));
        assert_eq!((rs.pkgs_done, rs.pkgs_total), (3, 5));
    }

    #[test]
    fn stage_dbsync_plan_and_log_cap() {
        let mut rs = RunState::new();
        rs.apply(&Event::Stage {
            stage: Stage::Prepare,
        });
        assert_eq!(rs.stage, Stage::Prepare);
        rs.apply(&Event::DbSync {
            repo: "core".into(),
            done: 1,
            total: 4,
        });
        rs.apply(&Event::DbSync {
            repo: "core".into(),
            done: 4,
            total: 4,
        });
        assert_eq!(rs.dbs, vec![("core".to_string(), 4, 4)]);
        rs.apply(&Event::Plan {
            install: vec![planned("a")],
            remove: vec![],
            download_total: 7,
        });
        assert_eq!(rs.plan.as_ref().map(|p| (p.0.len(), p.1)), Some((1, 7)));
        for i in 0..2005 {
            rs.apply(&log(i));
        }
        assert_eq!(rs.log.len(), 2000);
        assert_eq!(rs.log.back().unwrap(), "line 2004");
    }

    #[test]
    fn helper_exit_without_finished_is_failure() {
        let mut rs = RunState::new();
        for i in 0..30 {
            rs.apply(&log(i));
        }
        let e = Event::Finished {
            ok: false,
            error: Some("The helper stopped unexpectedly (exit status 1)".into()),
            upgraded: vec![],
        };
        let d = finish(&rs, &e, &BTreeSet::new());
        assert!(!d.ok);
        assert!(
            d.error
                .unwrap()
                .starts_with("The helper stopped unexpectedly")
        );
        assert_eq!(d.log_tail.len(), 20);
        assert_eq!(d.log_tail[0], "line 10");
        assert_eq!(d.log_tail[19], "line 29");
    }

    #[test]
    fn kernel_upgrade_sets_flag() {
        let rs = RunState::new();
        let kernels: BTreeSet<String> = ["linux-cachyos".to_string()].into();
        let fin = |names: &[&str]| Event::Finished {
            ok: true,
            error: None,
            upgraded: names.iter().map(|n| planned(n)).collect(),
        };
        assert!(finish(&rs, &fin(&["bash", "linux-cachyos"]), &kernels).kernel_updated);
        assert!(!finish(&rs, &fin(&["bash"]), &kernels).kernel_updated);
    }

    #[test]
    fn aur_installs_are_recorded_by_pkgname() {
        use nichy_core::post::AurLine;
        let mut rs = RunState::for_run(false, &["foo-lib".to_string()], &[]);
        let line = |l: AurLine, t: &str| StageLine::Aur(l, t.to_string());
        rs.apply_stage_line(line(
            AurLine::Building("foo".into()),
            "==> Making package: foo",
        ));
        rs.apply_stage_line(line(
            AurLine::Built("foo".into()),
            "==> Finished making: foo",
        ));
        assert!(
            rs.aur.as_ref().unwrap().installed.is_empty(),
            "built is not installed"
        );
        rs.apply_stage_line(line(
            AurLine::Installing("foo-lib".into()),
            "(1/1) installing foo-lib",
        ));
        rs.apply_stage_line(line(
            AurLine::Installing("foo-lib".into()),
            "(1/1) installing foo-lib",
        ));
        assert_eq!(
            rs.aur.as_ref().unwrap().installed,
            vec!["foo-lib".to_string()]
        );
    }
}
