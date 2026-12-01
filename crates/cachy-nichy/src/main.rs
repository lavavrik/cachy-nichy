//! `cachy-nichy`: the TUI, `--check` for cachy-update's timer, and `--setup`/`--unsetup`.
//!
//! The terminal guard (raw mode, alternate screen, panic hook) is adapted from puppy's
//! `puppy-tui/src/runtime.rs` (MIT OR Apache-2.0), Copyright (c) 2026 lavavrik.
//!
//! # Input across terminal suspensions
//!
//! Before `sudo -v` and the fallback `sudo pacman -Syu` the terminal is handed back
//! (alternate screen left, raw mode off, cursor shown). crossterm's `EventStream` keeps a
//! background thread that blocks *reading the tty* whenever the stream last returned
//! `Pending`, so it would race sudo for the password keystrokes (and later deliver them as
//! key presses). crossterm has no public way to pause that thread; dropping the stream is
//! what stops it (its `Drop` wakes the blocked poll and the thread exits). So [`Input`]
//! is the long-lived input source and owns an `Option<EventStream>`: `pause()` drops the
//! stream, `resume()` makes a new one. Events crossterm already parsed live in its global
//! reader queue, not in the stream, so a new stream delivers them: nothing is lost and
//! nothing is delivered twice. While paused, the tty belongs to the child process only.
//! (Side effect: the dropped stream leaves a stale wake-up in crossterm's reader, so
//! after a pause nothing may query the cursor position; see [`Tui::resume`].)

mod setup;
mod stages;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Write};
use std::panic::{self, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use crossterm::event::{Event as TermEvent, EventStream};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{cursor, execute};
use futures_util::StreamExt;
use nichy_alpm::{ConfPaths, Update};
use nichy_core::aur::{self, AurApi, AurInfo, BuildSet, ReviewItem, RpcApi, SystemGit};
use nichy_core::client::{self, HelperClient};
use nichy_core::foreign::{self, ForeignLists};
use nichy_core::holds::Holds;
use nichy_core::news::{self, NewsItem};
use nichy_core::paths::Paths;
use nichy_core::post::{self, ArchUpdateConf, PostFacts, parse_arch_update_conf};
use nichy_core::runner::{self, StageKind, StageLine};
use nichy_core::tray;
use nichy_proto::{Event, LogLevel, Planned, Request};
use nichy_tui::app::{App, Effect, Popup, Screen};
use nichy_tui::run_state::{DoneState, ForeignStage};
use nichy_tui::theme::{Theme, ThemeChoice};
use nichy_tui::ui;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use stages::RunStage;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};

/// Minimum time between two frames.
const FRAME: Duration = Duration::from_millis(50);
/// Animation tick (spinners, progress, toast expiry).
const TICK: Duration = Duration::from_millis(100);
/// Timeout for syncing the temporary databases at startup.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for each of the AUR and flatpak update checks.
const FOREIGN_TIMEOUT: Duration = Duration::from_secs(60);
/// Why an AUR build has no reviewed material to check against.
const NOT_REVIEWED: &str =
    "These AUR packages weren't reviewed in this session. Review them before building.";
/// Why an AUR build didn't start: sudo authentication was refused.
const AUTH_FAILED: &str = "Authentication failed.";
/// The AUR stage was stopped during its checks, before paru started.
const STOPPED_BEFORE_BUILD: &str = "Stopped before the build started.";
/// Timeout for `diff -u` on a `.pacnew` file.
const DIFF_TIMEOUT: Duration = Duration::from_secs(2);
/// Where kernel modules live; a missing dir for the running kernel means reboot.
const MODULES_ROOT: &str = "/usr/lib/modules";

const USAGE: &str = "\
Usage: cachy-nichy [--check | --setup | --unsetup]

  (no option)  open the updater
  --check      run \"arch-update --check\", then leave held packages out of the tray state
  --setup      make cachy-update's tray open cachy-nichy and its timer run --check
  --unsetup    undo --setup
";

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Tui,
    Check,
    Setup,
    Unsetup,
    Help,
    Version,
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Mode, String> {
    let args: Vec<String> = args.into_iter().collect();
    match args.as_slice() {
        [] => Ok(Mode::Tui),
        [a] => match a.as_str() {
            "--check" => Ok(Mode::Check),
            "--setup" => Ok(Mode::Setup),
            "--unsetup" => Ok(Mode::Unsetup),
            "-h" | "--help" => Ok(Mode::Help),
            "-V" | "--version" => Ok(Mode::Version),
            other => Err(format!("unknown option {other:?}")),
        },
        _ => Err("expected at most one option".into()),
    }
}

