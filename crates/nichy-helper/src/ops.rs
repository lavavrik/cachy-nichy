//! Post-update operations: service scan and restarts, package cache cleanup, `.pacnew`
//! replace/remove/backup, restoring a backed-up config and changing install reasons.
//!
//! Every request is checked against a fresh scan done here, as root: unit names and paths
//! that come from the TUI are never trusted on their own.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use alpm::{Alpm, PackageReason, TransFlag};
use nichy_post::{
    DM_UNITS, account_db_refusal, hold_pkg_reason_refusal, is_account_db, is_network_unit,
    parse_checkservices, placed_without_backup, protected_reason_refusal, replace_risk,
    symlink_refusal,
};
use nichy_proto::{Event, LogLevel, PacnewAction};

/// Runs external programs. Faked in tests so nothing touches the real system.
pub trait Sys {
    fn run(&self, argv: &[&str]) -> io::Result<Output>;
    fn sleep(&self, d: Duration);
}

/// The real system. Programs run with `LC_ALL=C` so their output is parseable.
pub struct RealSys;

impl Sys for RealSys {
    fn run(&self, argv: &[&str]) -> io::Result<Output> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
        Command::new(prog)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

const RESTART_SETTLE: Duration = Duration::from_secs(3);
const MAX_KEEP: u32 = 100;

/// Runs `argv`; a start failure or non-zero exit becomes a user-facing error.
fn run_ok(sys: &dyn Sys, argv: &[&str]) -> Result<Output, String> {
    let o = sys
        .run(argv)
        .map_err(|e| format!("Couldn't run {}: {e}", argv[0]))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        let err = err.trim();
        return Err(if err.is_empty() {
            format!("{} failed ({})", argv.join(" "), o.status)
        } else {
            format!("{} failed: {err}", argv.join(" "))
        });
    }
    Ok(o)
}

fn log(out: &dyn Fn(Event), level: LogLevel, line: impl Into<String>) {
    out(Event::Log {
        level,
        line: line.into(),
    });
}

/// Services that run outdated binaries or libraries, display managers excluded.
/// `-L` keeps checkservices from running `systemctl daemon-reload` during a scan.
pub fn scan_services(sys: &dyn Sys) -> Result<Vec<String>, String> {
    let mut argv = vec!["checkservices", "-F", "-P", "-R", "-L", "-A", "-Z"];
    for dm in DM_UNITS {
        argv.extend(["-i", dm]);
    }
    let o = run_ok(sys, &argv)?;
    Ok(parse_checkservices(&String::from_utf8_lossy(&o.stdout)))
}

/// Restarts `units` one at a time after a daemon-reload, reporting each unit's state,
/// then sends a fresh `Services` list (a failed rescan is only a warning).
/// The whole request is refused (before anything runs) if any unit isn't in a fresh scan
/// or is a network/Bluetooth unit. Returns whether every unit ended up active.
pub fn restart_services(
    sys: &dyn Sys,
    units: &[String],
    out: &dyn Fn(Event),
) -> Result<bool, String> {
    let scanned = scan_services(sys)?;
    for u in units {
        if !scanned.contains(u) {
            return Err(format!(
                "Refusing to restart {u}: it isn't in the list of services that need a restart"
            ));
        }
        if is_network_unit(u) {
            return Err(format!(
                "Refusing to restart {u}: network and Bluetooth services only pick up updates on reboot"
            ));
        }
    }
    if units.is_empty() {
        return Ok(true);
    }
    run_ok(sys, &["systemctl", "daemon-reload"])?;
    let mut all_active = true;
    for u in units {
        match sys.run(&["systemctl", "restart", u]) {
            Ok(o) if !o.status.success() => {
                let err = String::from_utf8_lossy(&o.stderr);
                log(
                    out,
                    LogLevel::Warning,
                    format!("Restarting {u} failed: {}", err.trim()),
                );
            }
            Ok(_) => {}
            Err(e) => log(
                out,
                LogLevel::Warning,
                format!("Couldn't run systemctl restart {u}: {e}"),
            ),
        }
        sys.sleep(RESTART_SETTLE);
        // is-active exits non-zero for anything but "active"; the state is on stdout.
        let state = match sys.run(&["systemctl", "is-active", u]) {
            Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            Err(e) => {
                log(
                    out,
                    LogLevel::Warning,
                    format!("Couldn't run systemctl is-active {u}: {e}"),
                );
                "unknown".to_string()
            }
        };
        let active = state == "active";
        all_active &= active;
        out(Event::ServiceResult {
            unit: u.clone(),
            active,
            state,
        });
    }
    // The restarted units no longer use old files: send the fresh list.
    match scan_services(sys) {
        Ok(units) => out(Event::Services { units }),
        Err(e) => log(out, LogLevel::Warning, format!("Service scan failed: {e}")),
    }
    Ok(all_active)
}

/// Removes old package versions from the cache: keeps `keep_old` versions of installed
/// packages and `keep_uninstalled` of uninstalled ones. Each output line is logged.
pub fn clean_cache(
    sys: &dyn Sys,
    keep_old: u32,
    keep_uninstalled: u32,
    out: &dyn Fn(Event),
) -> Result<(), String> {
    if keep_old > MAX_KEEP || keep_uninstalled > MAX_KEEP {
        return Err("Invalid keep count".into());
    }
    for arg in [format!("-rk{keep_old}"), format!("-ruk{keep_uninstalled}")] {
        let o = run_ok(sys, &["paccache", &arg])?;
        for stream in [&o.stdout, &o.stderr] {
            for line in String::from_utf8_lossy(stream).lines() {
                if !line.trim().is_empty() {
                    log(out, LogLevel::Info, line.trim_end());
                }
            }
        }
    }
    Ok(())
}

/// Where configs are backed up before the helper changes them.
pub const BACKUP_ROOT: &str = "/var/lib/cachy-nichy/backups";

/// Backups go to `<root>/<stamp>/<absolute original path>`. The stamp directory is
/// chosen once per process (on the first save) and created exclusively: if another
/// process already made one with the same time stamp, `-1`, `-2`... is appended. A backup
/// file is never overwritten.
pub struct Backups {
    root: PathBuf,
    stamp: String,
    dir: std::cell::OnceCell<PathBuf>,
    warnings: std::cell::RefCell<Vec<String>>,
}

