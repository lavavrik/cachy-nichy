//! The AUR review model: every package paru will build, its build files, and the
//! user's decision on each. Nothing is built that wasn't approved here.

use nichy_core::aur::{AurInfo, BuildSet, ReviewItem};
use std::cell::Cell;

/// Why a picked package the AUR doesn't know any more is dropped.
pub const MISSING_REASON: &str = "no longer on the AUR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewEntry {
    pub info: AurInfo,
    /// `None` while the build files load.
    pub item: Option<Result<ReviewItem, String>>,
    /// `Some(true)` approved, `Some(false)` dropped, `None` undecided.
    pub decision: Option<bool>,
    /// A new AUR dependency, not one of the picked updates.
    pub is_dep: bool,
    /// The packages in this build that need this one.
    pub needed_by: Vec<String>,
    /// Why it was dropped, when the user didn't drop it directly
    /// (`needs <dep>`, or [`MISSING_REASON`]).
    pub reason: Option<String>,
}

impl ReviewEntry {
    /// The build files loaded and can be approved.
    pub fn loaded(&self) -> Option<&ReviewItem> {
        self.item.as_ref().and_then(|r| r.as_ref().ok())
    }
}

#[derive(Debug, Clone)]
pub struct ReviewState {
    pub items: Vec<ReviewEntry>,
    pub sel: usize,
    /// The file shown for the selected package.
    pub file_idx: usize,
    /// First visible line of that file.
    pub scroll: u16,
    /// Largest useful `scroll`, set by the renderer each frame.
    pub max_scroll: Cell<u16>,
    /// False until the build set arrives.
    pub ready: bool,
    /// Resolving the build set failed.
    pub error: Option<String>,
}

impl Default for ReviewState {
    fn default() -> Self {
        Self::new()
    }
}

