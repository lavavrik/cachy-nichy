//! The `/usr/lib/cachy-nichy/launch` wrapper (packaging/cachy-nichy-launch), run against
//! fake binaries through its test-only `CACHY_NICHY_BIN` / `ARCH_UPDATE_BIN` overrides.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FALLBACK_LINE: &str =
    "cachy-nichy can't start (libalpm mismatch?); falling back to cachy-update.";

fn launcher() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/cachy-nichy-launch")
}

/// A fake binary that records its arguments in `<dir>/<name>.args` and exits with `code`.
fn fake(dir: &Path, name: &str, code: i32) -> PathBuf {
    let path = dir.join(name);
    let log = dir.join(format!("{name}.args"));
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"$*\" > '{}'\nexit {code}\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn args_of(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(format!("{name}.args")))
        .ok()
        .map(|s| s.trim_end().to_string())
}

/// Runs the launcher, which must exec the freshly written fakes itself. A fork in a
/// concurrent test can briefly hold a fake open for writing, and the exec then fails
/// with ETXTBSY ("Text file busy"); that run is retried.
fn run(bin: &Path, fallback: &Path, args: &[&str]) -> Output {
    let once = || {
        Command::new(launcher())
            .args(args)
            .env("CACHY_NICHY_BIN", bin)
            .env("ARCH_UPDATE_BIN", fallback)
            // An untranslated "Text file busy" to look for.
            .env("LC_ALL", "C")
            .output()
            .unwrap()
    };
    for _ in 0..40 {
        let out = once();
        if !text_file_busy(&out) {
            return out;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    once()
}

fn text_file_busy(out: &Output) -> bool {
    String::from_utf8_lossy(&out.stderr).contains("Text file busy")
}

#[test]
fn a_fake_busy_at_first_is_retried() {
    let d = tempfile::tempdir().unwrap();
    let bin = fake(d.path(), "cachy-nichy", 0);
    let au = fake(d.path(), "arch-update", 0);
    // Open for writing, as a concurrent fork's copy of the fd would be: exec fails
    // with ETXTBSY until it is closed.
    let w = std::fs::OpenOptions::new().write(true).open(&bin).unwrap();
    let h = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(w);
    });
    let out = run(&bin, &au, &["--check"]);
    h.join().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(args_of(d.path(), "cachy-nichy").as_deref(), Some("--check"));
    assert_eq!(args_of(d.path(), "arch-update"), None);
}

#[test]
fn exit_127_falls_back_to_cachy_update() {
    let d = tempfile::tempdir().unwrap();
    let bin = fake(d.path(), "cachy-nichy", 127);
    let au = fake(d.path(), "arch-update", 0);
    let out = run(&bin, &au, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(args_of(d.path(), "cachy-nichy").as_deref(), Some(""));
    assert_eq!(args_of(d.path(), "arch-update").as_deref(), Some(""));
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(all.trim_end(), FALLBACK_LINE);
}

#[test]
fn check_exit_127_falls_back_to_cachy_update_check() {
    let d = tempfile::tempdir().unwrap();
    let bin = fake(d.path(), "cachy-nichy", 127);
    let au = fake(d.path(), "arch-update", 4);
    let out = run(&bin, &au, &["--check"]);
    assert_eq!(args_of(d.path(), "cachy-nichy").as_deref(), Some("--check"));
    assert_eq!(args_of(d.path(), "arch-update").as_deref(), Some("--check"));
    // The fallback's own status is the result.
    assert_eq!(out.status.code(), Some(4));
}

#[test]
fn a_missing_binary_falls_back_too() {
    let d = tempfile::tempdir().unwrap();
    let au = fake(d.path(), "arch-update", 0);
    let out = run(&d.path().join("nope"), &au, &["--check"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(args_of(d.path(), "arch-update").as_deref(), Some("--check"));
}

#[test]
fn other_exit_codes_pass_through() {
    let d = tempfile::tempdir().unwrap();
    let au = fake(d.path(), "arch-update", 0);
    for (code, args) in [(3, &["--check"][..]), (0, &[][..]), (1, &[][..])] {
        let bin = fake(d.path(), "cachy-nichy", code);
        let out = run(&bin, &au, args);
        assert_eq!(out.status.code(), Some(code));
        assert!(out.stderr.is_empty() && out.stdout.is_empty());
    }
    assert_eq!(args_of(d.path(), "arch-update"), None);
}
