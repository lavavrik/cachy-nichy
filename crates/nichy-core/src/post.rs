pub use nichy_post::*;

use std::collections::BTreeSet;
use std::path::Path;

pub trait Runner {
    fn run(&self, argv: &[&str]) -> std::io::Result<std::process::Output>;
}

pub struct SystemRunner;

const MISSING_CONTRIB: &str = "pacman-contrib isn't installed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostFacts {
    pub kernel_reboot: bool,
    pub hook_installed: bool,
    pub pacnew: Result<Vec<String>, String>,
    pub cache: Result<CacheDry, String>,
    pub new_orphans: Vec<String>,
}

impl Runner for SystemRunner {
    fn run(&self, argv: &[&str]) -> std::io::Result<std::process::Output> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| std::io::Error::other("empty argv"))?;
        std::process::Command::new(prog)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
    }
}

/// Run a tool, mapping failures to a short human message.
fn run_checked(r: &dyn Runner, argv: &[&str], missing: &str) -> Result<String, String> {
    match r.run(argv) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(missing.to_string()),
        Err(e) => Err(e.to_string()),
        Ok(o) if !o.status.success() => {
            let err = String::from_utf8_lossy(&o.stderr);
            let line = err
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            Err(if line.is_empty() {
                format!("{} failed ({})", argv[0], o.status)
            } else {
                line.to_string()
            })
        }
        Ok(o) => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
    }
}

/// The paccache dry runs (old versions plus uninstalled packages), summed.
pub(crate) fn cache_dry(r: &dyn Runner, conf: &ArchUpdateConf) -> Result<CacheDry, String> {
    let keep = format!("-dk{}", conf.keep_old);
    let keep_u = format!("-duk{}", conf.keep_uninstalled);
    run_checked(r, &["paccache", &keep], MISSING_CONTRIB).and_then(|a| {
        let b = run_checked(r, &["paccache", &keep_u], MISSING_CONTRIB)?;
        let (a, b) = (parse_paccache_dry(&a), parse_paccache_dry(&b));
        Ok(CacheDry {
            candidates: a.candidates + b.candidates,
            bytes: a.bytes + b.bytes,
        })
    })
}

#[allow(clippy::too_many_arguments)]
pub fn scan(
    r: &dyn Runner,
    conf: &ArchUpdateConf,
    kernel_updated: bool,
    modules_root: &Path,
    release: &str,
    hook_installed: bool,
    orphans_before: &BTreeSet<String>,
    orphans_after: &BTreeSet<String>,
) -> PostFacts {
    let pacnew = run_checked(r, &["pacdiff", "-o"], MISSING_CONTRIB).map(|out| {
        // Only .pacnew files: .pacsave and .pacorig aren't handled here.
        out.lines()
            .map(str::trim)
            .filter(|l| l.ends_with(".pacnew"))
            .map(str::to_string)
            .collect()
    });
    let cache = cache_dry(r, conf);
    PostFacts {
        kernel_reboot: kernel_updated || kernel_reboot_needed(modules_root, release),
        hook_installed,
        pacnew,
        cache,
        new_orphans: orphans_after.difference(orphans_before).cloned().collect(),
    }
}

