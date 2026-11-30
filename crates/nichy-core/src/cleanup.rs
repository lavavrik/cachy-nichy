//! The unprivileged cleanup scan: removal candidates, cache dry run, unused flatpaks.

use alpm::Alpm;
use nichy_post::{ArchUpdateConf, CacheDry, is_protected, parse_flatpak_unused};
use std::path::Path;

use crate::post::{self, Runner};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub desc: String,
    /// Installed size of the package itself.
    pub size: u64,
    /// What goes with it under `-Rs`, excluding `name`.
    pub cascade: Vec<String>,
    pub cascade_size: u64,
    pub optional_for: Vec<String>,
    pub protected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupFacts {
    pub orphans: Vec<Candidate>,
    pub optional_only: Vec<Candidate>,
    pub cache: Result<CacheDry, String>,
    /// `None` when flatpak isn't installed.
    pub flatpak_unused: Option<Result<Vec<String>, String>>,
}

pub const SYSTEMD_DIR: &str = "/etc/systemd/system";

/// The package owning the enabled `display-manager.service` (under `/etc/systemd/system`).
pub fn display_manager_package(alpm: &Alpm) -> Option<String> {
    display_manager_package_in(alpm, Path::new(SYSTEMD_DIR))
}

/// As [`display_manager_package`], with the systemd unit dir given.
pub fn display_manager_package_in(alpm: &Alpm, systemd_dir: &Path) -> Option<String> {
    let link = std::fs::read_link(systemd_dir.join("display-manager.service")).ok()?;
    let unit = link.file_name()?.to_str()?;
    nichy_alpm::file_owner(alpm, &format!("usr/lib/systemd/system/{unit}"))
}

fn candidates(
    alpm: &Alpm,
    names: impl IntoIterator<Item = String>,
    dm: Option<&str>,
) -> Vec<Candidate> {
    let db = alpm.localdb();
    let protected = |n: &str| is_protected(n, dm);
    names
        .into_iter()
        .filter_map(|name| {
            let pkg = db.pkg(name.as_str()).ok()?;
            let cascade: Vec<String> =
                nichy_alpm::removal_set(alpm, std::slice::from_ref(&name), &protected)
                    .into_iter()
                    .filter(|n| *n != name)
                    .collect();
            let cascade_size = cascade
                .iter()
                .filter_map(|n| db.pkg(n.as_str()).ok())
                .map(|p| p.isize().max(0) as u64)
                .sum();
            Some(Candidate {
                desc: pkg.desc().unwrap_or_default().to_string(),
                size: pkg.isize().max(0) as u64,
                cascade,
                cascade_size,
                optional_for: pkg.optional_for().iter().map(str::to_string).collect(),
                protected: protected(&name),
                name,
            })
        })
        .collect()
}

fn flatpak_unused(r: &dyn Runner) -> Option<Result<Vec<String>, String>> {
    match r.run(&["flatpak", "uninstall", "--unused"]) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Err(e.to_string())),
        Ok(o) => {
            let ids = parse_flatpak_unused(&String::from_utf8_lossy(&o.stdout));
            // With no tty the prompt hits EOF and may exit nonzero after listing.
            if !ids.is_empty() || o.status.success() {
                return Some(Ok(ids));
            }
            let err = String::from_utf8_lossy(&o.stderr);
            let line = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            Some(Err(if line.trim().is_empty() {
                format!("flatpak failed ({})", o.status)
            } else {
                line.trim().to_string()
            }))
        }
    }
}