impl Backups {
    /// [`BACKUP_ROOT`], stamped with the UTC time now.
    pub fn system() -> Self {
        Backups {
            root: PathBuf::from(BACKUP_ROOT),
            stamp: chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string(),
            dir: std::cell::OnceCell::new(),
            warnings: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn new(root: PathBuf, stamp: &str) -> Self {
        Backups {
            root,
            stamp: stamp.to_string(),
            dir: std::cell::OnceCell::new(),
            warnings: Default::default(),
        }
    }

    /// Problems that didn't stop a backup (to be logged as warnings), oldest first.
    pub fn take_warnings(&self) -> Vec<String> {
        self.warnings.take()
    }

    /// This process's stamp directory, created (mode 0700) on first use.
    fn stamp_dir(&self) -> Result<&Path, String> {
        if let Some(d) = self.dir.get() {
            return Ok(d);
        }
        let mkdir = |d: &Path, recursive: bool| {
            std::fs::DirBuilder::new()
                .recursive(recursive)
                .mode(0o700)
                .create(d)
        };
        mkdir(&self.root, true)
            .map_err(|e| format!("couldn't create {}: {e}", self.root.display()))?;
        for n in 0..1000u32 {
            let name = match n {
                0 => self.stamp.clone(),
                n => format!("{}-{n}", self.stamp),
            };
            let d = self.root.join(name);
            match mkdir(&d, false) {
                Ok(()) => {
                    std::fs::File::open(&self.root)
                        .and_then(|f| f.sync_all())
                        .map_err(|e| format!("couldn't sync {}: {e}", self.root.display()))?;
                    return Ok(self.dir.get_or_init(|| d));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("couldn't create {}: {e}", d.display())),
            }
        }
        Err(format!(
            "too many backups stamped {} in {}",
            self.stamp,
            self.root.display()
        ))
    }

    /// Copies `original` (a regular file, never a symlink, in a folder reached without
    /// symlinks) into this backup, keeping its mode, owner and mtime. Directories it
    /// creates are mode 0700. Fails rather than overwrite an existing backup. Returns the
    /// copy's path.
    pub fn save(&self, original: &Path) -> Result<PathBuf, String> {
        let rel = relative(original).ok_or("it isn't an absolute path")?;
        let meta = std::fs::symlink_metadata(original).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Err("it's a symlink".into());
        }
        if !meta.is_file() {
            return Err("it isn't a regular file".into());
        }
        let parent = original.parent().ok_or("it has no parent directory")?;
        if std::fs::canonicalize(parent).map_err(|e| e.to_string())? != parent {
            return Err("its folder is a symlink.".into());
        }
        let dest = self.stamp_dir()?.join(rel);
        let dir = dest.parent().ok_or("it has no parent directory")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
        let warn = |w: String| self.warnings.borrow_mut().push(w);
        copy_preserving(original, &dest, Place::NoReplace, &warn).map_err(|e| e.to_string())?;
        Ok(dest)
    }

    /// The newest backup of `original` under `root`: the latest stamp directory (by time
    /// stamp, then numeric `-N` suffix) that holds it as a regular file. Symlinks are
    /// ignored.
    pub fn latest(root: &Path, original: &Path) -> Option<PathBuf> {
        let rel = relative(original)?;
        let mut stamps: Vec<(String, u32)> = std::fs::read_dir(root)
            .ok()?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .map(|name| {
                let n = name
                    .rsplit_once('-')
                    .filter(|(base, _)| base.contains('-'))
                    .and_then(|(_, n)| n.parse::<u32>().ok());
                (name, n.unwrap_or(0))
            })
            .collect();
        let base = |name: &str, n: u32| -> String {
            if n == 0 {
                name.to_string()
            } else {
                name.rsplit_once('-').map_or(name, |(b, _)| b).to_string()
            }
        };
        stamps.sort_unstable_by(|(a, an), (b, bn)| (base(b, *bn), bn).cmp(&(base(a, *an), an)));
        stamps
            .into_iter()
            .map(|(s, _)| root.join(s).join(rel))
            .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()))
    }
}

/// `p` without its leading `/`, if it is absolute and has only plain components (no
/// `..`), so it can be joined below a backup directory without escaping it.
fn relative(p: &Path) -> Option<&Path> {
    let rel = p.strip_prefix("/").ok()?;
    let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
    (plain && rel.components().next().is_some()).then_some(rel)
}

/// How [`copy_preserving`] puts the finished copy in place.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// rename() over whatever is at the destination (restore).
    Replace,
    /// hard_link(): fails if anything is already at the destination (backups).
    NoReplace,
}

/// Copies the regular file `src` to `dst` like `cp -a`: contents, then owner, mode and
/// times. Symlinks are never followed: `src` is opened with O_NOFOLLOW, and the copy is
/// written to a new temp file next to `dst`, then renamed over it (a symlink at `dst` is
/// replaced, not written through) or, with [`Place::NoReplace`], hard-linked to it (an
/// existing `dst` is an error). The directory is fsynced afterwards. On
/// [`CopyError::NotPlaced`] `dst` is untouched and the temp file removed; on
/// [`CopyError::Unsynced`] the copy is in place but the folder sync failed.
fn copy_preserving(
    src: &Path,
    dst: &Path,
    place: Place,
    warn: &dyn Fn(String),
) -> Result<(), CopyError> {
    copy_to_place(src, dst, place, warn).map_err(CopyError::NotPlaced)?;
    let dir = dst.parent().unwrap_or(Path::new("/"));
    sync_dir(dir).map_err(CopyError::Unsynced)
}

/// Why [`copy_preserving`] failed: before or after the copy was put at `dst`.
#[derive(Debug)]
enum CopyError {
    /// Nothing changed at `dst`.
    NotPlaced(io::Error),
    /// The copy is at `dst`; only the folder's fsync failed.
    Unsynced(io::Error),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CopyError::NotPlaced(e) | CopyError::Unsynced(e) => e.fmt(f),
        }
    }
}

/// [`copy_preserving`] up to putting the copy in place, without the folder sync.
fn copy_to_place(src: &Path, dst: &Path, place: Place, warn: &dyn Fn(String)) -> io::Result<()> {
    let mut from = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)?;
    let meta = from.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("it isn't a regular file"));
    }
    let dir = dst
        .parent()
        .ok_or_else(|| io::Error::other("no parent directory"))?;
    let name = dst
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".cachy-nichy-{}.tmp", std::process::id()));
    let tmp = dir.join(tmp_name);
    // create_new: fails rather than following anything already at `tmp`.
    let mut to = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let written = (|| {
        io::copy(&mut from, &mut to)?;
        // chown first: it may clear setuid/setgid bits, which the chmod then restores.
        std::os::unix::fs::fchown(&to, Some(meta.uid()), Some(meta.gid()))?;
        to.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        to.set_times(
            std::fs::FileTimes::new()
                .set_accessed(meta.accessed()?)
                .set_modified(meta.modified()?),
        )?;
        to.sync_all()?;
        match place {
            Place::Replace => std::fs::rename(&tmp, dst),
            Place::NoReplace => std::fs::hard_link(&tmp, dst),
        }
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    } else if place == Place::NoReplace
        && let Err(e) = std::fs::remove_file(&tmp)
    {
        warn(format!(
            "Couldn't remove the temporary file {}: {e}",
            tmp.display()
        ));
    }
    written
}

#[cfg(test)]
thread_local! {
    /// Tests: make [`sync_dir`] fail, as if the folder couldn't be synced.
    static FAIL_DIR_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// fsyncs the folder `dir`.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_DIR_SYNC.get() {
        return Err(io::Error::other("injected sync failure"));
    }
    std::fs::File::open(dir)?.sync_all()
}

/// fsyncs the folder holding `p`, after a rename into it.
fn sync_parent(p: &str) -> Result<(), String> {
    let dir = Path::new(p).parent().unwrap_or(Path::new("/"));
    std::fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("Replaced {p}, but couldn't sync {}: {e}", dir.display()))
}

/// Moves `path` to `original`, which didn't exist when checked: hard_link() then
/// remove, so an original that appears in between is never overwritten.
fn move_into_place(path: &str, original: &str) -> Result<(), String> {
    std::fs::hard_link(path, original).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            format!("Couldn't replace {original}: it appeared while replacing. Try again.")
        } else {
            format!("Couldn't replace {original} with {path}: {e}")
        }
    })?;
    std::fs::remove_file(path)
        .map_err(|e| format!("Replaced {original}, but couldn't remove {path}: {e}"))?;
    sync_parent(original)
}

