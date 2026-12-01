//! cachy-nichy-helper: runs the full system upgrade (or installs kernel-modules-hook, or
//! removes packages) through libalpm as root, and the post-update operations (service
//! restarts, cache cleanup, .pacnew files, install reasons).
//!
//! Protocol: JSON lines (nichy-proto). Events go to stdout, requests come from stdin.
//! The alpm handle lives on the main thread; a reader thread forwards requests over a
//! channel and handles Cancel itself (see `cancel`).

mod ops;
mod questions;
mod txn;

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

use nichy_proto::{
    CANT_STOP, CANT_STOP_REMOVE, Event, LogLevel, PROTO_VERSION, Planned, Request, read_line,
    write_line,
};

pub(crate) const CANCELLED: &str = "Cancelled";

/// Logged for a refused Cancel or signal during a post-update operation (installs log
/// `CANT_STOP`).
pub(crate) const OP_CANT_STOP: &str = "Can't stop now: this step is already running.";

/// Locks, ignoring poisoning: a panic elsewhere must not stop us reporting `Finished`.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The single stdout writer. `Finished` goes out at most once, whoever sends it.
pub(crate) struct Out {
    inner: Mutex<OutInner>,
}

struct OutInner {
    w: std::io::Stdout,
    finished: bool,
}

impl Out {
    fn new() -> Self {
        Out {
            inner: Mutex::new(OutInner {
                w: std::io::stdout(),
                finished: false,
            }),
        }
    }

    /// Write errors (the TUI went away) are ignored: the transaction must still run to a
    /// safe end.
    pub(crate) fn send(&self, e: &Event) {
        let mut g = lock(&self.inner);
        let _ = write_line(&mut g.w, e);
    }

    pub(crate) fn log(&self, level: LogLevel, line: impl Into<String>) {
        self.send(&Event::Log {
            level,
            line: line.into(),
        });
    }

    /// Sends `Finished` unless it was already sent. Returns whether this call sent it.
    pub(crate) fn finish(&self, ok: bool, error: Option<String>, upgraded: Vec<Planned>) -> bool {
        let mut g = lock(&self.inner);
        if g.finished {
            return false;
        }
        g.finished = true;
        let _ = write_line(
            &mut g.w,
            &Event::Finished {
                ok,
                error,
                upgraded,
            },
        );
        true
    }
}

/// Where the main thread is, as far as Cancel is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// Waiting for the first request; Cancel is forwarded to the main thread.
    Idle,
    /// Downloading sync dbs. Cancel stops the process (like Ctrl-C in `pacman -Sy`).
    Syncing,
    /// Running the read-only service scan (ScanServices). Cancel stops the process, as
    /// in Syncing; nothing on the system changes.
    Scanning,
    /// trans_init/prepare and waiting for Proceed; Cancel is forwarded (= Abort).
    Preparing,
    /// Inside trans_commit, before anything is checked or installed. Cancel stops the
    /// process; nothing on the system has changed yet.
    Downloading,
    /// Inside trans_commit after the downloads: integrity checks, hooks, installing.
    /// Cancel is refused.
    Committing,
    /// Restarting services, cleaning the cache or replacing/removing a .pacnew. Cancel is
    /// refused, as in Committing.
    Operating,
    /// The transaction is over (or being released). Cancel is ignored.
    Done,
}

pub(crate) struct Gate {
    pub(crate) phase: Phase,
    /// The libalpm handle, set while the handle exists (cleared before it is freed).
    pub(crate) handle: *mut alpm_sys::alpm_handle_t,
    /// The transaction removes packages (changes the Committing refusal text).
    pub(crate) removing: bool,
}

// The pointer is only used under the mutex, and only for alpm_unlock right before _exit.
unsafe impl Send for Gate {}

/// State shared with the stdin reader. The main thread changes `phase` only while holding
/// the lock, and the reader holds the lock across its whole Cancel decision, so the main
/// thread can never move from Downloading into Committing while a Cancel is being acted on.
pub(crate) struct Shared {
    pub(crate) gate: Mutex<Gate>,
}

impl Shared {
    pub(crate) fn set_phase(&self, p: Phase) {
        lock(&self.gate).phase = p;
    }
}

pub(crate) enum Msg {
    Req(Request),
    /// stdin reached EOF or failed.
    Closed,
}

fn reader(out: Arc<Out>, shared: Arc<Shared>, tx: Sender<Msg>) {
    use std::io::BufRead;
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match read_line::<Request>(&line) {
            Err(e) => out.log(
                LogLevel::Warning,
                format!("Ignoring malformed request: {e}"),
            ),
            Ok(Request::Cancel) => stop(&out, &shared, &tx, Stop::Request(StopRequest::Cancel)),
            Ok(Request::Abort) => stop(&out, &shared, &tx, Stop::Request(StopRequest::Abort)),
            Ok(r) => {
                if tx.send(Msg::Req(r)).is_err() {
                    return;
                }
            }
        }
    }
    let _ = tx.send(Msg::Closed);
}

