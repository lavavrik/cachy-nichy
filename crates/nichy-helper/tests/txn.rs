//! Runs the real helper binary as the current user against fake pacman roots.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use nichy_fixtures::{FakePkg, FakeSystem};
use nichy_proto::{
    Answer, Event, LogLevel, Op, PacnewAction, Planned, Question, Request, Stage, read_line,
    write_line,
};

enum Act {
    Nothing,
    Send(Request),
    SendAll(Vec<Request>),
    CloseStdin,
    /// Sends these signals to the helper process, in order.
    Signal(Vec<i32>),
}

/// Runs the helper, feeding it the script's replies, and returns every event it wrote.
/// Fails the test if the helper is still running after 60 s.
fn drive_with(
    conf: &Path,
    mut script: impl FnMut(&Event) -> Act,
) -> (Vec<Event>, std::process::ExitStatus) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cachy-nichy-helper"))
        .arg("--config")
        .arg(conf)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn helper");
    let stdout = child.stdout.take().unwrap();
    let mut stdin = child.stdin.take();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut evs = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => {
                let e: Event =
                    read_line(&line).unwrap_or_else(|err| panic!("bad line {line:?}: {err}"));
                match script(&e) {
                    Act::Nothing => {}
                    Act::Send(r) => {
                        if let Some(w) = stdin.as_mut() {
                            write_line(w, &r).unwrap();
                        }
                    }
                    Act::SendAll(rs) => {
                        if let Some(w) = stdin.as_mut() {
                            for r in rs {
                                write_line(w, &r).unwrap();
                            }
                        }
                    }
                    Act::CloseStdin => stdin = None,
                    Act::Signal(sigs) => {
                        for sig in sigs {
                            unsafe { libc::kill(child.id() as i32, sig) };
                        }
                    }
                }
                evs.push(e);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                panic!("helper hung; events so far: {evs:#?}");
            }
        }
    }
    drop(stdin);
    let status = child.wait().unwrap();
    (evs, status)
}

fn drive(conf: &Path, mut script: impl FnMut(&Event) -> Option<Request>) -> Vec<Event> {
    drive_with(conf, |e| match script(e) {
        Some(r) => Act::Send(r),
        None => Act::Nothing,
    })
    .0
}

/// Starts the upgrade with `ignore`, accepts the plan, answers every question with No.
fn upgrade(ignore: &[&str]) -> impl FnMut(&Event) -> Option<Request> {
    let ignore: Vec<String> = ignore.iter().map(|s| s.to_string()).collect();
    move |e| match e {
        Event::Hello { .. } => Some(Request::SysUpgrade {
            ignore: ignore.clone(),
        }),
        Event::Plan { .. } => Some(Request::Proceed),
        Event::Question { id, .. } => Some(Request::Answer {
            id: *id,
            answer: Answer::No,
        }),
        _ => None,
    }
}

fn finished(evs: &[Event]) -> (bool, Option<String>, Vec<Planned>) {
    let all: Vec<_> = evs
        .iter()
        .filter(|e| matches!(e, Event::Finished { .. }))
        .collect();
    assert_eq!(all.len(), 1, "exactly one Finished expected: {evs:#?}");
    assert!(
        matches!(evs.last(), Some(Event::Finished { .. })),
        "Finished must be last: {evs:#?}"
    );
    match all[0] {
        Event::Finished {
            ok,
            error,
            upgraded,
        } => (*ok, error.clone(), upgraded.clone()),
        _ => unreachable!(),
    }
}

fn plan(evs: &[Event]) -> Option<Vec<Planned>> {
    evs.iter().find_map(|e| {
        if let Event::Plan { install, .. } = e {
            Some(install.clone())
        } else {
            None
        }
    })
}

#[test]
fn upgrades_and_streams_events() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let evs = drive(&s.conf, |e| match e {
        Event::Hello { .. } => Some(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Some(Request::Proceed),
        _ => None,
    });
    assert!(matches!(&evs[0], Event::Hello { proto: 4, .. }));
    let plan = plan(&evs).unwrap();
    assert_eq!(
        plan,
        vec![Planned {
            name: "foo".into(),
            old: Some("1.0-1".into()),
            new: "2.0-1".into(),
            download_size: plan[0].download_size
        }]
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Progress { op: Op::Upgrade, pkg, .. } if pkg == "foo"))
    );
    let (ok, error, upgraded) = finished(&evs);
    assert!(ok, "{error:?}");
    assert_eq!(upgraded, plan);
    assert!(s.root.join("usr/share/foo/README").exists());
    assert!(s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
    // Stages arrive in order and include the ones this transaction passes through.
    let stages: Vec<Stage> = evs
        .iter()
        .filter_map(|e| {
            if let Event::Stage { stage } = e {
                Some(*stage)
            } else {
                None
            }
        })
        .collect();
    assert!(stages.windows(2).all(|w| w[0] < w[1]), "{stages:?}");
    for st in [
        Stage::Sync,
        Stage::Prepare,
        Stage::Download,
        Stage::Install,
        Stage::Done,
    ] {
        assert!(stages.contains(&st), "missing {st:?} in {stages:?}");
    }
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::DbSync { repo, .. } if repo == "core"))
    );
    let log = std::fs::read_to_string(s.dir.path().join("pacman.log")).unwrap();
    assert!(
        log.contains("[cachy-nichy] starting full system upgrade"),
        "{log}"
    );
}