/// Replaces the original config with `path` (like pacdiff's overwrite), removes `path`,
/// or only backs up the original (before a merge). `path` must be a `.pacnew` file that
/// `pacdiff -o` lists right now. Replace backs the original up first and is refused for
/// account databases, symlinks and replacements that would break the system.
///
/// `Ok(Some(line))` is a note for the log (Info): Replace found no original, so the
/// `.pacnew` was moved into place without a backup (see [`placed_without_backup`]).
pub fn pacnew(
    sys: &dyn Sys,
    backups: &Backups,
    path: &str,
    action: PacnewAction,
) -> Result<Option<String>, String> {
    pacnew_in(sys, backups, "/etc/", path, action)
}

/// [`pacnew`], where `prefix` stands in for `/etc/` when deciding whether a file is an
/// account database or a risky replacement (tests use a temp dir). Files are always used
/// at the paths `pacdiff -o` lists.
fn pacnew_in(
    sys: &dyn Sys,
    backups: &Backups,
    prefix: &str,
    path: &str,
    action: PacnewAction,
) -> Result<Option<String>, String> {
    let refuse = || format!("Refusing: {path} isn't a pending .pacnew file");
    let Some(original) = path.strip_suffix(".pacnew") else {
        return Err(refuse());
    };
    if original.is_empty() {
        return Err(refuse());
    }
    // 1. Membership.
    let o = run_ok(sys, &["pacdiff", "-o"])?;
    // Only .pacnew files (not .pacsave/.pacorig), compared exactly: `lines()` already
    // drops the newline.
    let listed = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| l.ends_with(".pacnew"))
        .any(|l| l == path);
    if !listed {
        return Err(refuse());
    }
    // The name the checks know the file by: identical to `original` unless testing.
    let known = match original.strip_prefix(prefix) {
        Some(rest) if prefix != "/etc/" => format!("/etc/{rest}"),
        _ => original.to_string(),
    };
    // A folder reached through a symlink would let the backup or the new file land
    // somewhere else. Remove only deletes the listed .pacnew, so it is unaffected.
    if action != PacnewAction::Remove {
        let parent = Path::new(original)
            .parent()
            .ok_or_else(|| format!("Couldn't read {original}: it has no folder"))?;
        let real = std::fs::canonicalize(parent)
            .map_err(|e| format!("Couldn't read the folder of {original}: {e}"))?;
        if real != parent {
            return Err(match action {
                PacnewAction::Backup => {
                    format!("Couldn't back up {original}: its folder is a symlink.")
                }
                _ => format!("Refusing to replace {original}: its folder is a symlink."),
            });
        }
    }
    match action {
        PacnewAction::Replace => {
            // 2. Account databases.
            if is_account_db(&known) {
                return Err(account_db_refusal(original));
            }
            // 3. Symlinks: rename() would replace the link itself, not the file it
            // points to.
            match std::fs::symlink_metadata(original) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(symlink_refusal(original));
                }
                Ok(_) => {}
                // No original: nothing to lose, so no risk check and no backup.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    move_into_place(path, original)?;
                    return Ok(Some(placed_without_backup(path, original)));
                }
                Err(e) => return Err(format!("Couldn't read {original}: {e}")),
            }
            // 4. Risk.
            let read = |p: &str| {
                std::fs::read(p)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .map_err(|e| format!("Couldn't read {p}: {e}"))
            };
            let current = read(original)?;
            let new = read(path)?;
            if let Some(reason) = replace_risk(&known, &current, &new) {
                return Err(format!(
                    "Refusing to replace {original}: {reason}. Delete the .pacnew to keep yours, or merge it."
                ));
            }
            // 5. Backup: on failure nothing has changed.
            backups
                .save(Path::new(original))
                .map_err(|e| format!("Couldn't back up {original}: {e}"))?;
            // 6. Rename.
            std::fs::rename(path, original)
                .map_err(|e| format!("Couldn't replace {original} with {path}: {e}"))?;
            sync_parent(original).map(|()| None)
        }
        PacnewAction::Remove => std::fs::remove_file(path)
            .map(|()| None)
            .map_err(|e| format!("Couldn't remove {path}: {e}")),
        PacnewAction::Backup => {
            // The first step of a merge: merging through a symlink would edit whatever
            // it points to, so it is refused like Replace.
            if std::fs::symlink_metadata(original).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(symlink_refusal(original));
            }
            backups
                .save(Path::new(original))
                .map(|_| None)
                .map_err(|e| format!("Couldn't back up {original}: {e}"))
        }
    }
}

/// Copies the newest backup of `original` (under [`BACKUP_ROOT`] in production) back
/// into place, keeping its mode, owner and mtime. The backup is kept.
///
/// This is a one-step undo: it always uses the latest backup. Earlier backups stay on
/// disk (backups are never overwritten) but are not reachable from here.
pub fn restore(backups_root: &Path, original: &str) -> Result<(), String> {
    restore_in("/etc/", backups_root, original)
}

/// [`restore`] for files under `prefix` (tests use a temp dir in place of `/etc/`).
fn restore_in(prefix: &str, backups_root: &Path, original: &str) -> Result<(), String> {
    let path = Path::new(original);
    let allowed =
        original.len() > prefix.len() && original.starts_with(prefix) && relative(path).is_some();
    if !allowed {
        return Err(format!(
            "Refusing to restore {original}: only files under {prefix} can be restored"
        ));
    }
    // The folder must be reached without symlinks, so the write can't land outside
    // `prefix`.
    let parent = path
        .parent()
        .ok_or_else(|| format!("Refusing to restore {original}: it has no folder"))?;
    let real =
        std::fs::canonicalize(parent).map_err(|e| format!("Couldn't restore {original}: {e}"))?;
    if real != parent || !real.starts_with(prefix) {
        return Err(format!(
            "Refusing to restore {original}: its folder is a symlink."
        ));
    }
    let exists = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!("Refusing to restore {original}: it's a symlink"));
        }
        Ok(m) if !m.is_file() => {
            return Err(format!(
                "Refusing to restore {original}: it isn't a regular file"
            ));
        }
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("Couldn't restore {original}: {e}")),
    };
    let Some(saved) = Backups::latest(backups_root, path) else {
        return Err(format!("No backup of {original} was found."));
    };
    // Undoing a Replace: keep the version being replaced (usually the upstream one) as
    // the .pacnew, so it is pending again and can be merged later.
    let kept = if exists {
        keep_as_pacnew(original, &saved)?
    } else {
        None
    };
    match copy_preserving(&saved, path, Place::Replace, &|_| {}) {
        Ok(()) => Ok(()),
        // Restored: the .pacnew is now the only name of the replaced version; keep it.
        Err(CopyError::Unsynced(e)) => Err(format!(
            "Restored {original}, but couldn't sync the folder: {e}"
        )),
        Err(CopyError::NotPlaced(e)) => {
            // The original is untouched: drop the extra name it was given.
            if let Some(p) = &kept {
                let _ = std::fs::remove_file(p);
            }
            Err(format!(
                "Couldn't restore {original} from {}: {e}",
                saved.display()
            ))
        }
    }
}