/// The running kernel's release string.
pub fn running_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    struct Fake {
        map: HashMap<String, std::io::Result<(i32, String, String)>>,
    }
    impl Runner for Fake {
        fn run(&self, argv: &[&str]) -> std::io::Result<Output> {
            match self.map.get(&argv.join(" ")) {
                Some(Ok((code, o, e))) => Ok(Output {
                    status: ExitStatus::from_raw(code << 8),
                    stdout: o.clone().into_bytes(),
                    stderr: e.clone().into_bytes(),
                }),
                Some(Err(e)) => Err(std::io::Error::new(e.kind(), "x")),
                None => Err(std::io::Error::other("unexpected")),
            }
        }
    }
    fn ok(s: &str) -> std::io::Result<(i32, String, String)> {
        Ok((0, s.into(), String::new()))
    }
    fn fake() -> Fake {
        let mut map = HashMap::new();
        map.insert("pacdiff -o".into(), ok("/etc/a.pacnew\n/etc/b.pacnew\n"));
        map.insert(
            "paccache -dk3".into(),
            ok("==> finished dry run: 5 candidates (disk space saved: 500.00 MiB)\n"),
        );
        map.insert(
            "paccache -duk0".into(),
            ok("==> finished dry run: 2 candidates (disk space saved: 100.00 MiB)\n"),
        );
        Fake { map }
    }
    fn conf() -> ArchUpdateConf {
        parse_arch_update_conf("")
    }
    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn system_runner_sets_lc_all_and_null_stdin() {
        let o = SystemRunner
            .run(&["sh", "-c", r#"printf %s "$LC_ALL"; read x || echo EOF"#])
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim_end(), "CEOF");
    }

    #[test]
    fn scan_collects_everything() {
        let d = tempfile::tempdir().unwrap();
        let f = scan(
            &fake(),
            &conf(),
            false,
            d.path(),
            "6.1.0",
            true,
            &set(&["a"]),
            &set(&["a", "z", "b"]),
        );
        assert!(f.kernel_reboot);
        assert!(f.hook_installed);
        assert_eq!(
            f.pacnew,
            Ok(vec!["/etc/a.pacnew".into(), "/etc/b.pacnew".into()])
        );
        let c = f.cache.unwrap();
        assert_eq!(c.candidates, 7);
        assert_eq!(c.bytes, 600 * 1024 * 1024);
        assert_eq!(f.new_orphans, vec!["b", "z"]);
    }

    #[test]
    fn pacnew_list_keeps_only_pacnew_files() {
        let mut r = fake();
        r.map.insert(
            "pacdiff -o".into(),
            ok("/etc/a.pacnew\n/etc/b.pacsave\n/etc/c.pacorig\n/etc/d.pacnew\n"),
        );
        let d = tempfile::tempdir().unwrap();
        let f = scan(
            &r,
            &conf(),
            false,
            d.path(),
            "x",
            false,
            &set(&[]),
            &set(&[]),
        );
        assert_eq!(
            f.pacnew,
            Ok(vec!["/etc/a.pacnew".into(), "/etc/d.pacnew".into()])
        );
    }

    #[test]
    fn kernel_updated_forces_reboot() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("6.1.0")).unwrap();
        let f = scan(
            &fake(),
            &conf(),
            false,
            d.path(),
            "6.1.0",
            false,
            &set(&[]),
            &set(&[]),
        );
        assert!(!f.kernel_reboot);
        let f = scan(
            &fake(),
            &conf(),
            true,
            d.path(),
            "6.1.0",
            false,
            &set(&[]),
            &set(&[]),
        );
        assert!(f.kernel_reboot);
    }

    #[test]
    fn missing_tool_marks_only_that_item() {
        let mut r = fake();
        r.map.insert(
            "pacdiff -o".into(),
            Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        );
        let d = tempfile::tempdir().unwrap();
        let f = scan(
            &r,
            &conf(),
            false,
            d.path(),
            "x",
            false,
            &set(&[]),
            &set(&[]),
        );
        assert_eq!(f.pacnew, Err("pacman-contrib isn't installed".into()));
        assert!(f.cache.is_ok());
    }

    #[test]
    fn nonzero_exit_gives_first_stderr_line() {
        let mut r = fake();
        r.map.insert(
            "pacdiff -o".into(),
            Ok((1, String::new(), "boom\nmore\n".into())),
        );
        let d = tempfile::tempdir().unwrap();
        let f = scan(
            &r,
            &conf(),
            false,
            d.path(),
            "x",
            false,
            &set(&[]),
            &set(&[]),
        );
        assert_eq!(f.pacnew, Err("boom".into()));
    }

    #[test]
    fn new_orphans_are_the_difference() {
        let d = tempfile::tempdir().unwrap();
        let f = scan(
            &fake(),
            &conf(),
            false,
            d.path(),
            "x",
            false,
            &set(&["a", "b"]),
            &set(&["b", "c", "a"]),
        );
        assert_eq!(f.new_orphans, vec!["c"]);
    }
}