#[test]
fn abort_at_plan_changes_nothing() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let evs = drive(&s.conf, |e| match e {
        Event::Hello { .. } => Some(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Some(Request::Abort),
        _ => None,
    });
    assert!(plan(&evs).is_some());
    assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn cancel_at_plan_is_abort() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let evs = drive(&s.conf, |e| match e {
        Event::Hello { .. } => Some(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Some(Request::Cancel),
        _ => None,
    });
    assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn locked_db_reports_lock() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    std::fs::write(s.dbpath.join("db.lck"), "").unwrap();
    let evs = drive(&s.conf, upgrade(&[]));
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    let error = error.unwrap();
    let want = format!(
        "Another package manager is running (database locked: {}/db.lck)",
        s.dbpath.display()
    );
    assert_eq!(error, want);
    assert!(plan(&evs).is_none());
    // Someone else's lock is never removed.
    assert!(s.dbpath.join("db.lck").exists());
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
}

#[test]
fn hold_conflict_names_the_hold() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libbar", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").dep("libbar"));
    s.publish(
        "core",
        &[
            FakePkg::new("libbar", "2.0-1"),
            FakePkg::new("app", "2.0-1").dep("libbar>=2.0"),
        ],
    );
    let mut questions = Vec::new();
    let mut inner = upgrade(&["libbar"]);
    let evs = drive(&s.conf, |e| {
        if let Event::Question { q, .. } = e {
            questions.push(q.clone());
        }
        inner(e)
    });
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    assert_eq!(
        error.as_deref(),
        Some("libbar is held back but app needs it. Release the hold on libbar (h) and try again.")
    );
    // The hold is answered by the helper itself; never offered to the user.
    assert!(
        !questions
            .iter()
            .any(|q| matches!(q, Question::InstallIgnorepkg { .. })),
        "{questions:?}"
    );
    assert!(plan(&evs).is_none());
    assert!(s.dbpath.join("local/app-1.0-1").exists());
    assert!(s.dbpath.join("local/libbar-1.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

/// Runs an upgrade holding `held` and returns the error, checking nothing changed.
fn held_upgrade_error(s: &FakeSystem, held: &str) -> Option<String> {
    let mut questions = Vec::new();
    let ignore = [held];
    let mut inner = upgrade(&ignore);
    let evs = drive(&s.conf, |e| {
        if let Event::Question { q, .. } = e {
            questions.push(q.clone());
        }
        inner(e)
    });
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    assert!(
        !questions
            .iter()
            .any(|q| matches!(q, Question::InstallIgnorepkg { .. })),
        "{questions:?}"
    );
    assert!(plan(&evs).is_none());
    assert!(!s.dbpath.join("db.lck").exists());
    error
}

#[test]
fn held_package_broken_by_the_update_names_the_hold() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libbar", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("foo", "1.0-1").dep("libbar=1.0"));
    s.publish(
        "core",
        &[
            FakePkg::new("libbar", "2.0-1"),
            FakePkg::new("foo", "2.0-1").dep("libbar=2.0"),
        ],
    );
    assert_eq!(
        held_upgrade_error(&s, "foo").as_deref(),
        Some(
            "foo is held back but needs libbar=1.0 (from the update). \
             Release the hold on foo (h) and try again."
        )
    );
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(s.dbpath.join("local/libbar-1.0-1").exists());
}

#[test]
fn held_provider_names_the_hold() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("mesa", "1.0-1").provides("libgl=1.0").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").dep("libgl"));
    s.publish(
        "core",
        &[
            FakePkg::new("mesa", "2.0-1").provides("libgl=2.0"),
            FakePkg::new("app", "2.0-1").dep("libgl>=2.0"),
        ],
    );
    assert_eq!(
        held_upgrade_error(&s, "mesa").as_deref(),
        Some("mesa is held back but app needs it. Release the hold on mesa (h) and try again.")
    );
    assert!(s.dbpath.join("local/app-1.0-1").exists());
    assert!(s.dbpath.join("local/mesa-1.0-1").exists());
}

#[test]
fn unsatisfied_dep_without_hold_names_the_dep() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("app", "1.0-1"));
    s.publish("core", &[FakePkg::new("app", "2.0-1").dep("libmissing>=3")]);
    let evs = drive(&s.conf, upgrade(&[]));
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    assert_eq!(
        error.as_deref(),
        Some("app needs libmissing>=3, which can't be installed")
    );
    assert!(s.dbpath.join("local/app-1.0-1").exists());
}

#[test]
fn held_package_is_not_upgraded() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.install_local(&FakePkg::new("bar", "1.0-1"));
    s.publish(
        "core",
        &[FakePkg::new("foo", "2.0-1"), FakePkg::new("bar", "2.0-1")],
    );
    let evs = drive(&s.conf, upgrade(&["foo"]));
    let names: Vec<String> = plan(&evs).unwrap().into_iter().map(|p| p.name).collect();
    assert_eq!(names, vec!["bar"]);
    let (ok, error, _) = finished(&evs);
    assert!(ok, "{error:?}");
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(s.dbpath.join("local/bar-2.0-1").exists());
}

#[test]
fn nothing_to_do_finishes_ok_without_plan() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "1.0-1")]);
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::SysUpgrade { ignore: vec![] }),
        _ => Act::Nothing,
    });
    assert_eq!(finished(&evs), (true, None, vec![]));
    assert!(plan(&evs).is_none());
    assert!(status.success());
}

