//! The libalpm transactions (sysupgrade, install, remove): libalpm callbacks -> Events,
//! errors -> user-facing text.

use std::cell::Cell;
use std::ffi::CStr;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use alpm::{
    Alpm, AnyDownloadEvent, AnyQuestion, CommitData, CommitError, DownloadEvent, DownloadResult,
    PrepareData, PrepareError, Progress, TransFlag,
};
use nichy_alpm::{ConfPaths, open};
use nichy_proto::{Answer, Event, LogLevel, Op, Planned, Request, Stage};

use crate::{CANCELLED, Msg, Out, Phase, Shared, lock, questions};

/// A failed step, with enough detail to explain it to the user.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// The database lock is held by someone else.
    Locked { lockfile: String },
    UnsatisfiedDeps {
        missing: Vec<MissingDep>,
        msg: String,
    },
    ConflictingDeps {
        pairs: Vec<(String, String)>,
        msg: String,
    },
    FileConflicts {
        conflicts: Vec<FileConflict>,
        msg: String,
    },
    /// Anything else: libalpm's own message.
    Other(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MissingDep {
    /// The package that has the dependency.
    pub target: String,
    /// The dependency as written, e.g. `libbar>=2.0`.
    pub dep: String,
    /// Just the name, e.g. `libbar`.
    pub name: String,
    /// Sync packages that would satisfy `dep` (e.g. through `provides`), first per db.
    pub providers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileConflict {
    pub target: String,
    pub file: String,
    /// The other package that owns `file`; None when it is on disk but owned by nothing.
    pub other: Option<String>,
}

/// User-facing text for a failure. `held` is the list of held (ignored) packages.
pub fn describe(err: &Failure, held: &[String]) -> String {
    let lines: Vec<String> = match err {
        Failure::Locked { lockfile } => {
            return format!("Another package manager is running (database locked: {lockfile})");
        }
        Failure::Other(m) => return m.clone(),
        Failure::UnsatisfiedDeps { missing, .. } => missing
            .iter()
            .map(|m| {
                let held_provider = if held.contains(&m.name) {
                    Some(&m.name)
                } else {
                    m.providers.iter().find(|p| held.contains(p))
                };
                if let Some(dep) = held_provider {
                    format!(
                        "{dep} is held back but {pkg} needs it. Release the hold on {dep} (h) and try again.",
                        pkg = m.target
                    )
                } else if held.contains(&m.target) {
                    format!(
                        "{pkg} is held back but needs {dep} (from the update). Release the hold on {pkg} (h) and try again.",
                        pkg = m.target,
                        dep = m.dep
                    )
                } else {
                    format!("{} needs {}, which can't be installed", m.target, m.dep)
                }
            })
            .collect(),
        Failure::ConflictingDeps { pairs, .. } => {
            pairs.iter().map(|(a, b)| format!("{a} and {b} conflict")).collect()
        }
        Failure::FileConflicts { conflicts, .. } => conflicts
            .iter()
            .map(|c| match &c.other {
                Some(o) => format!("{} exists in both {} and {o}", c.file, c.target),
                None => format!("{} already exists on disk (owned by nothing)", c.file),
            })
            .collect(),
    };
    let mut out: Vec<String> = Vec::new();
    for l in lines {
        if !out.contains(&l) {
            out.push(l);
        }
    }
    if out.is_empty() {
        // libalpm gave no detail list; fall back to its message.
        return match err {
            Failure::UnsatisfiedDeps { msg, .. }
            | Failure::ConflictingDeps { msg, .. }
            | Failure::FileConflicts { msg, .. } => msg.clone(),
            _ => unreachable!(),
        };
    }
    out.join("\n")
}

pub(crate) fn alpm_failure(e: alpm::Error, lockfile: &str) -> Failure {
    match e {
        alpm::Error::HandleLock => Failure::Locked {
            lockfile: lockfile.to_string(),
        },
        e => Failure::Other(e.to_string()),
    }
}

/// Fills in which sync packages would satisfy each missing dependency. Each db's package
/// list is searched directly: libalpm's db-level search skips ignored (held) packages.
fn find_providers(alpm: &Alpm, f: &mut Failure) {
    if let Failure::UnsatisfiedDeps { missing, .. } = f {
        for m in missing {
            m.providers = alpm
                .syncdbs()
                .iter()
                .filter_map(|db| {
                    db.pkgs()
                        .find_satisfier(m.dep.as_str())
                        .map(|p| p.name().to_string())
                })
                .collect();
        }
    }
}

fn prepare_failure(e: &PrepareError, lockfile: &str) -> Failure {
    let msg = e.error().to_string();
    match e.data() {
        Some(PrepareData::UnsatisfiedDeps(list)) => Failure::UnsatisfiedDeps {
            missing: list
                .iter()
                .map(|m| MissingDep {
                    target: m.target().to_string(),
                    dep: m.depend().to_string(),
                    name: m.depend().name().to_string(),
                    providers: Vec::new(),
                })
                .collect(),
            msg,
        },
        Some(PrepareData::ConflictingDeps(list)) => Failure::ConflictingDeps {
            pairs: list
                .iter()
                .map(|c| {
                    (
                        c.package1().name().to_string(),
                        c.package2().name().to_string(),
                    )
                })
                .collect(),
            msg,
        },
        Some(PrepareData::PkgInvalidArch(list)) => {
            let names: Vec<&str> = list.iter().map(|p| p.name()).collect();
            Failure::Other(format!("{msg}: {}", names.join(", ")))
        }
        None => alpm_failure(e.error(), lockfile),
    }
}

fn cstr(p: *const std::os::raw::c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

// Never format a CommitError with Debug: alpm 5.0.2 types the FileConflicts list as
// `Conflict` (package conflicts) and Debug would read it as such.
fn commit_failure(e: &CommitError, lockfile: &str) -> Failure {
    let msg = e.error().to_string();
    match e.data() {
        Some(CommitData::FileConflict(list)) => Failure::FileConflicts {
            conflicts: list
                .iter()
                .map(|c| {
                    // SAFETY: for ALPM_ERR_FILE_CONFLICTS libalpm's data list holds
                    // alpm_fileconflict_t pointers; alpm 5.0.2 mislabels them as
                    // `&Conflict`. Read them as what they are.
                    let fc = unsafe {
                        &*(c as *const alpm::Conflict as *const alpm_sys::alpm_fileconflict_t)
                    };
                    let other = cstr(fc.ctarget);
                    FileConflict {
                        target: cstr(fc.target),
                        file: cstr(fc.file),
                        other: (!other.is_empty()).then_some(other),
                    }
                })
                .collect(),
            msg,
        },
        Some(CommitData::PkgInvalid(list)) => {
            let files: Vec<&str> = list.iter().collect();
            Failure::Other(if files.is_empty() {
                msg
            } else {
                format!("{msg}: {}", files.join(", "))
            })
        }
        None => alpm_failure(e.error(), lockfile),
    }
}

/// State the libalpm callbacks share. They all run on the main thread.
struct Cb {
    out: Arc<Out>,
    shared: Arc<Shared>,
    rx: Rc<Receiver<Msg>>,
    ignore: Vec<String>,
    stage: Cell<Option<Stage>>,
    next_question: Cell<u64>,
    stdin_closed: Cell<bool>,
    /// A Cancel/Abort arrived while a question was open (before commit).
    cancelled: Cell<bool>,
}

impl Cb {
    /// Stages only move forward.
    fn stage(&self, s: Stage) {
        if self.stage.get().is_none_or(|c| s > c) {
            self.stage.set(Some(s));
            self.out.send(&Event::Stage { stage: s });
        }
    }

    fn phase(&self) -> Phase {
        lock(&self.shared.gate).phase
    }

    /// Downloads are over; from here on Cancel is refused. Changing the phase under the
    /// gate means a Cancel that is being handled finishes (and exits) before we go on.
    fn enter_install(&self) {
        {
            let mut g = lock(&self.shared.gate);
            match g.phase {
                Phase::Downloading => g.phase = Phase::Committing,
                Phase::Committing => {}
                _ => return,
            }
        }
        self.stage(Stage::Install);
    }

    /// Handles one libalpm event.
    ///
    /// # Safety
    /// `ev` must be the pointer libalpm passed to the event callback.
    unsafe fn on_event(&self, ev: *const alpm_sys::alpm_event_t) {
        use alpm_sys::_alpm_event_type_t::*;
        // alpm 5.0.2's AnyEvent reads the type through `*const alpm_event_t` (8-aligned),
        // but libalpm passes 4-aligned alpm_event_any_t/alpm_event_hook_t for many events;
        // debug builds abort on that. Read the type as a plain u32 and then cast to the
        // struct libalpm actually built for that type.
        let ty = unsafe { std::ptr::read(ev as *const u32) };
        let is = |t: alpm_sys::alpm_event_type_t| ty == t as u32;
        if is(ALPM_EVENT_PKG_RETRIEVE_START) {
            if self.phase() == Phase::Downloading {
                self.stage(Stage::Download);
            }
        } else if is(ALPM_EVENT_INTEGRITY_START)
            || is(ALPM_EVENT_LOAD_START)
            || is(ALPM_EVENT_FILECONFLICTS_START)
            || is(ALPM_EVENT_DISKSPACE_START)
            || is(ALPM_EVENT_TRANSACTION_START)
            || is(ALPM_EVENT_PACKAGE_OPERATION_START)
        {
            self.enter_install();
        } else if is(ALPM_EVENT_HOOK_START) {
            self.enter_install();
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_hook_t) };
            let when = unsafe { std::ptr::read(std::ptr::addr_of!(e.when) as *const u32) };
            if when == alpm_sys::alpm_hook_when_t::ALPM_HOOK_POST_TRANSACTION as u32
                && self.phase() == Phase::Committing
            {
                self.stage(Stage::Hooks);
            }
        } else if is(ALPM_EVENT_HOOK_RUN_START) {
            self.enter_install();
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_hook_run_t) };
            let desc = cstr(e.desc);
            self.out.send(&Event::Hook {
                name: cstr(e.name),
                desc: (!desc.is_empty()).then_some(desc),
                pos: e.position,
                total: e.total,
            });
        } else if is(ALPM_EVENT_SCRIPTLET_INFO) {
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_scriptlet_info_t) };
            self.out.log(LogLevel::Info, cstr(e.line).trim_end());
        } else if is(ALPM_EVENT_PACNEW_CREATED) {
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_pacnew_created_t) };
            self.out.log(
                LogLevel::Warning,
                format!("{f} installed as {f}.pacnew", f = cstr(e.file)),
            );
        } else if is(ALPM_EVENT_PACSAVE_CREATED) {
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_pacsave_created_t) };
            self.out.log(
                LogLevel::Warning,
                format!("{f} saved as {f}.pacsave", f = cstr(e.file)),
            );
        } else if is(ALPM_EVENT_OPTDEP_REMOVAL) {
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_optdep_removal_t) };
            let pkg = cstr(unsafe { alpm_sys::alpm_pkg_get_name(e.pkg) });
            let dep = if e.optdep.is_null() {
                String::new()
            } else {
                cstr(unsafe { (*e.optdep).name })
            };
            self.out
                .log(LogLevel::Info, format!("{pkg} optionally requires {dep}"));
        } else if is(ALPM_EVENT_DATABASE_MISSING) {
            let e = unsafe { &*(ev as *const alpm_sys::alpm_event_database_missing_t) };
            self.out.log(
                LogLevel::Warning,
                format!("database file for '{}' does not exist", cstr(e.dbname)),
            );
        }
    }

    fn on_progress(&self, p: Progress, pkg: &str, percent: i32, howmany: usize, current: usize) {
        let op = match p {
            Progress::AddStart => Op::Install,
            Progress::UpgradeStart => Op::Upgrade,
            Progress::DowngradeStart => Op::Downgrade,
            Progress::ReinstallStart => Op::Reinstall,
            Progress::RemoveStart => Op::Remove,
            Progress::ConflictsStart => Op::Conflicts,
            Progress::DiskspaceStart => Op::DiskSpace,
            Progress::IntegrityStart => Op::Integrity,
            Progress::LoadStart => Op::Load,
            Progress::KeyringStart => Op::Keyring,
        };
        if !matches!(op, Op::Keyring) {
            self.enter_install();
        }
        self.out.send(&Event::Progress {
            op,
            pkg: pkg.to_string(),
            percent: percent.clamp(0, 100) as u8,
            current,
            howmany,
        });
    }

    fn on_download(&self, file: &str, ev: AnyDownloadEvent) {
        let ev = ev.event();
        if self.phase() == Phase::Syncing {
            // Sync dbs: "core.db" (and "core.db.sig", not reported).
            let Some(repo) = file.strip_suffix(".db") else {
                return;
            };
            let (done, total) = match ev {
                DownloadEvent::Init(_) => (0, 0),
                DownloadEvent::Progress(p) => (p.downloaded.max(0) as u64, p.total.max(0) as u64),
                DownloadEvent::Completed(c) if c.result != DownloadResult::Failed => {
                    let t = c.total.max(0) as u64;
                    (t, t)
                }
                _ => return,
            };
            self.out.send(&Event::DbSync {
                repo: repo.to_string(),
                done,
                total,
            });
            return;
        }
        match ev {
            DownloadEvent::Init(_) => self.out.send(&Event::Download {
                file: file.to_string(),
                done: 0,
                total: 0,
            }),
            DownloadEvent::Progress(p) => self.out.send(&Event::Download {
                file: file.to_string(),
                done: p.downloaded.max(0) as u64,
                total: p.total.max(0) as u64,
            }),
            DownloadEvent::Retry(_) => self
                .out
                .log(LogLevel::Warning, format!("Retrying download of {file}")),
            DownloadEvent::Completed(c) => self.out.send(&Event::DownloadDone {
                file: file.to_string(),
                ok: c.result != DownloadResult::Failed,
            }),
        }
    }

    fn on_question(&self, mut q: AnyQuestion) {
        if let alpm::Question::InstallIgnorepkg(x) = q.question() {
            let name = x.pkg().name().to_string();
            if self.ignore.contains(&name) {
                // A hold always holds; the user is never asked.
                questions::apply(&mut q, &Answer::No);
                self.out.log(LogLevel::Info, format!("{name} is held back"));
                return;
            }
        }
        let pq = questions::to_proto(&q);
        let default = questions::default_answer(&pq);
        if self.stdin_closed.get() {
            questions::apply(&mut q, &default);
            return;
        }
        let id = self.next_question.get() + 1;
        self.next_question.set(id);
        self.out.send(&Event::Question { id, q: pq });
        loop {
            match self.rx.recv() {
                Ok(Msg::Req(Request::Answer { id: got, answer })) if got == id => {
                    questions::apply(&mut q, &answer);
                    return;
                }
                Ok(Msg::Req(Request::Abort | Request::Cancel)) => {
                    self.cancelled.set(true);
                    questions::apply(&mut q, &default);
                    return;
                }
                Ok(Msg::Req(other)) => self.out.log(
                    LogLevel::Warning,
                    format!("Ignoring unexpected request: {other:?}"),
                ),
                Ok(Msg::Closed) | Err(_) => {
                    self.stdin_closed.set(true);
                    questions::apply(&mut q, &default);
                    return;
                }
            }
        }
    }
}

