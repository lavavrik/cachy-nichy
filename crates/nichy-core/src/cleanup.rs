//! The unprivileged cleanup scan: removal candidates, cache dry run, unused flatpaks.

use alpm::Alpm;
use nichy_post::{ArchUpdateConf, CacheDry, is_protected, parse_flatpak_unused};
use std::collections::BTreeMap;

use crate::post::{self, Runner};

// The lookup lives in nichy-alpm so the root helper can use it too.
pub use nichy_alpm::{SYSTEMD_DIR, display_manager_package, display_manager_package_in};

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
    /// The first protected package the real `-Rs` of this one would take: it can't be
    /// removed (the helper would refuse), so it is shown like a protected row.
    pub blocked_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupFacts {
    pub orphans: Vec<Candidate>,
    pub optional_only: Vec<Candidate>,
    pub cache: Result<CacheDry, String>,
    /// `None` when flatpak isn't installed.
    pub flatpak_unused: Option<Result<Vec<String>, String>>,
    /// Installed size of every candidate and every cascade member, so a removal total
    /// over any selection is exact.
    pub sizes: BTreeMap<String, u64>,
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
                blocked_by: first_protected_in_cascade(alpm, std::slice::from_ref(&name), dm),
                name,
            })
        })
        .collect()
}

/// What removing a selection really takes, computed against the local db right before
/// the confirmation opens. The helper's Plan (libalpm's own) still follows Proceed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalPlan {
    /// The selection, as asked for.
    pub names: Vec<String>,
    /// [`nichy_alpm::removal_set`] over the whole selection (protected filter on).
    pub all: Vec<String>,
    /// Installed size of each member of `all`, from the local db.
    pub sizes: BTreeMap<String, u64>,
    /// The first protected package in the unfiltered set: the removal is refused.
    pub blocked_by: Option<String>,
    /// Members of `all` that something staying installed optionally uses, with those users.
    pub optional_for: Vec<(String, Vec<String>)>,
}

/// The first protected package `-Rs` of `names` would take, other than the names themselves.
fn first_protected_in_cascade(alpm: &Alpm, names: &[String], dm: Option<&str>) -> Option<String> {
    nichy_alpm::removal_set(alpm, names, &|_| false)
        .into_iter()
        .find(|n| !names.contains(n) && is_protected(n, dm))
}

/// The real removal set of `names` (see [`RemovalPlan`]).
pub fn removal_plan(alpm: &Alpm, names: &[String], dm: Option<&str>) -> RemovalPlan {
    let db = alpm.localdb();
    let protected = |n: &str| is_protected(n, dm);
    let all = nichy_alpm::removal_set(alpm, names, &protected);
    let blocked_by = names
        .iter()
        .find(|n| protected(n))
        .cloned()
        .or_else(|| first_protected_in_cascade(alpm, names, dm));
    let mut sizes = BTreeMap::new();
    let mut optional_for = Vec::new();
    for n in &all {
        let Ok(p) = db.pkg(n.as_str()) else { continue };
        sizes.insert(n.clone(), p.isize().max(0) as u64);
        let users: Vec<String> = p
            .optional_for()
            .iter()
            .filter(|u| !all.iter().any(|a| a == u))
            .map(str::to_string)
            .collect();
        if !users.is_empty() {
            optional_for.push((n.clone(), users));
        }
    }
    RemovalPlan {
        names: names.to_vec(),
        all,
        sizes,
        blocked_by,
        optional_for,
    }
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
    let orphans = candidates(alpm, nichy_alpm::orphans(alpm), dm);
    let optional_only = candidates(alpm, nichy_alpm::optional_only(alpm), dm);
    let db = alpm.localdb();
    let sizes = orphans
        .iter()
        .chain(&optional_only)
        .flat_map(|c| std::iter::once(&c.name).chain(&c.cascade))
        .filter_map(|n| Some((n.clone(), db.pkg(n.as_str()).ok()?.isize().max(0) as u64)))
        .collect();
    CleanupFacts {
        orphans,
        optional_only,
        cache: post::cache_dry(r, conf),
        flatpak_unused: flatpak_unused(r),
        sizes,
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

    #[test]
    fn removal_plan_is_the_real_set_over_the_whole_selection() {
        // a and b both need shared, so it only goes when both are removed; x is
        // optional for explicit y.
        let sys = FakeSystem::new();
        sys.install_local(&FakePkg::new("a", "1-1").as_dep().dep("shared"));
        sys.install_local(&FakePkg::new("b", "1-1").as_dep().dep("shared").dep("x"));
        sys.install_local(&FakePkg::new("shared", "1-1").as_dep());
        sys.install_local(&FakePkg::new("x", "1-1").as_dep());
        sys.install_local(&FakePkg::new("y", "1-1").optdep("x: extra"));
        let alpm = alpm_for(&sys);
        let p = removal_plan(&alpm, &s(&["a", "b"]), None);
        assert_eq!(p.names, s(&["a", "b"]));
        assert_eq!(p.all, s(&["a", "b", "shared", "x"]));
        assert_eq!(p.blocked_by, None);
        let sz = "fixture\n".len() as u64;
        assert_eq!(p.sizes.len(), 4);
        assert!(p.sizes.values().all(|v| *v == sz));
        assert_eq!(p.optional_for, vec![("x".to_string(), s(&["y"]))]);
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
        // The real -Rs of a would take sudo (protected): a can't be removed.
        assert_eq!(a.blocked_by.as_deref(), Some("sudo"));
        assert!(f.optional_only.iter().all(|c| c.blocked_by.is_none()));
        // The whole-selection plan refuses it the same way.
        let p = removal_plan(&alpm, &s(&["a"]), None);
        assert_eq!(p.blocked_by.as_deref(), Some("sudo"));
        assert_eq!(p.all, s(&["a", "b"]));
        // Every candidate and cascade member has an installed size; others don't.
        let sz = "fixture\n".len() as u64;
        assert_eq!(f.sizes.get("a"), Some(&sz));
        assert_eq!(f.sizes.get("b"), Some(&sz));
        assert_eq!(f.sizes.get("o"), Some(&sz));
        assert_eq!(f.sizes.get("x"), None);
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
