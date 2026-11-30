//! Post-update operations: service scan and restarts, package cache cleanup, `.pacnew`
//! replace/remove.
//!
//! Every request is checked against a fresh scan done here, as root: unit names and paths
//! that come from the TUI are never trusted on their own.

use std::io;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use nichy_post::{
    DM_UNITS, account_db_refusal, is_account_db, is_network_unit, parse_checkservices,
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

/// Replaces the original config with `path` (like pacdiff's overwrite) or removes `path`.
/// `path` must be a `.pacnew` file that `pacdiff -o` lists right now.
pub fn pacnew(sys: &dyn Sys, path: &str, action: PacnewAction) -> Result<(), String> {
    let refuse = || format!("Refusing: {path} isn't a pending .pacnew file");
    let Some(original) = path.strip_suffix(".pacnew") else {
        return Err(refuse());
    };
    if original.is_empty() {
        return Err(refuse());
    }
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
    let is_symlink = || {
        std::fs::symlink_metadata(original).is_ok_and(|m| m.file_type().is_symlink())
    };
    match action {
        PacnewAction::Replace if is_account_db(original) => Err(account_db_refusal(original)),
        // rename() would replace the link itself, not the file it points to.
        PacnewAction::Replace if is_symlink() => Err(format!(
            "Refusing to replace {original}: it's a symlink. Use m to merge it with pacdiff."
        )),
        PacnewAction::Replace => std::fs::rename(path, original)
            .map_err(|e| format!("Couldn't replace {original} with {path}: {e}")),
        PacnewAction::Remove => {
            std::fs::remove_file(path).map_err(|e| format!("Couldn't remove {path}: {e}"))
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
            for action in [PacnewAction::Replace, PacnewAction::Remove] {
                assert_eq!(
                    pacnew(&sys, p, action),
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
            pacnew(&sys, p, PacnewAction::Remove),
            Err(format!("Refusing: {p} isn't a pending .pacnew file"))
        );
        for p in [&listed, &other, &not_pacnew, &pacsave] {
            assert!(p.exists(), "{} was touched", p.display());
        }
    }

    #[test]
    fn pacnew_replace_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("a.conf");
        let new = dir.path().join("a.conf.pacnew");
        std::fs::write(&orig, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        let p = new.to_str().unwrap();
        let sys = FakeSys::default().reply("pacdiff -o", 0, &format!("/etc/other.pacnew\n{p}\n"));

        assert_eq!(pacnew(&sys, p, PacnewAction::Replace), Ok(()));
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "new");
        assert!(!new.exists());

        std::fs::write(&new, "newer").unwrap();
        assert_eq!(pacnew(&sys, p, PacnewAction::Remove), Ok(()));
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
                pacnew(&sys, &p, PacnewAction::Replace),
                Err(format!(
                    "Refusing to replace {original}: it holds your user accounts. Use m to merge it with pacdiff."
                ))
            );
            // Remove is still allowed: it gets past the checks (and fails here only
            // because the file doesn't exist or isn't ours).
            let removed = pacnew(&sys, &p, PacnewAction::Remove);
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
            pacnew(&sys, p, PacnewAction::Replace),
            Err(format!(
                "Refusing to replace {o}: it's a symlink. Use m to merge it with pacdiff."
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
            pacnew(&sys, p, PacnewAction::Remove),
            Err(format!("Refusing: {p} isn't a pending .pacnew file"))
        );
        assert!(new.exists());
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