unsafe extern "C" fn raw_event_cb(ctx: *mut std::os::raw::c_void, ev: *mut alpm_sys::alpm_event_t) {
    if ctx.is_null() || ev.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cb = unsafe { &*(ctx as *const Cb) };
        unsafe { cb.on_event(ev) };
    }));
}

/// Installs `raw_event_cb` on the handle for as long as it lives; unsets it on drop
/// (declare it after the `Alpm` so it is dropped first).
struct EventCb {
    handle: *mut alpm_sys::alpm_handle_t,
    _cb: Rc<Cb>,
}

impl EventCb {
    fn new(handle: *mut alpm_sys::alpm_handle_t, cb: Rc<Cb>) -> Self {
        let ctx = Rc::as_ptr(&cb) as *mut std::os::raw::c_void;
        unsafe { alpm_sys::alpm_option_set_eventcb(handle, Some(raw_event_cb), ctx) };
        EventCb { handle, _cb: cb }
    }
}

impl Drop for EventCb {
    fn drop(&mut self) {
        unsafe { alpm_sys::alpm_option_set_eventcb(self.handle, None, std::ptr::null_mut()) };
    }
}

/// Publishes the raw handle to the Cancel path for as long as `alpm` lives. Declare it
/// after the `Alpm` so it is dropped (and the pointer cleared) first, also on unwind.
struct Registered<'a>(&'a Shared);