#[test]
fn closed_stdin_at_plan_is_clean_failure() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Act::CloseStdin,
        _ => Act::Nothing,
    });
    let (ok, error, upgraded) = finished(&evs);
    assert!(!ok);
    assert!(error.is_some());
    assert!(upgraded.is_empty());
    assert!(!status.success());
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn closed_stdin_before_request_is_clean_failure() {
    let s = FakeSystem::new();
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::CloseStdin,
        _ => Act::Nothing,
    });
    let (ok, _, _) = finished(&evs);
    assert!(!ok);
    assert!(!status.success());
}

/// Serves `dir` over HTTP; package files send half their body and then stall until the
/// client goes away.
fn stalling_server(dir: std::path::PathBuf) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_string();
                let Ok(body) = std::fs::read(dir.join(&path)) else {
                    let _ = c.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(head.as_bytes());
                if path.ends_with(".pkg.tar.zst") {
                    let _ = c.write_all(&body[..body.len() / 2]);
                    let _ = c.flush();
                    // Stall; the client must give up on its own.
                    let mut sink = [0u8; 64];
                    let _ = c.set_read_timeout(Some(Duration::from_secs(120)));
                    let _ = c.read(&mut sink);
                } else {
                    let _ = c.write_all(&body);
                }
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn cancel_during_download_stops_cleanly() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    // Big enough that half of it is a real partial download.
    let big: &'static [u8] = Box::leak(vec![7u8; 256 * 1024].into_boxed_slice());
    s.add_server("core", &stalling_server(s.repo_dir.clone()));
    s.publish(
        "core",
        &[FakePkg::new("foo", "2.0-1").file("usr/share/foo/big", big)],
    );
    let mut sent = false;
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Act::Send(Request::Proceed),
        Event::Download { done, .. } if *done > 0 && !sent => {
            sent = true;
            Act::Send(Request::Cancel)
        }
        _ => Act::Nothing,
    });
    assert!(sent, "never saw download progress: {evs:#?}");
    assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
    assert!(!status.success());
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.root.join("usr/share/foo/big").exists());
    assert!(!s.dbpath.join("db.lck").exists(), "lock left behind");
}

#[test]
fn unknown_argument_is_rejected() {
    let out = Command::new(env!("CARGO_BIN_EXE_cachy-nichy-helper"))
        .arg("--bogus")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn hooks_are_reported_after_install() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    for (name, when) in [("pre", "PreTransaction"), ("post", "PostTransaction")] {
        std::fs::write(
            s.dir.path().join(format!("hooks/{name}.hook")),
            format!(
                "[Trigger]\nOperation = Upgrade\nType = Package\nTarget = foo\n\n\
                 [Action]\nDescription = {name} hook\nWhen = {when}\nExec = /bin/true\n"
            ),
        )
        .unwrap();
    }
    let evs = drive(&s.conf, upgrade(&[]));
    let (ok, error, _) = finished(&evs);
    assert!(ok, "{error:?}");
    let pos = |pred: &dyn Fn(&Event) -> bool| {
        evs.iter()
            .position(pred)
            .unwrap_or_else(|| panic!("{evs:#?}"))
    };
    let install = pos(&|e| {
        matches!(
            e,
            Event::Stage {
                stage: Stage::Install
            }
        )
    });
    let pre = pos(&|e| matches!(e, Event::Hook { name, .. } if name == "pre.hook"));
    let upgrade = pos(&|e| {
        matches!(
            e,
            Event::Progress {
                op: Op::Upgrade,
                ..
            }
        )
    });
    let hooks = pos(&|e| {
        matches!(
            e,
            Event::Stage {
                stage: Stage::Hooks
            }
        )
    });
    let post = pos(
        &|e| matches!(e, Event::Hook { name, desc: Some(d), .. } if name == "post.hook" && d == "post hook"),
    );
    assert!(
        install < pre && pre < upgrade && upgrade < hooks && hooks < post,
        "{evs:#?}"
    );
}

#[test]
fn file_conflicts_are_explained() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.install_local(&FakePkg::new("bar", "1.0-1"));
    std::fs::write(s.root.join("usr/share/stray"), "x").unwrap();
    s.publish(
        "core",
        &[FakePkg::new("bar", "2.0-1")
            .file("usr/share/foo/README", b"mine")
            .file("usr/share/stray", b"y")],
    );
    let evs = drive(&s.conf, upgrade(&[]));
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    let error = error.unwrap();
    let mut lines: Vec<&str> = error.lines().collect();
    lines.sort();
    let root = s.root.display();
    assert_eq!(
        lines,
        vec![
            format!("{root}/usr/share/foo/README exists in both bar and foo"),
            format!("{root}/usr/share/stray already exists on disk (owned by nothing)"),
        ],
        "{error}"
    );
    assert!(s.dbpath.join("local/bar-1.0-1").exists());
    assert_eq!(
        std::fs::read_to_string(s.root.join("usr/share/stray")).unwrap(),
        "x"
    );
    assert!(!s.dbpath.join("db.lck").exists());
}

/// A package whose extraction takes long enough that events sent while it is being
/// installed still find the helper inside trans_commit.
fn slow_foo() -> FakePkg {
    // Not all one byte, so zstd cannot shrink it to nothing and extraction does real work.
    let big: Vec<u8> = (0..48u32 * 1024 * 1024)
        .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
        .collect();
    let big: &'static [u8] = Box::leak(big.into_boxed_slice());
    FakePkg::new("foo", "2.0-1").file("usr/share/foo/big", big)
}

