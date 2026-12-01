//! AUR and flatpak update checks. Each tool has its own thread and timeout,
//! so one hanging or failing check never affects the other.

use crate::post::{
    FlatpakUpdate, ForeignUpdate, Runner, parse_flatpak_mask, parse_flatpak_updates, parse_paru_qua,
};
use std::io::ErrorKind;
use std::process::Output;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// `None` means the tool isn't installed and its section is hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignLists {
    pub aur: Option<Result<Vec<ForeignUpdate>, String>>,
    pub flatpak: Option<Result<Vec<FlatpakUpdate>, String>>,
}

type Shared = Arc<dyn Runner + Send + Sync>;

pub fn check(r: Shared, timeout: Duration) -> ForeignLists {
    let (ra, rf) = (r.clone(), r);
    let aur = with_timeout(timeout, move || check_aur(&*ra));
    let flatpak = with_timeout(timeout, move || check_flatpak(&*rf));
    // Both threads are already running; collect in order.
    ForeignLists {
        aur: aur.wait(),
        flatpak: flatpak.wait(),
    }
}

/// The flatpak half of [`check`] alone, with its timeout: re-run after the flatpak
/// stage to see which refs still have an update.
pub fn check_flatpak_updates(
    r: Shared,
    timeout: Duration,
) -> Option<Result<Vec<FlatpakUpdate>, String>> {
    with_timeout(timeout, move || check_flatpak(&*r)).wait()
}

struct Pending<T> {
    rx: mpsc::Receiver<Option<Result<T, String>>>,
    deadline: std::time::Instant,
    timeout: Duration,
}

impl<T> Pending<T> {
    fn wait(self) -> Option<Result<T, String>> {
        let left = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        match self.rx.recv_timeout(left) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Some(Err(format!("timed out after {}s", self.timeout.as_secs())))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(Err("check crashed".into())),
        }
    }
}

fn with_timeout<T: Send + 'static>(
    timeout: Duration,
    f: impl FnOnce() -> Option<Result<T, String>> + Send + 'static,
) -> Pending<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    Pending {
        rx,
        deadline: std::time::Instant::now() + timeout,
        timeout,
    }
}

enum Ran {
    Missing,
    Done(Output),
    Failed(String),
}

fn run(r: &dyn Runner, argv: &[&str]) -> Ran {
    match r.run(argv) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ran::Missing,
        Err(e) => Ran::Failed(e.to_string()),
        Ok(o) => Ran::Done(o),
    }
}

fn first_err_line(argv0: &str, o: &Output) -> String {
    let err = String::from_utf8_lossy(&o.stderr);
    match err.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(l) => l.to_string(),
        None => format!("{argv0} failed ({})", o.status),
    }
}

fn check_aur(r: &dyn Runner) -> Option<Result<Vec<ForeignUpdate>, String>> {
    match run(r, &["paru", "-Qua", "--color", "never"]) {
        Ran::Missing => None,
        Ran::Failed(e) => Some(Err(e)),
        Ran::Done(o) => {
            let out = String::from_utf8_lossy(&o.stdout);
            if o.status.success() {
                Some(Ok(parse_paru_qua(&out)))
            } else if o.status.code() == Some(1)
                && out.trim().is_empty()
                && String::from_utf8_lossy(&o.stderr).trim().is_empty()
            {
                // paru -Qua exits 1 with no output when nothing is outdated.
                Some(Ok(vec![]))
            } else {
                Some(Err(first_err_line("paru", &o)))
            }
        }
    }
}

