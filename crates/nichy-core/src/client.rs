//! Async client for the root helper: spawns it and exchanges JSON lines.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nichy_proto::{Event, LogLevel, PROTO_VERSION, Request, read_line, write_line};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc};

pub const HELPER_PATH: &str = "/usr/lib/cachy-nichy/cachy-nichy-helper";

/// How long after the helper exits we keep reading its stdout for trailing events.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub enum Launch {
    Sudo,
    Direct(PathBuf),
}

/// Debug builds honour `CACHY_NICHY_HELPER=<path>`; everything else uses sudo.
pub fn default_launch() -> Launch {
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("CACHY_NICHY_HELPER") {
        return Launch::Direct(p.into());
    }
    Launch::Sudo
}

/// Runs `sudo -v` on the inherited terminal. `Ok(false)` if sudo refused.
pub fn sudo_validate() -> std::io::Result<bool> {
    Ok(std::process::Command::new("sudo")
        .arg("-v")
        .status()?
        .success())
}

/// `sudo -n true`: succeeds only if sudo runs without asking for a password.
fn sudo_check_command() -> std::process::Command {
    let mut c = std::process::Command::new("sudo");
    c.args(["-n", "true"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

/// Whether sudo can run without a password right now (its timestamp is valid). Checked
/// by exit status, so it doesn't depend on sudo's (localized) messages.
pub fn sudo_ready() -> bool {
    sudo_check_command().status().is_ok_and(|s| s.success())
}

#[derive(Debug)]
pub enum ClientError {
    Spawn(std::io::Error),
    Mismatch { expected: String, got: String },
    Io(std::io::Error),
    Closed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Spawn(e) => write!(f, "could not start the helper: {e}"),
            ClientError::Mismatch { expected, got } => {
                write!(f, "helper mismatch: expected {expected}, got {got}")
            }
            ClientError::Io(e) => write!(f, "helper I/O error: {e}"),
            ClientError::Closed => write!(f, "the helper is no longer running"),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct HelperClient {
    pub events: mpsc::Receiver<Event>,
    tx: Mutex<ChildStdin>,
}

fn major(v: &str) -> &str {
    v.split('.').next().unwrap_or(v)
}

fn describe(status: &std::io::Result<std::process::ExitStatus>) -> String {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Ok(s) => match (s.code(), s.signal()) {
            (Some(c), _) => format!("exit status {c}"),
            (None, Some(sig)) => format!("signal {sig}"),
            _ => "unknown exit status".into(),
        },
        Err(e) => format!("unknown exit status: {e}"),
    }
}

impl HelperClient {
    pub async fn start(launch: Launch, extra_args: &[String]) -> Result<Self, ClientError> {
        let mut child = helper_command(&launch, extra_args)
            .spawn()
            .map_err(ClientError::Spawn)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let (tx, mut rx) = mpsc::channel(256);

        let err_tx = tx.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let ev = Event::Log {
                    level: LogLevel::Warning,
                    line,
                };
                // If the receiver is gone, keep reading (and discarding) so the
                // helper never hits a closed pipe.
                let _ = err_tx.send(ev).await;
            }
        });
        tokio::spawn(pump(child, BufReader::new(stdout), tx, stderr_task));

        let expected = format!(
            "proto {PROTO_VERSION}, libalpm {}",
            major(&nichy_alpm::libalpm_version())
        );
        // Stderr noise before Hello is not the handshake; collect it for error text.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut noise: Vec<String> = Vec::new();
        let first = loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(Event::Log { line, .. })) => noise.push(line),
                other => break other,
            }
        };
        let with_noise = |mut got: String| {
            if !noise.is_empty() {
                got.push_str(&format!(" (helper said: {})", noise.join(" | ")));
            }
            got
        };
        match first {
            Ok(Some(Event::Hello { proto, libalpm, .. }))
                if proto == PROTO_VERSION
                    && major(&libalpm) == major(&nichy_alpm::libalpm_version()) =>
            {
                Ok(HelperClient {
                    events: rx,
                    tx: Mutex::new(stdin),
                })
            }
            Ok(Some(Event::Hello { proto, libalpm, .. })) => Err(ClientError::Mismatch {
                expected,
                got: with_noise(format!("proto {proto}, libalpm {}", major(&libalpm))),
            }),
            Ok(Some(Event::Finished { error, .. })) => Err(ClientError::Mismatch {
                expected,
                got: with_noise(
                    error.unwrap_or_else(|| "the helper finished without a Hello".into()),
                ),
            }),
            Ok(Some(other)) => Err(ClientError::Mismatch {
                expected,
                got: with_noise(format!("unexpected first event {other:?}")),
            }),
            Ok(None) => Err(ClientError::Mismatch {
                expected,
                got: with_noise("no output".into()),
            }),
            Err(_) => Err(ClientError::Mismatch {
                expected,
                got: with_noise("no Hello within 10 seconds".into()),
            }),
        }
    }

    pub async fn send(&self, r: Request) -> Result<(), ClientError> {
        let mut buf = Vec::new();
        write_line(&mut buf, &r).map_err(ClientError::Io)?;
        let mut w = self.tx.lock().await;
        let res = async {
            w.write_all(&buf).await?;
            w.flush().await
        }
        .await;
        res.map_err(|e| match e.kind() {
            std::io::ErrorKind::BrokenPipe => ClientError::Closed,
            _ => ClientError::Io(e),
        })
    }
}