/// What asked us to stop.
#[derive(Clone, Copy)]
enum Stop {
    /// Cancel or Abort from the TUI.
    Request(StopRequest),
    /// SIGHUP/SIGINT/SIGTERM/SIGQUIT (sudo forwards these to us).
    Signal(i32),
}

/// `Request` is not `Copy`; the two variants that can stop us.
#[derive(Clone, Copy)]
enum StopRequest {
    Cancel,
    Abort,
}

/// Cancel/Abort/stop signal. Where the main thread is blocked inside libalpm (sync db or
/// package downloads) it cannot be told to stop: libalpm's alpm_trans_interrupt only works
/// once packages are being installed (STATE_COMMITTING), which is exactly when stopping is
/// unsafe. So, like pacman's Ctrl-C handler, we drop the db lock and exit. Nothing has been
/// installed at that point; partial downloads stay in the cache as `.part` files.
fn stop(out: &Out, shared: &Shared, tx: &Sender<Msg>, why: Stop) {
    let g = lock(&shared.gate);
    match g.phase {
        Phase::Syncing | Phase::Scanning | Phase::Downloading => {
            out.finish(false, Some(CANCELLED.into()), vec![]);
            if !g.handle.is_null() {
                // Only removes the lock file if this handle holds it (lockfd >= 0).
                //
                // Race (Syncing only): alpm_db_update takes the lock on the main thread
                // while we read lockfd here without synchronisation. If we land between
                // libalpm creating db.lck (open O_CREAT|O_EXCL) and storing the fd, we see
                // -1 and leave a stale db.lck behind; the next run then reports "Another
                // package manager is running" and the user removes it, exactly as after a
                // pacman crash. The window is a few instructions wide, nothing is
                // installed, and libalpm offers no way to ask whether the lock is held
                // other than lockfd, so we accept it. In Downloading the lock was taken by
                // trans_init long before, so there is no race.
                unsafe { alpm_sys::alpm_unlock(g.handle) };
            }
            // Keep holding the gate: the main thread must not reach the install phase.
            unsafe { libc::_exit(1) }
        }
        Phase::Committing | Phase::Operating | Phase::Done => {
            if let Some(line) = refusal(g.phase, why, g.removing) {
                out.log(LogLevel::Warning, line);
            }
        }
        Phase::Idle | Phase::Preparing => {
            let r = match why {
                Stop::Request(StopRequest::Abort) => Request::Abort,
                _ => Request::Cancel,
            };
            let _ = tx.send(Msg::Req(r));
        }
    }
}

/// What to log when a stop is refused in `phase` (None: ignored silently or not refused).
/// `removing`: the transaction removes packages.
fn refusal(phase: Phase, why: Stop, removing: bool) -> Option<String> {
    match (phase, why) {
        (Phase::Committing, _) if removing => Some(CANT_STOP_REMOVE.into()),
        (Phase::Committing, Stop::Request(_)) => Some(CANT_STOP.into()),
        (Phase::Committing, Stop::Signal(sig)) => Some(format!(
            "Ignoring signal {sig}: packages are being installed."
        )),
        (Phase::Operating, _) => Some(OP_CANT_STOP.into()),
        _ => None,
    }
}

/// Write end of the self-pipe the signal handler writes to (-1 until set up).
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

/// Async-signal-safe: one write(2) of the signal number, errno preserved.
extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            let saved = *libc::__errno_location();
            let b = sig as u8;
            let _ = libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
            *libc::__errno_location() = saved;
        }
    }
}

/// sudo forwards SIGHUP/SIGINT/SIGTERM/SIGQUIT; the default action would kill us in the
/// middle of trans_commit (half-upgraded system, stale db.lck). Catch them with a handler
/// (not SIG_IGN: ignored signals survive exec into hooks and scriptlets, handlers are reset)
/// and let a thread treat them like Cancel: stop during sync/downloads, ignore while
/// installing.
fn install_signal_handlers(out: Arc<Out>, shared: Arc<Shared>, tx: Sender<Msg>) {
    let mut fds = [0 as libc::c_int; 2];
    // Without the pipe the handler does nothing, but we still never die from these.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
        unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) };
        SIGNAL_PIPE.store(fds[1], Ordering::Relaxed);
        let rd = fds[0];
        std::thread::spawn(move || {
            loop {
                let mut b = 0u8;
                let n = unsafe { libc::read(rd, &mut b as *mut u8 as *mut libc::c_void, 1) };
                if n == 1 {
                    stop(&out, &shared, &tx, Stop::Signal(b as i32));
                } else if n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                } else {
                    return;
                }
            }
        });
    }
    for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

