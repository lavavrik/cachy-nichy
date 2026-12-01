use nichy_alpm::*;
use nichy_fixtures::{FakePkg, FakeSystem};

#[test]
fn info_reports_reason_and_reverse_deps() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libfoo", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "2.0-1").dep("libfoo"));
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    let i = local_info(&alpm, "libfoo").unwrap();
    assert!(!i.explicit);
    assert_eq!(i.required_by, vec!["app"]);
    assert_eq!(i.desc, "libfoo test package");
    assert!(local_info(&alpm, "app").unwrap().explicit);
    assert!(local_info(&alpm, "nope").is_none());
}
#[test]
fn empty_url_is_none() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("blank", "1.0-1").url(""));
    s.install_local(&FakePkg::new("site", "1.0-1").url("https://example.org"));
    s.install_local(&FakePkg::new("none", "1.0-1"));
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    assert_eq!(local_info(&alpm, "blank").unwrap().url, None);
    assert_eq!(
        local_info(&alpm, "site").unwrap().url.as_deref(),
        Some("https://example.org")
    );
    assert_eq!(local_info(&alpm, "none").unwrap().url, None);
}

#[test]
fn kernel_detection() {
    assert!(is_kernel(["usr/lib/modules/7.3.7-1-cachyos/vmlinuz"]));
    assert!(!is_kernel([
        "usr/lib/modules/7.3.7-1-cachyos/kernel/foo.ko.zst",
        "usr/src/linux/vmlinuz"
    ]));
}
#[test]
fn libalpm_is_16() {
    assert!(libalpm_version().starts_with("16."));
}
#[test]
fn open_keeps_system_hookdir_and_ignoregroups() {
    // pacman adds <root>/usr/share/libalpm/hooks/ itself (snap-pac, mkinitcpio, dkms live
    // there); a handle built from pacman.conf must not lose it.
    let s = FakeSystem::new();
    let mut text = std::fs::read_to_string(&s.conf).unwrap();
    text = text.replacen("[options]\n", "[options]\nIgnoreGroup = gnome\n", 1);
    std::fs::write(&s.conf, text).unwrap();
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    let dirs: Vec<String> = alpm.hookdirs().iter().map(|d| d.to_string()).collect();
    let sys = format!("{}/usr/share/libalpm/hooks/", s.root.display());
    let user = format!("{}/hooks/", s.dir.path().display());
    assert_eq!(dirs, vec![sys, user]);
    let groups: Vec<String> = alpm.ignoregroups().iter().map(|d| d.to_string()).collect();
    assert_eq!(groups, vec!["gnome"]);
}

#[test]
fn orphans_match_pacman_qtd() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("lib", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("libused", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").dep("libused"));
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    let o = orphans(&alpm);
    assert_eq!(o.into_iter().collect::<Vec<_>>(), vec!["lib".to_string()]);
}

#[test]
fn is_installed_checks_localdb() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("app", "1.0-1"));
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    assert!(is_installed(&alpm, "app"));
    assert!(!is_installed(&alpm, "nope"));
}

#[test]
fn optional_dependency_is_not_an_orphan() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("opt", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("lone", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "1.0-1").optdep("opt: extra"));
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    assert_eq!(
        orphans(&alpm).into_iter().collect::<Vec<_>>(),
        vec!["lone".to_string()]
    );
}

#[test]
fn dep_satisfied_checks_versions_and_provides() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("glibc", "2.40-1"));
    s.install_local(&FakePkg::new("sh-impl", "1.0-1").provides("sh"));
    s.publish(
        "extra",
        &[FakePkg::new("repolib", "3.0-1").provides("virt=3.0")],
    );
    // Stand in for `pacman -Sy`: place the published db where libalpm looks for it.
    std::fs::create_dir_all(s.dbpath.join("sync")).unwrap();
    std::fs::copy(s.repo_dir.join("extra.db"), s.dbpath.join("sync/extra.db")).unwrap();
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    assert!(dep_satisfied(&alpm, "glibc"));
    assert!(dep_satisfied(&alpm, "glibc>=2.0"));
    assert!(!dep_satisfied(&alpm, "glibc>=3.0"));
    assert!(dep_satisfied(&alpm, "sh"));
    assert!(!dep_satisfied(&alpm, "nonexistent"));
    // Sync-db only package (and its provides) count too.
    assert!(dep_satisfied(&alpm, "repolib"));
    assert!(dep_satisfied(&alpm, "virt>=2.0"));
}