/// The command that starts the helper. Through sudo it runs with `LC_ALL=C`, so the
/// error texts shown (sudo's and the helper's) are in English.
fn helper_command(launch: &Launch, extra_args: &[String]) -> Command {
    let mut cmd = match launch {
        Launch::Sudo => {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(HELPER_PATH).env("LC_ALL", "C");
            c
        }
        Launch::Direct(p) => Command::new(p),
    };
    cmd.args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The helper must never be killed mid-transaction because the TUI went away.
        .kill_on_drop(false);
    cmd
}

/// Forwards helper events until `Finished` or process exit, then closes the channel.
async fn pump(
    mut child: Child,
    stdout: BufReader<tokio::process::ChildStdout>,
    tx: mpsc::Sender<Event>,
    mut stderr_task: tokio::task::JoinHandle<()>,
) {
    let mut lines = stdout.lines();
    let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
    let mut pending_finish: Option<Event> = None;
    let mut rx_alive = true;
    loop {
        let line = if exit.is_some() {
            // The helper is gone: only wait a grace period for *new* data, so
            // buffered lines are never skipped.
            match tokio::time::timeout(DRAIN_GRACE, lines.next_line()).await {
                Ok(l) => l,
                Err(_) => break,
            }
        } else {
            tokio::select! {
                biased;
                l = lines.next_line() => l,
                status = child.wait() => {
                    exit = Some(status);
                    continue;
                }
            }
        };
        let Ok(Some(l)) = line else { break };
        let ev = match read_line::<Event>(&l) {
            Ok(ev) => ev,
            Err(e) => Event::Log {
                level: LogLevel::Warning,
                line: format!("unparseable helper output ({e}): {l}"),
            },
        };
        if matches!(ev, Event::Finished { .. }) {
            pending_finish = Some(ev);
            break;
        }
        // If the receiver is gone keep draining so the helper's pipe stays open.
        if rx_alive && tx.send(ev).await.is_err() {
            rx_alive = false;
        }
    }
    // Let the last stderr lines (e.g. a panic message) through before the final event.
    if tokio::time::timeout(Duration::from_millis(500), &mut stderr_task)
        .await
        .is_err()
    {
        stderr_task.abort();
    }
    let last = match pending_finish {
        Some(f) => f,
        None => {
            let status = match exit {
                Some(s) => s,
                None => child.wait().await,
            };
            Event::Finished {
                ok: false,
                error: Some(format!(
                    "The helper stopped unexpectedly ({})",
                    describe(&status)
                )),
                upgraded: vec![],
            }
        }
    };
    let _ = tx.send(last).await;
    drop(tx);
    // Reap the helper so it never lingers as a zombie.
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(c: &std::process::Command, key: &str) -> Option<String> {
        c.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn sudo_check_is_non_interactive_and_in_english() {
        let c = sudo_check_command();
        assert_eq!(c.get_program(), "sudo");
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args, ["-n", "true"]);
        assert_eq!(env_of(&c, "LC_ALL").as_deref(), Some("C"));
    }

    #[test]
    fn sudo_launch_sets_lc_all() {
        let c = helper_command(&Launch::Sudo, &[]);
        let c = c.as_std();
        assert_eq!(c.get_program(), "sudo");
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args, ["-n", HELPER_PATH]);
        assert_eq!(env_of(c, "LC_ALL").as_deref(), Some("C"));
    }
}