fn check_flatpak(r: &dyn Runner) -> Option<Result<Vec<FlatpakUpdate>, String>> {
    let step = |argv: &[&str]| -> Result<Option<String>, String> {
        match run(r, argv) {
            Ran::Missing => Ok(None),
            Ran::Failed(e) => Err(e),
            Ran::Done(o) if o.status.success() => {
                Ok(Some(String::from_utf8_lossy(&o.stdout).into_owned()))
            }
            Ran::Done(o) => Err(first_err_line(argv[0], &o)),
        }
    };
    let remote_ls = match step(&[
        "flatpak",
        "remote-ls",
        "--updates",
        "--columns=application,version,branch,origin",
    ]) {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(e) => return Some(Err(e)),
    };
    let list = match step(&[
        "flatpak",
        "list",
        "--columns=application,version,branch,installation",
    ]) {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(e) => return Some(Err(e)),
    };
    let masks = match step(&["flatpak", "mask"]) {
        Ok(Some(s)) => parse_flatpak_mask(&s),
        Ok(None) => return None,
        Err(e) => return Some(Err(e)),
    };
    Some(Ok(parse_flatpak_updates(&remote_ls, &list, &masks)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::time::Instant;

    type Reply = (i32, &'static str, &'static str);

    struct Fake {
        map: HashMap<&'static str, Reply>,
        sleep_on: Option<(&'static str, Duration)>,
    }
    impl Runner for Fake {
        fn run(&self, argv: &[&str]) -> std::io::Result<Output> {
            if let Some((prefix, d)) = self.sleep_on
                && argv[0] == prefix
            {
                std::thread::sleep(d);
            }
            match self.map.get(argv.join(" ").as_str()) {
                Some((code, o, e)) => Ok(Output {
                    status: ExitStatus::from_raw(code << 8),
                    stdout: o.as_bytes().to_vec(),
                    stderr: e.as_bytes().to_vec(),
                }),
                None => Err(std::io::Error::new(ErrorKind::NotFound, "nf")),
            }
        }
    }

    const PARU: &str = "paru -Qua --color never";
    const RLS: &str = "flatpak remote-ls --updates --columns=application,version,branch,origin";
    const FLIST: &str = "flatpak list --columns=application,version,branch,installation";

    fn full() -> HashMap<&'static str, Reply> {
        HashMap::from([
            (
                PARU,
                (0, "foo 1.0-1 -> 1.1-1\nbar 2-1 -> 3-1 [ignored]\n", ""),
            ),
            (RLS, (0, "org.x.App\t2.0\tstable\tflathub\n", "")),
            (FLIST, (0, "org.x.App\t1.0\tstable\tsystem\n", "")),
            ("flatpak mask", (0, "", "")),
        ])
    }

    fn arc(f: Fake) -> Shared {
        Arc::new(f)
    }

    #[test]
    fn both_lists_parsed() {
        let l = check(
            arc(Fake {
                map: full(),
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        let aur = l.aur.unwrap().unwrap();
        assert_eq!(aur.len(), 1);
        assert_eq!(aur[0].name, "foo");
        let fp = l.flatpak.unwrap().unwrap();
        assert_eq!(fp.len(), 1);
        assert_eq!(fp[0].app, "org.x.App");
        assert_eq!(fp[0].old, "1.0");
        assert_eq!(fp[0].new, "2.0");
    }

    #[test]
    fn aur_check_timeout_isolated() {
        let t = Instant::now();
        let l = check(
            arc(Fake {
                map: full(),
                sleep_on: Some(("paru", Duration::from_secs(3))),
            }),
            Duration::from_secs(1),
        );
        assert!(t.elapsed() < Duration::from_millis(2500));
        assert_eq!(l.aur.unwrap().unwrap_err(), "timed out after 1s");
        assert!(l.flatpak.unwrap().is_ok());
    }

    #[test]
    fn missing_tools_hide_sections() {
        let l = check(
            arc(Fake {
                map: HashMap::new(),
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        assert!(l.aur.is_none());
        assert!(l.flatpak.is_none());
    }

    #[test]
    fn paru_exit_1_empty_is_no_updates() {
        let mut m = full();
        m.insert(PARU, (1, "", ""));
        let l = check(
            arc(Fake {
                map: m,
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        assert_eq!(l.aur, Some(Ok(vec![])));
    }

    #[test]
    fn paru_exit_1_empty_stdout_with_stderr_is_error() {
        let mut m = full();
        m.insert(PARU, (1, "", "error: failed retrieving file"));
        let l = check(
            arc(Fake {
                map: m,
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        assert_eq!(l.aur, Some(Err("error: failed retrieving file".into())));
    }

    #[test]
    fn paru_other_failure_is_error_and_flatpak_independent() {
        let mut m = full();
        m.insert(PARU, (2, "", "\nerror: boom\n"));
        m.insert("flatpak mask", (1, "", "bad"));
        let l = check(
            arc(Fake {
                map: m,
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        assert_eq!(l.aur, Some(Err("error: boom".into())));
        assert_eq!(l.flatpak, Some(Err("bad".into())));
    }

    #[test]
    fn flatpak_recheck_runs_only_the_flatpak_half() {
        let mut m = full();
        // paru would fail; the flatpak re-check never runs it.
        m.insert(PARU, (2, "", "error: boom"));
        let l = check_flatpak_updates(
            arc(Fake {
                map: m.clone(),
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        let fp = l.unwrap().unwrap();
        assert_eq!(fp.len(), 1);
        assert_eq!(
            (fp[0].app.as_str(), fp[0].branch.as_str()),
            ("org.x.App", "stable")
        );
        m.insert(RLS, (1, "", "network down"));
        let l = check_flatpak_updates(
            arc(Fake {
                map: m,
                sleep_on: None,
            }),
            Duration::from_secs(5),
        );
        assert_eq!(l, Some(Err("network down".into())));
    }
}
