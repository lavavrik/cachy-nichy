//! Runs the AUR (paru) and flatpak stages as the user and turns their output
//! into parsed stage events.

use std::process::Stdio;
use std::time::Duration;

use nichy_post::{AurLine, FlatpakLine, parse_flatpak_line, parse_paru_line};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

/// Hard cap on how long output is drained after the child exits.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageLine {
    /// Always the first event once the child is running: its pid, for [`interrupt`].
    /// Not sent when the child couldn't be started (an error line and `Done` follow).
    Started {
        pid: u32,
    },
    Aur(AurLine, String),
    Flatpak(FlatpakLine, String),
    Done {
        ok: bool,
        code: Option<i32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    Aur,
    Flatpak,
}

pub fn paru_args(pkgs: &[String], interactive: bool) -> Vec<String> {
    let mut a: Vec<String> = vec!["-S".into()];
    if !interactive {
        a.push("--noconfirm".into());
    }
    a.extend(
        ["--skipreview", "--sudoloop", "--color", "never"]
            .iter()
            .map(|s| s.to_string()),
    );
    a.extend(pkgs.iter().cloned());
    a
}

pub fn flatpak_args(refs: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["update", "--noninteractive", "-y"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.extend(refs.iter().cloned());
    a
}

/// Removes terminal escape sequences: CSI (`ESC [` ... final byte `@`-`~`),
/// charset selects (`ESC (`/`ESC )` + one byte), OSC (`ESC ]` ... BEL or
/// `ESC \`), and any other `ESC` + one byte. Never panics on truncated input.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some('(') | Some(')') => {
                chars.next();
            }
            Some(']') => {
                while let Some(n) = chars.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    r: R,
    tx: mpsc::UnboundedSender<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut rd = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            // Split on CR too so progress redraws become separate lines.
            for piece in buf.split(|&b| b == b'\n' || b == b'\r') {
                if piece.is_empty() {
                    continue;
                }
                if tx
                    .send(String::from_utf8_lossy(piece).into_owned())
                    .is_err()
                {
                    return;
                }
            }
        }
    })
}

/// Sends SIGINT to the stage's child (`pid` from [`StageLine::Started`]) only, not to
/// its process group: paru and flatpak handle it and end, and the stage ends through
/// its usual `Done`.
pub fn interrupt(pid: u32) -> std::io::Result<()> {
    let pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: kill(2) with a positive pid signals that one process; no memory involved.
    if unsafe { libc::kill(pid, libc::SIGINT) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Runs `program` with `args` as the user, streaming parsed lines: `Started`, the
/// output, then `Done`. The child inherits our environment, plus `LC_ALL=C` and
/// settings that make git and ssh fail rather than prompt (stdin is null).
pub async fn run_stage(
    program: &str,
    args: &[String],
    kind: StageKind,
) -> mpsc::Receiver<StageLine> {
    let (tx, rx) = mpsc::channel(256);
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let raw = format!("failed to start {program}: {e}");
            let _ = tx.send(line_for(kind, raw)).await;
            let _ = tx
                .send(StageLine::Done {
                    ok: false,
                    code: None,
                })
                .await;
            return rx;
        }
    };
    if let Some(pid) = child.id() {
        let _ = tx.send(StageLine::Started { pid }).await;
    }
    let (ltx, mut lrx) = mpsc::unbounded_channel::<String>();
    let mut readers = Vec::new();
    if let Some(o) = child.stdout.take() {
        readers.push(spawn_reader(o, ltx.clone()));
    }
    if let Some(e) = child.stderr.take() {
        readers.push(spawn_reader(e, ltx.clone()));
    }
    drop(ltx);

    tokio::spawn(async move {
        let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
        let mut rx_alive = true;
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let line = if let Some(dl) = deadline {
                match tokio::time::timeout_at(dl, lrx.recv()).await {
                    Ok(l) => l,
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    biased;
                    l = lrx.recv() => l,
                    status = child.wait() => {
                        exit = Some(status);
                        deadline = Some(tokio::time::Instant::now() + DRAIN_GRACE);
                        continue;
                    }
                }
            };
            let Some(raw) = line else { break };
            if rx_alive && tx.send(line_for(kind, raw)).await.is_err() {
                rx_alive = false;
            }
        }
        for r in &readers {
            r.abort();
        }
        let status = match exit {
            Some(s) => s,
            None => child.wait().await,
        };
        let done = match status {
            Ok(s) => StageLine::Done {
                ok: s.success(),
                code: s.code(),
            },
            Err(_) => StageLine::Done {
                ok: false,
                code: None,
            },
        };
        let _ = tx.send(done).await;
    });
    rx
}