fn main() -> ExitCode {
    let mode = match parse_args(std::env::args().skip(1)) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("cachy-nichy: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match mode {
        Mode::Help => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Mode::Version => {
            println!("cachy-nichy {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Mode::Check => return run_check(),
        Mode::Setup => setup_dirs().and_then(|d| {
            setup::setup(&d, &setup::systemctl)?;
            println!("cachy-update's tray now opens cachy-nichy, and its timer runs \"cachy-nichy --check\".");
            println!("Undo with: cachy-nichy --unsetup");
            Ok(())
        }),
        Mode::Unsetup => setup_dirs().and_then(|d| {
            setup::unsetup(&d, &setup::systemctl)?;
            println!("cachy-update is back to its own updater and check.");
            Ok(())
        }),
        Mode::Tui => run_tui_blocking(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cachy-nichy: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn setup_dirs() -> Result<setup::Dirs> {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(h) if h.is_absolute() => Ok(setup::Dirs::from_env(&h, &|k| std::env::var(k).ok())),
        _ => bail!("HOME is not set"),
    }
}

/// `--check`: arch-update's own check (notifications, AUR, flatpak), then drop held
/// packages from the tray state. Exits with arch-update's status.
fn run_check() -> ExitCode {
    let mut cmd = std::process::Command::new("arch-update");
    cmd.arg("--check");
    ExitCode::from(check_with(cmd, &Paths::from_env()))
}

/// [`run_check`] with the command injected. Around the command, the unfiltered list is
/// restored (so cachy-update notifies only on real changes) and saved again.
fn check_with(mut cmd: std::process::Command, paths: &Paths) -> u8 {
    if let Err(e) = tray::restore_unfiltered(paths) {
        eprintln!("cachy-nichy: {e:#}");
    }
    let status = cmd.status();
    let code = match &status {
        Ok(s) => exit_code(s),
        Err(e) => {
            eprintln!("cachy-nichy: couldn't run \"arch-update --check\": {e}");
            1
        }
    };
    if let Err(e) = tray::save_unfiltered(paths) {
        eprintln!("cachy-nichy: couldn't save the update list: {e:#}");
    }
    match Holds::load(paths) {
        Ok(h) => {
            if let Err(e) = tray::filter_held(paths, &h.held) {
                eprintln!("cachy-nichy: couldn't update the tray state: {e:#}");
            }
        }
        Err(e) => eprintln!("cachy-nichy: {e:#}"),
    }
    code
}

/// The exit code to pass on for a child's status (1 if it died from a signal).
fn exit_code(s: &ExitStatus) -> u8 {
    s.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)
}

// ---------------------------------------------------------------------------------------
// Pure helpers

/// What a confirmed stop of `requested` does.
#[derive(Debug, PartialEq, Eq)]
enum StopPlan {
    /// The stage isn't the active one (a stale request): nothing.
    Ignore,
    /// Ask the runner to SIGINT the stage's child.
    Signal,
    /// The AUR checks run (no child yet): paru won't start.
    BeforeBuild,
}

fn stop_plan(
    requested: ForeignStage,
    active: Option<ForeignStage>,
    has_child: bool,
    prebuild_running: bool,
) -> StopPlan {
    if active != Some(requested) {
        StopPlan::Ignore
    } else if has_child {
        StopPlan::Signal
    } else if prebuild_running && requested == ForeignStage::Aur {
        StopPlan::BeforeBuild
    } else {
        StopPlan::Ignore
    }
}

/// The held updates that were ignored and are therefore still pending after a run.
fn remaining_held(ignored: &[String], upgraded: &[Planned]) -> Vec<String> {
    ignored
        .iter()
        .filter(|n| !upgraded.iter().any(|p| &p.name == *n))
        .cloned()
        .collect()
}

/// After a successful run: rewrite the tray state. A failure is added to the Done log.
fn record_success(paths: &Paths, today: NaiveDate, remaining: &[String], done: &mut DoneState) {
    if let Some(msg) = record_tray(paths, today, remaining) {
        done.log_tail.push(msg);
    }
}

/// Rewrites the tray state after a successful repo stage; the error line on failure.
fn record_tray(paths: &Paths, today: NaiveDate, remaining: &[String]) -> Option<String> {
    tray::after_successful_update(paths, today, remaining)
        .err()
        .map(|e| format!("Couldn't update the tray state: {e:#}"))
}

/// `RecordSuccess`: on Done (repo-only run, or the fallback), or as soon as the repo
/// stage's `Finished` arrives while the AUR and flatpak stages still run. `ignored`:
/// held packages with a pending update. A failure goes to the screen's log.
fn record_repo_success(paths: &Paths, today: NaiveDate, ignored: &[String], screen: &mut Screen) {
    match screen {
        Screen::Done(done) => {
            let remaining = remaining_held(ignored, &done.upgraded);
            record_success(paths, today, &remaining, done);
        }
        Screen::Running(rs) => {
            let upgraded = match &rs.repo_finished {
                Some(Event::Finished { upgraded, .. }) => upgraded.clone(),
                _ => Vec::new(),
            };
            let remaining = remaining_held(ignored, &upgraded);
            if let Some(msg) = record_tray(paths, today, &remaining) {
                rs.log.push_back(msg);
            }
        }
        _ => {}
    }
}

/// Saves the holds and drops held packages from the tray state. Returns a toast on failure.
/// Packages whose hold was released go back into the tray state.
fn save_holds(paths: &Paths, holds: &Holds) -> Option<String> {
    let before = Holds::load(paths).map(|h| h.held).unwrap_or_default();
    if let Err(e) = holds.save(paths) {
        return Some(format!("Couldn't save holds: {e:#}"));
    }
    let released: BTreeSet<String> = before.difference(&holds.held).cloned().collect();
    tray::release_holds(paths, &released, &holds.held)
        .err()
        .map(|e| format!("Couldn't update the tray state: {e:#}"))
}

/// Arguments to `sudo` for the fallback: `pacman -Syu`, plus `--ignore a,b` for holds.
fn fallback_args(held: &[String]) -> Vec<String> {
    let mut v = vec!["pacman".to_string(), "-Syu".to_string()];
    if !held.is_empty() {
        v.push("--ignore".into());
        v.push(held.join(","));
    }
    v
}

/// Whether a finished check's temp dir must be kept: the sync may have timed out, and
/// its thread may then still be writing there.
fn must_keep_check_dir(failed: bool, elapsed: Duration) -> bool {
    failed && elapsed >= CHECK_TIMEOUT
}

/// Shown on Done when the fallback ran instead of a run that had AUR or flatpak work.
const FALLBACK_SKIPPED_FOREIGN: &str =
    "AUR and flatpak updates were skipped because the updater fell back to plain pacman.";

/// The Done screen after the fallback `sudo pacman -Syu`. `skipped_foreign`: the run
/// had AUR or flatpak stages, which the fallback doesn't run.
fn fallback_done(
    status: &io::Result<ExitStatus>,
    kernel_pending: bool,
    skipped_foreign: bool,
) -> DoneState {
    let mut done = match status {
        Ok(s) if s.success() => DoneState {
            ok: true,
            kernel_updated: kernel_pending,
            log_tail: vec!["Updated with \"sudo pacman -Syu\" in the terminal.".into()],
            ..Default::default()
        },
        Ok(s) => DoneState {
            ok: false,
            error: Some(format!(
                "\"sudo pacman -Syu\" did not finish successfully ({s})."
            )),
            ..Default::default()
        },
        Err(e) => DoneState {
            ok: false,
            error: Some(format!("Couldn't run \"sudo pacman -Syu\": {e}")),
            ..Default::default()
        },
    };
    if skipped_foreign {
        done.notes.push(FALLBACK_SKIPPED_FOREIGN.into());
    }
    done
}

/// `arch-update.conf`'s cache keep counts and diff program. A missing or unreadable file
/// gives upstream's defaults.
fn load_conf(path: &Path) -> ArchUpdateConf {
    std::fs::read_to_string(path)
        .map(|t| parse_arch_update_conf(&t))
        .unwrap_or_default()
}

/// Why a helper didn't start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchError {
    /// sudo wanted a password and authenticating was refused.
    AuthFailed,
    /// Anything else, as a message.
    Failed(String),
}

/// Starts a helper. If sudo would ask for a password (`sudo_ready` is false: its
/// timestamp expired), runs `reauth` first, and starts nothing if that is refused. The
/// check uses sudo's exit status, never its (localized) messages. The outer error is
/// `reauth`'s own (the terminal couldn't be taken back).
async fn launch_authenticated<C, E: std::fmt::Display, X>(
    mut sudo_ready: impl AsyncFnMut() -> bool,
    mut reauth: impl AsyncFnMut() -> Result<bool, X>,
    mut launch: impl AsyncFnMut() -> Result<C, E>,
) -> Result<Result<C, LaunchError>, X> {
    if !sudo_ready().await && !reauth().await? {
        return Ok(Err(LaunchError::AuthFailed));
    }
    Ok(launch()
        .await
        .map_err(|e| LaunchError::Failed(e.to_string())))
}

/// The upgrade's helper didn't start: back to the list. Refused authentication just says
/// so; any other reason offers the fallback.
fn upgrade_launch_failed(app: &mut App, err: LaunchError) {
    app.screen = Screen::Updates;
    match err {
        LaunchError::AuthFailed => {
            app.popup = None;
            app.show_toast("Authentication failed", std::time::Instant::now());
        }
        LaunchError::Failed(reason) => app.popup = Some(Popup::Fallback { reason }),
    }
}

/// The command (after `sudo`) that merges one `.pacnew`: arch-update's `DiffProg`
/// split on whitespace (`vim -d` when unset or blank), then the original and the new file.
fn merge_argv(diff_prog: Option<&str>, original: &str, pacnew: &str) -> Vec<String> {
    let mut argv: Vec<String> = diff_prog
        .map(|p| p.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    if argv.is_empty() {
        argv = vec!["vim".into(), "-d".into()];
    }
    argv.push(original.into());
    argv.push(pacnew.into());
    argv
}

/// The list suggestion for each pending `.pacnew` path. Files are read with `read` (as
/// the user); when either can't be read, the suggestion is `review the diff`.
fn pacnew_suggestions(
    paths: &[String],
    read: impl Fn(&str) -> io::Result<String>,
) -> BTreeMap<String, String> {
    paths
        .iter()
        .map(|p| {
            let orig = p.strip_suffix(".pacnew").unwrap_or(p);
            let text = match (read(orig), read(p)) {
                (Ok(cur), Ok(new)) => nichy_post::pacnew_suggestion(orig, &cur, &new),
                _ => "review the diff".to_string(),
            };
            (p.clone(), text)
        })
        .collect()
}

/// Reads a config file for a suggestion; big files aren't worth reading whole.
fn read_for_suggestion(path: &str) -> io::Result<String> {
    const MAX: u64 = 4 << 20;
    if std::fs::metadata(path)?.len() > MAX {
        return Err(io::Error::other("too large"));
    }
    std::fs::read_to_string(path)
}

/// What to print when `sudo <args>` (the merge) didn't succeed, naming the command.
fn merge_failure(args: &[String], status: &io::Result<ExitStatus>) -> Option<String> {
    let cmd = format!("sudo {}", args.join(" "));
    match status {
        Ok(s) if s.success() => None,
        Ok(s) => Some(format!("\n\"{cmd}\" did not finish successfully ({s}).")),
        Err(e) => Some(format!("\nCouldn't run \"{cmd}\": {e}")),
    }
}

const DIFF_NEEDS_ROOT: &str =
    "Can't read this file without root. Use m to review it in the merge tool.";

/// The text to show for `diff -u`'s result (exit status 0 same, 1 different, 2 trouble).
fn diff_text(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> String {
    match code {
        Some(0) => "The files are identical.".into(),
        Some(1) => String::from_utf8_lossy(stdout).into_owned(),
        Some(_) => {
            let err = String::from_utf8_lossy(stderr);
            if err.contains("Permission denied") {
                DIFF_NEEDS_ROOT.into()
            } else {
                let line = err
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("diff failed");
                format!("Couldn't show the diff: {line}")
            }
        }
        None => "Couldn't show the diff: diff was killed".into(),
    }
}

/// The orphans from before the update; without a baseline (the local db couldn't be
/// read at startup) none count as new.
fn orphan_baseline_or(
    before: Option<BTreeSet<String>>,
    after: &BTreeSet<String>,
) -> BTreeSet<String> {
    before.unwrap_or_else(|| after.clone())
}

/// Orphaned packages in the real local db; None if it can't be opened.
fn local_orphans() -> Option<BTreeSet<String>> {
    nichy_alpm::open(&ConfPaths::default())
        .ok()
        .map(|(alpm, _)| nichy_alpm::orphans(&alpm))
}

/// The unprivileged post-update scan (blocking: runs pacdiff and paccache dry runs).
fn post_scan(
    conf: &ArchUpdateConf,
    kernel_updated: bool,
    before: Option<BTreeSet<String>>,
) -> PostFacts {
    let (after, hook_installed) = match nichy_alpm::open(&ConfPaths::default()) {
        Ok((alpm, _)) => (
            nichy_alpm::orphans(&alpm),
            nichy_alpm::is_installed(&alpm, "kernel-modules-hook"),
        ),
        // Unknown: don't offer installing the hook.
        Err(_) => (BTreeSet::new(), true),
    };
    let before = orphan_baseline_or(before, &after);
    post::scan(
        &post::SystemRunner,
        conf,
        kernel_updated,
        Path::new(MODULES_ROOT),
        &post::running_release(),
        hook_installed,
        &before,
        &after,
    )
}

/// The unprivileged cleanup scan (blocking: opens the local db, runs paccache and
/// flatpak dry runs).
fn cleanup_scan(conf: &ArchUpdateConf) -> Result<nichy_core::cleanup::CleanupFacts, String> {
    let (alpm, _) = nichy_alpm::open(&ConfPaths::default()).map_err(|e| e.to_string())?;
    let dm = nichy_core::cleanup::display_manager_package(&alpm);
    Ok(nichy_core::cleanup::scan(
        &alpm,
        &post::SystemRunner,
        conf,
        dm.as_deref(),
    ))
}

/// The real `-Rs` set of the checked packages (blocking: opens the local db).
fn compute_removal(names: &[String]) -> Result<nichy_core::cleanup::RemovalPlan, String> {
    let (alpm, _) = nichy_alpm::open(&ConfPaths::default()).map_err(|e| e.to_string())?;
    let dm = nichy_core::cleanup::display_manager_package(&alpm);
    Ok(nichy_core::cleanup::removal_plan(
        &alpm,
        names,
        dm.as_deref(),
    ))
}

/// Follows the cleanup view's unused-flatpak removal: keeps its last non-empty output
/// line so a failure can say what flatpak said.
#[derive(Debug, Default)]
struct FlatpakRemoval {
    last: Option<String>,
}

impl FlatpakRemoval {
    /// One line of the stage; at its end, `(ok, error)` for `cleanup_op_finished`.
    fn line(&mut self, l: StageLine) -> Option<(bool, Option<String>)> {
        match l {
            StageLine::Done { ok, .. } => {
                let err = (!ok).then(|| match self.last.take() {
                    Some(l) => format!("flatpak couldn't remove the unused runtimes: {l}"),
                    None => "flatpak couldn't remove the unused runtimes.".to_string(),
                });
                Some((ok, err))
            }
            StageLine::Flatpak(_, t) | StageLine::Aur(_, t) => {
                if !t.trim().is_empty() {
                    self.last = Some(t.trim().to_string());
                }
                None
            }
        }
    }
}

/// An event from the background service scan's helper. It is not a post-update
/// operation: its `Finished` never reaches the app (it would end a running operation).
fn scan_event(app: &mut App, ev: Event) -> Effect {
    match ev {
        Event::Finished {
            ok: false, error, ..
        } => {
            let why = error.unwrap_or_else(|| "the helper failed".into());
            app.show_toast(
                format!("Service scan failed: {why}"),
                std::time::Instant::now(),
            );
            Effect::None
        }
        Event::Finished { .. } => Effect::None,
        ev => app.on_event(ev),
    }
}

/// `diff -u <original> <path.pacnew>` as the user, for the pacnew list's diff view.
async fn load_diff(pacnew: &str) -> String {
    let orig = pacnew.strip_suffix(".pacnew").unwrap_or(pacnew);
    let out = tokio::process::Command::new("diff")
        .args(["-u", "--", orig, pacnew])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(DIFF_TIMEOUT, out).await {
        Ok(Ok(o)) => diff_text(o.status.code(), &o.stdout, &o.stderr),
        Ok(Err(e)) => format!("Couldn't run diff: {e}"),
        Err(_) => "Couldn't show the diff: diff took longer than 2 seconds".into(),
    }
}

/// `systemctl reboot` (logind lets the active session reboot without sudo).
async fn reboot() -> Result<(), String> {
    let o = tokio::process::Command::new("systemctl")
        .arg("reboot")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if o.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&o.stderr);
    let line = err.lines().map(str::trim).find(|l| !l.is_empty());
    Err(line.map_or_else(|| o.status.to_string(), String::from))
}

/// The unprivileged update check: sync a private copy of the sync dbs, then compare.
/// Also returns the synced copy's dbpath (the AUR review resolves against it).
fn check_updates(tmp: &Path, held: &BTreeSet<String>) -> Result<CheckResult> {
    let conf = ConfPaths::default().conf;
    let db = nichy_alpm::sync_temp(&conf, tmp, CHECK_TIMEOUT)?;
    let (alpm, _) = nichy_alpm::open(&ConfPaths {
        conf,
        dbpath_override: Some(db.clone()),
    })?;
    Ok((nichy_alpm::compute(&alpm, held), db))
}

/// The repo updates and the synced dbpath they were computed from.
type CheckResult = (Vec<Update>, PathBuf);

/// A result of the background review preparation, tagged with its review generation.
enum ReviewMsg {
    BuildSet(u64, BuildSet),
    Item(u64, String, Result<ReviewItem, String>),
    Failed(u64, String),
}

/// The package bases to fetch for review, once each: targets first, then new deps.
fn review_bases(bs: &BuildSet) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in bs.targets.iter().chain(&bs.new_deps) {
        if !out.contains(&i.base) {
            out.push(i.base.clone());
        }
    }
    out
}

/// Resolves what paru will build for `names` against the alpm handle at `dbpath`
/// (`None`: the real system db), through the AUR RPC.
fn resolve_build_set(dbpath: Option<PathBuf>, names: &[String]) -> Result<BuildSet> {
    let (alpm, _) = nichy_alpm::open(&ConfPaths {
        conf: ConfPaths::default().conf,
        dbpath_override: dbpath,
    })?;
    aur::resolve(&RpcApi, &|d| nichy_alpm::dep_satisfied(&alpm, d), names)
}

/// Shared state of the background review jobs.
#[derive(Clone)]
struct ReviewCtx {
    tx: mpsc::UnboundedSender<ReviewMsg>,
    /// Serializes git work on the review clones (a stale job may still be running).
    git_lock: Arc<Mutex<()>>,
    /// The newest review generation; older jobs stop fetching.
    current: Arc<AtomicU64>,
}

/// Blocking: resolve the build set for `names`, then fetch each base's review material.
fn review_job(
    ctx: ReviewCtx,
    generation: u64,
    names: Vec<String>,
    db: Option<PathBuf>,
    scratch: PathBuf,
) {
    let bs = match resolve_build_set(db, &names) {
        Ok(bs) => bs,
        Err(e) => {
            let _ = ctx.tx.send(ReviewMsg::Failed(generation, format!("{e:#}")));
            return;
        }
    };
    let bases = review_bases(&bs);
    let _ = ctx.tx.send(ReviewMsg::BuildSet(generation, bs));
    let clone_root = aur::paru_clone_dir();
    for base in bases {
        if ctx.current.load(Ordering::SeqCst) != generation {
            return;
        }
        let item = {
            let _g = ctx.git_lock.lock().unwrap_or_else(|e| e.into_inner());
            aur::prepare_review(&SystemGit, &clone_root, &scratch, &base)
                .map_err(|e| format!("{e:#}"))
        };
        if ctx
            .tx
            .send(ReviewMsg::Item(generation, base, item))
            .is_err()
        {
            return;
        }
    }
}

/// Blocking: the checks right before paru runs (see [`stages::prebuild_check`]).
/// `approved` are the reviewed packages (targets and dependencies); `targets` are the
/// approved packages to hand to paru. Returns the names for paru's argv.
fn prebuild_job(
    git_lock: &Mutex<()>,
    scratch: &Path,
    pins: &[(String, String)],
    approved: &[String],
    targets: &[String],
) -> Result<Vec<String>, String> {
    let _g = git_lock.lock().unwrap_or_else(|e| e.into_inner());
    let bases: Vec<String> = pins.iter().map(|(b, _)| b.clone()).collect();
    stages::prebuild_check(
        || aur::verify_unchanged(&SystemGit, &aur::paru_clone_dir(), scratch, pins),
        // The real system db: paru (no -y) resolves against it.
        || resolve_build_set(None, targets),
        approved,
        &bases,
    )
}

// ---------------------------------------------------------------------------------------
// Terminal

/// Whether the terminal is in TUI mode (restoring it is then due).
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);

type PanicHook = Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>;

/// The terminal in TUI mode while alive. Dropping it restores the terminal; a panic hook
/// restores it before the panic message is printed.
struct TerminalGuard {
    previous_hook: Option<Arc<PanicHook>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        let previous: Arc<PanicHook> = Arc::new(panic::take_hook());
        let chained = previous.clone();
        // Only a panic on this (the UI) thread ends the app; a panicking background
        // task surfaces as a JoinError or a closed channel and the UI carries on.
        let ui_thread = std::thread::current().id();
        panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == ui_thread {
                leave_tui();
            }
            chained(info);
        }));
        let guard = TerminalGuard {
            previous_hook: Some(previous),
        };
        enter_tui()?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        leave_tui();
        if !std::thread::panicking()
            && let Some(previous) = self.previous_hook.take()
        {
            drop(panic::take_hook());
            panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

fn enter_tui() -> io::Result<()> {
    TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, cursor::Hide)
}