impl<'a> Registered<'a> {
    fn new(shared: &'a Shared, raw: *mut alpm_sys::alpm_handle_t) -> Self {
        lock(&shared.gate).handle = raw;
        Registered(shared)
    }
}

/// alpm 5.0.2 keeps Alpm::as_ptr private; the local db knows its handle.
fn raw_handle(alpm: &Alpm) -> *mut alpm_sys::alpm_handle_t {
    unsafe { alpm_sys::alpm_db_get_handle(alpm.localdb().as_ptr()) }
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        let mut g = lock(&self.0.gate);
        g.phase = Phase::Done;
        g.handle = std::ptr::null_mut();
        g.removing = false;
    }
}

/// The only packages `Kind::Install` will install.
pub const INSTALLABLE: &[&str] = &["kernel-modules-hook"];

/// What a transaction does.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// Full system upgrade, holding back `ignore`.
    SysUpgrade { ignore: Vec<String> },
    /// Install these packages from the sync dbs (each must be in `INSTALLABLE`);
    /// already up-to-date ones are skipped.
    Install { names: Vec<String> },
    /// Remove these installed packages with `pacman -Rns` semantics (RECURSE | NO_SAVE).
    /// Refused if the plan libalpm prepares contains a protected package.
    Remove { names: Vec<String> },
}