fn parse_args() -> Result<PathBuf, String> {
    let mut conf = PathBuf::from("/etc/pacman.conf");
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--config") => {
                conf = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or("--config needs a path")?;
            }
            _ => return Err(format!("unknown argument: {}", a.to_string_lossy())),
        }
    }
    // A pacman.conf picks RootDir, DBPath and HookDir: as root, another config would let
    // whoever can start the helper run arbitrary hooks. Only debug builds allow it.
    if !cfg!(debug_assertions)
        && unsafe { libc::geteuid() } == 0
        && conf != std::path::Path::new("/etc/pacman.conf")
    {
        return Err("--config is not allowed when running as root".into());
    }
    Ok(conf)
}

/// Waits for the request that decides what this run does. Cancel/Abort before it, or
/// stdin closing, end the run (with `Finished`) and return None.
fn first_request(out: &Out, rx: &Receiver<Msg>) -> Option<Request> {
    loop {
        match rx.recv() {
            Ok(Msg::Req(Request::Abort | Request::Cancel)) => {
                out.finish(false, Some(CANCELLED.into()), vec![]);
                return None;
            }
            Ok(Msg::Req(
                r @ (Request::SysUpgrade { .. }
                | Request::InstallPackages { .. }
                | Request::ScanServices
                | Request::RestartServices { .. }
                | Request::CleanCache { .. }
                | Request::Pacnew { .. }
                | Request::RestoreConfig { .. }
                | Request::RemovePackages { .. }
                | Request::SetReason { .. }),
            )) => return Some(r),
            Ok(Msg::Req(other)) => out.log(
                LogLevel::Warning,
                format!("Ignoring unexpected request: {other:?}"),
            ),
            Ok(Msg::Closed) | Err(_) => {
                out.finish(
                    false,
                    Some("Input closed before an update was requested".into()),
                    vec![],
                );
                return None;
            }
        }
    }
}

fn run(conf: &std::path::Path, out: &Arc<Out>, shared: &Arc<Shared>, rx: Receiver<Msg>) -> bool {
    let Some(req) = first_request(out, &rx) else {
        return false;
    };
    let rx = Rc::new(rx);
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| match req {
        Request::SysUpgrade { ignore } => {
            let up =
                txn::run_transaction(conf, txn::Kind::SysUpgrade { ignore }, out, shared, &rx)?;
            shared.set_phase(Phase::Done);
            post_upgrade_scan(out);
            Ok(up)
        }
        Request::InstallPackages { names } => {
            let done = txn::run_transaction(conf, txn::Kind::Install { names }, out, shared, &rx)?;
            shared.set_phase(Phase::Done);
            if done.iter().any(|p| p.name == "kernel-modules-hook") {
                post_install_enable(out);
            }
            Ok(done)
        }
        Request::RemovePackages { names } => {
            nichy_post::check_package_names(&names)?;
            txn::run_transaction(conf, txn::Kind::Remove { names }, out, shared, &rx)?;
            shared.set_phase(Phase::Done);
            Ok(vec![])
        }
        other => post_op(conf, other, out, shared, &rx).map(|()| vec![]),
    }));
    shared.set_phase(Phase::Done);
    let (ok, error, upgraded) = match res {
        Ok(Ok(up)) => (true, None, up),
        Ok(Err(msg)) => (false, Some(msg), vec![]),
        Err(_) => (
            false,
            Some("Internal error in cachy-nichy-helper".into()),
            vec![],
        ),
    };
    // If a Cancel already reported Finished, the process is exiting; report failure.
    out.finish(ok, error, upgraded) && ok
}

/// After a successful upgrade: which services now run outdated code. Needs root
/// (checkservices reads every process's maps), so it is skipped otherwise. A failed scan
/// doesn't fail the upgrade. Runs in phase Done: the upgrade is over, nothing to cancel.
fn post_upgrade_scan(out: &Out) {
    if unsafe { libc::geteuid() } != 0 {
        out.log(LogLevel::Info, "service scan skipped (not root)");
        return;
    }
    match ops::scan_services(&ops::RealSys) {
        Ok(units) => out.send(&Event::Services { units }),
        Err(e) => out.log(LogLevel::Warning, format!("Service scan failed: {e}")),
    }
}

/// After kernel-modules-hook was installed: enable its cleanup unit. Changes the real
/// system, so only as root; a failure doesn't fail the install. Runs in phase Done.
fn post_install_enable(out: &Out) {
    if unsafe { libc::geteuid() } != 0 {
        out.log(
            LogLevel::Info,
            "enabling linux-modules-cleanup.service skipped (not root)",
        );
        return;
    }
    ops::enable_modules_cleanup(&ops::RealSys, &|e: Event| out.send(&e));
}