/// Leaves TUI mode; idempotent. Each step is attempted even if one fails.
fn leave_tui() {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = execute!(out, cursor::Show);
    let _ = disable_raw_mode();
    let _ = out.flush();
}

/// Terminal input that can be paused while a child process owns the tty (see the
/// module docs).
struct Input {
    stream: Option<EventStream>,
}

impl Input {
    fn new() -> Self {
        Self {
            stream: Some(EventStream::new()),
        }
    }

    /// Stops crossterm's tty reader thread. Parsed but unread events stay queued.
    fn pause(&mut self) {
        self.stream = None;
    }

    fn resume(&mut self) {
        if self.stream.is_none() {
            self.stream = Some(EventStream::new());
        }
    }

    async fn next(&mut self) -> Option<io::Result<TermEvent>> {
        match &mut self.stream {
            Some(s) => s.next().await,
            None => std::future::pending().await,
        }
    }
}

// ---------------------------------------------------------------------------------------
// The TUI

type Term = Terminal<CrosstermBackend<io::Stdout>>;

fn run_tui_blocking() -> Result<()> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        bail!("cachy-nichy needs an interactive terminal");
    }
    let paths = Paths::from_env();
    // A broken holds.toml must not block updating: start without holds and say so. It
    // is only overwritten if the user changes a hold.
    let (holds, holds_error) = match Holds::load(&paths) {
        Ok(h) => (h, None),
        Err(e) => (
            Holds::default(),
            Some(format!("Couldn't read holds.toml: {e:#}")),
        ),
    };
    let rt = tokio::runtime::Runtime::new().context("starting the async runtime")?;
    let result = rt.block_on(run_tui(paths, holds, holds_error));
    // A check still syncing (spawn_blocking) must not keep the process alive.
    rt.shutdown_background();
    result
}

async fn run_tui(paths: Paths, holds: Holds, holds_error: Option<String>) -> Result<()> {
    let theme = Theme::detect(ThemeChoice::Auto, &|k| std::env::var(k).ok());
    let guard = TerminalGuard::enter().context("cannot set up the terminal")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;
    let mut app = App::new(theme, holds);
    app.conf = load_conf(&paths.arch_update_conf);
    let (review_tx, review_rx) = mpsc::unbounded_channel();
    let mut tui = Tui {
        app,
        paths,
        terminal,
        input: Input::new(),
        client: None,
        scan_client: None,
        orphans_task: Some(tokio::task::spawn_blocking(local_orphans)),
        orphans_before: None,
        post_scan: None,
        rescan: false,
        cleanup_scan: None,
        cleanup_rescan: false,
        cleanup_stage: None,
        cleanup_flatpak: FlatpakRemoval::default(),
        removal_task: None,
        removal_next: None,
        check: None,
        synced_db: None,
        foreign_check: None,
        handoff_recheck: false,
        aur_info_task: None,
        news: None,
        check_dir: None,
        review: ReviewCtx {
            tx: review_tx,
            git_lock: Arc::new(Mutex::new(())),
            current: Arc::new(AtomicU64::new(0)),
        },
        review_rx,
        review_scratch: None,
        prebuild: None,
        stage_rx: None,
        stage_stop: None,
        flatpak_recheck: None,
        stop_requested: false,
        planned_foreign: false,
        foreign_run: false,
        aur_targets: Vec::new(),
        ignored: Vec::new(),
        dirty: true,
        quit: false,
    };
    if let Some(msg) = holds_error {
        tui.app.show_toast(msg, std::time::Instant::now());
    }
    tui.start_check();
    tui.news = Some(tokio::spawn(news::fetch()));
    let result = tui.run().await;
    if tui.check.is_some() {
        // Quitting mid-check: the sync thread may still be writing there.
        tui.keep_check_dir();
    }
    drop(tui.terminal);
    drop(guard);
    result
}

struct Tui {
    app: App,
    paths: Paths,
    terminal: Term,
    input: Input,
    client: Option<HelperClient>,
    /// A helper running only the service scan, after the fallback's plain pacman (no
    /// helper scanned then). Separate from `client`: its Finished is not an operation's.
    scan_client: Option<HelperClient>,
    /// The orphan baseline, taken at startup from the real local db.
    orphans_task: Option<JoinHandle<Option<BTreeSet<String>>>>,
    orphans_before: Option<BTreeSet<String>>,
    /// The running post-update scan, and whether another was asked for meanwhile.
    post_scan: Option<JoinHandle<(PostFacts, BTreeMap<String, String>)>>,
    rescan: bool,
    /// The running cleanup scan, and whether another was asked for meanwhile.
    cleanup_scan: Option<JoinHandle<Result<nichy_core::cleanup::CleanupFacts, String>>>,
    cleanup_rescan: bool,
    /// The cleanup view's unused-flatpak removal.
    cleanup_stage: Option<mpsc::Receiver<StageLine>>,
    /// Its last output line, for the error toast.
    cleanup_flatpak: FlatpakRemoval,
    /// The removal set being worked out for the cleanup view's confirmation.
    removal_task: Option<JoinHandle<Result<nichy_core::cleanup::RemovalPlan, String>>>,
    /// Asked for while `removal_task` ran; started when it ends.
    removal_next: Option<Vec<String>>,
    check: Option<JoinHandle<Result<CheckResult>>>,
    /// The last successful check's synced dbpath (inside `check_dir`, kept alive).
    synced_db: Option<PathBuf>,
    /// The AUR and flatpak update checks.
    foreign_check: Option<JoinHandle<ForeignLists>>,
    /// The running foreign check follows a paru hand-off: it rewrites the AUR tray list.
    handoff_recheck: bool,
    /// AUR details for the detail pane.
    aur_info_task: Option<JoinHandle<Result<Vec<AurInfo>>>>,
    news: Option<JoinHandle<Result<Vec<NewsItem>>>>,
    /// The running check's temp dir and start time. Removed when the check ends, unless
    /// the sync may have timed out (see `nichy_alpm::sync_temp`): then it is left behind.
    check_dir: Option<(tempfile::TempDir, Instant)>,
    /// Held packages with a pending update when the upgrade started (all holds are ignored).
    ignored: Vec<String>,
    review: ReviewCtx,
    review_rx: mpsc::UnboundedReceiver<ReviewMsg>,
    /// Where packages not in paru's clone dir are fetched for review. Lives for the
    /// session: the pre-build check fetches there again.
    review_scratch: Option<tempfile::TempDir>,
    /// The checks right before paru runs; yields the names to build.
    prebuild: Option<JoinHandle<Result<Vec<String>, String>>>,
    /// Output of the running AUR or flatpak stage.
    stage_rx: Option<mpsc::Receiver<StageLine>>,
    /// Stops the running stage: the runner signals its child only while it is
    /// unreaped, so a late stop can't reach a reused pid.
    stage_stop: Option<runner::StageStop>,
    /// The flatpak check after the flatpak stage, and the stage's `Done`, passed on
    /// once the check tells which refs were updated.
    flatpak_recheck: Option<(JoinHandle<FlatpakCheck>, StageLine)>,
    /// A stop was confirmed while the AUR checks ran (no child yet): paru won't start.
    stop_requested: bool,
    /// The last run started had AUR or flatpak stages (the fallback then says it
    /// skipped them).
    planned_foreign: bool,
    /// The current run has AUR or flatpak stages whose tray lists are still to be written.
    foreign_run: bool,
    /// The approved AUR packages the user picked (not dependencies): paru's targets.
    aur_targets: Vec<String>,
    dirty: bool,
    quit: bool,
}

type FlatpakCheck = Option<Result<Vec<post::FlatpakUpdate>, String>>;

