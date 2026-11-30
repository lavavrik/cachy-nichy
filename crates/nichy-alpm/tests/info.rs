use nichy_alpm::*;
use nichy_fixtures::{FakePkg, FakeSystem};

#[test]
fn info_reports_reason_and_reverse_deps() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libfoo", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "2.0-1").dep("libfoo"));
    let (alpm, _) = open(&ConfPaths { conf: s.conf.clone(), dbpath_override: None }).unwrap();
    let i = local_info(&alpm, "libfoo").unwrap();
    assert!(!i.explicit);
    assert_eq!(i.required_by, vec!["app"]);
    assert_eq!(i.desc, "libfoo test package");
    assert!(local_info(&alpm, "app").unwrap().explicit);
    assert!(local_info(&alpm, "nope").is_none());
}
#[test]
fn kernel_detection() {
    assert!(is_kernel(["usr/lib/modules/7.3.7-1-cachyos/vmlinuz"]));
    assert!(!is_kernel(["usr/lib/modules/7.3.7-1-cachyos/kernel/foo.ko.zst", "usr/src/linux/vmlinuz"]));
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
    let (alpm, _) = open(&ConfPaths { conf: s.conf.clone(), dbpath_override: None }).unwrap();
    let dirs: Vec<String> = alpm.hookdirs().iter().map(|d| d.to_string()).collect();
    let sys = format!("{}/usr/share/libalpm/hooks/", s.root.display());
    let user = format!("{}/hooks/", s.dir.path().display());
    assert_eq!(dirs, vec![sys, user]);
    let groups: Vec<String> = alpm.ignoregroups().iter().map(|d| d.to_string()).collect();
    assert_eq!(groups, vec!["gnome"]);
}