fn first_upgrade_progress(e: &Event) -> bool {
    matches!(e, Event::Progress { op: Op::Upgrade, percent, .. } if *percent < 100)
}

#[test]
fn signals_during_install_are_ignored() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[slow_foo()]);
    let mut sent = false;
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Act::Send(Request::Proceed),
        e if first_upgrade_progress(e) && !sent => {
            sent = true;
            Act::Signal(vec![
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
            ])
        }
        _ => Act::Nothing,
    });
    assert!(sent, "{evs:#?}");
    let (ok, error, _) = finished(&evs);
    assert!(ok, "{error:?}");
    assert!(status.success());
    // All four arrived while installing (not after the run) and were each refused.
    let refused = evs
        .iter()
        .filter(|e| matches!(e, Event::Log { line, .. } if line.starts_with("Ignoring signal")))
        .count();
    assert_eq!(refused, 4, "{evs:#?}");
    assert!(s.dbpath.join("local/foo-2.0-1").exists());
    assert!(s.root.join("usr/share/foo/big").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn cancel_during_install_is_refused() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[slow_foo()]);
    let mut sent = false;
    let evs = drive(&s.conf, |e| match e {
        Event::Hello { .. } => Some(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Some(Request::Proceed),
        Event::Stage {
            stage: Stage::Install,
        } => {
            sent = true;
            Some(Request::Cancel)
        }
        _ => None,
    });
    assert!(sent);
    let (ok, error, _) = finished(&evs);
    assert!(ok, "{error:?}");
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Log { line, .. } if line.starts_with("Can't stop now"))),
        "{evs:#?}"
    );
    assert!(s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn sigterm_during_download_cancels() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    let big: &'static [u8] = Box::leak(vec![7u8; 256 * 1024].into_boxed_slice());
    s.add_server("core", &stalling_server(s.repo_dir.clone()));
    s.publish(
        "core",
        &[FakePkg::new("foo", "2.0-1").file("usr/share/foo/big", big)],
    );
    let mut sent = false;
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Act::Send(Request::Proceed),
        Event::Download { done, .. } if *done > 0 && !sent => {
            sent = true;
            Act::Signal(vec![libc::SIGTERM])
        }
        _ => Act::Nothing,
    });
    assert!(sent, "{evs:#?}");
    assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
    assert!(!status.success());
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.dbpath.join("db.lck").exists(), "lock left behind");
}

#[test]
fn question_round_trip_applies_matching_answer_only() {
    // During a sysupgrade libalpm resolves deps without prompting for IgnorePkg, so the
    // question the fixtures can trigger is RemovePkgs ("skip app, its deps can't be
    // resolved?"). A wrong-id No must be ignored; the matching Yes (skip) applied, which
    // turns the failure into an empty, successful run.
    let s = FakeSystem::new();
    let text = std::fs::read_to_string(&s.conf).unwrap();
    std::fs::write(
        &s.conf,
        text.replacen("[options]\n", "[options]\nIgnorePkg = libbar\n", 1),
    )
    .unwrap();
    s.install_local(&FakePkg::new("libbar", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").dep("libbar"));
    s.publish(
        "core",
        &[
            FakePkg::new("libbar", "2.0-1"),
            FakePkg::new("app", "2.0-1").dep("libbar>=2.0"),
        ],
    );
    let mut asked = Vec::new();
    let (evs, _) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::SysUpgrade { ignore: vec![] }),
        Event::Plan { .. } => Act::Send(Request::Proceed),
        Event::Question { id, q } => {
            asked.push(q.clone());
            Act::SendAll(vec![
                Request::Answer {
                    id: id + 100,
                    answer: Answer::No,
                },
                Request::Answer {
                    id: *id,
                    answer: Answer::Yes,
                },
            ])
        }
        _ => Act::Nothing,
    });
    assert_eq!(
        asked,
        vec![Question::RemovePkgs {
            pkgs: vec!["app".into()]
        }]
    );
    assert_eq!(finished(&evs), (true, None, vec![]), "{evs:#?}");
    assert!(evs.iter().any(
        |e| matches!(e, Event::Log { line, .. } if line.starts_with("Ignoring unexpected request"))
    ));
    assert!(s.dbpath.join("local/app-1.0-1").exists());
    assert!(s.dbpath.join("local/libbar-1.0-1").exists());
}

#[test]
fn upgrade_skips_service_scan_when_not_root() {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "run the tests as a normal user"
    );
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let evs = drive(&s.conf, upgrade(&[]));
    assert!(finished(&evs).0, "{evs:#?}");
    assert!(evs.iter().any(
        |e| matches!(e, Event::Log { level: LogLevel::Info, line } if line == "service scan skipped (not root)")
    ));
    assert!(!evs.iter().any(|e| matches!(e, Event::Services { .. })));
}

/// Runs one post-update request (no SysUpgrade) and returns the events.
fn post_op(r: Request) -> Vec<Event> {
    let s = FakeSystem::new();
    let mut r = Some(r);
    drive(&s.conf, move |e| match e {
        Event::Hello { .. } => r.take(),
        _ => None,
    })
}