async fn next_helper_event(c: &mut Option<HelperClient>) -> Option<Event> {
    match c {
        Some(c) => c.events.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_stage_line(rx: &mut Option<mpsc::Receiver<StageLine>>) -> Option<StageLine> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn join_recheck(
    h: &mut Option<(JoinHandle<FlatpakCheck>, StageLine)>,
) -> Result<FlatpakCheck, tokio::task::JoinError> {
    match h {
        Some((h, _)) => h.await,
        None => std::future::pending().await,
    }
}

async fn join<T>(h: &mut Option<JoinHandle<T>>) -> Result<T, tokio::task::JoinError> {
    match h {
        Some(h) => h.await,
        None => std::future::pending().await,
    }
}

impl Tui {
    async fn run(&mut self) -> Result<()> {
        // Ctrl-C reaches us as a signal only while a child owns the terminal (raw mode
        // is off); the child handles it, we must survive it.
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sighup = signal(SignalKind::hangup())?;
        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut ticks: u64 = 0;
        let mut last_draw: Option<Instant> = None;
        while !self.quit {
            self.advance().await?;
            self.record_foreign_tray();
            let frame_due = last_draw.map_or_else(Instant::now, |t| t + FRAME);
            tokio::select! {
                ev = self.input.next() => match ev {
                    Some(Ok(TermEvent::Key(k))) => {
                        let eff = self.app.handle_key(k);
                        self.apply(eff).await?;
                        self.dirty = true;
                    }
                    Some(Ok(TermEvent::Resize(..))) => self.dirty = true,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e).context("cannot read from the terminal"),
                    None => break,
                },
                ev = next_helper_event(&mut self.client), if self.client.is_some() => match ev {
                    Some(ev) => {
                        let eff = self.app.on_event(ev);
                        self.apply(eff).await?;
                        self.dirty = true;
                    }
                    None => self.client = None,
                },
                ev = next_helper_event(&mut self.scan_client), if self.scan_client.is_some() => match ev {
                    Some(ev) => {
                        let eff = scan_event(&mut self.app, ev);
                        self.apply(eff).await?;
                        self.dirty = true;
                    }
                    None => self.scan_client = None,
                },
                r = join(&mut self.post_scan), if self.post_scan.is_some() => {
                    self.post_scan = None;
                    match r {
                        Ok((facts, suggestions)) => {
                            self.app.set_post_facts(facts);
                            self.app.set_pacnew_suggestions(suggestions);
                        }
                        Err(e) => self.app.show_toast(format!("The post-update scan failed: {e}"), std::time::Instant::now()),
                    }
                    if std::mem::take(&mut self.rescan) {
                        self.start_post_scan().await;
                    }
                    self.dirty = true;
                }
                r = join(&mut self.cleanup_scan), if self.cleanup_scan.is_some() => {
                    self.cleanup_scan = None;
                    match r {
                        Ok(Ok(facts)) => self.app.set_cleanup_facts(facts),
                        Ok(Err(e)) => self.app.set_cleanup_scan_error(e),
                        Err(e) => self.app.set_cleanup_scan_error(e.to_string()),
                    }
                    if std::mem::take(&mut self.cleanup_rescan) {
                        self.start_cleanup_scan();
                    }
                    self.dirty = true;
                }
                r = join(&mut self.removal_task), if self.removal_task.is_some() => {
                    self.removal_task = None;
                    self.app.set_removal_plan(r.unwrap_or_else(|e| Err(e.to_string())));
                    if let Some(names) = self.removal_next.take() {
                        self.apply(Effect::ComputeRemoval(names)).await?;
                    }
                    self.dirty = true;
                }
                l = next_stage_line(&mut self.cleanup_stage), if self.cleanup_stage.is_some() => {
                    // A closed channel without Done failed.
                    let l = l.unwrap_or(StageLine::Done { ok: false, code: None });
                    if let Some((ok, err)) = self.cleanup_flatpak.line(l) {
                        self.cleanup_stage = None;
                        let eff = self.app.cleanup_op_finished(ok, err);
                        self.apply(eff).await?;
                    }
                    self.dirty = true;
                }
                r = join(&mut self.check), if self.check.is_some() => {
                    self.check = None;
                    let failed = !matches!(r, Ok(Ok(_)));
                    match self.check_dir.as_ref() {
                        // The review resolves against the synced copy: keep it.
                        _ if !failed => {}
                        Some((_, started)) if must_keep_check_dir(failed, started.elapsed()) => {
                            self.keep_check_dir()
                        }
                        _ => self.check_dir = None,
                    }
                    match r {
                        Ok(Ok((ups, db))) => {
                            self.synced_db = Some(db);
                            self.app.set_updates(ups);
                        }
                        Ok(Err(e)) => self.app.screen = Screen::CheckFailed(format!("{e:#}")),
                        Err(e) => self.app.screen = Screen::CheckFailed(e.to_string()),
                    }
                    self.dirty = true;
                }
                r = join(&mut self.foreign_check), if self.foreign_check.is_some() => {
                    self.foreign_check = None;
                    // A crashed check is silent: the sections just don't show.
                    if let Ok(lists) = r {
                        self.foreign_checked(lists);
                        self.dirty = true;
                    }
                }
                r = join(&mut self.aur_info_task), if self.aur_info_task.is_some() => {
                    self.aur_info_task = None;
                    // Silent on failure: the detail pane just has less to say.
                    if let Ok(Ok(infos)) = r {
                        for i in infos {
                            self.app.aur_info.insert(i.name.clone(), i);
                        }
                        self.dirty = true;
                    }
                }
                Some(m) = self.review_rx.recv() => {
                    match m {
                        ReviewMsg::BuildSet(g, bs) => self.app.set_build_set(g, bs),
                        ReviewMsg::Item(g, base, item) => self.app.set_review_item(g, &base, item),
                        ReviewMsg::Failed(g, msg) => self.app.review_failed(g, msg),
                    }
                    self.dirty = true;
                }
                r = join(&mut self.prebuild), if self.prebuild.is_some() => {
                    self.prebuild = None;
                    let r = r.unwrap_or_else(|e| Err(format!("The check before building failed: {e}")));
                    let r = if std::mem::take(&mut self.stop_requested) {
                        Err(STOPPED_BEFORE_BUILD.to_string())
                    } else {
                        r
                    };
                    match r {
                        // The sudo timestamp may have run out during the checks.
                        Ok(targets) if self.sudo_session("Authenticating to build the AUR packages…").await? => {
                            let args = runner::paru_args(&targets, false);
                            let stage = runner::run_stage("paru", &args, StageKind::Aur).await;
                            self.set_stage(stage);
                        }
                        Ok(_) => {
                            let eff = self.app.foreign_stage_failed(ForeignStage::Aur, AUTH_FAILED.into());
                            self.apply(eff).await?;
                        }
                        Err(msg) => {
                            let eff = self.app.foreign_stage_failed(ForeignStage::Aur, msg);
                            self.apply(eff).await?;
                        }
                    }
                    self.dirty = true;
                }
                l = next_stage_line(&mut self.stage_rx), if self.stage_rx.is_some() => {
                    // A stage always ends with Done; a closed channel without one failed.
                    let l = l.unwrap_or(StageLine::Done { ok: false, code: None });
                    if matches!(l, StageLine::Done { .. }) {
                        self.stage_rx = None;
                        self.stage_stop = None;
                        if self.app.active_foreign_stage() == Some(ForeignStage::Flatpak) {
                            // What counts as updated comes from a fresh check, never
                            // from flatpak's output. Done waits for it.
                            let check = tokio::task::spawn_blocking(|| {
                                foreign::check_flatpak_updates(
                                    Arc::new(post::SystemRunner),
                                    FOREIGN_TIMEOUT,
                                )
                            });
                            self.flatpak_recheck = Some((check, l));
                            self.app.begin_flatpak_check();
                            self.dirty = true;
                            continue;
                        }
                        if self.app.active_foreign_stage() == Some(ForeignStage::Aur) {
                            // What counts as updated comes from the local db, never
                            // from paru's output.
                            let rows = self.app.aur_rows().to_vec();
                            let updated = tokio::task::spawn_blocking(move || {
                                stages::aur_updated(&ConfPaths::default(), &rows)
                            })
                            .await
                            .ok()
                            .flatten();
                            self.app.set_aur_updated(updated);
                        }
                    }
                    let eff = self.app.on_stage_line(l);
                    self.apply(eff).await?;
                    self.dirty = true;
                }
                r = join_recheck(&mut self.flatpak_recheck), if self.flatpak_recheck.is_some() => {
                    let Some((_, done)) = self.flatpak_recheck.take() else { continue };
                    let picked = match &self.app.screen {
                        Screen::Running(rs) => rs.flatpak.as_ref().map(|p| p.names.clone()).unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    // A crashed check counts as a failed one.
                    let updated = stages::flatpak_updated(&picked, r.ok().flatten());
                    self.app.set_flatpak_updated(updated);
                    let eff = self.app.on_stage_line(done);
                    self.apply(eff).await?;
                    self.dirty = true;
                }
                r = join(&mut self.news), if self.news.is_some() => {
                    self.news = None;
                    // A failed news fetch is silent: no banner.
                    if let Ok(Ok(items)) = r {
                        let last = tray::read_last_update_run(&self.paths);
                        self.app.set_news(items, last);
                        self.dirty = true;
                    }
                }
                _ = sigint.recv() => {}
                _ = sigterm.recv() => self.quit = true,
                _ = sighup.recv() => self.quit = true,
                _ = sleep_until(frame_due), if self.dirty => {
                    self.draw()?;
                    last_draw = Some(Instant::now());
                }
                _ = tick.tick() => {
                    ticks += 1;
                    let now = std::time::Instant::now();
                    if self.app.toast.is_some() && self.app.live_toast(now).is_none() {
                        self.app.toast = None;
                        self.dirty = true;
                    }
                    let animated = matches!(self.app.screen, Screen::Checking | Screen::Running(_));
                    if animated || ticks.is_multiple_of(10) {
                        self.dirty = true;
                    }
                }
            }
        }
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        self.terminal
            .draw(|f| ui::draw(f, &self.app))
            .context("drawing")?;
        self.dirty = false;
        Ok(())
    }

    fn start_check(&mut self) {
        self.app.screen = Screen::Checking;
        self.app.popup = None;
        let held = self.app.holds.held.clone();
        if self.check.take().is_some() {
            self.keep_check_dir();
        }
        self.synced_db = None;
        self.start_foreign_check();
        self.check = Some(
            match tempfile::Builder::new().prefix("cachy-nichy-").tempdir() {
                Ok(dir) => {
                    let path = dir.path().to_path_buf();
                    self.check_dir = Some((dir, Instant::now()));
                    tokio::task::spawn_blocking(move || check_updates(&path, &held))
                }
                Err(e) => tokio::spawn(async move {
                    Err(anyhow::Error::new(e).context("creating a temporary directory"))
                }),
            },
        );
    }

    /// Starts the AUR and flatpak update checks (read-only) in the background.
    fn start_foreign_check(&mut self) {
        self.foreign_check = Some(tokio::task::spawn_blocking(|| {
            foreign::check(Arc::new(post::SystemRunner), FOREIGN_TIMEOUT)
        }));
    }

    /// The foreign checks finished: show the lists, fetch AUR details, and after a paru
    /// hand-off rewrite the AUR tray list from what is still outdated.
    fn foreign_checked(&mut self, lists: ForeignLists) {
        if std::mem::take(&mut self.handoff_recheck)
            && let Some(Ok(aur)) = &lists.aur
            && let Err(e) =
                tray::after_foreign_stages(&self.paths, Some(aur), None, &self.app.holds.held)
        {
            self.app.show_toast(
                format!("Couldn't update the tray state: {e:#}"),
                std::time::Instant::now(),
            );
        }
        let names: Vec<String> = match &lists.aur {
            Some(Ok(v)) => v.iter().map(|u| u.name.clone()).collect(),
            _ => Vec::new(),
        };
        self.app.set_foreign(lists);
        if !names.is_empty() {
            self.aur_info_task = Some(tokio::task::spawn_blocking(move || RpcApi.info(&names)));
        }
    }

    /// The review scratch dir, created on first use.
    fn review_scratch(&mut self) -> io::Result<PathBuf> {
        if self.review_scratch.is_none() {
            self.review_scratch = Some(
                tempfile::Builder::new()
                    .prefix("cachy-nichy-review-")
                    .tempdir()?,
            );
        }
        Ok(self.review_scratch.as_ref().unwrap().path().to_path_buf())
    }

    /// Resolves and fetches the review material in the background.
    fn prepare_review(&mut self, generation: u64, names: Vec<String>) {
        let scratch = match self.review_scratch() {
            Ok(p) => p,
            Err(e) => {
                self.app.review_failed(
                    generation,
                    format!("Couldn't create a temporary directory: {e}"),
                );
                return;
            }
        };
        self.review.current.store(generation, Ordering::SeqCst);
        let ctx = self.review.clone();
        let db = self.synced_db.clone();
        tokio::task::spawn_blocking(move || review_job(ctx, generation, names, db, scratch));
    }

    /// Starts the next AUR or flatpak stage once the stage before it has ended. A stage
    /// refused before it starts is marked failed and the run goes on.
    async fn advance(&mut self) -> Result<()> {
        loop {
            if self.prebuild.is_some() || self.stage_rx.is_some() || self.flatpak_recheck.is_some()
            {
                return Ok(());
            }
            let Screen::Running(rs) = &self.app.screen else {
                return Ok(());
            };
            if rs.repo && rs.repo_finished.is_none() {
                return Ok(());
            }
            let Some(stage) = rs.pending_foreign() else {
                return Ok(());
            };
            let names = rs.prog(stage).map(|p| p.names.clone()).unwrap_or_default();
            // Before anything else: a stray Done is ignored unless its stage is active.
            self.app.begin_foreign_stage(stage);
            self.stop_requested = false;
            self.dirty = true;
            if stage == ForeignStage::Aur
                && let Some(why) = stages::aur_skip_reason(&self.aur_targets)
            {
                // Every picked package was dropped: no paru run at all.
                let eff = self.app.foreign_stage_skipped(stage, why.into());
                self.apply(eff).await?;
                continue;
            }
            let refused = match stage {
                ForeignStage::Aur => self.start_aur(names).await?,
                ForeignStage::Flatpak => self.start_flatpak(names).await,
            };
            if let Some(msg) = refused {
                let eff = self.app.foreign_stage_failed(stage, msg);
                self.apply(eff).await?;
            }
        }
    }

    /// The AUR stage: sudo first (asking for the password if needed), then in the
    /// background the reviewed commits are verified and the build set re-resolved;
    /// paru starts when that passes. Returns why the stage was refused.
    async fn start_aur(&mut self, names: Vec<String>) -> Result<Option<String>> {
        if let Err(msg) = stages::check_names(&names) {
            return Ok(Some(msg));
        }
        let pins = self.app.aur_pins.clone();
        let scratch = match &self.review_scratch {
            Some(d) if !pins.is_empty() => d.path().to_path_buf(),
            _ => return Ok(Some(NOT_REVIEWED.into())),
        };
        self.draw()?;
        if !self
            .sudo_session("Authenticating to build the AUR packages…")
            .await?
        {
            return Ok(Some(AUTH_FAILED.into()));
        }
        let lock = self.review.git_lock.clone();
        let targets = self.aur_targets.clone();
        self.prebuild = Some(tokio::task::spawn_blocking(move || {
            prebuild_job(&lock, &scratch, &pins, &names, &targets)
        }));
        Ok(None)
    }

    /// The flatpak stage. Returns why it was refused.
    async fn start_flatpak(&mut self, refs: Vec<String>) -> Option<String> {
        if let Err(msg) = stages::check_refs(&refs) {
            return Some(msg);
        }
        let args = runner::flatpak_args(&refs);
        let stage = runner::run_stage("flatpak", &args, StageKind::Flatpak).await;
        self.set_stage(stage);
        None
    }

    fn set_stage(&mut self, stage: runner::Stage) {
        self.stage_rx = Some(stage.lines);
        self.stage_stop = Some(stage.stop);
    }

    /// Once a run with AUR or flatpak stages is on Done: rewrite their tray lists with
    /// the entries still pending. Runs after `RecordSuccess` (which rebuilds the
    /// combined list from the old lists).
    fn record_foreign_tray(&mut self) {
        if !self.foreign_run {
            return;
        }
        let Screen::Done(done) = &self.app.screen else {
            return;
        };
        self.foreign_run = false;
        let ended =
            |p: &Option<nichy_tui::run_state::StageProg>| p.clone().filter(|p| p.ok.is_some());
        let aur = ended(&done.aur).map(|p| stages::aur_remaining(self.app.aur_rows(), &p));
        let flatpak =
            ended(&done.flatpak).map(|p| stages::flatpak_remaining(self.app.flatpak_rows(), &p));
        if aur.is_none() && flatpak.is_none() {
            return;
        }
        let r = tray::after_foreign_stages(
            &self.paths,
            aur.as_deref(),
            flatpak.as_deref(),
            &self.app.holds.held,
        );
        if let (Err(e), Screen::Done(done)) = (r, &mut self.app.screen) {
            done.log_tail
                .push(format!("Couldn't update the tray state: {e:#}"));
        }
        self.dirty = true;
    }

    /// The failed AUR packages, finished with paru in the terminal. The reviewed commits
    /// are verified and the build set re-resolved first; any doubt refuses with a toast.
    async fn run_paru_interactive(
        &mut self,
        pkgs: Vec<String>,
        pins: Vec<(String, String)>,
    ) -> Result<Effect> {
        let now = std::time::Instant::now;
        if let Err(msg) = stages::check_names(&pkgs) {
            self.app.show_toast(msg, now());
            return Ok(Effect::None);
        }
        let scratch = match &self.review_scratch {
            Some(d) if !pins.is_empty() && !pkgs.is_empty() => d.path().to_path_buf(),
            _ => {
                self.app.show_toast(NOT_REVIEWED, now());
                return Ok(Effect::None);
            }
        };
        // Everything the run approved was reviewed; only that may be built.
        let approved = match &self.app.screen {
            Screen::Done(d) => d.aur.as_ref().map(|p| p.names.clone()).unwrap_or_default(),
            _ => Vec::new(),
        };
        let targets = match stages::handoff_targets(&pkgs, &approved, &self.aur_targets) {
            Ok(t) => t,
            Err(msg) => {
                self.app.show_toast(msg, now());
                return Ok(Effect::None);
            }
        };
        if !self.sudo_session("Authenticating to run paru…").await? {
            self.app.show_toast("Authentication failed", now());
            return Ok(Effect::None);
        }
        self.app
            .show_toast("Checking the AUR packages again…", now());
        self.draw()?;
        let lock = self.review.git_lock.clone();
        let check = tokio::task::spawn_blocking(move || {
            prebuild_job(&lock, &scratch, &pins, &approved, &targets)
        })
        .await
        .unwrap_or_else(|e| Err(format!("The check before building failed: {e}")));
        self.app.toast = None;
        let build = match check {
            Ok(b) => b,
            Err(msg) => {
                self.app.show_toast(msg, now());
                return Ok(Effect::None);
            }
        };
        let args = runner::paru_args(&build, true);
        self.suspend();
        println!("Running \"paru {}\"…\n", args.join(" "));
        let status = tokio::process::Command::new("paru")
            .args(&args)
            .kill_on_drop(false)
            .status()
            .await;
        match &status {
            Ok(s) if s.success() => {}
            Ok(s) => println!("\n\"paru\" did not finish successfully ({s})."),
            Err(e) => println!("\nCouldn't run paru: {e}"),
        }
        wait_for_enter().await;
        self.resume()?;
        self.handoff_recheck = true;
        self.start_foreign_check();
        Ok(Effect::PostScan)
    }

    /// A confirmed stop: the runner sends SIGINT to the stage's child only (never once
    /// it was reaped); the stage then ends through its usual `Done`. During the AUR
    /// checks (no child yet) paru just won't start. Only the active stage is stopped:
    /// a request for a stage that already ended is ignored.
    fn stop_foreign_stage(&mut self, stage: ForeignStage) {
        let plan = stop_plan(
            stage,
            self.app.active_foreign_stage(),
            self.stage_stop.is_some(),
            self.prebuild.is_some(),
        );
        match plan {
            StopPlan::Ignore => {}
            StopPlan::Signal => {
                if let Some(stop) = &self.stage_stop {
                    stop.stop();
                }
            }
            StopPlan::BeforeBuild => self.stop_requested = true,
        }
    }

    /// Leaves the current check's temp dir on disk (a sync thread may still use it).
    fn keep_check_dir(&mut self) {
        if let Some((dir, _)) = self.check_dir.take() {
            let _ = dir.keep();
        }
    }

    /// Hands the terminal to a child process: input paused, TUI mode left.
    fn suspend(&mut self) {
        self.input.pause();
        leave_tui();
    }

    /// Takes the terminal back and forces a full redraw.
    ///
    /// Not `Terminal::clear()`: it asks the terminal for the cursor position, and that
    /// query fails at once after a pause, because dropping the `EventStream` leaves a
    /// pending wake-up in crossterm's reader (it makes the next tty poll return "no
    /// event"). `resize` to the current size clears the screen and resets ratatui's back
    /// buffer the same way, without the query.
    fn resume(&mut self) -> Result<()> {
        enter_tui().context("cannot set up the terminal")?;
        let size = self.terminal.size()?;
        self.terminal
            .resize(ratatui::layout::Rect::new(0, 0, size.width, size.height))?;
        self.input.resume();
        self.dirty = true;
        Ok(())
    }

    /// Runs effects until one yields no further effect.
    async fn apply(&mut self, mut eff: Effect) -> Result<()> {
        loop {
            eff = match eff {
                Effect::None => return Ok(()),
                Effect::Quit => {
                    self.quit = true;
                    Effect::None
                }
                Effect::Recheck => {
                    self.start_check();
                    Effect::None
                }
                Effect::SaveHolds => {
                    if let Some(msg) = save_holds(&self.paths, &self.app.holds) {
                        self.app.show_toast(msg, std::time::Instant::now());
                    }
                    Effect::None
                }
                Effect::OpenUrl(url) => {
                    if let Err(e) = open_url(&url) {
                        self.app.show_toast(
                            format!("Couldn't open the link: {e}"),
                            std::time::Instant::now(),
                        );
                    }
                    Effect::None
                }
                Effect::Send(req) => {
                    self.send(req).await;
                    Effect::None
                }
                Effect::StartUpgrade {
                    ignore,
                    aur,
                    flatpak,
                } => self.start_upgrade(ignore, &aur, &flatpak).await?,
                Effect::RunFallback => self.run_fallback().await?,
                Effect::StopForeignStage(stage) => {
                    self.stop_foreign_stage(stage);
                    Effect::None
                }
                Effect::PrepareReview { generation, names } => {
                    self.prepare_review(generation, names);
                    Effect::None
                }
                Effect::RunParuInteractive { pkgs, pins } => {
                    self.run_paru_interactive(pkgs, pins).await?
                }
                Effect::RecordSuccess => {
                    let today = chrono::Local::now().date_naive();
                    record_repo_success(&self.paths, today, &self.ignored, &mut self.app.screen);
                    Effect::None
                }
                Effect::Many(effs) => {
                    for e in effs {
                        Box::pin(self.apply(e)).await?;
                    }
                    Effect::None
                }
                Effect::PostScan => {
                    self.start_post_scan().await;
                    Effect::None
                }
                Effect::HelperOp(req) => {
                    self.helper_op(req).await?;
                    Effect::None
                }
                Effect::CleanupScan => {
                    self.start_cleanup_scan();
                    Effect::None
                }
                Effect::ComputeRemoval(names) => {
                    // One at a time; a newer request runs when it ends (the app drops a
                    // plan for a selection that has changed since).
                    if self.removal_task.is_some() {
                        self.removal_next = Some(names);
                    } else {
                        self.removal_task =
                            Some(tokio::task::spawn_blocking(move || compute_removal(&names)));
                    }
                    Effect::None
                }
                Effect::RemoveUnusedFlatpaks => {
                    let args = runner::flatpak_unused_args();
                    let stage = runner::run_stage("flatpak", &args, StageKind::Flatpak).await;
                    self.cleanup_flatpak = FlatpakRemoval::default();
                    self.cleanup_stage = Some(stage.lines);
                    Effect::None
                }
                Effect::Reboot => {
                    if let Err(e) = reboot().await {
                        self.app
                            .show_toast(format!("Couldn't reboot: {e}"), std::time::Instant::now());
                    }
                    Effect::None
                }
                Effect::RunMerge(path) => self.merge_pacnew(&path).await?,
                Effect::LoadDiff(path) => {
                    let text = load_diff(&path).await;
                    self.app.set_pacnew_diff(&path, text);
                    Effect::None
                }
            };
        }
    }

    async fn send(&mut self, req: Request) {
        let Some(c) = &self.client else { return };
        if let Err(e) = c.send(req).await {
            // If the helper is gone its Finished event follows; just note it in the log.
            self.app.on_event(Event::Log {
                level: LogLevel::Warning,
                line: format!("Couldn't send to the helper: {e}"),
            });
        }
    }

    /// The orphan baseline; waits for the startup task if it hasn't finished yet.
    async fn orphan_baseline(&mut self) -> Option<BTreeSet<String>> {
        if let Some(h) = self.orphans_task.take() {
            self.orphans_before = h.await.ok().flatten();
        }
        self.orphans_before.clone()
    }

    /// Starts the cleanup scan in the background (or queues one if it is running).
    fn start_cleanup_scan(&mut self) {
        if self.cleanup_scan.is_some() {
            self.cleanup_rescan = true;
            return;
        }
        let conf = self.app.conf.clone();
        self.cleanup_scan = Some(tokio::task::spawn_blocking(move || cleanup_scan(&conf)));
    }

    /// Starts the post-update scan in the background (or queues one if it is running).
    async fn start_post_scan(&mut self) {
        if self.post_scan.is_some() {
            self.rescan = true;
            return;
        }
        let Screen::Done(done) = &self.app.screen else {
            return;
        };
        let kernel_updated = done.kernel_updated;
        let conf = self.app.conf.clone();
        let before = self.orphan_baseline().await;
        self.post_scan = Some(tokio::task::spawn_blocking(move || {
            let facts = post_scan(&conf, kernel_updated, before);
            let paths = facts.pacnew.as_ref().map(Vec::as_slice).unwrap_or_default();
            let suggestions = pacnew_suggestions(paths, read_for_suggestion);
            (facts, suggestions)
        }));
    }

    /// Hands the terminal to `sudo -v` (sudo wants a password), printing `why` first.
    async fn reauthenticate(&mut self, why: &str) -> Result<bool> {
        self.suspend();
        println!("{why}");
        let auth = tokio::task::spawn_blocking(client::sudo_validate).await;
        self.resume()?;
        Ok(matches!(auth, Ok(Ok(true))))
    }

    /// Makes sure sudo runs without a password (paru's own sudo calls), authenticating
    /// in the terminal first if it wants one. False if that was refused.
    async fn sudo_session(&mut self, why: &str) -> Result<bool> {
        let r = launch_authenticated(
            async || {
                tokio::task::spawn_blocking(client::sudo_ready)
                    .await
                    .unwrap_or(false)
            },
            async || self.reauthenticate(why).await,
            async || Ok::<(), std::convert::Infallible>(()),
        )
        .await?;
        Ok(r.is_ok())
    }

    /// Starts the helper, authenticating first if sudo wants a password (`why` is
    /// printed then). The inner error is why it didn't start.
    async fn launch_helper(&mut self, why: &str) -> Result<Result<HelperClient, LaunchError>> {
        let launch = client::default_launch();
        let direct = matches!(launch, client::Launch::Direct(_));
        launch_authenticated(
            async || {
                direct
                    || tokio::task::spawn_blocking(client::sudo_ready)
                        .await
                        .unwrap_or(false)
            },
            async || self.reauthenticate(why).await,
            async || HelperClient::start(launch.clone(), &[]).await,
        )
        .await
    }

    /// A post-update operation in a fresh helper. Without a busy item it is the
    /// background service scan after the fallback. Never opens the Fallback popup.
    async fn helper_op(&mut self, req: Request) -> Result<()> {
        let background = self.app.post_op.is_none();
        // Show the item as Busy: starting the helper can take a while.
        self.draw()?;
        match self
            .launch_helper("Your sudo session has expired. Authenticating again…")
            .await?
        {
            Ok(c) => {
                if let Err(e) = c.send(req).await {
                    // The helper then finishes on its own (input closed) and says why.
                    self.app.show_toast(
                        format!("Couldn't send to the helper: {e}"),
                        std::time::Instant::now(),
                    );
                }
                if background {
                    self.scan_client = Some(c);
                } else {
                    self.client = Some(c);
                }
            }
            Err(err) => {
                let msg = match err {
                    LaunchError::AuthFailed => "Authentication failed".to_string(),
                    LaunchError::Failed(reason) => format!("Couldn't start the helper: {reason}"),
                };
                if background {
                    self.app.show_toast(msg, std::time::Instant::now());
                } else {
                    self.app.post_op_failed(msg);
                }
            }
        }
        self.dirty = true;
        Ok(())
    }

    /// Merges one `.pacnew` (its backup is already made) with `sudo <diff_prog> <original>
    /// <pacnew>` in the terminal; then rescans.
    async fn merge_pacnew(&mut self, pacnew: &str) -> Result<Effect> {
        let original = pacnew.strip_suffix(".pacnew").unwrap_or(pacnew);
        let args = merge_argv(self.app.conf.diff_prog.as_deref(), original, pacnew);
        self.suspend();
        println!("Running \"sudo {}\"…\n", args.join(" "));
        let status = tokio::process::Command::new("sudo")
            .args(&args)
            .kill_on_drop(false)
            .status()
            .await;
        if let Some(msg) = merge_failure(&args, &status) {
            println!("{msg}");
        }
        wait_for_enter().await;
        self.resume()?;
        Ok(Effect::PostScan)
    }

    /// Starts a run: the repo stage through the helper when it has updates. The AUR and
    /// flatpak stages follow from the main loop ([`Tui::advance`]).
    async fn start_upgrade(
        &mut self,
        ignore: Vec<String>,
        aur: &[String],
        flatpak: &[String],
    ) -> Result<Effect> {
        // The post-update summary's orphan baseline must predate the transaction.
        self.orphan_baseline().await;
        let plan = stages::stages(self.app.repo_count(), aur, flatpak);
        self.aur_targets = stages::run_targets(aur, &self.app.picked_aur());
        self.foreign_run = plan.iter().any(|s| *s != RunStage::Repo);
        self.planned_foreign = self.foreign_run;
        self.app.begin_run();
        self.app.set_aur_targets(self.aur_targets.clone());
        self.draw()?;
        if !plan.contains(&RunStage::Repo) {
            // No repo stage: no helper, no sudo for it.
            self.ignored = self.app.pending_held();
            return Ok(Effect::None);
        }
        // Asks for the password only if sudo wants one. Refused authentication goes back
        // to the list; only other failures offer the fallback.
        match self
            .launch_helper("Authenticating to update the system…")
            .await?
        {
            Ok(c) => {
                // Only held packages with a pending update stay pending afterwards.
                self.ignored = self.app.pending_held();
                self.client = Some(c);
                self.send(Request::SysUpgrade { ignore }).await;
            }
            Err(err) => {
                self.foreign_run = false;
                upgrade_launch_failed(&mut self.app, err);
            }
        }
        Ok(Effect::None)
    }

    async fn run_fallback(&mut self) -> Result<Effect> {
        let args = fallback_args(&self.app.ignore_list());
        // The fallback is pacman only: no AUR or flatpak stages.
        self.foreign_run = false;
        self.orphan_baseline().await;
        self.suspend();
        println!("Running \"sudo {}\"…\n", args.join(" "));
        let status = tokio::process::Command::new("sudo")
            .args(&args)
            .kill_on_drop(false)
            .status()
            .await;
        wait_for_enter().await;
        self.resume()?;
        let kernel_pending = self.app.updates.iter().any(|u| u.info.is_kernel);
        let done = fallback_done(&status, kernel_pending, self.planned_foreign);
        let ok = done.ok;
        self.app.screen = Screen::Done(done);
        self.app.popup = None;
        // Held packages were passed to --ignore: those with an update stay pending.
        self.ignored = self.app.pending_held();
        // No helper ran, so nothing scanned the services: a helper does that alone.
        Ok(if ok {
            Effect::Many(vec![
                Effect::RecordSuccess,
                Effect::PostScan,
                Effect::HelperOp(Request::ScanServices),
            ])
        } else {
            Effect::None
        })
    }
}

/// Waits for Enter on the (suspended, cooked) terminal.
async fn wait_for_enter() {
    println!("\nPress Enter to return to cachy-nichy.");
    let _ = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().read_line(&mut line)
    })
    .await;
}