#[test]
fn installed_at_least_uses_vercmp_on_the_local_db() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("aa", "2.0-1"));
    s.install_local(&FakePkg::new("bb", "1.10-1"));
    s.install_local(&FakePkg::new("cc", "1:0.1-1"));
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    assert!(installed_at_least(&alpm, "aa", "2.0-1"));
    assert!(installed_at_least(&alpm, "aa", "1.9-3"));
    assert!(!installed_at_least(&alpm, "aa", "2.0-2"));
    // vercmp, not string order: 1.10 is newer than 1.9.
    assert!(installed_at_least(&alpm, "bb", "1.9-1"));
    // An epoch beats any version without one.
    assert!(installed_at_least(&alpm, "cc", "9.9-1"));
    assert!(!installed_at_least(&alpm, "missing", "1-1"));
}

/// What libalpm itself plans for `pacman -Rs targets` (trans_remove after prepare with
/// RECURSE), as a sorted list. Takes and releases the fixture's db lock.
fn libalpm_rs_plan(s: &FakeSystem, targets: &[&str]) -> Vec<String> {
    let (mut alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    alpm.trans_init(alpm::TransFlag::RECURSE | alpm::TransFlag::NO_SAVE)
        .unwrap();
    for t in targets {
        let pkg = alpm.localdb().pkg(*t).unwrap();
        alpm.trans_remove_pkg(pkg).unwrap();
    }
    alpm.trans_prepare().unwrap();
    let mut plan: Vec<String> = alpm
        .trans_remove()
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    alpm.trans_release().unwrap();
    plan.sort();
    plan
}

fn rs(s: &FakeSystem, targets: &[&str]) -> Vec<String> {
    let (alpm, _) = open(&ConfPaths {
        conf: s.conf.clone(),
        dbpath_override: None,
    })
    .unwrap();
    let t: Vec<String> = targets.iter().map(|x| x.to_string()).collect();
    removal_set(&alpm, &t, &|_| false)
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

#[test]
fn removal_set_diamond_takes_the_shared_dependency() {
    // a and b both need c; removing both takes c, removing one alone doesn't.
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("a", "1-1").as_dep().dep("c"));
    s.install_local(&FakePkg::new("b", "1-1").as_dep().dep("c"));
    s.install_local(&FakePkg::new("c", "1-1").as_dep());
    assert_eq!(rs(&s, &["a", "b"]), ["a", "b", "c"]);
    assert_eq!(rs(&s, &["a"]), ["a"]);
    assert_eq!(
        sorted(rs(&s, &["a", "b"])),
        libalpm_rs_plan(&s, &["a", "b"])
    );
    assert_eq!(sorted(rs(&s, &["a"])), libalpm_rs_plan(&s, &["a"]));
}

#[test]
fn removal_set_follows_provides() {
    // a needs "virt", which only impl provides; impl goes with a. b needs "virt2",
    // provided by impl2, which explicit x needs too: impl2 stays.
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("a", "1-1").as_dep().dep("virt"));
    s.install_local(&FakePkg::new("impl", "1-1").as_dep().provides("virt"));
    s.install_local(&FakePkg::new("b", "1-1").as_dep().dep("virt2"));
    s.install_local(&FakePkg::new("impl2", "1-1").as_dep().provides("virt2"));
    s.install_local(&FakePkg::new("x", "1-1").dep("virt2"));
    assert_eq!(rs(&s, &["a", "b"]), ["a", "b", "impl"]);
    assert_eq!(
        sorted(rs(&s, &["a", "b"])),
        libalpm_rs_plan(&s, &["a", "b"])
    );
}

#[test]
fn removal_set_cycle_matches_libalpm() {
    // a needs m; m and n need each other. libalpm's -Rs takes a cycle that only the
    // targets keep alive, and so must we. A cycle through a target goes whole too.
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("a", "1-1").as_dep().dep("m"));
    s.install_local(&FakePkg::new("m", "1-1").as_dep().dep("n"));
    s.install_local(&FakePkg::new("n", "1-1").as_dep().dep("m"));
    s.install_local(&FakePkg::new("t", "1-1").as_dep().dep("u"));
    s.install_local(&FakePkg::new("u", "1-1").as_dep().dep("t"));
    assert_eq!(rs(&s, &["a"]), ["a", "m", "n"]);
    assert_eq!(sorted(rs(&s, &["a"])), libalpm_rs_plan(&s, &["a"]));
    assert_eq!(rs(&s, &["t"]), ["t", "u"]);
    assert_eq!(sorted(rs(&s, &["t"])), libalpm_rs_plan(&s, &["t"]));
    assert_eq!(rs(&s, &["a", "m"]), ["a", "m", "n"]);
    assert_eq!(
        sorted(rs(&s, &["a", "m"])),
        libalpm_rs_plan(&s, &["a", "m"])
    );
    // An explicit package needing n keeps the whole cycle.
    s.install_local(&FakePkg::new("x", "1-1").dep("n"));
    assert_eq!(rs(&s, &["a"]), ["a"]);
    assert_eq!(sorted(rs(&s, &["a"])), libalpm_rs_plan(&s, &["a"]));
}