#[test]
fn clean_cache_rejects_bad_count_before_running_anything() {
    let evs = post_op(Request::CleanCache {
        keep_old: 3,
        keep_uninstalled: 1000,
    });
    assert_eq!(
        finished(&evs),
        (false, Some("Invalid keep count".into()), vec![])
    );
}

#[test]
fn pacnew_refuses_a_path_that_is_not_a_pacnew() {
    let evs = post_op(Request::Pacnew {
        path: "/etc/passwd".into(),
        action: PacnewAction::Remove,
    });
    assert_eq!(
        finished(&evs),
        (
            false,
            Some("Refusing: /etc/passwd isn't a pending .pacnew file".into()),
            vec![]
        )
    );
}

#[test]
fn restore_config_refuses_a_path_outside_etc() {
    let evs = post_op(Request::RestoreConfig {
        original: "/root/.bashrc".into(),
    });
    assert_eq!(
        finished(&evs),
        (
            false,
            Some(
                "Refusing to restore /root/.bashrc: only files under /etc/ can be restored".into()
            ),
            vec![]
        )
    );
    assert_eq!(
        evs.iter()
            .filter(|e| matches!(e, Event::Finished { .. }))
            .count(),
        1
    );
}

const KMH: &str = "kernel-modules-hook";
const ENABLE_SKIPPED: &str = "enabling linux-modules-cleanup.service skipped (not root)";

/// Asks for `names`, accepts the plan.
fn install(names: &[&str]) -> impl FnMut(&Event) -> Option<Request> {
    let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    move |e| match e {
        Event::Hello { .. } => Some(Request::InstallPackages {
            names: names.clone(),
        }),
        Event::Plan { .. } => Some(Request::Proceed),
        _ => None,
    }
}

/// Syncs the fake system's dbs the way the upgrade before an install does: a SysUpgrade
/// with nothing to upgrade.
fn presync(s: &FakeSystem) {
    let evs = drive(&s.conf, upgrade(&[]));
    assert!(finished(&evs).0, "{evs:#?}");
}

fn logged(evs: &[Event], level: LogLevel, text: &str) -> bool {
    evs.iter()
        .any(|e| matches!(e, Event::Log { level: l, line } if *l == level && line == text))
}

