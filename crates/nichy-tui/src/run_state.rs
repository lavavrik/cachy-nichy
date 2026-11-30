//! Data and reducer for the Running and Done screens.

use crate::summary::PostState;
use nichy_proto::{Event, Op, Planned, Stage};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

const LOG_CAP: usize = 2000;
const TAIL_LEN: usize = 20;
const METER_WINDOW: Duration = Duration::from_secs(3);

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
        }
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
            Event::Log { line, .. } => {
                if self.log.len() >= LOG_CAP {
                    self.log.pop_front();
                }
                self.log.push_back(line.clone());
            }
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
    let mut post = PostState {
        services: rs.services.clone(),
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
    }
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
}
