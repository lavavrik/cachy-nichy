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

fn run(bin: &Path, fallback: &Path, args: &[&str]) -> Output {
    Command::new(launcher())
        .args(args)
        .env("CACHY_NICHY_BIN", bin)
        .env("ARCH_UPDATE_BIN", fallback)
        .output()
        .unwrap()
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