#[test]
fn installs_allowed_package_after_plan() {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "run the tests as a normal user"
    );
    let s = FakeSystem::new();
    s.publish("core", &[FakePkg::new(KMH, "1-1")]);
    presync(&s);
    let evs = drive(&s.conf, install(&[KMH]));
    let plan = plan(&evs).expect("a Plan before installing");
    assert_eq!(
        plan,
        vec![Planned {
            name: KMH.into(),
            old: None,
            new: "1-1".into(),
            download_size: plan[0].download_size
        }]
    );
    let (ok, error, installed) = finished(&evs);
    assert!(ok, "{error:?} {evs:#?}");
    assert_eq!(installed, plan);
    assert!(s.dbpath.join("local/kernel-modules-hook-1-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
    assert!(logged(&evs, LogLevel::Info, ENABLE_SKIPPED), "{evs:#?}");
    // Not an upgrade: no post-upgrade service scan.
    assert!(!logged(
        &evs,
        LogLevel::Info,
        "service scan skipped (not root)"
    ));
    assert!(!evs.iter().any(|e| matches!(e, Event::Services { .. })));
}

#[test]
fn abort_at_install_plan_changes_nothing() {
    let s = FakeSystem::new();
    s.publish("core", &[FakePkg::new(KMH, "1-1")]);
    presync(&s);
    let evs = drive(&s.conf, |e| match e {
        Event::Hello { .. } => Some(Request::InstallPackages {
            names: vec![KMH.into()],
        }),
        Event::Plan { .. } => Some(Request::Abort),
        _ => None,
    });
    assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
    assert!(!s.dbpath.join("local/kernel-modules-hook-1-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
    assert!(!logged(&evs, LogLevel::Info, ENABLE_SKIPPED));
}

#[test]
fn installing_an_installed_package_is_a_no_op() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new(KMH, "1-1"));
    s.publish("core", &[FakePkg::new(KMH, "1-1")]);
    presync(&s);
    let evs = drive(&s.conf, install(&[KMH]));
    assert_eq!(finished(&evs), (true, None, vec![]), "{evs:#?}");
    assert!(plan(&evs).is_none());
    assert!(s.dbpath.join("local/kernel-modules-hook-1-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn refuses_other_packages() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish(
        "core",
        &[FakePkg::new("foo", "2.0-1"), FakePkg::new(KMH, "1-1")],
    );
    for names in [vec!["foo"], vec![KMH, "foo"]] {
        let evs = drive(&s.conf, install(&names));
        assert_eq!(
            finished(&evs),
            (
                false,
                Some(
                    "Refusing to install foo: only kernel-modules-hook can be installed from here"
                        .into()
                ),
                vec![]
            )
        );
        // Refused before touching anything: no sync, no plan.
        assert!(
            !evs.iter()
                .any(|e| matches!(e, Event::Stage { .. } | Event::Plan { .. }))
        );
    }
    assert!(s.dbpath.join("local/foo-1.0-1").exists());
    assert!(!s.dbpath.join("local/foo-2.0-1").exists());
    assert!(!s.dbpath.join("local/kernel-modules-hook-1-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn missing_from_repos_reports() {
    let s = FakeSystem::new();
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    presync(&s);
    let evs = drive(&s.conf, install(&[KMH]));
    assert_eq!(
        finished(&evs),
        (
            false,
            Some("kernel-modules-hook wasn't found in the repositories".into()),
            vec![]
        )
    );
    assert!(plan(&evs).is_none());
    assert!(!s.dbpath.join("local/kernel-modules-hook-1-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn install_uses_the_synced_dbs_without_syncing() {
    let s = FakeSystem::new();
    s.publish("core", &[FakePkg::new(KMH, "1-1")]);
    presync(&s);
    // The repo moves on after the upgrade's sync; the install must not pick that up
    // (pacman -S, never -Sy pkg: that would be a partial upgrade).
    std::thread::sleep(Duration::from_millis(1100));
    s.publish("core", &[FakePkg::new(KMH, "2-1")]);
    let evs = drive(&s.conf, install(&[KMH]));
    assert!(
        !evs.iter().any(|e| matches!(
            e,
            Event::DbSync { .. } | Event::Stage { stage: Stage::Sync }
        )),
        "{evs:#?}"
    );
    let first_stage = evs.iter().find_map(|e| match e {
        Event::Stage { stage } => Some(*stage),
        _ => None,
    });
    assert_eq!(first_stage, Some(Stage::Prepare), "{evs:#?}");
    let plan = plan(&evs).expect("a Plan before installing");
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].new, "1-1");
    let (ok, error, _) = finished(&evs);
    assert!(ok, "{error:?} {evs:#?}");
    assert!(s.dbpath.join("local/kernel-modules-hook-1-1").exists());
    assert!(!s.dbpath.join("db.lck").exists());
}

/// Asks to remove `names`, accepts the plan.
fn remove(names: &[&str]) -> impl FnMut(&Event) -> Option<Request> {
    let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    move |e| match e {
        Event::Hello { .. } => Some(Request::RemovePackages {
            names: names.clone(),
        }),
        Event::Plan { .. } => Some(Request::Proceed),
        _ => None,
    }
}

/// The Plan's (install, remove) lists, remove sorted.
fn remove_plan(evs: &[Event]) -> Option<(Vec<Planned>, Vec<String>)> {
    evs.iter().find_map(|e| {
        if let Event::Plan {
            install, remove, ..
        } = e
        {
            let mut r = remove.clone();
            r.sort();
            Some((install.clone(), r))
        } else {
            None
        }
    })
}

fn installed(s: &FakeSystem, dir: &str) -> bool {
    s.dbpath.join("local").join(dir).exists()
}

/// Whether the local db records `dir` (name-version) as installed as a dependency.
fn is_dep(s: &FakeSystem, dir: &str) -> bool {
    let desc = std::fs::read_to_string(s.dbpath.join("local").join(dir).join("desc")).unwrap();
    desc.contains("%REASON%\n1\n")
}

#[test]
fn remove_orphan_and_cascade_after_plan() {
    let s = FakeSystem::new();
    // leftover is an orphan; libdeep goes with it; libshared stays (app needs it).
    s.install_local(
        &FakePkg::new("leftover", "1.0-1")
            .as_dep()
            .dep("libdeep")
            .dep("libshared")
            .file("usr/share/leftover/README", b"x"),
    );
    s.install_local(
        &FakePkg::new("libdeep", "1.0-1")
            .as_dep()
            .file("usr/share/libdeep/README", b"x"),
    );
    s.install_local(&FakePkg::new("libshared", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").dep("libshared"));
    let evs = drive(&s.conf, remove(&["leftover"]));
    let (install, removed) = remove_plan(&evs).expect("a Plan before removing");
    assert!(install.is_empty());
    assert_eq!(removed, vec!["leftover", "libdeep"]);
    let (ok, error, upgraded) = finished(&evs);
    assert!(ok, "{error:?} {evs:#?}");
    assert!(upgraded.is_empty());
    assert!(!installed(&s, "leftover-1.0-1"));
    assert!(!installed(&s, "libdeep-1.0-1"));
    assert!(installed(&s, "libshared-1.0-1"));
    assert!(installed(&s, "app-1.0-1"));
    assert!(!s.root.join("usr/share/leftover/README").exists());
    assert!(!s.root.join("usr/share/libdeep/README").exists());
    assert!(!s.dbpath.join("db.lck").exists());
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Progress { op: Op::Remove, pkg, .. } if pkg == "leftover"))
    );
    // No db sync for a removal.
    assert!(
        !evs.iter().any(|e| matches!(
            e,
            Event::DbSync { .. } | Event::Stage { stage: Stage::Sync }
        )),
        "{evs:#?}"
    );
    // The log line names what was actually removed, cascade included.
    let log = pacman_log(&s);
    let line = log
        .lines()
        .find(|l| l.contains("[cachy-nichy] removing "))
        .unwrap_or_else(|| panic!("{log}"));
    assert!(
        line.contains("leftover") && line.contains("libdeep"),
        "{line}"
    );
}

/// The fixture's pacman.log ("" when nothing was ever logged).
fn pacman_log(s: &FakeSystem) -> String {
    std::fs::read_to_string(s.dir.path().join("pacman.log")).unwrap_or_default()
}

#[test]
fn remove_refuses_hold_pkg_in_plan() {
    let s = FakeSystem::new();
    s.hold_pkg(&["glibc"]);
    s.install_local(&FakePkg::new("leftover", "1.0-1").as_dep().dep("glibc"));
    s.install_local(&FakePkg::new("glibc", "2.0-1").as_dep());
    let evs = drive(&s.conf, remove(&["leftover"]));
    assert_eq!(
        finished(&evs),
        (
            false,
            Some("Refusing to remove glibc: pacman.conf lists it in HoldPkg.".into()),
            vec![]
        ),
        "{evs:#?}"
    );
    assert!(remove_plan(&evs).is_none());
    assert!(installed(&s, "leftover-1.0-1"));
    assert!(installed(&s, "glibc-2.0-1"));
    assert!(!s.dbpath.join("db.lck").exists());
    assert!(!pacman_log(&s).contains("removing"));
}

#[test]
fn remove_refuses_the_running_display_manager() {
    let s = FakeSystem::new();
    // This system's display manager is mydm (not on the fixed list); gdm is just a package.
    s.install_local(
        &FakePkg::new("mydm", "1-1")
            .as_dep()
            .file("usr/lib/systemd/system/mydm.service", b"u"),
    );
    s.install_local(&FakePkg::new("gdm", "1-1").as_dep());
    let units = s.root.join("etc/systemd/system");
    std::fs::create_dir_all(&units).unwrap();
    std::os::unix::fs::symlink(
        "/usr/lib/systemd/system/mydm.service",
        units.join("display-manager.service"),
    )
    .unwrap();
    let evs = drive(&s.conf, remove(&["mydm"]));
    assert_eq!(
        finished(&evs),
        (
            false,
            Some("Refusing to remove mydm: it's part of the protected system set.".into()),
            vec![]
        ),
        "{evs:#?}"
    );
    assert!(installed(&s, "mydm-1-1"));
    let evs = drive(&s.conf, remove(&["gdm"]));
    assert!(finished(&evs).0, "{evs:#?}");
    assert!(!installed(&s, "gdm-1-1"));
}

#[test]
fn remove_refuses_names_with_control_chars_or_whitespace() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("leftover", "1.0-1").as_dep());
    for (bad, shown) in [("leftover\nfake", "leftover\\nfake"), ("a b", "a b")] {
        let evs = drive(&s.conf, remove(&["leftover", bad]));
        assert_eq!(
            finished(&evs),
            (
                false,
                Some(format!("Refusing: {shown} isn't a valid package name.")),
                vec![]
            )
        );
        assert!(remove_plan(&evs).is_none());
        assert!(
            !evs.iter().any(|e| matches!(e, Event::Stage { .. })),
            "{evs:#?}"
        );
        let evs = set_reason(&s, &[bad], true);
        assert_eq!(
            finished(&evs),
            (
                false,
                Some(format!("Refusing: {shown} isn't a valid package name.")),
                vec![]
            )
        );
    }
    assert!(installed(&s, "leftover-1.0-1"));
    assert_eq!(pacman_log(&s), "");
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn remove_refuses_protected_in_plan() {
    let s = FakeSystem::new();
    // An orphan whose cascade pulls in a protected package.
    s.install_local(&FakePkg::new("leftover", "1.0-1").as_dep().dep("sudo"));
    s.install_local(&FakePkg::new("sudo", "1.0-1").as_dep());
    // And a protected target asked for directly.
    s.install_local(&FakePkg::new("linux-zen", "6.0-1"));
    for (names, refused) in [(vec!["leftover"], "sudo"), (vec!["linux-zen"], "linux-zen")] {
        let evs = drive(&s.conf, remove(&names));
        assert_eq!(
            finished(&evs),
            (
                false,
                Some(format!(
                    "Refusing to remove {refused}: it's part of the protected system set."
                )),
                vec![]
            ),
            "{evs:#?}"
        );
        assert!(remove_plan(&evs).is_none(), "{evs:#?}");
        assert!(!s.dbpath.join("db.lck").exists());
    }
    assert!(installed(&s, "leftover-1.0-1"));
    assert!(installed(&s, "sudo-1.0-1"));
    assert!(installed(&s, "linux-zen-6.0-1"));
}

#[test]
fn plan_reflects_current_state() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libbar", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").dep("libbar"));
    // libbar is required by app: libalpm's prepare refuses.
    let evs = drive(&s.conf, remove(&["libbar"]));
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    let error = error.unwrap();
    assert!(
        error.starts_with("could not satisfy dependencies"),
        "{error}"
    );
    assert!(error.contains("app needs libbar"), "{error}");
    assert!(remove_plan(&evs).is_none());
    assert!(installed(&s, "libbar-1.0-1"));
    assert!(installed(&s, "app-1.0-1"));
    assert!(!s.dbpath.join("db.lck").exists());
    // A name that isn't installed (any more).
    let evs = drive(&s.conf, remove(&["ghost"]));
    assert_eq!(
        finished(&evs),
        (false, Some("ghost isn't installed.".into()), vec![])
    );
    assert!(remove_plan(&evs).is_none());
    assert!(!s.dbpath.join("db.lck").exists());
}