impl ReviewState {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            sel: 0,
            file_idx: 0,
            scroll: 0,
            // Unknown until the first frame: don't clamp before then.
            max_scroll: Cell::new(u16::MAX),
            ready: false,
            error: None,
        }
    }

    /// Lists the picked targets, then the new dependencies, then the picks the AUR no
    /// longer has (already dropped).
    pub fn set_build_set(&mut self, bs: BuildSet) {
        let entry = |info: AurInfo, is_dep: bool| ReviewEntry {
            needed_by: bs.needed_by.get(&info.name).cloned().unwrap_or_default(),
            info,
            item: None,
            decision: None,
            is_dep,
            reason: None,
        };
        let mut items: Vec<ReviewEntry> = bs
            .targets
            .iter()
            .cloned()
            .map(|i| entry(i, false))
            .chain(bs.new_deps.iter().cloned().map(|i| entry(i, true)))
            .collect();
        let first_missing = items.len();
        items.extend(bs.missing.iter().map(|name| ReviewEntry {
            info: AurInfo {
                name: name.clone(),
                base: name.clone(),
                version: String::new(),
                desc: None,
                url: None,
                depends: vec![],
                make_depends: vec![],
                check_depends: vec![],
                maintainer: None,
                last_modified: 0,
            },
            item: Some(Err(MISSING_REASON.into())),
            decision: None,
            is_dep: false,
            needed_by: bs.needed_by.get(name).cloned().unwrap_or_default(),
            reason: None,
        }));
        self.items = items;
        for i in first_missing..self.items.len() {
            self.drop_pkg(i);
            self.items[i].reason = Some(MISSING_REASON.into());
        }
        self.ready = true;
        self.error = None;
        self.sel = 0;
        self.file_idx = 0;
        self.scroll = 0;
    }

    /// Stores the build files for every package built from `base`. Loaded material is
    /// never replaced: what the user saw (and may have approved) is what gets built. A
    /// fetch error may be replaced, and the user's own decision then resets.
    pub fn set_item(&mut self, base: &str, r: Result<ReviewItem, String>) {
        for e in self.items.iter_mut().filter(|e| e.info.base == base) {
            match &e.item {
                Some(Ok(_)) => continue,
                // A package the AUR no longer has keeps its reason.
                _ if e.reason.as_deref() == Some(MISSING_REASON) => continue,
                // The user's own decision on the error resets; a drop caused by a
                // dropped dependency stands.
                Some(Err(_)) if e.reason.is_none() => e.decision = None,
                Some(Err(_)) | None => {}
            }
            e.item = Some(r.clone());
        }
    }

    pub fn selected(&self) -> Option<&ReviewEntry> {
        self.items.get(self.sel)
    }

    /// A dropped package that the one at `i` needs.
    fn dropped_dep(&self, i: usize) -> Option<&str> {
        let name = &self.items.get(i)?.info.name;
        self.items
            .iter()
            .find(|d| d.decision == Some(false) && d.needed_by.contains(name))
            .map(|d| d.info.name.as_str())
    }

    /// Approves the package at `i`, or says why it can't be.
    pub fn approve(&mut self, i: usize) -> Result<(), String> {
        let Some(e) = self.items.get(i) else {
            return Ok(());
        };
        let name = &e.info.name;
        match &e.item {
            None => return Err(format!("{name}'s build files are still loading.")),
            Some(Err(_)) => {
                return Err(format!(
                    "{name}'s build files couldn't be fetched, so it can only be dropped."
                ));
            }
            Some(Ok(_)) => {}
        }
        if let Some(dep) = self.dropped_dep(i) {
            return Err(format!("{name} needs {dep}, which is dropped."));
        }
        let e = &mut self.items[i];
        e.decision = Some(true);
        e.reason = None;
        Ok(())
    }

    /// Approves every undecided package whose build files loaded. Dropped ones stay
    /// dropped.
    pub fn approve_all(&mut self) {
        for i in 0..self.items.len() {
            if self.items[i].decision.is_none() && self.items[i].loaded().is_some() {
                // Refusals (a dropped dependency) leave it undecided.
                let _ = self.approve(i);
            }
        }
    }

    /// Drops the package at `i` and, transitively, every package that needs it.
    /// Dependents show `needs <dep>`.
    pub fn drop_pkg(&mut self, i: usize) {
        let Some(e) = self.items.get_mut(i) else {
            return;
        };
        e.decision = Some(false);
        e.reason = None;
        let mut stack = vec![i];
        while let Some(j) = stack.pop() {
            let dep = self.items[j].info.name.clone();
            for n in self.items[j].needed_by.clone() {
                for k in 0..self.items.len() {
                    let d = &mut self.items[k];
                    if d.info.name == n && d.decision != Some(false) {
                        d.decision = Some(false);
                        d.reason = Some(format!("needs {dep}"));
                        stack.push(k);
                    }
                }
            }
        }
    }

    /// The build set arrived and every package is approved or dropped.
    pub fn all_decided(&self) -> bool {
        self.ready && self.items.iter().all(|e| e.decision.is_some())
    }

    /// Approved package names, in list order.
    pub fn approved(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|e| e.decision == Some(true))
            .map(|e| e.info.name.clone())
            .collect()
    }

    /// `(base, reviewed commit)` for each approved package base, once each.
    pub fn pins(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for e in self.items.iter().filter(|e| e.decision == Some(true)) {
            if let Some(it) = e.loaded()
                && !out.iter().any(|(b, _)| *b == it.base)
            {
                out.push((it.base.clone(), it.commit.clone()));
            }
        }
        out
    }

    pub fn move_sel(&mut self, delta: isize) {
        let last = self.items.len().saturating_sub(1);
        let to = self.sel.saturating_add_signed(delta).min(last);
        if to != self.sel {
            self.sel = to;
            self.file_idx = 0;
            self.scroll = 0;
        }
    }

    /// Steps through the selected package's files, wrapping.
    pub fn next_file(&mut self, delta: isize) {
        let n = self
            .selected()
            .and_then(ReviewEntry::loaded)
            .map_or(0, |it| it.files.len());
        if n == 0 {
            return;
        }
        self.file_idx = (self.file_idx as isize + delta).rem_euclid(n as isize) as usize;
        self.scroll = 0;
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let max = i32::from(self.max_scroll.get());
        self.scroll = (i32::from(self.scroll) + delta).clamp(0, max) as u16;
    }
}
