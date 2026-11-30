//! Runs the AUR (paru) and flatpak stages as the user and turns their output
//! into parsed stage events.

use std::process::Stdio;
use std::time::Duration;

use nichy_post::{AurLine, FlatpakLine, parse_flatpak_line, parse_paru_line};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

/// After the child exits, only wait this long for *new* output.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageLine {
    Aur(AurLine, String),
    Flatpak(FlatpakLine, String),
    Done { ok: bool, code: Option<i32> },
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

/// Removes ANSI CSI escape sequences (`ESC [` ... final byte in `@`-`~`).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if ('@'..='~').contains(&n) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    r: R,
    tx: mpsc::UnboundedSender<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if tx.send(l).is_err() {
                break;
            }
        }
    })
}

pub async fn run_stage(
    program: &str,
    args: &[String],
    kind: StageKind,
) -> mpsc::Receiver<StageLine> {
    let (tx, rx) = mpsc::channel(256);
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("LC_ALL", "C")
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
        loop {
            let line = if exit.is_some() {
                match tokio::time::timeout(DRAIN_GRACE, lrx.recv()).await {
                    Ok(l) => l,
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    biased;
                    l = lrx.recv() => l,
                    status = child.wait() => {
                        exit = Some(status);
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

    async fn collect(mut rx: mpsc::Receiver<StageLine>) -> Vec<StageLine> {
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
        let p = script(&d, "echo hi; sleep 30 &\nexit 0");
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
    }
}