/// Before restoring `saved` over `original`: if the current file differs from it, gives
/// the current file the name `<original>.pacnew` too (hard_link(), so an existing
/// `.pacnew` is never overwritten; then it is skipped). The restore's rename then takes
/// the original name away from it, so the current file ends up only at the `.pacnew`.
/// Returns the `.pacnew` path if it was made.
fn keep_as_pacnew(original: &str, saved: &Path) -> Result<Option<String>, String> {
    if same_content(Path::new(original), saved)
        .map_err(|e| format!("Couldn't restore {original}: {e}"))?
    {
        return Ok(None);
    }
    let pending = format!("{original}.pacnew");
    match std::fs::hard_link(original, &pending) {
        Ok(()) => Ok(Some(pending)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(format!(
            "Couldn't restore {original}: couldn't keep the current version as {pending}: {e}"
        )),
    }
}

/// Whether regular files `a` and `b` (opened without following symlinks) hold the same
/// bytes: sizes first, then contents in 64 KiB chunks.
fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    use io::Read;
    let open = |p: &Path| {
        std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(p)
    };
    let (mut fa, mut fb) = (open(a)?, open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            // Same size, so b should be at its end too (unless it grew meanwhile).
            return Ok(fb.read(&mut bb[..1])? == 0);
        }
        // Read exactly n bytes of b to line up with a's chunk.
        if let Err(e) = fb.read_exact(&mut bb[..n]) {
            return if e.kind() == io::ErrorKind::UnexpectedEof {
                Ok(false)
            } else {
                Err(e)
            };
        }
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// After installing kernel-modules-hook: enable the unit that removes the old kernel's
/// modules after a reboot. A failure is logged as a warning; it never fails the install.
pub fn enable_modules_cleanup(sys: &dyn Sys, out: &dyn Fn(Event)) {
    match run_ok(
        sys,
        &[
            "/usr/bin/systemctl",
            "enable",
            "linux-modules-cleanup.service",
        ],
    ) {
        Ok(_) => log(out, LogLevel::Info, "Enabled linux-modules-cleanup.service"),
        Err(e) => log(
            out,
            LogLevel::Warning,
            format!("Couldn't enable linux-modules-cleanup.service: {e}"),
        ),
    }
}

/// `pacman -D --asexplicit` (`explicit`) or `--asdeps` for `names`. Like pacman, holds the
/// db lock through an empty transaction while it writes the local db, so no other package
/// manager runs meanwhile. Every name is checked (installed; a protected package or a
/// pacman.conf `HoldPkg` entry (`hold`) is never made a dependency) after taking the lock
/// and before anything changes.
pub fn set_reason(
    alpm: &mut Alpm,
    names: &[String],
    explicit: bool,
    hold: &[String],
    out: &dyn Fn(Event),
) -> Result<(), String> {
    let lockfile = alpm.lockfile().to_string();
    alpm.trans_init(TransFlag::NONE)
        .map_err(|e| crate::txn::describe(&crate::txn::alpm_failure(e, &lockfile), &[]))?;
    let res = set_reason_locked(alpm, names, explicit, hold, out);
    if let Err(e) = alpm.trans_release() {
        log(
            out,
            LogLevel::Warning,
            format!("Releasing the database lock failed: {e}"),
        );
    }
    res
}

fn set_reason_locked(
    alpm: &Alpm,
    names: &[String],
    explicit: bool,
    hold: &[String],
    out: &dyn Fn(Event),
) -> Result<(), String> {
    let db = alpm.localdb();
    for name in names {
        db.pkg(name.as_str())
            .map_err(|_| crate::txn::not_installed(name))?;
    }
    if !explicit {
        let dm = nichy_alpm::display_manager_package(alpm);
        if let Some(bad) =
            crate::txn::first_protected(names.iter().map(String::as_str), dm.as_deref())
        {
            return Err(protected_reason_refusal(bad));
        }
        if let Some(bad) = names.iter().find(|n| nichy_post::is_held_pkg(n, hold)) {
            return Err(hold_pkg_reason_refusal(bad));
        }
    }
    let (reason, what) = if explicit {
        (PackageReason::Explicit, "explicitly installed")
    } else {
        (PackageReason::Depend, "a dependency")
    };
    let mut changed: Vec<&str> = Vec::new();
    for name in names {
        let pkg = db
            .pkg(name.as_str())
            .map_err(|_| crate::txn::not_installed(name))?;
        if pkg.reason() == reason {
            continue;
        }
        if let Err(e) = pkg.set_reason(reason) {
            return Err(if changed.is_empty() {
                format!("Couldn't change the install reason of {name}: {e}")
            } else {
                format!(
                    "Changed {} before failing on {name}: {e}",
                    changed.join(", ")
                )
            });
        }
        changed.push(name);
        if let Err(e) = alpm.log_action("cachy-nichy", format!("marked {name} as {what}\n")) {
            log(
                out,
                LogLevel::Warning,
                format!("Could not write to the pacman log: {e}"),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    /// Records every command and sleep. Replies are looked up by the full argv joined with
    /// spaces, then by argv[0..2]; anything else succeeds with empty output.
    #[derive(Default)]
    struct FakeSys {
        replies: HashMap<String, (i32, String)>,
        /// One-shot replies, used (in order) before `replies`.
        queued: RefCell<HashMap<String, std::collections::VecDeque<(i32, String)>>>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeSys {
        fn reply(mut self, key: &str, code: i32, stdout: &str) -> Self {
            self.replies.insert(key.into(), (code, stdout.into()));
            self
        }
        fn reply_once(self, key: &str, code: i32, stdout: &str) -> Self {
            self.queued
                .borrow_mut()
                .entry(key.into())
                .or_default()
                .push_back((code, stdout.into()));
            self
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Sys for FakeSys {
        fn run(&self, argv: &[&str]) -> io::Result<Output> {
            let full = argv.join(" ");
            self.calls.borrow_mut().push(full.clone());
            let short = argv[..argv.len().min(2)].join(" ");
            let queued = {
                let mut q = self.queued.borrow_mut();
                [&full, &short]
                    .into_iter()
                    .find_map(|k| q.get_mut(k.as_str()).and_then(|v| v.pop_front()))
            };
            let (code, stdout) = queued
                .or_else(|| {
                    self.replies
                        .get(&full)
                        .or_else(|| self.replies.get(&short))
                        .cloned()
                })
                .unwrap_or((0, String::new()));
            Ok(Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            })
        }
        fn sleep(&self, d: Duration) {
            self.calls
                .borrow_mut()
                .push(format!("sleep {}", d.as_secs()));
        }
    }

    const SCAN: &str = "checkservices -F";

    fn scan_output(units: &[&str]) -> String {
        let mut s = String::from("==> Services with broken links or deleted files:\n");
        for u in units {
            s.push_str(&format!("  -> '{u}' (pid 42)\n"));
        }
        s
    }

    fn units(u: &[&str]) -> Vec<String> {
        u.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn scan_passes_dm_excludes_and_no_reload() {
        let sys = FakeSys::default().reply(SCAN, 0, &scan_output(&["sshd.service"]));
        assert_eq!(scan_services(&sys).unwrap(), units(&["sshd.service"]));
        let calls = sys.calls();
        assert_eq!(calls.len(), 1);
        let argv: Vec<&str> = calls[0].split(' ').collect();
        assert_eq!(
            &argv[..7],
            &["checkservices", "-F", "-P", "-R", "-L", "-A", "-Z"]
        );
        assert!(calls[0].contains("-i sddm.service"), "{}", calls[0]);
        for dm in DM_UNITS {
            assert!(calls[0].contains(&format!("-i {dm}")), "{dm} not excluded");
        }
    }

    #[test]
    fn scan_failure_is_an_error() {
        let sys = FakeSys::default().reply(SCAN, 1, "");
        assert!(scan_services(&sys).is_err());
    }

    #[test]
    fn restart_refuses_unlisted_and_network_units() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let scan = scan_output(&["sshd.service", "NetworkManager.service"]);

        let sys = FakeSys::default().reply(SCAN, 0, &scan);
        assert_eq!(
            restart_services(&sys, &units(&["sshd.service", "evil.service"]), &out),
            Err("Refusing to restart evil.service: it isn't in the list of services that need a restart".into())
        );
        assert!(
            !sys.calls().iter().any(|c| c.starts_with("systemctl")),
            "{:?}",
            sys.calls()
        );

        let sys = FakeSys::default().reply(SCAN, 0, &scan);
        assert_eq!(
            restart_services(&sys, &units(&["sshd.service", "NetworkManager.service"]), &out),
            Err("Refusing to restart NetworkManager.service: network and Bluetooth services only pick up updates on reboot".into())
        );
        assert!(
            !sys.calls().iter().any(|c| c.starts_with("systemctl")),
            "{:?}",
            sys.calls()
        );
        assert!(evs.borrow().is_empty());
    }

    #[test]
    fn restart_reloads_then_restarts_one_at_a_time() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default()
            .reply(
                SCAN,
                0,
                &scan_output(&["a.service", "b.service", "c.service"]),
            )
            .reply("systemctl is-active", 0, "active\n");
        assert_eq!(
            restart_services(&sys, &units(&["a.service", "b.service"]), &out),
            Ok(true)
        );
        let calls = sys.calls();
        assert!(calls[0].starts_with("checkservices "));
        assert_eq!(
            &calls[1..8],
            &[
                "systemctl daemon-reload",
                "systemctl restart a.service",
                "sleep 3",
                "systemctl is-active a.service",
                "systemctl restart b.service",
                "sleep 3",
                "systemctl is-active b.service",
            ]
        );
        assert_eq!(
            evs.borrow()[..2],
            [
                Event::ServiceResult {
                    unit: "a.service".into(),
                    active: true,
                    state: "active".into()
                },
                Event::ServiceResult {
                    unit: "b.service".into(),
                    active: true,
                    state: "active".into()
                },
            ]
        );
    }

    #[test]
    fn restart_rescans_and_emits_services() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default()
            .reply_once(SCAN, 0, &scan_output(&["a.service", "b.service"]))
            .reply_once(SCAN, 0, &scan_output(&["b.service"]))
            .reply("systemctl is-active", 0, "active\n");
        assert_eq!(
            restart_services(&sys, &units(&["a.service"]), &out),
            Ok(true)
        );
        let calls = sys.calls();
        assert!(
            calls.last().unwrap().starts_with("checkservices "),
            "{calls:?}"
        );
        assert_eq!(
            *evs.borrow(),
            vec![
                Event::ServiceResult {
                    unit: "a.service".into(),
                    active: true,
                    state: "active".into()
                },
                Event::Services {
                    units: units(&["b.service"])
                },
            ]
        );
    }

    #[test]
    fn failed_rescan_after_restart_is_a_warning() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default()
            .reply_once(SCAN, 0, &scan_output(&["a.service"]))
            .reply_once(SCAN, 1, "")
            .reply("systemctl is-active", 0, "active\n");
        assert_eq!(
            restart_services(&sys, &units(&["a.service"]), &out),
            Ok(true)
        );
        let evs = evs.borrow();
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert!(matches!(&evs[0], Event::ServiceResult { .. }));
        assert!(
            matches!(&evs[1], Event::Log { level: LogLevel::Warning, line }
                if line.starts_with("Service scan failed: ")),
            "{evs:?}"
        );
    }

    #[test]
    fn restart_reports_inactive_unit() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default()
            .reply(SCAN, 0, &scan_output(&["a.service"]))
            .reply("systemctl is-active", 3, "failed\n");
        assert_eq!(
            restart_services(&sys, &units(&["a.service"]), &out),
            Ok(false)
        );
        assert_eq!(
            evs.borrow()[..1],
            [Event::ServiceResult {
                unit: "a.service".into(),
                active: false,
                state: "failed".into()
            }]
        );
    }

    #[test]
    fn clean_cache_runs_both_with_counts() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default()
            .reply("paccache -rk3", 0, "==> finished: 2 packages removed\n")
            .reply(
                "paccache -ruk0",
                0,
                "==> no candidate packages found for pruning\n",
            );
        assert_eq!(clean_cache(&sys, 3, 0, &out), Ok(()));
        assert_eq!(sys.calls(), vec!["paccache -rk3", "paccache -ruk0"]);
        assert_eq!(
            *evs.borrow(),
            vec![
                Event::Log {
                    level: LogLevel::Info,
                    line: "==> finished: 2 packages removed".into()
                },
                Event::Log {
                    level: LogLevel::Info,
                    line: "==> no candidate packages found for pruning".into()
                },
            ]
        );
    }

    #[test]
    fn clean_cache_rejects_huge_counts() {
        let out = |_| {};
        let sys = FakeSys::default();
        assert_eq!(
            clean_cache(&sys, 101, 0, &out),
            Err("Invalid keep count".into())
        );
        assert_eq!(
            clean_cache(&sys, 3, u32::MAX, &out),
            Err("Invalid keep count".into())
        );
        assert!(sys.calls().is_empty());
        assert_eq!(clean_cache(&sys, 100, 100, &out), Ok(()));
    }

    #[test]
    fn pacnew_refuses_unlisted_path() {
        let dir = tempfile::tempdir().unwrap();
        let listed = dir.path().join("a.conf.pacnew");
        let other = dir.path().join("b.conf.pacnew");
        let not_pacnew = dir.path().join("a.conf");
        for p in [&listed, &other, &not_pacnew] {
            std::fs::write(p, "x").unwrap();
        }
        let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("{}\n", listed.display()));
        for p in [&other, &not_pacnew] {
            let p = p.to_str().unwrap();
            for action in [
                PacnewAction::Replace,
                PacnewAction::Remove,
                PacnewAction::Backup,
            ] {
                assert_eq!(
                    pacnew(&sys, &nobk(), p, action),
                    Err(format!("Refusing: {p} isn't a pending .pacnew file"))
                );
            }
        }
        // A listed .pacsave is not a .pacnew either.
        let pacsave = dir.path().join("c.conf.pacsave");
        std::fs::write(&pacsave, "x").unwrap();
        let p = pacsave.to_str().unwrap();
        let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("{p}\n"));
        assert_eq!(
            pacnew(&sys, &nobk(), p, PacnewAction::Remove),
            Err(format!("Refusing: {p} isn't a pending .pacnew file"))
        );
        for p in [&listed, &other, &not_pacnew, &pacsave] {
            assert!(p.exists(), "{} was touched", p.display());
        }
    }

    #[test]
    fn pacnew_replace_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let bk = backups_in(dir.path());
        let orig = dir.path().join("a.conf");
        let new = dir.path().join("a.conf.pacnew");
        std::fs::write(&orig, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        let p = new.to_str().unwrap();
        let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("/etc/other.pacnew\n{p}\n"));

        assert_eq!(pacnew(&sys, &bk, p, PacnewAction::Replace), Ok(None));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "new");
        assert!(!new.exists());

        std::fs::write(&new, "newer").unwrap();
        assert_eq!(pacnew(&sys, &bk, p, PacnewAction::Remove), Ok(None));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "new");
        assert!(!new.exists());
        assert_eq!(sys.calls(), vec!["pacdiff -o", "pacdiff -o"]);
    }

    #[test]
    fn pacnew_refuses_replacing_account_dbs() {
        for original in ["/etc/passwd", "/etc/shadow", "/etc/group", "/etc/gshadow"] {
            let p = format!("{original}.pacnew");
            let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("{p}\n"));
            assert_eq!(
                pacnew(&sys, &nobk(), &p, PacnewAction::Replace),
                Err(format!(
                    "Refusing to replace {original}: it holds your user accounts. Use m to merge it."
                ))
            );
            // Remove is still allowed: it gets past the checks (and fails here only
            // because the file doesn't exist or isn't ours).
            let removed = pacnew(&sys, &nobk(), &p, PacnewAction::Remove);
            assert!(
                removed
                    .as_ref()
                    .is_err_and(|e| e.starts_with(&format!("Couldn't remove {p}"))),
                "{removed:?}"
            );
        }
    }

    #[test]
    fn pacnew_refuses_replacing_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.conf");
        let orig = dir.path().join("a.conf");
        let new = dir.path().join("a.conf.pacnew");
        std::fs::write(&target, "old").unwrap();
        std::os::unix::fs::symlink(&target, &orig).unwrap();
        std::fs::write(&new, "new").unwrap();
        let p = new.to_str().unwrap();
        let o = orig.to_str().unwrap();
        let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("{p}\n"));
        assert_eq!(
            pacnew(&sys, &nobk(), p, PacnewAction::Replace),
            Err(format!(
                "Refusing to replace {o}: it's a symlink. Delete the .pacnew to keep yours, or edit the file it points to."
            ))
        );
        assert!(orig.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
        assert!(new.exists());
    }

    #[test]
    fn pacnew_membership_is_exact() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("a.conf.pacnew");
        std::fs::write(&new, "new").unwrap();
        let p = new.to_str().unwrap();
        // A listed line with trailing whitespace is a different path.
        let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("{p} \n"));
        assert_eq!(
            pacnew(&sys, &nobk(), p, PacnewAction::Remove),
            Err(format!("Refusing: {p} isn't a pending .pacnew file"))
        );
        assert!(new.exists());
    }

    /// A backup root nothing may be written to: the tests that use it never get that far.
    fn nobk() -> Backups {
        Backups::new(
            PathBuf::from("/nonexistent/cachy-nichy-test-backups"),
            STAMP,
        )
    }

    const STAMP: &str = "20261130-120000";

    fn backups_in(dir: &Path) -> Backups {
        Backups::new(dir.join("backups"), STAMP)
    }

    /// Where `original` is backed up under `root` with `stamp`.
    fn backup_path(root: &Path, stamp: &str, original: &Path) -> PathBuf {
        root.join(stamp).join(original.strip_prefix("/").unwrap())
    }

    fn mode(p: &Path) -> u32 {
        std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    fn mtime(p: &Path) -> std::time::SystemTime {
        std::fs::symlink_metadata(p).unwrap().modified().unwrap()
    }

    const OLD_TIME: std::time::SystemTime = std::time::SystemTime::UNIX_EPOCH;

    /// Writes `text` to `p` with `mode` and an old mtime.
    fn write_file(p: &Path, text: &str, mode: u32) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(OLD_TIME)
            .unwrap();
    }

    fn listing(p: &Path) -> FakeSys {
        FakeSys::default().reply("pacdiff -o", 0, &format!("{}\n", p.display()))
    }

    #[test]
    fn replace_backs_up_then_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("etc/app/a.conf");
        let new = dir.path().join("etc/app/a.conf.pacnew");
        write_file(&orig, "old", 0o640);
        write_file(&new, "new", 0o644);
        let bk = backups_in(dir.path());
        let sys = listing(&new);
        assert_eq!(
            pacnew(&sys, &bk, new.to_str().unwrap(), PacnewAction::Replace),
            Ok(None)
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "new");
        assert!(!new.exists());

        let root = dir.path().join("backups");
        let saved = backup_path(&root, STAMP, &orig);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "old");
        assert_eq!(mode(&saved), 0o640);
        assert_eq!(mtime(&saved), OLD_TIME);
        let meta = std::fs::metadata(&saved).unwrap();
        let src_owner = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(meta.uid(), src_owner.uid());
        // Every directory the backup created is private.
        let mut d = saved.parent().unwrap();
        loop {
            assert_eq!(mode(d), 0o700, "{}", d.display());
            if d == root {
                break;
            }
            d = d.parent().unwrap();
        }
        assert_eq!(Backups::latest(&root, &orig), Some(saved));
    }

    #[test]
    fn replace_refuses_risky_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let orig = dir.path().join("etc/pacman.conf");
        let new = dir.path().join("etc/pacman.conf.pacnew");
        let cur = "[options]\nArchitecture = auto\n[cachyos]\nInclude = x\n[core]\nInclude = y\n[cachyos-v3]\nInclude = z\n";
        let upd = "[options]\nArchitecture = auto\n[core]\nInclude = y\n";
        write_file(&orig, cur, 0o644);
        write_file(&new, upd, 0o644);
        let bk = backups_in(dir.path());
        let sys = listing(&new);
        let o = orig.to_str().unwrap();
        assert_eq!(
            pacnew_in(
                &sys,
                &bk,
                &prefix,
                new.to_str().unwrap(),
                PacnewAction::Replace
            ),
            Err(format!(
                "Refusing to replace {o}: the new version drops these repositories: cachyos, cachyos-v3. Delete the .pacnew to keep yours, or merge it."
            ))
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), cur);
        assert_eq!(std::fs::read_to_string(&new).unwrap(), upd);
        assert!(!dir.path().join("backups").exists());

        // Generated files are refused wherever they are, through the public entry point.
        let gen_orig = dir.path().join("gen.conf");
        let gen_new = dir.path().join("gen.conf.pacnew");
        write_file(&gen_orig, "# Generated by mkinitcpio.\nx\n", 0o644);
        write_file(&gen_new, "y\n", 0o644);
        let g = gen_orig.to_str().unwrap();
        assert_eq!(
            pacnew(
                &listing(&gen_new),
                &bk,
                gen_new.to_str().unwrap(),
                PacnewAction::Replace
            ),
            Err(format!(
                "Refusing to replace {g}: it is generated by mkinitcpio. Delete the .pacnew to keep yours, or merge it."
            ))
        );
        assert!(gen_new.exists());
        assert!(!dir.path().join("backups").exists());

        // Remove is still allowed for a risky file.
        assert_eq!(
            pacnew_in(
                &sys,
                &bk,
                &prefix,
                new.to_str().unwrap(),
                PacnewAction::Remove
            ),
            Ok(None)
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), cur);
    }

    #[test]
    fn replace_aborts_when_backup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("a.conf");
        let new = dir.path().join("a.conf.pacnew");
        write_file(&orig, "old", 0o644);
        write_file(&new, "new", 0o644);
        // A regular file where the backup root should be: no directory can be made in it,
        // even by root.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "").unwrap();
        let bk = Backups::new(blocker.join("backups"), STAMP);
        let o = orig.to_str().unwrap();
        let res = pacnew(
            &listing(&new),
            &bk,
            new.to_str().unwrap(),
            PacnewAction::Replace,
        );
        assert!(
            res.as_ref()
                .is_err_and(|e| e.starts_with(&format!("Couldn't back up {o}: "))),
            "{res:?}"
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new");
    }

    #[test]
    fn backup_action_saves_only() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("a.conf");
        let new = dir.path().join("a.conf.pacnew");
        write_file(&orig, "old", 0o600);
        write_file(&new, "new", 0o644);
        let bk = backups_in(dir.path());
        assert_eq!(
            pacnew(
                &listing(&new),
                &bk,
                new.to_str().unwrap(),
                PacnewAction::Backup
            ),
            Ok(None)
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new");
        let saved = backup_path(&dir.path().join("backups"), STAMP, &orig);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "old");
        assert_eq!(mode(&saved), 0o600);
        assert_eq!(mtime(&saved), OLD_TIME);

        // A symlinked original is refused and nothing is saved for it.
        let target = dir.path().join("target.conf");
        let link = dir.path().join("l.conf");
        let link_new = dir.path().join("l.conf.pacnew");
        write_file(&target, "t", 0o644);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_file(&link_new, "n", 0o644);
        let l = link.to_str().unwrap();
        assert_eq!(
            pacnew(
                &listing(&link_new),
                &bk,
                link_new.to_str().unwrap(),
                PacnewAction::Backup
            ),
            Err(format!(
                "Refusing to replace {l}: it's a symlink. Delete the .pacnew to keep yours, or edit the file it points to."
            ))
        );
        assert!(!backup_path(&dir.path().join("backups"), STAMP, &link).exists());
        assert!(link_new.exists());
    }

    #[test]
    fn restore_brings_back_latest() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let orig = dir.path().join("etc/app/a.conf");
        write_file(
            &backup_path(&root, "20261130-100000", &orig),
            "older",
            0o644,
        );
        write_file(
            &backup_path(&root, "20261130-110000", &orig),
            "newer",
            0o600,
        );
        // A later stamp without this file doesn't count.
        write_file(
            &backup_path(&root, "20261130-120000", &dir.path().join("etc/other")),
            "x",
            0o644,
        );
        write_file(&orig, "changed", 0o644);
        std::fs::File::options()
            .write(true)
            .open(&orig)
            .unwrap()
            .set_modified(std::time::SystemTime::now())
            .unwrap();
        let o = orig.to_str().unwrap();
        assert_eq!(restore_in(&prefix, &root, o), Ok(()));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "newer");
        assert_eq!(mode(&orig), 0o600);
        assert_eq!(mtime(&orig), OLD_TIME);
        // The backups are kept, and no temp file is left behind (the replaced version
        // is kept as the .pacnew).
        assert!(backup_path(&root, "20261130-110000", &orig).exists());
        assert!(backup_path(&root, "20261130-100000", &orig).exists());
        let mut left: Vec<_> = std::fs::read_dir(orig.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                std::ffi::OsString::from("a.conf"),
                std::ffi::OsString::from("a.conf.pacnew")
            ]
        );
        std::fs::remove_file(dir.path().join("etc/app/a.conf.pacnew")).unwrap();

        // A missing original is restored too.
        std::fs::remove_file(&orig).unwrap();
        assert_eq!(restore_in(&prefix, &root, o), Ok(()));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "newer");
    }

    #[test]
    fn restore_keeps_the_replaced_version_as_pacnew() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let orig = dir.path().join("etc/a.conf");
        let pending = dir.path().join("etc/a.conf.pacnew");
        let o = orig.to_str().unwrap();
        write_file(&backup_path(&root, STAMP, &orig), "mine", 0o644);
        write_file(&orig, "upstream", 0o640);
        assert_eq!(restore_in(&prefix, &root, o), Ok(()));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "mine");
        // The upstream version is pending again, as it was.
        assert_eq!(std::fs::read_to_string(&pending).unwrap(), "upstream");
        assert_eq!(mode(&pending), 0o640);

        // Same content as the backup: nothing to keep.
        std::fs::remove_file(&pending).unwrap();
        assert_eq!(restore_in(&prefix, &root, o), Ok(()));
        assert!(!pending.exists());

        // An existing .pacnew is never overwritten; the restore still happens.
        write_file(&orig, "upstream", 0o644);
        write_file(&pending, "newer upstream", 0o644);
        assert_eq!(restore_in(&prefix, &root, o), Ok(()));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&pending).unwrap(), "newer upstream");
    }

    #[test]
    fn restore_keeps_the_pacnew_when_only_the_folder_sync_fails() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let orig = dir.path().join("etc/a.conf");
        let pending = dir.path().join("etc/a.conf.pacnew");
        let o = orig.to_str().unwrap();
        write_file(&backup_path(&root, STAMP, &orig), "mine", 0o644);
        write_file(&orig, "upstream", 0o644);
        FAIL_DIR_SYNC.set(true);
        let res = restore_in(&prefix, &root, o);
        FAIL_DIR_SYNC.set(false);
        assert_eq!(
            res,
            Err(format!(
                "Restored {o}, but couldn't sync the folder: injected sync failure"
            ))
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "mine");
        // The upstream version's only name is kept.
        assert_eq!(std::fs::read_to_string(&pending).unwrap(), "upstream");
    }

    #[test]
    fn same_content_compares_sizes_then_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let big: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&a, &big).unwrap();
        std::fs::write(&b, &big).unwrap();
        assert!(same_content(&a, &b).unwrap());
        let mut other = big.clone();
        *other.last_mut().unwrap() ^= 1;
        std::fs::write(&b, &other).unwrap();
        assert!(!same_content(&a, &b).unwrap());
        std::fs::write(&b, &big[..big.len() - 1]).unwrap();
        assert!(!same_content(&a, &b).unwrap());
    }

    #[test]
    fn restore_refuses_a_symlinked_original() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let orig = dir.path().join("etc/a.conf");
        let target = dir.path().join("elsewhere");
        write_file(&backup_path(&root, STAMP, &orig), "saved", 0o644);
        write_file(&target, "target", 0o644);
        std::fs::create_dir_all(orig.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &orig).unwrap();
        let o = orig.to_str().unwrap();
        assert_eq!(
            restore_in(&prefix, &root, o),
            Err(format!("Refusing to restore {o}: it's a symlink"))
        );
        assert!(orig.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "target");

        // A backup that is a symlink is not used either.
        let orig2 = dir.path().join("etc/b.conf");
        write_file(&orig2, "mine", 0o644);
        let saved2 = backup_path(&root, STAMP, &orig2);
        std::os::unix::fs::symlink(&target, &saved2).unwrap();
        let o2 = orig2.to_str().unwrap();
        assert_eq!(
            restore_in(&prefix, &root, o2),
            Err(format!("No backup of {o2} was found."))
        );
        assert_eq!(std::fs::read_to_string(&orig2).unwrap(), "mine");
    }

    #[test]
    fn restore_refuses_paths_without_backup() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let orig = dir.path().join("etc/a.conf");
        write_file(&orig, "mine", 0o644);
        let o = orig.to_str().unwrap();
        // No backup root at all.
        assert_eq!(
            restore_in(&prefix, &root, o),
            Err(format!("No backup of {o} was found."))
        );
        // A backup root with other files only.
        write_file(
            &backup_path(&root, STAMP, &dir.path().join("etc/b.conf")),
            "b",
            0o644,
        );
        assert_eq!(
            restore_in(&prefix, &root, o),
            Err(format!("No backup of {o} was found."))
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "mine");
    }

    #[test]
    fn restore_refuses_outside_prefix_and_dotdot() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let outside = dir.path().join("secret");
        write_file(&outside, "mine", 0o644);
        // Backups exist, so only the path rules can refuse.
        write_file(&backup_path(&root, STAMP, &outside), "saved", 0o644);
        let dotdot = format!("{prefix}../secret");
        let rel = "etc/secret".to_string();
        for o in [
            outside.to_str().unwrap().to_string(),
            dotdot,
            rel,
            prefix.clone(),
        ] {
            assert_eq!(
                restore_in(&prefix, &root, &o),
                Err(format!(
                    "Refusing to restore {o}: only files under {prefix} can be restored"
                )),
                "{o}"
            );
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "mine");
        // The public entry point only allows /etc/.
        let o = outside.to_str().unwrap();
        assert_eq!(
            restore(&root, o),
            Err(format!(
                "Refusing to restore {o}: only files under /etc/ can be restored"
            ))
        );
        assert_eq!(
            restore(&root, "/etc/../root/x"),
            Err(
                "Refusing to restore /etc/../root/x: only files under /etc/ can be restored".into()
            )
        );
    }

    #[test]
    fn backups_with_the_same_stamp_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("backups");
        let orig = dir.path().join("a.conf");
        write_file(&orig, "first", 0o644);
        let one = Backups::new(root.clone(), STAMP);
        let first = one.save(&orig).unwrap();
        assert_eq!(first, backup_path(&root, STAMP, &orig));

        // The same instance never overwrites its own backup.
        write_file(&orig, "changed", 0o644);
        let again = one.save(&orig);
        assert!(again.is_err(), "{again:?}");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");

        // Another process with the same time stamp gets its own directory.
        let two = Backups::new(root.clone(), STAMP);
        let second = two.save(&orig).unwrap();
        assert_eq!(second, backup_path(&root, &format!("{STAMP}-1"), &orig));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "changed");
        assert_eq!(mode(&root.join(format!("{STAMP}-1"))), 0o700);
        assert_eq!(Backups::latest(&root, &orig), Some(second));
        // No temp files are left next to the backups.
        for d in [
            first.parent().unwrap(),
            backup_path(&root, &format!("{STAMP}-1"), &orig)
                .parent()
                .unwrap(),
        ] {
            let names: Vec<_> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(
                names,
                vec![std::ffi::OsString::from("a.conf")],
                "{}",
                d.display()
            );
        }
    }

    #[test]
    fn latest_orders_suffixed_stamps_numerically() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("backups");
        let orig = dir.path().join("a.conf");
        for (stamp, text) in [
            (STAMP.to_string(), "0"),
            (format!("{STAMP}-2"), "2"),
            (format!("{STAMP}-10"), "10"),
            ("20261130-110000-99".to_string(), "older"),
        ] {
            write_file(&backup_path(&root, &stamp, &orig), text, 0o644);
        }
        let latest = Backups::latest(&root, &orig).unwrap();
        assert_eq!(std::fs::read_to_string(latest).unwrap(), "10");
    }

    #[test]
    fn replace_with_missing_original_moves_the_pacnew_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let orig = dir.path().join("etc/pacman.conf");
        let new = dir.path().join("etc/pacman.conf.pacnew");
        write_file(&new, "[options]\n", 0o644);
        let bk = backups_in(dir.path());
        assert_eq!(
            pacnew_in(
                &listing(&new),
                &bk,
                &prefix,
                new.to_str().unwrap(),
                PacnewAction::Replace
            ),
            Ok(Some(format!(
                "Put {} in place as {} (there was no file to back up).",
                new.display(),
                orig.display()
            )))
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "[options]\n");
        assert!(!new.exists());
        // Nothing to lose, so nothing was backed up.
        assert!(!dir.path().join("backups").exists());
    }

    #[test]
    fn placing_a_missing_original_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("a.conf");
        let new = dir.path().join("a.conf.pacnew");
        write_file(&new, "new", 0o644);
        // The original appeared after the check.
        write_file(&orig, "appeared", 0o644);
        let (o, p) = (orig.to_str().unwrap(), new.to_str().unwrap());
        assert_eq!(
            move_into_place(p, o),
            Err(format!(
                "Couldn't replace {o}: it appeared while replacing. Try again."
            ))
        );
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "appeared");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new");

        std::fs::remove_file(&orig).unwrap();
        assert_eq!(move_into_place(p, o), Ok(()));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "new");
        assert!(!new.exists());
    }

    #[test]
    fn save_refuses_a_symlinked_folder() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let linked = dir.path().join("linked");
        write_file(&real.join("a.conf"), "old", 0o644);
        write_file(&real.join("a.conf.pacnew"), "new", 0o644);
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        let orig = linked.join("a.conf");
        let new = linked.join("a.conf.pacnew");
        let o = orig.to_str().unwrap();
        let bk = backups_in(dir.path());
        assert_eq!(
            pacnew(
                &listing(&new),
                &bk,
                new.to_str().unwrap(),
                PacnewAction::Backup
            ),
            Err(format!("Couldn't back up {o}: its folder is a symlink."))
        );
        assert_eq!(
            pacnew(
                &listing(&new),
                &bk,
                new.to_str().unwrap(),
                PacnewAction::Replace
            ),
            Err(format!("Refusing to replace {o}: its folder is a symlink."))
        );
        // Also when the original is missing: nothing is moved through the link.
        std::fs::remove_file(real.join("a.conf")).unwrap();
        assert_eq!(
            pacnew(
                &listing(&new),
                &bk,
                new.to_str().unwrap(),
                PacnewAction::Replace
            ),
            Err(format!("Refusing to replace {o}: its folder is a symlink."))
        );
        assert!(!real.join("a.conf").exists());
        write_file(&real.join("a.conf"), "old", 0o644);
        assert_eq!(std::fs::read_to_string(real.join("a.conf")).unwrap(), "old");
        assert!(real.join("a.conf.pacnew").exists());
    }

    #[test]
    fn restore_refuses_a_symlinked_folder() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}/etc/", dir.path().display());
        let root = dir.path().join("backups");
        let outside = dir.path().join("outside");
        write_file(&outside.join("a.conf"), "mine", 0o644);
        std::fs::create_dir_all(dir.path().join("etc")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("etc/app")).unwrap();
        let orig = dir.path().join("etc/app/a.conf");
        write_file(&backup_path(&root, STAMP, &orig), "saved", 0o644);
        let o = orig.to_str().unwrap();
        assert_eq!(
            restore_in(&prefix, &root, o),
            Err(format!("Refusing to restore {o}: its folder is a symlink."))
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("a.conf")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn failed_restart_is_a_warning_and_still_checks_the_state() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default()
            .reply(SCAN, 0, &scan_output(&["a.service"]))
            .reply("systemctl restart", 1, "")
            .reply("systemctl is-active", 3, "failed\n");
        assert_eq!(
            restart_services(&sys, &units(&["a.service"]), &out),
            Ok(false)
        );
        assert!(
            sys.calls()
                .contains(&"systemctl is-active a.service".to_string()),
            "{:?}",
            sys.calls()
        );
        let evs = evs.borrow();
        assert!(
            matches!(&evs[0], Event::Log { level: LogLevel::Warning, line }
                if line.starts_with("Restarting a.service failed")),
            "{evs:?}"
        );
        assert_eq!(
            evs[1],
            Event::ServiceResult {
                unit: "a.service".into(),
                active: false,
                state: "failed".into()
            }
        );
    }

    #[test]
    fn enable_modules_cleanup_logs_success() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default();
        enable_modules_cleanup(&sys, &out);
        assert_eq!(
            sys.calls(),
            vec!["/usr/bin/systemctl enable linux-modules-cleanup.service"]
        );
        assert_eq!(
            *evs.borrow(),
            vec![Event::Log {
                level: LogLevel::Info,
                line: "Enabled linux-modules-cleanup.service".into()
            }]
        );
    }

    #[test]
    fn enable_modules_cleanup_failure_is_a_warning() {
        let evs = RefCell::new(Vec::new());
        let out = |e| evs.borrow_mut().push(e);
        let sys = FakeSys::default().reply("/usr/bin/systemctl enable", 1, "");
        enable_modules_cleanup(&sys, &out);
        let evs = evs.borrow();
        assert_eq!(evs.len(), 1);
        assert!(
            matches!(&evs[0], Event::Log { level: LogLevel::Warning, line }
                if line.starts_with("Couldn't enable linux-modules-cleanup.service: ")),
            "{evs:?}"
        );
    }
}