/// `xdg-open <url>`, detached with null stdio; reaped in the background.
fn open_url(url: &str) -> io::Result<()> {
    let mut child = tokio::process::Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    fn planned(name: &str) -> Planned {
        Planned {
            name: name.into(),
            old: Some("1".into()),
            new: "2".into(),
            download_size: 1,
        }
    }

    #[test]
    fn failed_flatpak_removal_names_its_last_line() {
        use nichy_post::FlatpakLine;
        let line = |t: &str| StageLine::Flatpak(FlatpakLine::Other, t.into());
        let mut f = FlatpakRemoval::default();
        assert_eq!(f.line(line("Uninstalling org.a.Runtime")), None);
        assert_eq!(f.line(line("error: org.a.Runtime is in use")), None);
        assert_eq!(f.line(line("   ")), None);
        assert_eq!(
            f.line(StageLine::Done {
                ok: false,
                code: Some(1)
            }),
            Some((
                false,
                Some(
                    "flatpak couldn't remove the unused runtimes: error: org.a.Runtime is in use"
                        .into()
                )
            ))
        );
        // Nothing printed: the plain message.
        let mut f = FlatpakRemoval::default();
        assert_eq!(
            f.line(StageLine::Done {
                ok: false,
                code: None
            }),
            Some((
                false,
                Some("flatpak couldn't remove the unused runtimes.".into())
            ))
        );
        let mut f = FlatpakRemoval::default();
        f.line(line("done"));
        assert_eq!(
            f.line(StageLine::Done {
                ok: true,
                code: Some(0)
            }),
            Some((true, None))
        );
    }

    #[test]
    fn args() {
        assert_eq!(parse_args(s(&[])), Ok(Mode::Tui));
        assert_eq!(parse_args(s(&["--check"])), Ok(Mode::Check));
        assert_eq!(parse_args(s(&["--setup"])), Ok(Mode::Setup));
        assert_eq!(parse_args(s(&["--unsetup"])), Ok(Mode::Unsetup));
        assert_eq!(parse_args(s(&["--help"])), Ok(Mode::Help));
        assert!(parse_args(s(&["--nope"])).is_err());
        assert!(parse_args(s(&["--check", "--setup"])).is_err());
    }

    #[test]
    fn remaining_held_is_ignored_minus_upgraded() {
        assert_eq!(
            remaining_held(&s(&["a", "b"]), &[planned("b"), planned("c")]),
            s(&["a"])
        );
        assert!(remaining_held(&[], &[planned("x")]).is_empty());
    }

    #[test]
    fn record_success_writes_tray_state() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        std::fs::create_dir_all(&p.state_dir).unwrap();
        std::fs::write(
            p.state_dir.join("last_updates_check_packages"),
            "a 1 -> 2\nb 1 -> 2\n",
        )
        .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let mut done = DoneState {
            ok: true,
            ..Default::default()
        };
        record_success(&p, today, &s(&["a"]), &mut done);
        assert!(done.log_tail.is_empty());
        assert_eq!(
            std::fs::read_to_string(p.state_dir.join("last_updates_check_packages")).unwrap(),
            "a 1 -> 2\n"
        );
        assert_eq!(tray::read_last_update_run(&p), Some(today));
    }

    /// The repo stage's success is recorded as soon as its `Finished` arrives, while
    /// the AUR and flatpak stages still run.
    #[test]
    fn repo_success_is_recorded_while_foreign_stages_run() {
        use nichy_tui::run_state::RunState;
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        std::fs::create_dir_all(&p.state_dir).unwrap();
        std::fs::write(
            p.state_dir.join("last_updates_check_packages"),
            "a 1 -> 2\nb 1 -> 2\n",
        )
        .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let mut app = App::new(
            Theme::detect(ThemeChoice::Dark, &|_| None),
            Holds::default(),
        );
        app.screen = Screen::Running(RunState::for_run(true, &s(&["aa"]), &[]));
        let eff = app.on_event(Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![planned("b")],
        });
        assert_eq!(eff, Effect::RecordSuccess);
        // `a` was held and ignored; `b` was upgraded.
        record_repo_success(&p, today, &s(&["a", "b"]), &mut app.screen);
        assert!(matches!(app.screen, Screen::Running(_)));
        assert_eq!(
            std::fs::read_to_string(p.state_dir.join("last_updates_check_packages")).unwrap(),
            "a 1 -> 2\n"
        );
        assert_eq!(tray::read_last_update_run(&p), Some(today));

        // A failure goes to the run's log, and from there to Done.
        std::fs::remove_dir_all(&p.state_dir).unwrap();
        std::fs::write(&p.state_dir, "").unwrap();
        record_repo_success(&p, today, &[], &mut app.screen);
        let Screen::Running(rs) = &app.screen else {
            panic!()
        };
        assert!(
            rs.log
                .back()
                .is_some_and(|l| l.starts_with("Couldn't update the tray state")),
            "{:?}",
            rs.log
        );
    }

    #[test]
    fn record_success_failure_goes_to_the_log() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        // The state dir is a file: every write fails.
        std::fs::create_dir_all(p.state_dir.parent().unwrap()).unwrap();
        std::fs::write(&p.state_dir, "").unwrap();
        let mut done = DoneState {
            ok: true,
            ..Default::default()
        };
        record_success(
            &p,
            NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
            &[],
            &mut done,
        );
        assert_eq!(done.log_tail.len(), 1);
        assert!(
            done.log_tail[0].starts_with("Couldn't update the tray state"),
            "{:?}",
            done.log_tail
        );
    }

    #[test]
    fn save_holds_saves_and_filters_tray() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        std::fs::create_dir_all(&p.state_dir).unwrap();
        std::fs::write(
            p.state_dir.join("last_updates_check"),
            "mesa 1 -> 2\nfoo 1 -> 2\n",
        )
        .unwrap();
        let mut h = Holds::default();
        h.toggle("mesa");
        assert_eq!(save_holds(&p, &h), None);
        assert!(Holds::load(&p).unwrap().held.contains("mesa"));
        assert_eq!(
            std::fs::read_to_string(p.state_dir.join("last_updates_check")).unwrap(),
            "foo 1 -> 2\n"
        );
    }

    #[test]
    fn save_holds_puts_a_released_package_back_in_the_tray() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        std::fs::create_dir_all(&p.state_dir).unwrap();
        let read = |n: &str| std::fs::read_to_string(p.state_dir.join(n)).unwrap();
        std::fs::write(
            p.state_dir.join("last_updates_check_packages"),
            "mesa 1 -> 2\nfoo 1 -> 2\n",
        )
        .unwrap();
        std::fs::write(
            p.state_dir.join("last_updates_check"),
            "mesa 1 -> 2\nfoo 1 -> 2\n",
        )
        .unwrap();
        let mut h = Holds::default();
        h.toggle("mesa");
        assert_eq!(save_holds(&p, &h), None);
        assert_eq!(read("last_updates_check"), "foo 1 -> 2\n");
        h.toggle("mesa");
        assert_eq!(save_holds(&p, &h), None);
        assert!(Holds::load(&p).unwrap().held.is_empty());
        assert_eq!(read("last_updates_check"), "mesa 1 -> 2\nfoo 1 -> 2\n");
        assert_eq!(
            read("last_updates_check_packages"),
            "foo 1 -> 2\nmesa 1 -> 2\n"
        );
    }

    #[test]
    fn save_holds_failure_is_a_toast() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        std::fs::create_dir_all(p.config_dir.parent().unwrap()).unwrap();
        std::fs::write(&p.config_dir, "").unwrap();
        let msg = save_holds(&p, &Holds::default()).unwrap();
        assert!(msg.starts_with("Couldn't save holds"), "{msg}");
    }

    #[test]
    fn fallback_done_from_exit_status() {
        let ok = fallback_done(&Ok(ExitStatus::from_raw(0)), true, false);
        assert!(ok.ok && ok.kernel_updated && ok.error.is_none());
        assert!(ok.notes.is_empty());
        let failed = fallback_done(&Ok(ExitStatus::from_raw(1 << 8)), true, false);
        assert!(!failed.ok && !failed.kernel_updated);
        assert!(failed.error.unwrap().contains("exit status: 1"));
        let missing = fallback_done(&Err(io::Error::from(io::ErrorKind::NotFound)), false, false);
        assert!(!missing.ok && missing.error.unwrap().starts_with("Couldn't run"));
    }

    #[test]
    fn fallback_says_the_foreign_stages_were_skipped() {
        let note =
            "AUR and flatpak updates were skipped because the updater fell back to plain pacman.";
        for status in [
            Ok(ExitStatus::from_raw(0)),
            Ok(ExitStatus::from_raw(1 << 8)),
        ] {
            assert_eq!(fallback_done(&status, false, true).notes, s(&[note]));
        }
    }

    #[test]
    fn fallback_ignores_every_hold() {
        let mut h = Holds::default();
        h.toggle("mesa");
        h.toggle("linux");
        let mut app = App::new(Theme::detect(ThemeChoice::Dark, &|_| None), h);
        app.set_updates(Vec::new());
        // Neither hold has a pending update; both must still be ignored.
        assert_eq!(
            fallback_args(&app.ignore_list()),
            s(&["pacman", "-Syu", "--ignore", "linux,mesa"])
        );
        assert!(app.pending_held().is_empty());
    }

    #[test]
    fn fallback_args_pass_holds_to_ignore() {
        assert_eq!(fallback_args(&[]), s(&["pacman", "-Syu"]));
        assert_eq!(
            fallback_args(&s(&["mesa", "linux"])),
            s(&["pacman", "-Syu", "--ignore", "mesa,linux"])
        );
    }

    #[test]
    fn only_a_possibly_timed_out_check_keeps_its_dir() {
        assert!(!must_keep_check_dir(false, CHECK_TIMEOUT * 2));
        assert!(!must_keep_check_dir(true, Duration::from_secs(1)));
        assert!(must_keep_check_dir(true, CHECK_TIMEOUT));
    }

    /// A fake `arch-update --check`, run as `/bin/bash <script>`: the freshly written
    /// script is never exec'd, so a concurrent fork can't make it busy (ETXTBSY).
    fn fake_check(dir: &Path, state: &Path, updates: &str) -> std::process::Command {
        let script = dir.join("arch-update");
        let body = format!(
            "#!/bin/bash\nset -e\ncd '{st}'\ncp last_updates_check '{d}/seen' 2>/dev/null || true\n\
             printf '{u}' > last_updates_check_packages\n\
             touch last_updates_check last_updates_check_aur last_updates_check_flatpak\n\
             update_available=$(cat last_updates_check_{{packages,aur,flatpak}})\n\
             echo \"$update_available\" > current_updates_check\n\
             if [ -n \"$update_available\" ] && ! diff current_updates_check last_updates_check >/dev/null; then\n\
             touch '{d}/notified'\nfi\nmv -f current_updates_check last_updates_check\n",
            st = state.display(),
            d = dir.display(),
            u = updates,
        );
        std::fs::write(&script, body).unwrap();
        let mut c = std::process::Command::new("/bin/bash");
        c.arg(script).arg("--check");
        c
    }

    #[test]
    fn check_with_a_held_update_notifies_only_once() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(&d.path().join("home"));
        std::fs::create_dir_all(&p.state_dir).unwrap();
        let mut h = Holds::default();
        h.toggle("mesa");
        h.save(&p).unwrap();
        let notified = d.path().join("notified");
        let updates = "mesa 1 -> 2\\nfoo 1 -> 2\\n";
        assert_eq!(
            check_with(fake_check(d.path(), &p.state_dir, updates), &p),
            0
        );
        assert!(notified.exists(), "first check notifies");
        assert_eq!(
            std::fs::read_to_string(p.state_dir.join("last_updates_check")).unwrap(),
            "foo 1 -> 2\n"
        );
        std::fs::remove_file(&notified).unwrap();
        assert_eq!(
            check_with(fake_check(d.path(), &p.state_dir, updates), &p),
            0
        );
        assert!(
            !notified.exists(),
            "nothing changed: no second notification"
        );
        assert_eq!(
            std::fs::read_to_string(p.state_dir.join("last_updates_check")).unwrap(),
            "foo 1 -> 2\n"
        );
    }

    #[test]
    fn check_with_restores_the_unfiltered_list_first() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(&d.path().join("home"));
        std::fs::create_dir_all(&p.state_dir).unwrap();
        std::fs::write(p.state_dir.join("last_updates_check"), "foo 1 -> 2\n").unwrap();
        std::fs::write(
            p.state_dir
                .join("last_updates_check.cachy-nichy-unfiltered"),
            "mesa 1 -> 2\nfoo 1 -> 2\n",
        )
        .unwrap();
        check_with(fake_check(d.path(), &p.state_dir, ""), &p);
        assert_eq!(
            std::fs::read_to_string(d.path().join("seen")).unwrap(),
            "mesa 1 -> 2\nfoo 1 -> 2\n"
        );
    }

    fn spawn_error() -> client::ClientError {
        client::ClientError::Spawn(io::Error::from(io::ErrorKind::NotFound))
    }

    #[tokio::test]
    async fn launch_with_cached_sudo_does_not_reauthenticate() {
        let (mut checks, mut validates, mut launches) = (0, 0, 0);
        let r = launch_authenticated(
            async || {
                checks += 1;
                true
            },
            async || -> Result<bool, ()> {
                validates += 1;
                Ok(true)
            },
            async || -> Result<i32, client::ClientError> {
                launches += 1;
                Ok(42)
            },
        )
        .await;
        assert_eq!(r, Ok(Ok(42)));
        assert_eq!((checks, validates, launches), (1, 0, 1));
    }

    #[tokio::test]
    async fn launch_validates_once_when_sudo_wants_a_password() {
        let (mut checks, mut validates, mut launches) = (0, 0, 0);
        let r = launch_authenticated(
            async || {
                checks += 1;
                false
            },
            async || -> Result<bool, ()> {
                validates += 1;
                Ok(true)
            },
            async || -> Result<i32, client::ClientError> {
                launches += 1;
                Ok(42)
            },
        )
        .await;
        assert_eq!(r, Ok(Ok(42)));
        assert_eq!((checks, validates, launches), (1, 1, 1));
    }

    #[tokio::test]
    async fn refused_validation_does_not_launch() {
        let (mut validates, mut launches) = (0, 0);
        let r = launch_authenticated(
            async || false,
            async || -> Result<bool, ()> {
                validates += 1;
                Ok(false)
            },
            async || -> Result<i32, client::ClientError> {
                launches += 1;
                Ok(42)
            },
        )
        .await;
        assert_eq!(r, Ok(Err(LaunchError::AuthFailed)));
        assert_eq!((validates, launches), (1, 0));
    }

    #[tokio::test]
    async fn launch_failure_is_reported_without_retry() {
        let (mut validates, mut launches) = (0, 0);
        let r: Result<Result<(), LaunchError>, ()> = launch_authenticated(
            async || true,
            async || {
                validates += 1;
                Ok(true)
            },
            async || {
                launches += 1;
                Err(spawn_error())
            },
        )
        .await;
        let Ok(Err(LaunchError::Failed(reason))) = r else {
            panic!("{r:?}")
        };
        assert!(reason.starts_with("could not start the helper"), "{reason}");
        assert_eq!((validates, launches), (0, 1));
    }

    #[test]
    fn refused_upgrade_authentication_returns_to_updates_without_fallback() {
        let mut app = App::new(
            Theme::detect(ThemeChoice::Dark, &|_| None),
            Holds::default(),
        );
        app.set_updates(Vec::new());
        app.begin_run();
        upgrade_launch_failed(&mut app, LaunchError::AuthFailed);
        assert!(matches!(app.screen, Screen::Updates));
        assert!(app.popup.is_none(), "{:?}", app.popup);
        assert_eq!(
            app.live_toast(std::time::Instant::now()),
            Some("Authentication failed")
        );
        // Any other reason offers the fallback.
        app.begin_run();
        app.toast = None;
        upgrade_launch_failed(&mut app, LaunchError::Failed("no Hello".into()));
        assert!(matches!(app.screen, Screen::Updates));
        assert!(matches!(&app.popup, Some(Popup::Fallback { reason }) if reason == "no Hello"));
    }

    #[test]
    fn scan_slot_finished_never_finishes_a_post_op() {
        use nichy_core::post::CacheDry;
        use nichy_tui::summary::{ItemKind, ItemState};
        let mut app = App::new(
            Theme::detect(ThemeChoice::Dark, &|_| None),
            Holds::default(),
        );
        app.screen = Screen::Done(DoneState {
            ok: true,
            ..Default::default()
        });
        app.set_post_facts(PostFacts {
            kernel_reboot: false,
            hook_installed: true,
            pacnew: Ok(vec![]),
            cache: Ok(CacheDry {
                candidates: 2,
                bytes: 9,
            }),
            new_orphans: vec![],
        });
        // The user starts a cache cleanup while the background scan still runs.
        app.handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Enter,
        ));
        let eff = app.handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Enter,
        ));
        assert!(matches!(eff, Effect::HelperOp(Request::CleanCache { .. })));
        let busy = |a: &App| {
            let Screen::Done(d) = &a.screen else { panic!() };
            d.post
                .items
                .iter()
                .find(|(k, _)| *k == ItemKind::Cache)
                .map(|(_, s)| s.clone())
        };
        let ok = Event::Finished {
            ok: true,
            error: None,
            upgraded: vec![],
        };
        assert_eq!(scan_event(&mut app, ok), Effect::None);
        assert_eq!(app.post_op, Some(ItemKind::Cache));
        assert_eq!(busy(&app), Some(ItemState::Busy));
        let failed = Event::Finished {
            ok: false,
            error: Some("boom".into()),
            upgraded: vec![],
        };
        assert_eq!(scan_event(&mut app, failed), Effect::None);
        assert_eq!(app.post_op, Some(ItemKind::Cache));
        assert_eq!(
            app.live_toast(std::time::Instant::now()),
            Some("Service scan failed: boom")
        );
        // Its Services list does reach the summary.
        scan_event(
            &mut app,
            Event::Services {
                units: vec!["cups.service".into()],
            },
        );
        let Screen::Done(d) = &app.screen else {
            panic!()
        };
        assert_eq!(d.post.restartable(), vec!["cups.service".to_string()]);
    }

    #[test]
    fn merge_argv_splits_diffprog() {
        let m = |p| merge_argv(p, "/etc/a", "/etc/a.pacnew");
        assert_eq!(m(None), s(&["vim", "-d", "/etc/a", "/etc/a.pacnew"]));
        assert_eq!(m(Some("meld")), s(&["meld", "/etc/a", "/etc/a.pacnew"]));
        assert_eq!(
            m(Some("nvim -d")),
            s(&["nvim", "-d", "/etc/a", "/etc/a.pacnew"])
        );
        assert_eq!(m(Some("  ")), s(&["vim", "-d", "/etc/a", "/etc/a.pacnew"]));
        assert_eq!(m(Some("")), s(&["vim", "-d", "/etc/a", "/etc/a.pacnew"]));
    }

    #[test]
    fn merge_failure_names_the_command() {
        let args = merge_argv(Some("meld"), "/etc/a", "/etc/a.pacnew");
        assert_eq!(merge_failure(&args, &Ok(ExitStatus::from_raw(0))), None);
        assert_eq!(
            merge_failure(&args, &Ok(ExitStatus::from_raw(1 << 8))).as_deref(),
            Some(
                "\n\"sudo meld /etc/a /etc/a.pacnew\" did not finish successfully (exit status: 1)."
            )
        );
        let e = Err(io::Error::from(io::ErrorKind::NotFound));
        let msg = merge_failure(&args, &e).unwrap();
        assert!(
            msg.starts_with("\nCouldn't run \"sudo meld /etc/a /etc/a.pacnew\": "),
            "{msg}"
        );
    }

    #[test]
    fn suggestions_use_contents_and_fall_back_when_unreadable() {
        let read = |p: &str| -> io::Result<String> {
            match p {
                "/etc/pacman.d/mirrorlist" => Ok("Server = https://a/$repo\n".into()),
                "/etc/pacman.d/mirrorlist.pacnew" => Ok("#Server = https://a/$repo\n".into()),
                "/etc/ok.conf" | "/etc/ok.conf.pacnew" => Ok("x=1\n".into()),
                _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            }
        };
        let paths = s(&[
            "/etc/pacman.d/mirrorlist.pacnew",
            "/etc/ok.conf.pacnew",
            "/etc/secret.pacnew",
        ]);
        let m = pacnew_suggestions(&paths, read);
        assert_eq!(
            m["/etc/pacman.d/mirrorlist.pacnew"],
            "keep yours: the new version has no active servers, so its repositories would have no mirrors"
        );
        assert_eq!(m["/etc/ok.conf.pacnew"], "review the diff");
        assert_eq!(m["/etc/secret.pacnew"], "review the diff");
    }

    #[test]
    fn conf_loaded_from_arch_update_conf() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        assert_eq!(load_conf(&p.arch_update_conf), ArchUpdateConf::default());
        std::fs::create_dir_all(p.arch_update_conf.parent().unwrap()).unwrap();
        std::fs::write(
            &p.arch_update_conf,
            "KeepOldPackages=5\nKeepUninstalledPackages=1\nDiffProg=meld\n",
        )
        .unwrap();
        let c = load_conf(&p.arch_update_conf);
        assert_eq!(
            (c.keep_old, c.keep_uninstalled, c.diff_prog.as_deref()),
            (5, 1, Some("meld"))
        );
    }

    #[test]
    fn diff_text_from_diff_output() {
        assert_eq!(diff_text(Some(1), b"--- a\n+++ b\n", b""), "--- a\n+++ b\n");
        assert_eq!(diff_text(Some(0), b"", b""), "The files are identical.");
        assert_eq!(
            diff_text(
                Some(2),
                b"",
                b"diff: /etc/shadow.pacnew: Permission denied\n"
            ),
            "Can't read this file without root. Use m to review it in the merge tool."
        );
        assert_eq!(
            diff_text(Some(2), b"", b"diff: /etc/x: No such file or directory\n"),
            "Couldn't show the diff: diff: /etc/x: No such file or directory"
        );
        assert_eq!(
            diff_text(None, b"", b""),
            "Couldn't show the diff: diff was killed"
        );
    }

    #[test]
    fn post_scan_without_a_baseline_reports_no_new_orphans() {
        let after: BTreeSet<String> = ["a".to_string()].into();
        assert_eq!(orphan_baseline_or(None, &after), after);
        assert!(orphan_baseline_or(Some(BTreeSet::new()), &after).is_empty());
    }

    #[test]
    fn verify_failure_skips_aur_without_handoff() {
        use nichy_tui::run_state::RunState;
        let changed =
            "aa changed on the AUR after you reviewed it. Review it again before building.";
        let mut app = App::new(
            Theme::detect(ThemeChoice::Dark, &|_| None),
            Holds::default(),
        );
        app.screen = Screen::Running(RunState::for_run(
            false,
            &s(&["aa"]),
            &s(&["org.x//stable"]),
        ));
        let msg = stages::prebuild_check(
            || Err(changed.to_string()),
            || panic!("resolved after a failed verify"),
            &s(&["aa"]),
            &s(&["aa"]),
        )
        .unwrap_err();
        app.begin_foreign_stage(ForeignStage::Aur);
        // The AUR stage is refused; the flatpak stage still runs.
        assert_eq!(
            app.foreign_stage_failed(ForeignStage::Aur, msg),
            Effect::None
        );
        let Screen::Running(rs) = &app.screen else {
            panic!()
        };
        assert_eq!(rs.pending_foreign(), Some(ForeignStage::Flatpak));
        app.begin_foreign_stage(ForeignStage::Flatpak);
        let eff = app.on_stage_line(StageLine::Done {
            ok: true,
            code: Some(0),
        });
        assert_eq!(eff, Effect::PostScan, "no repo stage: no RecordSuccess");
        let Screen::Done(d) = &app.screen else {
            panic!()
        };
        // No terminal hand-off: the user must review again.
        assert_eq!(d.aur_failed, None);
        assert_eq!(d.post.run_paru, None);
        assert_eq!(d.aur.as_ref().unwrap().error.as_deref(), Some(changed));
        // Nothing was built: every AUR entry stays in the tray list.
        let rows = vec![(
            post::ForeignUpdate {
                name: "aa".into(),
                old: "1".into(),
                new: "2".into(),
            },
            true,
        )];
        assert_eq!(
            stages::aur_remaining(&rows, d.aur.as_ref().unwrap()).len(),
            1
        );
    }

    #[test]
    fn review_fetches_each_base_once() {
        let info = |name: &str, base: &str| AurInfo {
            name: name.into(),
            base: base.into(),
            version: "1".into(),
            desc: None,
            url: None,
            depends: vec![],
            make_depends: vec![],
            check_depends: vec![],
            maintainer: None,
            last_modified: 0,
        };
        let bs = BuildSet {
            targets: vec![info("a", "a"), info("a-lib", "a")],
            new_deps: vec![info("dep", "dep-base"), info("a2", "a")],
            needed_by: Default::default(),
            missing: vec!["gone".into()],
        };
        assert_eq!(review_bases(&bs), s(&["a", "dep-base"]));
    }

    #[test]
    fn a_stop_for_a_stage_that_is_not_running_is_ignored() {
        use ForeignStage::{Aur, Flatpak};
        // A stale effect: the AUR stage ended and the flatpak stage runs now.
        assert_eq!(stop_plan(Aur, Some(Flatpak), true, false), StopPlan::Ignore);
        assert_eq!(stop_plan(Aur, None, false, true), StopPlan::Ignore);
        assert_eq!(
            stop_plan(Flatpak, Some(Flatpak), true, false),
            StopPlan::Signal
        );
        // The AUR checks are running: paru just won't start.
        assert_eq!(
            stop_plan(Aur, Some(Aur), false, true),
            StopPlan::BeforeBuild
        );
        assert_eq!(stop_plan(Aur, Some(Aur), false, false), StopPlan::Ignore);
    }

    #[test]
    fn exit_codes_pass_through() {
        assert_eq!(exit_code(&ExitStatus::from_raw(0)), 0);
        assert_eq!(exit_code(&ExitStatus::from_raw(3 << 8)), 3);
        // Killed by SIGTERM: no code.
        assert_eq!(exit_code(&ExitStatus::from_raw(15)), 1);
    }
}
