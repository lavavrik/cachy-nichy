use nichy_alpm::*;
use nichy_fixtures::{FakePkg, FakeSystem};
use std::time::Duration;

fn snapshot(dir: &std::path::Path) -> Vec<(String, std::time::SystemTime)> {
    fn walk(d: &std::path::Path, out: &mut Vec<(String, std::time::SystemTime)>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let m = e.metadata().unwrap();
            out.push((e.path().display().to_string(), m.modified().unwrap()));
            if m.is_dir() {
                walk(&e.path(), out);
            }
        }
    }
    let mut v = vec![];
    walk(dir, &mut v);
    v.sort();
    v
}

#[test]
fn finds_updates_and_marks_holds() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.install_local(&FakePkg::new("bar", "1.0-1"));
    s.install_local(
        &FakePkg::new("linux-test", "7.3.6-1").file("usr/lib/modules/7.3.6/vmlinuz", b"k"),
    );
    s.publish(
        "core",
        &[
            FakePkg::new("foo", "2.0-1"),
            FakePkg::new("bar", "1.0-1"),
            FakePkg::new("linux-test", "7.3.7-1").file("usr/lib/modules/7.3.7/vmlinuz", b"k"),
        ],
    );
    let tmp = tempfile::tempdir().unwrap();
    let before = (
        snapshot(&s.dbpath.join("local")),
        snapshot(&s.dbpath.join("sync")),
    );
    let db = sync_temp(&s.conf, tmp.path(), Duration::from_secs(10)).unwrap();
    assert!(db.join("sync").join("core.db").exists());
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: Some(db),
    })
    .unwrap();
    let ups = compute(&alpm, &["foo".to_string()].into());
    assert_eq!(
        ups.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(),
        ["foo", "linux-test"]
    );
    assert!(ups[0].held && ups[0].old == "1.0-1" && ups[0].new == "2.0-1" && ups[0].repo == "core");
    assert!(ups[1].info.is_kernel);
    // the real local db is never written to
    let after = (
        snapshot(&s.dbpath.join("local")),
        snapshot(&s.dbpath.join("sync")),
    );
    assert_eq!(before, after);
    assert!(!s.dbpath.join("sync").join("core.db").exists());
}

#[test]
fn sync_times_out_and_reports() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let s = FakeSystem::new();
    s.add_server("core", &format!("http://{}", l.local_addr().unwrap()));
    let tmp = tempfile::tempdir().unwrap();
    let err = sync_temp(&s.conf, tmp.path(), Duration::from_secs(2)).unwrap_err();
    assert!(err.to_string().contains("timed out after 2s"));
}

#[test]
fn sync_error_includes_libalpm_reason() {
    let s = FakeSystem::new();
    s.add_server("core", "file:///nonexistent/nichy-repo");
    let tmp = tempfile::tempdir().unwrap();
    let err = sync_temp(&s.conf, tmp.path(), Duration::from_secs(10))
        .unwrap_err()
        .to_string();
    println!("{err}");
    assert!(err.starts_with("syncing databases:"), "{err}");
    assert!(
        err.contains('(') && err.contains("core"),
        "no libalpm detail: {err}"
    );
}

/// Network-dependent: compares against the system `checkupdates`.
#[test]
#[ignore]
fn real_system_check_matches_checkupdates() {
    let tmp = tempfile::tempdir().unwrap();
    let conf = std::path::Path::new("/etc/pacman.conf");
    let db = sync_temp(conf, tmp.path(), Duration::from_secs(60)).unwrap();
    let (alpm, _) = open(&ConfPaths {
        conf: conf.into(),
        dbpath_override: Some(db),
    })
    .unwrap();
    let mut ours: Vec<String> = compute(&alpm, &Default::default())
        .iter()
        .map(|u| format!("{} {} -> {}", u.name, u.old, u.new))
        .collect();
    let out = std::process::Command::new("checkupdates")
        .arg("--nocolor")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    let mut theirs: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    ours.sort();
    theirs.sort();
    assert_eq!(ours, theirs);
}