#[test]
fn remove_abort_at_plan_changes_nothing() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("leftover", "1.0-1").as_dep());
    for stop in [Request::Abort, Request::Cancel] {
        let mut stop = Some(stop);
        let evs = drive(&s.conf, |e| match e {
            Event::Hello { .. } => Some(Request::RemovePackages {
                names: vec!["leftover".into()],
            }),
            Event::Plan { .. } => stop.take(),
            _ => None,
        });
        assert!(remove_plan(&evs).is_some());
        assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
        assert!(installed(&s, "leftover-1.0-1"));
        assert!(!s.dbpath.join("db.lck").exists());
    }
    // A signal while the plan is shown is a Cancel too.
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::RemovePackages {
            names: vec!["leftover".into()],
        }),
        Event::Plan { .. } => Act::Signal(vec![libc::SIGTERM]),
        _ => Act::Nothing,
    });
    assert_eq!(finished(&evs), (false, Some("Cancelled".into()), vec![]));
    assert!(!status.success());
    assert!(!pacman_log(&s).contains("removing"), "{}", pacman_log(&s));
    // Input closing at the plan is a clean failure.
    let (evs, status) = drive_with(&s.conf, |e| match e {
        Event::Hello { .. } => Act::Send(Request::RemovePackages {
            names: vec!["leftover".into()],
        }),
        Event::Plan { .. } => Act::CloseStdin,
        _ => Act::Nothing,
    });
    assert!(!finished(&evs).0);
    assert!(!status.success());
    assert!(installed(&s, "leftover-1.0-1"));
    assert!(!s.dbpath.join("db.lck").exists());
    assert!(!pacman_log(&s).contains("removing"));
}