/// The message for a package that is asked for by name but isn't in the local db.
pub(crate) fn not_installed(name: &str) -> String {
    format!("{name} isn't installed.")
}

/// User-facing text for a failed removal prepare: libalpm's message, then which
/// installed package needs what is being removed.
fn describe_remove(err: &Failure) -> String {
    match err {
        Failure::UnsatisfiedDeps { missing, msg } => {
            let mut lines = vec![msg.clone()];
            for m in missing {
                let l = format!("{} needs {}", m.target, m.dep);
                if !lines.contains(&l) {
                    lines.push(l);
                }
            }
            lines.join("\n")
        }
        other => describe(other, &[]),
    }
}

/// The first package in `planned` that is protected, given the system's display manager.
pub(crate) fn first_protected<'a>(
    planned: impl IntoIterator<Item = &'a str>,
    dm: Option<&str>,
) -> Option<&'a str> {
    planned
        .into_iter()
        .find(|n| nichy_post::is_protected(n, dm))
}

/// Runs the whole transaction: sync, prepare, Plan, wait for Proceed, commit. Returns
/// the installed/upgraded packages, or the user-facing error. The caller sends `Finished`.
pub fn run_transaction(
    conf: &Path,
    kind: Kind,
    out: &Arc<Out>,
    shared: &Arc<Shared>,
    rx: &Rc<Receiver<Msg>>,
) -> Result<Vec<Planned>, String> {
    // Checked before anything is opened, synced or locked.
    if let Kind::Install { names } = &kind
        && let Some(bad) = names.iter().find(|n| !INSTALLABLE.contains(&n.as_str()))
    {
        return Err(format!(
            "Refusing to install {bad}: only kernel-modules-hook can be installed from here"
        ));
    }
    if let Kind::Remove { names } = &kind {
        nichy_post::check_package_names(names)?;
    }
    let empty = Vec::new();
    let ignore: &[String] = match &kind {
        Kind::SysUpgrade { ignore } => ignore,
        Kind::Install { .. } | Kind::Remove { .. } => &empty,
    };
    let (mut alpm, pconf) = open(&ConfPaths {
        conf: conf.to_path_buf(),
        dbpath_override: None,
    })
    .map_err(|e| format!("{e:#}"))?;
    for name in ignore {
        alpm.add_ignorepkg(name.as_str())
            .map_err(|e| format!("{e}"))?;
    }
    let cb = Rc::new(Cb {
        out: out.clone(),
        shared: shared.clone(),
        rx: rx.clone(),
        ignore: ignore.to_vec(),
        stage: Cell::new(None),
        next_question: Cell::new(0),
        stdin_closed: Cell::new(false),
        cancelled: Cell::new(false),
    });
    alpm.set_log_cb(cb.clone(), |level, msg, cb: &mut Rc<Cb>| {
        let level = if level.contains(alpm::LogLevel::ERROR) {
            LogLevel::Error
        } else if level.contains(alpm::LogLevel::WARNING) {
            LogLevel::Warning
        } else {
            return;
        };
        cb.out.log(level, msg.trim_end());
    });
    let raw = raw_handle(&alpm);
    let _event_cb = EventCb::new(raw, cb.clone());
    alpm.set_progress_cb(
        cb.clone(),
        |p, pkg, pct, howmany, current, cb: &mut Rc<Cb>| {
            cb.on_progress(p, pkg, pct, howmany, current)
        },
    );
    alpm.set_dl_cb(cb.clone(), |file, ev, cb: &mut Rc<Cb>| {
        cb.on_download(file, ev)
    });
    alpm.set_question_cb(cb.clone(), |q, cb: &mut Rc<Cb>| cb.on_question(q));
    // A removal logs what it removes right before committing, once the user has seen and
    // accepted the plan (see prepare_and_commit).
    let action = match &kind {
        Kind::SysUpgrade { .. } => Some("starting full system upgrade\n".to_string()),
        Kind::Install { names } => Some(format!("installing {}\n", names.join(" "))),
        Kind::Remove { .. } => None,
    };
    if let Some(action) = action {
        log_action(&alpm, out, action);
    }
    let lockfile = alpm.lockfile().to_string();
    let _registered = Registered::new(shared, raw);
    lock(&shared.gate).removing = matches!(kind, Kind::Remove { .. });

    // Sync, for the upgrade only. An install uses the dbs as they are (like `pacman -S`):
    // the upgrade before it has just synced them, and syncing without upgrading would
    // make this a partial upgrade (`pacman -Sy pkg`). A removal needs no sync dbs.
    if let Kind::SysUpgrade { .. } = &kind {
        shared.set_phase(Phase::Syncing);
        cb.stage(Stage::Sync);
        let synced = alpm.syncdbs_mut().update(false);
        shared.set_phase(Phase::Preparing);
        synced.map_err(|e| describe(&alpm_failure(e, &lockfile), ignore))?;
    } else {
        shared.set_phase(Phase::Preparing);
    }

    // Prepare.
    cb.stage(Stage::Prepare);
    let flags = match &kind {
        Kind::SysUpgrade { .. } => TransFlag::NONE,
        // An installed, up-to-date package is skipped, not reinstalled.
        Kind::Install { .. } => TransFlag::NEEDED,
        // `pacman -Rns`: unneeded dependencies go too, no .pacsave files.
        Kind::Remove { .. } => TransFlag::RECURSE | TransFlag::NO_SAVE,
    };
    alpm.trans_init(flags)
        .map_err(|e| describe(&alpm_failure(e, &lockfile), ignore))?;
    let res = prepare_and_commit(
        &mut alpm,
        &kind,
        &cb,
        rx,
        ignore,
        &pconf.hold_pkg,
        &lockfile,
    );
    shared.set_phase(Phase::Done);
    if let Err(e) = alpm.trans_release() {
        out.log(
            LogLevel::Warning,
            format!("Releasing the transaction failed: {e}"),
        );
    }
    res
}