/// Runs a post-update operation. ScanServices only reads, so Cancel and signals stop it
/// (phase Scanning). The others change the system and can't be interrupted halfway, so
/// they run in phase Operating, where stop requests are refused.
fn post_op(
    conf: &std::path::Path,
    req: Request,
    out: &Out,
    shared: &Shared,
    rx: &Receiver<Msg>,
) -> Result<(), String> {
    let sys = ops::RealSys;
    let emit = |e: Event| out.send(&e);
    if let Request::ScanServices = req {
        shared.set_phase(Phase::Scanning);
        // A Cancel that arrived while we were still Idle was queued, not acted on.
        while let Ok(m) = rx.try_recv() {
            if let Msg::Req(Request::Cancel | Request::Abort) = m {
                return Err(CANCELLED.into());
            }
        }
        let units = ops::scan_services(&sys)?;
        // Holding the gate while leaving Scanning: a racing Cancel either already exited
        // the process or will now be ignored, never both reported and ignored.
        shared.set_phase(Phase::Done);
        out.send(&Event::Services { units });
        return Ok(());
    }
    shared.set_phase(Phase::Operating);
    match req {
        Request::RestartServices { units } => {
            if ops::restart_services(&sys, &units, &emit)? {
                Ok(())
            } else {
                Err("Some services aren't running after the restart".into())
            }
        }
        Request::CleanCache {
            keep_old,
            keep_uninstalled,
        } => ops::clean_cache(&sys, keep_old, keep_uninstalled, &emit),
        Request::Pacnew { path, action } => {
            let backups = ops::Backups::system();
            let res = ops::pacnew(&sys, &backups, &path, action);
            for w in backups.take_warnings() {
                out.log(LogLevel::Warning, w);
            }
            // A note (no original, so no backup) goes out as Info before Finished ok.
            res.map(|note| {
                if let Some(line) = note {
                    out.log(LogLevel::Info, line);
                }
            })
        }
        Request::RestoreConfig { original } => {
            ops::restore(std::path::Path::new(ops::BACKUP_ROOT), &original)
        }
        Request::SetReason { names, explicit } => {
            nichy_post::check_package_names(&names)?;
            let (mut alpm, pconf) = nichy_alpm::open(&nichy_alpm::ConfPaths {
                conf: conf.to_path_buf(),
                dbpath_override: None,
            })
            .map_err(|e| format!("{e:#}"))?;
            ops::set_reason(&mut alpm, &names, explicit, &pconf.hold_pkg, &emit)
        }
        other => Err(format!("Unexpected request: {other:?}")),
    }
}

fn main() {
    let conf = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cachy-nichy-helper: {e}");
            eprintln!("usage: cachy-nichy-helper [--config <pacman.conf>]");
            std::process::exit(2);
        }
    };
    let out = Arc::new(Out::new());
    let shared = Arc::new(Shared {
        gate: Mutex::new(Gate {
            phase: Phase::Idle,
            handle: std::ptr::null_mut(),
            removing: false,
        }),
    });
    let (tx, rx) = mpsc::channel();
    install_signal_handlers(out.clone(), shared.clone(), tx.clone());
    out.send(&Event::Hello {
        proto: PROTO_VERSION,
        helper_version: env!("CARGO_PKG_VERSION").into(),
        libalpm: alpm::version().to_string(),
    });
    {
        let (out, shared) = (out.clone(), shared.clone());
        std::thread::spawn(move || reader(out, shared, tx));
    }
    let ok = run(&conf, &out, &shared, rx);
    std::process::exit(if ok { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_name_what_is_running() {
        let cancel = Stop::Request(StopRequest::Cancel);
        assert_eq!(
            refusal(Phase::Committing, cancel, false).as_deref(),
            Some(CANT_STOP)
        );
        assert_eq!(
            refusal(Phase::Committing, Stop::Signal(15), false).as_deref(),
            Some("Ignoring signal 15: packages are being installed.")
        );
        for why in [cancel, Stop::Request(StopRequest::Abort), Stop::Signal(2)] {
            assert_eq!(
                refusal(Phase::Operating, why, false).as_deref(),
                Some(OP_CANT_STOP)
            );
            // During a removal's commit every stop gets the removal text.
            assert_eq!(
                refusal(Phase::Committing, why, true).as_deref(),
                Some(CANT_STOP_REMOVE)
            );
        }
        assert_eq!(
            CANT_STOP_REMOVE,
            "Can't stop now: packages are being removed. Stopping here could leave the system broken."
        );
        assert_eq!(
            OP_CANT_STOP,
            "Can't stop now: this step is already running."
        );
        assert_eq!(refusal(Phase::Done, cancel, false), None);
    }
}
