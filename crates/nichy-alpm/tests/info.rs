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