fn log_action(alpm: &Alpm, out: &Out, action: String) {
    if let Err(e) = alpm.log_action("cachy-nichy", action) {
        out.log(
            LogLevel::Warning,
            format!("Could not write to the pacman log: {e}"),
        );
    }
}

/// `hold`: pacman.conf's HoldPkg; a removal never takes any of them.
fn prepare_and_commit(
    alpm: &mut Alpm,
    kind: &Kind,
    cb: &Cb,
    rx: &Receiver<Msg>,
    ignore: &[String],
    hold: &[String],
    lockfile: &str,
) -> Result<Vec<Planned>, String> {
    match kind {
        Kind::SysUpgrade { .. } => alpm
            .sync_sysupgrade(false)
            .map_err(|e| describe(&alpm_failure(e, lockfile), ignore))?,
        Kind::Install { names } => {
            for name in names {
                // Exact name, first sync db that has it (like `pacman -S name`).
                let pkg = alpm
                    .syncdbs()
                    .iter()
                    .find_map(|db| db.pkg(name.as_str()).ok())
                    .ok_or_else(|| format!("{name} wasn't found in the repositories"))?;
                alpm.trans_add_pkg(pkg)
                    .map_err(|e| describe(&alpm_failure(e.error, lockfile), ignore))?;
            }
        }
        Kind::Remove { names } => {
            let mut seen: Vec<&str> = Vec::new();
            for name in names {
                if seen.contains(&name.as_str()) {
                    continue;
                }
                seen.push(name);
                // Installed packages only (like `pacman -R name`).
                let pkg = alpm
                    .localdb()
                    .pkg(name.as_str())
                    .map_err(|_| not_installed(name))?;
                alpm.trans_remove_pkg(pkg)
                    .map_err(|e| describe(&alpm_failure(e, lockfile), ignore))?;
            }
        }
    }
    let failed = alpm
        .trans_prepare()
        .err()
        .map(|e| prepare_failure(&e, lockfile));
    if let Some(mut f) = failed {
        if let Kind::Remove { .. } = kind {
            return Err(describe_remove(&f));
        }
        find_providers(alpm, &mut f);
        return Err(describe(&f, ignore));
    }
    if cb.cancelled.get() {
        return Err(CANCELLED.into());
    }
    // The final plan, cascade included, is checked: a protected package never goes, no
    // matter how it got into the plan. The display manager is the one this system
    // actually runs; when that is unknown every known display manager counts.
    if let Kind::Remove { .. } = kind {
        let dm = nichy_alpm::display_manager_package(alpm);
        let planned = alpm.trans_remove();
        if let Some(bad) = first_protected(planned.iter().map(|p| p.name()), dm.as_deref()) {
            return Err(nichy_post::protected_refusal(bad));
        }
        // pacman asks before removing a HoldPkg; we don't remove them at all.
        if let Some(bad) = planned
            .iter()
            .find(|p| nichy_post::is_held_pkg(p.name(), hold))
        {
            return Err(nichy_post::hold_pkg_refusal(bad.name()));
        }
        // A removal never installs anything.
        if !alpm.trans_add().is_empty() {
            return Err("Refusing to remove: the plan would also install packages".into());
        }
    }
    let install: Vec<Planned> = alpm
        .trans_add()
        .iter()
        .map(|p| Planned {
            name: p.name().to_string(),
            old: alpm
                .localdb()
                .pkg(p.name())
                .ok()
                .map(|l| l.version().to_string()),
            new: p.version().to_string(),
            download_size: p.download_size().max(0) as u64,
        })
        .collect();
    let remove: Vec<String> = alpm
        .trans_remove()
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    if install.is_empty() && remove.is_empty() {
        cb.stage(Stage::Done);
        return Ok(vec![]);
    }
    let download_total = install.iter().map(|p| p.download_size).sum();
    cb.out.send(&Event::Plan {
        install: install.clone(),
        remove,
        download_total,
    });

    // Nothing is installed until the user has seen the plan and said Proceed.
    loop {
        match rx.recv() {
            Ok(Msg::Req(Request::Proceed)) => break,
            Ok(Msg::Req(Request::Abort | Request::Cancel)) => return Err(CANCELLED.into()),
            Ok(Msg::Req(other)) => cb.out.log(
                LogLevel::Warning,
                format!("Ignoring unexpected request: {other:?}"),
            ),
            Ok(Msg::Closed) | Err(_) => {
                return Err(match kind {
                    Kind::Remove { .. } => "Input closed before the removal was confirmed",
                    _ => "Input closed before the update was confirmed",
                }
                .into());
            }
        }
    }
    // A removal downloads nothing, so it goes straight to Committing: from here on stops
    // are refused (and the process never exits with packages half removed). An install or
    // upgrade can still be stopped while it downloads.
    let removing = matches!(kind, Kind::Remove { .. });
    begin_commit(&cb.shared, rx, &cb.out, removing, &cb.stdin_closed)?;
    if removing {
        let names: Vec<&str> = alpm.trans_remove().iter().map(|p| p.name()).collect();
        log_action(alpm, &cb.out, format!("removing {}\n", names.join(" ")));
    }
    let committed = alpm.trans_commit();
    cb.shared.set_phase(Phase::Done);
    if let Err(e) = committed {
        return Err(describe(&commit_failure(&e, lockfile), ignore));
    }
    cb.stage(Stage::Done);
    Ok(install)
}