fn line_for(kind: StageKind, raw: String) -> StageLine {
    let clean = strip_ansi(&raw);
    match kind {
        StageKind::Aur => StageLine::Aur(parse_paru_line(&clean), clean),
        StageKind::Flatpak => StageLine::Flatpak(parse_flatpak_line(&clean), clean),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn script(dir: &tempfile::TempDir, body: &str) -> String {
        let p = dir.path().join("fake.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_str().unwrap().to_string()
    }

    /// Every line up to `Done`, `Started` included.
    async fn collect_all(mut rx: mpsc::Receiver<StageLine>) -> Vec<StageLine> {
        let mut v = Vec::new();
        while let Some(l) = rx.recv().await {
            let done = matches!(l, StageLine::Done { .. });
            v.push(l);
            if done {
                break;
            }
        }
        v
    }

    /// The output lines and `Done`, without `Started`.
    async fn collect(rx: mpsc::Receiver<StageLine>) -> Vec<StageLine> {
        collect_all(rx)
            .await
            .into_iter()
            .filter(|l| !matches!(l, StageLine::Started { .. }))
            .collect()
    }

    #[test]
    fn paru_args_exact() {
        assert_eq!(
            paru_args(&s(&["a", "b"]), false),
            s(&[
                "-S",
                "--noconfirm",
                "--skipreview",
                "--sudoloop",
                "--color",
                "never",
                "a",
                "b"
            ])
        );
        assert!(!paru_args(&s(&["a"]), true).contains(&"--noconfirm".to_string()));
    }

    #[test]
    fn flatpak_args_exact() {
        assert_eq!(
            flatpak_args(&s(&["org.x.App//stable"])),
            s(&["update", "--noninteractive", "-y", "org.x.App//stable"])
        );
    }

    #[tokio::test]
    async fn runner_streams_parsed_lines() {
        let d = tempfile::tempdir().unwrap();
        let p = script(&d, "echo '==> Making package: foo 1-1 (x)'");
        let v = collect(run_stage(&p, &[], StageKind::Aur).await).await;
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(matches!(&v[0], StageLine::Aur(AurLine::Building(n), _) if n == "foo"));
        assert_eq!(
            v[1],
            StageLine::Done {
                ok: true,
                code: Some(0)
            }
        );
    }

    #[tokio::test]
    async fn runner_strips_ansi() {
        let d = tempfile::tempdir().unwrap();
        let p = script(
            &d,
            r"printf '\033[1m\033[32m==>\033[m\033[1m Making package: foo 1-1 (x)\033[m\n'",
        );
        let v = collect(run_stage(&p, &[], StageKind::Aur).await).await;
        match &v[0] {
            StageLine::Aur(AurLine::Building(n), raw) => {
                assert_eq!(n, "foo");
                assert_eq!(raw, "==> Making package: foo 1-1 (x)");
            }
            o => panic!("{o:?}"),
        }
    }

    #[tokio::test]
    async fn runner_merges_stderr() {
        let d = tempfile::tempdir().unwrap();
        let p = script(&d, "echo oops >&2");
        let v = collect(run_stage(&p, &[], StageKind::Flatpak).await).await;
        assert!(matches!(&v[0], StageLine::Flatpak(_, raw) if raw == "oops"));
    }

    #[tokio::test]
    async fn runner_never_waits_for_input() {
        let d = tempfile::tempdir().unwrap();
        let p = script(&d, "read x; exit 3");
        let t = Instant::now();
        let v = collect(run_stage(&p, &[], StageKind::Aur).await).await;
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(
            v.last().unwrap(),
            &StageLine::Done {
                ok: false,
                code: Some(3)
            }
        );
    }

    #[tokio::test]
    async fn runner_done_even_if_grandchild_holds_stdout() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let p = script(
            &d,
            &format!(
                "echo hi; sleep 30 &\necho $! > {}\nexit 0",
                pidfile.display()
            ),
        );
        let t = Instant::now();
        let v = collect(run_stage(&p, &[], StageKind::Aur).await).await;
        assert!(t.elapsed() < Duration::from_secs(3));
        assert_eq!(
            v.last().unwrap(),
            &StageLine::Done {
                ok: true,
                code: Some(0)
            }
        );
        assert!(matches!(&v[0], StageLine::Aur(_, raw) if raw == "hi"));
        if let Ok(pid) = std::fs::read_to_string(&pidfile) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }

    #[tokio::test]
    async fn runner_survives_invalid_utf8_and_cr() {
        let d = tempfile::tempdir().unwrap();
        let p = script(&d, r"printf 'ok\n\377\376 bad\nafter\n10%%\r20%%\n'");
        let v = collect(run_stage(&p, &[], StageKind::Flatpak).await).await;
        let raws: Vec<&str> = v
            .iter()
            .filter_map(|l| match l {
                StageLine::Flatpak(_, r) => Some(r.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(raws, ["ok", "\u{fffd}\u{fffd} bad", "after", "10%", "20%"]);
        assert_eq!(
            v.last().unwrap(),
            &StageLine::Done {
                ok: true,
                code: Some(0)
            }
        );
    }

    #[tokio::test]
    async fn runner_spawn_failure() {
        let v = collect(run_stage("/nonexistent/prog", &[], StageKind::Aur).await).await;
        assert_eq!(v.len(), 2);
        assert!(matches!(&v[0], StageLine::Aur(_, raw) if raw.contains("failed to start")));
        assert_eq!(
            v[1],
            StageLine::Done {
                ok: false,
                code: None
            }
        );
    }

    /// Writes `body` to a script run as `/bin/sh <script>`: the script itself is never
    /// exec'd, so a concurrent fork can't hold it open for writing (ETXTBSY).
    fn sh_script(dir: &tempfile::TempDir, body: &str) -> Vec<String> {
        let p = dir.path().join("fake.sh");
        std::fs::write(&p, format!("{body}\n")).unwrap();
        vec![p.to_str().unwrap().to_string()]
    }

    #[tokio::test]
    async fn runner_reports_the_child_pid_first() {
        let v = run_stage("/bin/echo", &s(&["hi"]), StageKind::Aur).await;
        let all = collect_all(v).await;
        match &all[0] {
            StageLine::Started { pid } => assert!(*pid > 0),
            o => panic!("{o:?}"),
        }
        assert!(matches!(&all[1], StageLine::Aur(_, raw) if raw == "hi"));
    }

    #[tokio::test]
    async fn runner_child_never_prompts() {
        let d = tempfile::tempdir().unwrap();
        let args = sh_script(
            &d,
            r#"echo "$GIT_TERMINAL_PROMPT|$GIT_SSH_COMMAND|$SSH_ASKPASS_REQUIRE|$HOME""#,
        );
        let v = collect(run_stage("/bin/sh", &args, StageKind::Aur).await).await;
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(
            matches!(&v[0], StageLine::Aur(_, raw)
                if *raw == format!("0|ssh -o BatchMode=yes|never|{home}")),
            "{v:?}"
        );
    }

    #[tokio::test]
    async fn interrupt_stops_the_child() {
        let d = tempfile::tempdir().unwrap();
        let args = sh_script(&d, "exec sleep 30");
        let mut rx = run_stage("/bin/sh", &args, StageKind::Aur).await;
        let Some(StageLine::Started { pid }) = rx.recv().await else {
            panic!("no pid")
        };
        let t = Instant::now();
        interrupt(pid).unwrap();
        let v = collect(rx).await;
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(
            v.last().unwrap(),
            &StageLine::Done {
                ok: false,
                code: None
            }
        );
    }

    #[test]
    fn interrupt_refuses_pid_zero() {
        assert!(interrupt(0).is_err());
    }

    #[test]
    fn strip_ansi_variants() {
        assert_eq!(strip_ansi("a\x1b[Kb"), "ab");
        assert_eq!(strip_ansi("a\x1b(Bb"), "ab");
        assert_eq!(strip_ansi("a\x1b]0;title\x07b"), "ab");
        assert_eq!(strip_ansi("a\x1b]0;title\x1b\\b"), "ab");
        assert_eq!(strip_ansi("a\x1bXb"), "ab");
        assert_eq!(strip_ansi("a\x1b["), "a");
        assert_eq!(strip_ansi("a\x1b"), "a");
        assert_eq!(strip_ansi("a\x1b("), "a");
    }
}
