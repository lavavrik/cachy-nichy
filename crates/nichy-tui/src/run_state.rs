//! Data for the Running and Done screens. Logic lands in Task 10.

use nichy_proto::{Op, Planned, Stage};
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

/// Download speed meter (filled in by Task 10).
#[derive(Debug, Clone, Default)]
pub struct Meter {}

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
        }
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
}
