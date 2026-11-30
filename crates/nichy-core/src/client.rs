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
    Ok(std::process::Command::new("sudo").arg("-v").status()?.success())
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
        let mut cmd = match &launch {
            Launch::Sudo => {
                let mut c = Command::new("sudo");
                c.arg("-n").arg(HELPER_PATH);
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
        let mut child = cmd.spawn().map_err(ClientError::Spawn)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let (tx, mut rx) = mpsc::channel(256);

        let err_tx = tx.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let ev = Event::Log { level: LogLevel::Warning, line };
                if err_tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(pump(child, BufReader::new(stdout), tx, stderr_task));

        let first = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
        let expected = format!("proto {PROTO_VERSION}, libalpm {}", major(&nichy_alpm::libalpm_version()));
        // Stderr noise before Hello is not the handshake; skip it.
        let mut first = first;
        while let Ok(Some(Event::Log { .. })) = first {
            first = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
        }
        match first {
            Ok(Some(Event::Hello { proto, libalpm, .. }))
                if proto == PROTO_VERSION
                    && major(&libalpm) == major(&nichy_alpm::libalpm_version()) =>
            {
                Ok(HelperClient { events: rx, tx: Mutex::new(stdin) })
            }
            Ok(Some(Event::Hello { proto, libalpm, .. })) => Err(ClientError::Mismatch {
                expected,
                got: format!("proto {proto}, libalpm {}", major(&libalpm)),
            }),
            Ok(Some(Event::Finished { error, .. })) => Err(ClientError::Mismatch {
                expected,
                got: error.unwrap_or_else(|| "the helper finished without a Hello".into()),
            }),
            Ok(Some(other)) => Err(ClientError::Mismatch {
                expected,
                got: format!("unexpected first event {other:?}"),
            }),
            Ok(None) => Err(ClientError::Mismatch { expected, got: "no output".into() }),
            Err(_) => Err(ClientError::Mismatch {
                expected,
                got: "no Hello within 10 seconds".into(),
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

/// Forwards helper events until `Finished` or process exit, then closes the channel.
async fn pump(
    mut child: Child,
    stdout: BufReader<tokio::process::ChildStdout>,
    tx: mpsc::Sender<Event>,
    stderr_task: tokio::task::JoinHandle<()>,
) {
    let mut lines = stdout.lines();
    let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
    let mut deadline: Option<tokio::time::Instant> = None;
    let mut finished = false;
    loop {
        let drain = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(l)) => {
                    let ev = match read_line::<Event>(&l) {
                        Ok(ev) => ev,
                        Err(e) => Event::Log {
                            level: LogLevel::Warning,
                            line: format!("unparseable helper output ({e}): {l}"),
                        },
                    };
                    let fin = matches!(ev, Event::Finished { .. });
                    if tx.send(ev).await.is_err() {
                        // Receiver gone; keep the helper running but stop reading.
                        break;
                    }
                    if fin {
                        finished = true;
                        break;
                    }
                }
                _ => break, // stdout closed or unreadable
            },
            status = child.wait(), if exit.is_none() => {
                exit = Some(status);
                deadline = Some(tokio::time::Instant::now() + DRAIN_GRACE);
            }
            _ = drain => break,
        }
    }
    stderr_task.abort();
    if !finished {
        let status = match exit {
            Some(s) => s,
            None => child.wait().await,
        };
        let _ = tx
            .send(Event::Finished {
                ok: false,
                error: Some(format!("The helper stopped unexpectedly ({})", describe(&status))),
                upgraded: vec![],
            })
            .await;
    }
    drop(tx);
    // Reap the helper in the background so it never lingers as a zombie.
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}