pub fn scan(alpm: &Alpm, r: &dyn Runner, conf: &ArchUpdateConf, dm: Option<&str>) -> CleanupFacts {
    CleanupFacts {
        orphans: candidates(alpm, nichy_alpm::orphans(alpm), dm),
        optional_only: candidates(alpm, nichy_alpm::optional_only(alpm), dm),
        cache: post::cache_dry(r, conf),
        flatpak_unused: flatpak_unused(r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nichy_alpm::{ConfPaths, open};
    use nichy_fixtures::{FakePkg, FakeSystem};
    use std::collections::HashMap;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    fn alpm_for(sys: &FakeSystem) -> Alpm {
        open(&ConfPaths {
            conf: sys.conf.clone(),
            dbpath_override: None,
        })
        .unwrap()
        .0
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    fn none(_: &str) -> bool {
        false
    }

    fn graph() -> FakeSystem {
        let sys = FakeSystem::new();
        sys.install_local(
            &FakePkg::new("a", "1-1")
                .as_dep()
                .dep("b")
                .dep("c")
                .dep("sudo"),
        );
        sys.install_local(&FakePkg::new("b", "1-1").as_dep());
        sys.install_local(&FakePkg::new("c", "1-1").as_dep());
        sys.install_local(&FakePkg::new("sudo", "1-1").as_dep());
        sys.install_local(&FakePkg::new("x", "1-1").dep("c"));
        sys
    }

    #[test]
    fn removal_set_follows_rs_semantics() {
        let sys = graph();
        let alpm = alpm_for(&sys);
        let p = |n: &str| is_protected(n, None);
        // c is also needed by explicit x; sudo is protected.
        assert_eq!(
            nichy_alpm::removal_set(&alpm, &s(&["a"]), &p),
            s(&["a", "b"])
        );
        // Without the protected rule sudo goes too.
        assert_eq!(
            nichy_alpm::removal_set(&alpm, &s(&["a"]), &none),
            s(&["a", "b", "sudo"])
        );
    }

    #[test]
    fn removal_set_is_recursive_and_keeps_target_order() {
        let sys = FakeSystem::new();
        sys.install_local(&FakePkg::new("t1", "1-1").as_dep().dep("m"));
        sys.install_local(&FakePkg::new("m", "1-1").as_dep().dep("z"));
        sys.install_local(&FakePkg::new("z", "1-1").as_dep());
        sys.install_local(&FakePkg::new("t0", "1-1").as_dep());
        let alpm = alpm_for(&sys);
        assert_eq!(
            nichy_alpm::removal_set(&alpm, &s(&["t1", "t0"]), &none),
            s(&["t1", "t0", "m", "z"])
        );
    }

    #[test]
    fn optional_only_lists_optional_for() {
        let sys = FakeSystem::new();
        sys.install_local(&FakePkg::new("x", "1-1").optdep("o: extra"));
        sys.install_local(&FakePkg::new("o", "1-1").as_dep());
        sys.install_local(&FakePkg::new("orphan", "1-1").as_dep());
        let alpm = alpm_for(&sys);
        let set = nichy_alpm::optional_only(&alpm);
        assert_eq!(set.into_iter().collect::<Vec<_>>(), s(&["o"]));
        assert_eq!(
            nichy_alpm::orphans(&alpm).into_iter().collect::<Vec<_>>(),
            s(&["orphan"])
        );
        let c = candidates(&alpm, s(&["o"]), None);
        assert_eq!(c[0].optional_for, s(&["x"]));
    }

    struct Fake(HashMap<String, std::io::Result<(i32, String)>>);
    impl Runner for Fake {
        fn run(&self, argv: &[&str]) -> std::io::Result<Output> {
            match self.0.get(&argv.join(" ")) {
                Some(Ok((code, o))) => Ok(Output {
                    status: ExitStatus::from_raw(code << 8),
                    stdout: o.clone().into_bytes(),
                    stderr: Vec::new(),
                }),
                Some(Err(e)) => Err(std::io::Error::new(e.kind(), "x")),
                None => Err(std::io::Error::other("unexpected")),
            }
        }
    }
    fn fake(flatpak: std::io::Result<(i32, String)>) -> Fake {
        let mut m = HashMap::new();
        m.insert(
            "paccache -dk3".to_string(),
            Ok((
                0,
                "==> finished dry run: 5 candidates (disk space saved: 500.00 MiB)\n".into(),
            )),
        );
        m.insert(
            "paccache -duk0".to_string(),
            Ok((
                0,
                "==> finished dry run: 2 candidates (disk space saved: 100.00 MiB)\n".into(),
            )),
        );
        m.insert("flatpak uninstall --unused".to_string(), flatpak);
        Fake(m)
    }
    fn conf() -> ArchUpdateConf {
        nichy_post::parse_arch_update_conf("")
    }

    #[test]
    fn scan_builds_candidates() {
        let sys = graph();
        sys.install_local(&FakePkg::new("o", "1-1").as_dep());
        sys.install_local(&FakePkg::new("intel-ucode", "1-1").as_dep());
        sys.install_local(&FakePkg::new("y", "1-1").optdep("o"));
        let alpm = alpm_for(&sys);
        let table = "  1. org.foo.Bar  x\n  2. org.baz.Qux  x\nProceed? [Y/n]:";
        let f = scan(&alpm, &fake(Ok((1, table.into()))), &conf(), None);
        let a = f.orphans.iter().find(|c| c.name == "a").unwrap();
        assert_eq!(a.cascade, s(&["b"]));
        assert_eq!(a.desc, "a test package");
        assert_eq!(a.size, "fixture\n".len() as u64);
        assert_eq!(a.cascade_size, "fixture\n".len() as u64);
        assert!(!a.protected);
        assert!(
            f.orphans
                .iter()
                .find(|c| c.name == "intel-ucode")
                .unwrap()
                .protected
        );
        assert_eq!(f.optional_only.len(), 1);
        assert_eq!(f.optional_only[0].name, "o");
        assert_eq!(f.optional_only[0].optional_for, s(&["y"]));
        let c = f.cache.unwrap();
        assert_eq!((c.candidates, c.bytes), (7, 600 * 1024 * 1024));
        assert_eq!(
            f.flatpak_unused,
            Some(Ok(s(&["org.foo.Bar", "org.baz.Qux"])))
        );
    }

    #[test]
    fn flatpak_missing_is_none_and_nothing_unused_is_empty() {
        let sys = FakeSystem::new();
        let alpm = alpm_for(&sys);
        let nf = Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(scan(&alpm, &fake(nf), &conf(), None).flatpak_unused, None);
        let f = scan(
            &alpm,
            &fake(Ok((0, "Nothing unused to uninstall\n".into()))),
            &conf(),
            None,
        );
        assert_eq!(f.flatpak_unused, Some(Ok(vec![])));
    }

    #[test]
    fn dm_package_lookup() {
        let sys = FakeSystem::new();
        sys.install_local(
            &FakePkg::new("sddm", "1-1").file("usr/lib/systemd/system/sddm.service", b"u"),
        );
        let alpm = alpm_for(&sys);
        let d = tempfile::tempdir().unwrap();
        assert_eq!(display_manager_package_in(&alpm, d.path()), None);
        std::os::unix::fs::symlink(
            "/usr/lib/systemd/system/sddm.service",
            d.path().join("display-manager.service"),
        )
        .unwrap();
        assert_eq!(
            display_manager_package_in(&alpm, d.path()),
            Some("sddm".into())
        );
        std::fs::remove_file(d.path().join("display-manager.service")).unwrap();
        std::os::unix::fs::symlink(
            "/usr/lib/systemd/system/nope.service",
            d.path().join("display-manager.service"),
        )
        .unwrap();
        assert_eq!(display_manager_package_in(&alpm, d.path()), None);
    }
}
