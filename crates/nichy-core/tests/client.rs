//! Drives the real helper binary (built on demand with `cargo build -p nichy-helper`,
//! in this test's profile) and small shell-script fakes.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use nichy_core::client::{ClientError, HelperClient, Launch};
use nichy_fixtures::{FakePkg, FakeSystem};
use nichy_proto::{Event, Request};

fn helper_bin() -> PathBuf {
    // Ask cargo where it put the binary: since cargo 1.100, test executables no longer
    // live next to the built binaries, so the path can't be derived from this exe.
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut cmd = std::process::Command::new(cargo);
        cmd.args([
            "build",
            "-p",
            "nichy-helper",
            "--message-format=json-render-diagnostics",
        ]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.stderr(std::process::Stdio::inherit()).output().unwrap();
        assert!(out.status.success(), "building helper failed");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|m| m["target"]["name"] == "cachy-nichy-helper")
            .find_map(|m| m["executable"].as_str().map(PathBuf::from))
            .expect("cargo reported no cachy-nichy-helper executable")
    })
    .clone()
}

fn script(dir: &tempfile::TempDir, body: &str) -> PathBuf {
    let p = dir.path().join("fake-helper.sh");
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn major() -> String {
    nichy_alpm::libalpm_version()
        .split('.')
        .next()
        .unwrap()
        .to_string()
}

/// Freshly written scripts can hit ETXTBSY when another test forks concurrently; retry.
async fn start_script(p: PathBuf) -> Result<HelperClient, ClientError> {
    for _ in 0..40 {
        match HelperClient::start(Launch::Direct(p.clone()), &[]).await {
            Err(ClientError::Spawn(e)) if e.raw_os_error() == Some(26) => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            r => return r,
        }
    }
    HelperClient::start(Launch::Direct(p), &[]).await
}

async fn next(c: &mut HelperClient) -> Option<Event> {
    tokio::time::timeout(Duration::from_secs(60), c.events.recv())
        .await
        .expect("timed out waiting for event")
}

#[tokio::test]
async fn client_runs_a_full_upgrade() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let mut c = HelperClient::start(
        Launch::Direct(helper_bin()),
        &["--config".into(), s.conf.to_string_lossy().into_owned()],
    )
    .await
    .unwrap();
    c.send(Request::SysUpgrade { ignore: vec![] })
        .await
        .unwrap();
    let mut last = None;
    while let Some(e) = next(&mut c).await {
        if matches!(e, Event::Plan { .. }) {
            c.send(Request::Proceed).await.unwrap();
        }
        last = Some(e);
    }
    match last {
        Some(Event::Finished { ok, error, .. }) => assert!(ok, "{error:?}"),
        other => panic!("expected Finished last, got {other:?}"),
    }
    assert!(s.dbpath.join("local/foo-2.0-1").exists());
    // The helper has exited; sending now errors instead of panicking.
    // (It may take a moment to actually exit after Finished.)
    let mut errored = false;
    for _ in 0..50 {
        if c.send(Request::Abort).await.is_err() {
            errored = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(errored, "send never failed after helper exit");
}

#[tokio::test]
async fn mismatch_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let p = script(
        &d,
        "echo '{\"type\":\"hello\",\"proto\":99,\"helper_version\":\"x\",\"libalpm\":\"1.0\"}'; sleep 5",
    );
    match start_script(p).await {
        Err(ClientError::Mismatch { .. }) => {}
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("expected mismatch"),
    }
}

#[tokio::test]
async fn spawn_failure_is_reported() {
    let r = HelperClient::start(Launch::Direct("/nonexistent/helper".into()), &[]).await;
    assert!(matches!(r, Err(ClientError::Spawn(_))));
}

#[tokio::test]
async fn helper_crash_synthesizes_failure() {
    let d = tempfile::tempdir().unwrap();
    let p = script(
        &d,
        &format!(
            "echo '{{\"type\":\"hello\",\"proto\":4,\"helper_version\":\"x\",\"libalpm\":\"{}.0.0\"}}'; echo oops >&2; exit 3",
            major()
        ),
    );
    let mut c = start_script(p).await.unwrap();
    let mut evs = vec![];
    while let Some(e) = next(&mut c).await {
        evs.push(e);
    }
    match evs.last() {
        Some(Event::Finished {
            ok: false,
            error: Some(m),
            ..
        }) => {
            assert!(m.contains("exit status 3"), "{m}")
        }
        other => panic!("{other:?}"),
    }
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Log { line, .. } if line == "oops"))
    );
}

#[tokio::test]
async fn open_stdout_after_exit_does_not_hang() {
    // A background child inherits stdout and outlives the helper.
    let d = tempfile::tempdir().unwrap();
    let p = script(
        &d,
        &format!(
            "echo '{{\"type\":\"hello\",\"proto\":4,\"helper_version\":\"x\",\"libalpm\":\"{}.0.0\"}}'; sleep 20 &\nexit 0",
            major()
        ),
    );
    let mut c = start_script(p).await.unwrap();
    let e = tokio::time::timeout(Duration::from_secs(10), c.events.recv())
        .await
        .expect("hung on open stdout");
    assert!(matches!(e, Some(Event::Finished { ok: false, .. })));
    assert!(next(&mut c).await.is_none());
}

#[tokio::test]
async fn real_finished_survives_slow_consumer_and_fast_exit() {
    let d = tempfile::tempdir().unwrap();
    let p = script(
        &d,
        &format!(
            "echo '{{\"type\":\"hello\",\"proto\":4,\"helper_version\":\"x\",\"libalpm\":\"{}.0.0\"}}'
i=0; while [ $i -lt 600 ]; do echo '{{\"type\":\"log\",\"level\":\"info\",\"line\":\"l\"}}'; i=$((i+1)); done
echo '{{\"type\":\"finished\",\"ok\":true,\"error\":null,\"upgraded\":[]}}'",
            major()
        ),
    );
    let mut c = start_script(p).await.unwrap();
    let mut logs = 0;
    let mut last = None;
    while let Some(e) = next(&mut c).await {
        tokio::time::sleep(Duration::from_millis(2)).await;
        if matches!(e, Event::Log { .. }) {
            logs += 1;
        }
        last = Some(e);
    }
    assert_eq!(logs, 600);
    assert!(
        matches!(last, Some(Event::Finished { ok: true, .. })),
        "{last:?}"
    );
}

#[tokio::test]
async fn pre_hello_stderr_is_in_the_error() {
    let d = tempfile::tempdir().unwrap();
    let p = script(&d, "echo 'sudo: a password is required' >&2; exit 1");
    match start_script(p).await {
        Err(e) => assert!(e.to_string().contains("a password is required"), "{e}"),
        Ok(_) => panic!("expected error"),
    }
}
