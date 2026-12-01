use alpm::{Alpm, PackageReason};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgInfo {
    pub name: String,
    pub version: String,
    pub desc: String,
    pub url: Option<String>,
    pub explicit: bool,
    pub required_by: Vec<String>,
    pub optional_for: Vec<String>,
    pub installed_size: u64,
    pub is_kernel: bool,
}

/// True iff some path is `usr/lib/modules/<version>/vmlinuz`.
pub fn is_kernel(files: impl IntoIterator<Item = impl AsRef<str>>) -> bool {
    files.into_iter().any(|f| {
        f.as_ref()
            .strip_prefix("usr/lib/modules/")
            .and_then(|r| r.strip_suffix("/vmlinuz"))
            .is_some_and(|mid| !mid.is_empty() && !mid.contains('/'))
    })
}

pub fn local_info(alpm: &Alpm, name: &str) -> Option<PkgInfo> {
    let pkg = alpm.localdb().pkg(name).ok()?;
    let files: Vec<String> = pkg
        .files()
        .files()
        .iter()
        .map(|f| String::from_utf8_lossy(f.name()).into_owned())
        .collect();
    Some(PkgInfo {
        name: pkg.name().to_string(),
        version: pkg.version().to_string(),
        desc: pkg.desc().unwrap_or_default().to_string(),
        url: pkg.url().filter(|u| !u.is_empty()).map(str::to_string),
        explicit: pkg.reason() == PackageReason::Explicit,
        required_by: pkg.required_by().iter().map(str::to_string).collect(),
        optional_for: pkg.optional_for().iter().map(str::to_string).collect(),
        installed_size: pkg.isize().max(0) as u64,
        is_kernel: is_kernel(&files),
    })
}

/// Local packages installed as dependencies that nothing requires or optionally
/// requires (`pacman -Qtdq`).
pub fn orphans(alpm: &Alpm) -> std::collections::BTreeSet<String> {
    alpm.localdb()
        .pkgs()
        .iter()
        .filter(|p| {
            p.reason() == PackageReason::Depend
                && p.required_by().is_empty()
                && p.optional_for().is_empty()
        })
        .map(|p| p.name().to_string())
        .collect()
}

/// Local packages installed as dependencies that nothing requires but that some package
/// optionally requires (`pacman -Qttdq` minus `-Qtdq`).
pub fn optional_only(alpm: &Alpm) -> std::collections::BTreeSet<String> {
    alpm.localdb()
        .pkgs()
        .iter()
        .filter(|p| {
            p.reason() == PackageReason::Depend
                && p.required_by().is_empty()
                && !p.optional_for().is_empty()
        })
        .map(|p| p.name().to_string())
        .collect()
}

/// What `pacman -Rs` would remove for `targets`: the targets (in the order given, those
/// installed), then every dependency that is installed as a dependency, is required by
/// nothing outside the set and is not `protected`, sorted. Repeated until nothing new joins.
pub fn removal_set(
    alpm: &Alpm,
    targets: &[String],
    protected: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    use std::collections::BTreeSet;
    let db = alpm.localdb();
    let mut ordered: Vec<String> = Vec::new();
    let mut set: BTreeSet<String> = BTreeSet::new();
    for t in targets {
        if db.pkg(t.as_str()).is_ok() && set.insert(t.clone()) {
            ordered.push(t.clone());
        }
    }
    let mut cascade: BTreeSet<String> = BTreeSet::new();
    loop {
        let mut added = Vec::new();
        for name in &set {
            let Ok(pkg) = db.pkg(name.as_str()) else {
                continue;
            };
            for dep in pkg.depends() {
                let Some(d) = db.pkgs().find_satisfier(dep.to_string()) else {
                    continue;
                };
                let dn = d.name();
                if set.contains(dn)
                    || added.iter().any(|a: &String| a == dn)
                    || d.reason() != PackageReason::Depend
                    || protected(dn)
                    || !d.required_by().iter().all(|r| set.contains(r))
                {
                    continue;
                }
                added.push(dn.to_string());
            }
        }
        if added.is_empty() {
            break;
        }
        for a in added {
            set.insert(a.clone());
            cascade.insert(a);
        }
    }
    ordered.extend(cascade);
    ordered
}

/// The installed package that owns `path` (relative, no leading slash).
pub fn file_owner(alpm: &Alpm, path: &str) -> Option<String> {
    alpm.localdb()
        .pkgs()
        .iter()
        .find(|p| p.files().contains(path).is_some())
        .map(|p| p.name().to_string())
}

pub const SYSTEMD_DIR: &str = "/etc/systemd/system";

/// The package owning the enabled `display-manager.service` (under `/etc/systemd/system`
/// in the handle's root).
pub fn display_manager_package(alpm: &Alpm) -> Option<String> {
    let dir = std::path::Path::new(alpm.root()).join(SYSTEMD_DIR.trim_start_matches('/'));
    display_manager_package_in(alpm, &dir)
}

/// As [`display_manager_package`], with the systemd unit dir given.
pub fn display_manager_package_in(alpm: &Alpm, systemd_dir: &std::path::Path) -> Option<String> {
    let link = std::fs::read_link(systemd_dir.join("display-manager.service")).ok()?;
    let unit = link.file_name()?.to_str()?;
    file_owner(alpm, &format!("usr/lib/systemd/system/{unit}"))
}

pub fn is_installed(alpm: &Alpm, name: &str) -> bool {
    alpm.localdb().pkg(name).is_ok()
}

/// True iff the local db or any sync db has a satisfier for `dep`
/// (version constraints and provides included). The handle must be freshly synced:
/// sync dbs are read as they are on disk.
pub fn dep_satisfied(alpm: &Alpm, dep: &str) -> bool {
    alpm.localdb().pkgs().find_satisfier(dep).is_some()
        || alpm.syncdbs().find_satisfier(dep).is_some()
}

/// True iff `name` is installed at `version` or newer (by `vercmp`).
pub fn installed_at_least(alpm: &Alpm, name: &str, version: &str) -> bool {
    alpm.localdb()
        .pkg(name)
        .is_ok_and(|p| alpm::vercmp(p.version().as_str(), version) != std::cmp::Ordering::Less)
}