/// Right after Proceed: moves to Committing (a removal) or Downloading, unless a Cancel
/// sent right after Proceed was queued before the phase change; that one is honoured.
///
/// The gate is held across the drain and the phase change. The reader decides about a
/// Cancel (and queues it, while Preparing) under the gate, so every Cancel it forwarded is
/// in the channel by now, and none can be decided in between: a Cancel is either drained
/// here (we cancel, and later stops see Done and stay silent) or comes after Committing
/// (refused, and nothing drains it). Never both "can't stop" and cancelled.
fn begin_commit(
    shared: &Shared,
    rx: &Receiver<Msg>,
    out: &Out,
    removing: bool,
    stdin_closed: &Cell<bool>,
) -> Result<(), String> {
    let mut g = lock(&shared.gate);
    while let Ok(m) = rx.try_recv() {
        match m {
            Msg::Req(Request::Abort | Request::Cancel) => {
                g.phase = Phase::Done;
                return Err(CANCELLED.into());
            }
            Msg::Closed => {
                stdin_closed.set(true);
                break;
            }
            // Same lock order as the reader's stop(): gate, then the writer.
            Msg::Req(other) => out.log(
                LogLevel::Warning,
                format!("Ignoring unexpected request: {other:?}"),
            ),
        }
    }
    g.phase = if removing {
        Phase::Committing
    } else {
        Phase::Downloading
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(phase: Phase) -> Shared {
        Shared {
            gate: std::sync::Mutex::new(crate::Gate {
                phase,
                handle: std::ptr::null_mut(),
                removing: true,
            }),
        }
    }

    #[test]
    fn cancel_drained_at_commit_is_never_also_refused() {
        let cancel = crate::Stop::Request(crate::StopRequest::Cancel);
        let out = crate::Out::new();
        for removing in [true, false] {
            // A Cancel queued while Preparing: the drain cancels, and a stop arriving
            // after it must not log "can't stop" for a removal that isn't happening.
            let shared = gate(Phase::Preparing);
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Msg::Req(Request::Cancel)).unwrap();
            let closed = Cell::new(false);
            assert_eq!(
                begin_commit(&shared, &rx, &out, removing, &closed),
                Err(CANCELLED.into())
            );
            let phase = lock(&shared.gate).phase;
            assert_eq!(crate::refusal(phase, cancel, removing), None, "{phase:?}");
            // Nothing queued: on to the commit, where stops are refused (removal) or
            // still stop the process (downloads).
            let shared = gate(Phase::Preparing);
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Msg::Closed).unwrap();
            assert_eq!(begin_commit(&shared, &rx, &out, removing, &closed), Ok(()));
            assert!(closed.get());
            let want = if removing {
                Phase::Committing
            } else {
                Phase::Downloading
            };
            assert_eq!(lock(&shared.gate).phase, want);
        }
    }

    fn held(h: &[&str]) -> Vec<String> {
        h.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn protected_check_uses_the_real_display_manager() {
        let plan = ["leftover", "gdm", "libfoo"];
        // Unknown display manager: every known one is protected.
        assert_eq!(first_protected(plan, None), Some("gdm"));
        // This system runs sddm: gdm is just a package, sddm is protected.
        assert_eq!(first_protected(plan, Some("sddm")), None);
        assert_eq!(first_protected(["x", "sddm"], Some("sddm")), Some("sddm"));
        assert_eq!(first_protected(["x", "sudo"], Some("sddm")), Some("sudo"));
    }

    #[test]
    fn remove_prepare_failure_keeps_alpm_message() {
        let f = Failure::UnsatisfiedDeps {
            missing: vec![MissingDep {
                target: "app".into(),
                dep: "libbar".into(),
                name: "libbar".into(),
                providers: vec![],
            }],
            msg: "could not satisfy dependencies".into(),
        };
        assert_eq!(
            describe_remove(&f),
            "could not satisfy dependencies\napp needs libbar"
        );
    }

    #[test]
    fn lock_message() {
        let f = Failure::Locked {
            lockfile: "/var/lib/pacman/db.lck".into(),
        };
        assert_eq!(
            describe(&f, &[]),
            "Another package manager is running (database locked: /var/lib/pacman/db.lck)"
        );
    }

    #[test]
    fn unsatisfied_deps_name_holds_and_dedupe() {
        let m = |t: &str, d: &str, n: &str| MissingDep {
            target: t.into(),
            dep: d.into(),
            name: n.into(),
            providers: vec![],
        };
        let f = Failure::UnsatisfiedDeps {
            missing: vec![
                m("app", "libbar>=2.0", "libbar"),
                m("app", "libbar>=2.0", "libbar"),
                m("tool", "libqux=3", "libqux"),
            ],
            msg: "could not satisfy dependencies".into(),
        };
        assert_eq!(
            describe(&f, &held(&["libbar"])),
            "libbar is held back but app needs it. Release the hold on libbar (h) and try again.\n\
             tool needs libqux=3, which can't be installed"
        );
    }

    #[test]
    fn unsatisfied_deps_name_a_held_target_or_provider() {
        let m = |t: &str, d: &str, n: &str, p: &[&str]| MissingDep {
            target: t.into(),
            dep: d.into(),
            name: n.into(),
            providers: held(p),
        };
        let f = Failure::UnsatisfiedDeps {
            missing: vec![
                m("foo", "libbar=1", "libbar", &["libbar"]),
                m("app", "libgl>=2", "libgl", &["other", "mesa"]),
            ],
            msg: "x".into(),
        };
        assert_eq!(
            describe(&f, &held(&["foo", "mesa"])),
            "foo is held back but needs libbar=1 (from the update). \
             Release the hold on foo (h) and try again.\n\
             mesa is held back but app needs it. Release the hold on mesa (h) and try again."
        );
    }

    #[test]
    fn conflicts_and_file_conflicts() {
        let f = Failure::ConflictingDeps {
            pairs: vec![("a".into(), "b".into())],
            msg: "x".into(),
        };
        assert_eq!(describe(&f, &[]), "a and b conflict");
        let f = Failure::FileConflicts {
            conflicts: vec![
                FileConflict {
                    target: "a".into(),
                    file: "/usr/bin/x".into(),
                    other: Some("b".into()),
                },
                FileConflict {
                    target: "a".into(),
                    file: "/usr/bin/y".into(),
                    other: None,
                },
            ],
            msg: "x".into(),
        };
        assert_eq!(
            describe(&f, &[]),
            "/usr/bin/x exists in both a and b\n/usr/bin/y already exists on disk (owned by nothing)"
        );
    }

    #[test]
    fn empty_detail_falls_back_to_alpm_message() {
        let f = Failure::UnsatisfiedDeps {
            missing: vec![],
            msg: "could not satisfy dependencies".into(),
        };
        assert_eq!(describe(&f, &[]), "could not satisfy dependencies");
        assert_eq!(describe(&Failure::Other("boom".into()), &[]), "boom");
    }
}