fn set_reason(s: &FakeSystem, names: &[&str], explicit: bool) -> Vec<Event> {
    let mut r = Some(Request::SetReason {
        names: names.iter().map(|n| n.to_string()).collect(),
        explicit,
    });
    drive(&s.conf, move |e| match e {
        Event::Hello { .. } => r.take(),
        _ => None,
    })
}

#[test]
fn set_reason_explicit_and_back() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libfoo", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("sudo", "1.0-1"));
    assert!(is_dep(&s, "libfoo-1.0-1"));

    let evs = set_reason(&s, &["libfoo"], true);
    assert_eq!(finished(&evs), (true, None, vec![]), "{evs:#?}");
    assert!(!is_dep(&s, "libfoo-1.0-1"));
    assert!(!s.dbpath.join("db.lck").exists());

    let evs = set_reason(&s, &["libfoo"], false);
    assert_eq!(finished(&evs), (true, None, vec![]), "{evs:#?}");
    assert!(is_dep(&s, "libfoo-1.0-1"));
    assert!(!s.dbpath.join("db.lck").exists());

    // A protected package is never made a dependency (it could then be cleaned up); the
    // whole request is refused before anything changes.
    let evs = set_reason(&s, &["libfoo", "sudo"], true);
    assert!(finished(&evs).0);
    let evs = set_reason(&s, &["libfoo", "sudo"], false);
    assert_eq!(
        finished(&evs),
        (
            false,
            Some("Refusing to change sudo: it's part of the protected system set.".into()),
            vec![]
        )
    );
    assert!(!is_dep(&s, "sudo-1.0-1"));
    assert!(!is_dep(&s, "libfoo-1.0-1"));

    // pacman.conf's HoldPkg is never made a dependency either.
    s.hold_pkg(&["libfoo"]);
    let evs = set_reason(&s, &["libfoo"], false);
    assert_eq!(
        finished(&evs),
        (
            false,
            Some("Refusing to change libfoo: pacman.conf lists it in HoldPkg.".into()),
            vec![]
        )
    );
    assert!(!is_dep(&s, "libfoo-1.0-1"));
    let text = std::fs::read_to_string(&s.conf).unwrap();
    std::fs::write(&s.conf, text.replacen("HoldPkg = libfoo\n", "", 1)).unwrap();

    // Unknown names fail, also before anything changes.
    let evs = set_reason(&s, &["libfoo", "ghost"], false);
    assert_eq!(
        finished(&evs),
        (false, Some("ghost isn't installed.".into()), vec![])
    );
    assert!(!is_dep(&s, "libfoo-1.0-1"));
    assert!(!s.dbpath.join("db.lck").exists());

    // Someone else's lock: refused, and the lock stays.
    std::fs::write(s.dbpath.join("db.lck"), "").unwrap();
    let evs = set_reason(&s, &["libfoo"], false);
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    assert!(
        error
            .unwrap()
            .starts_with("Another package manager is running"),
        "{evs:#?}"
    );
    assert!(!is_dep(&s, "libfoo-1.0-1"));
    assert!(s.dbpath.join("db.lck").exists());
}

#[test]
fn set_reason_failure_names_what_already_changed() {
    use std::os::unix::fs::PermissionsExt;
    // The failure comes from a read-only desc file, which root writes anyway: as root
    // there is nothing to fail, so the test can't say anything.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("liba", "1-1").as_dep());
    s.install_local(&FakePkg::new("libb", "1-1").as_dep());
    // libalpm can't rewrite libb's desc.
    let desc = s.dbpath.join("local/libb-1-1/desc");
    std::fs::set_permissions(&desc, std::fs::Permissions::from_mode(0o444)).unwrap();
    let evs = set_reason(&s, &["liba", "libb"], true);
    std::fs::set_permissions(&desc, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (ok, error, _) = finished(&evs);
    assert!(!ok);
    let error = error.unwrap();
    assert!(
        error.starts_with("Changed liba before failing on libb: "),
        "{error}"
    );
    assert!(!is_dep(&s, "liba-1-1"));
    assert!(is_dep(&s, "libb-1-1"));
    assert!(!s.dbpath.join("db.lck").exists());
}
