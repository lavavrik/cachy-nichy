//! Pure decisions for the AUR and flatpak stages: which stages run, which names may go
//! into an argv, whether a re-resolved build set is still what was reviewed, and which
//! entries are still pending afterwards.

use std::collections::BTreeSet;

use nichy_core::aur::BuildSet;
use nichy_core::post::{FlatpakUpdate, ForeignUpdate};
use nichy_tui::run_state::StageProg;

/// One stage of an update run, in run order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStage {
    Repo,
    Aur,
    Flatpak,
}

/// The stages of a run: the repo stage when it has updates (held ones don't count),
/// then the AUR and flatpak stages when they have something to do.
pub fn stages(repo_count: usize, aur: &[String], flatpak: &[String]) -> Vec<RunStage> {
    let mut v = Vec::new();
    if repo_count > 0 {
        v.push(RunStage::Repo);
    }
    if !aur.is_empty() {
        v.push(RunStage::Aur);
    }
    if !flatpak.is_empty() {
        v.push(RunStage::Flatpak);
    }
    v
}

/// An AUR package name that may go into paru's argv.
pub fn valid_pkg_name(name: &str) -> bool {
    valid_ref(name) && !name.contains('/')
}

/// A flatpak ref (`app//branch`) that may go into flatpak's argv.
pub fn valid_flatpak_ref(r: &str) -> bool {
    valid_ref(r)
}

/// Refuses the whole AUR stage when any name is not a plain package name.
pub fn check_names(names: &[String]) -> Result<(), String> {
    match names.iter().find(|n| !valid_pkg_name(n)) {
        Some(n) => Err(format!("Refusing to build {n}: not a valid package name.")),
        None => Ok(()),
    }
}

/// Refuses the whole flatpak stage when any ref could be read as an option.
pub fn check_refs(refs: &[String]) -> Result<(), String> {
    match refs.iter().find(|r| !valid_flatpak_ref(r)) {
        Some(r) => Err(format!("Refusing to update {r}: not a valid flatpak ref.")),
        None => Ok(()),
    }
}

/// After re-resolving the approved packages right before the build: refuses when the
/// AUR build set now holds a package that wasn't approved (so wasn't reviewed).
pub fn unreviewed(bs: &BuildSet, approved: &[String]) -> Result<(), String> {
    let approved: BTreeSet<&str> = approved.iter().map(String::as_str).collect();
    let new = bs
        .targets
        .iter()
        .chain(&bs.new_deps)
        .find(|p| !approved.contains(p.name.as_str()));
    match new {
        None => Ok(()),
        Some(dep) => {
            let by = bs
                .needed_by
                .get(&dep.name)
                .and_then(|v| v.first())
                .map_or("A package you approved", String::as_str);
            Err(format!(
                "{by} now needs {} from the AUR, which you haven't reviewed. \
                 Review it again before building.",
                dep.name
            ))
        }
    }
}

/// The checks right before paru runs, in order: the reviewed commits are still the
/// AUR's (`verify`), then the build set re-resolved against the real system db
/// (`resolve`) holds nothing unreviewed. `resolve` runs only after `verify` passed.
pub fn prebuild_check(
    verify: impl FnOnce() -> Result<(), String>,
    resolve: impl FnOnce() -> anyhow::Result<BuildSet>,
    approved: &[String],
) -> Result<(), String> {
    verify()?;
    let bs = resolve().map_err(|e| format!("Couldn't check the AUR dependencies again: {e:#}"))?;
    unreviewed(&bs, approved)
}

/// AUR entries still pending after the AUR stage: all of them unless the stage
/// succeeded (then those it was asked to build are done) or built them.
pub fn aur_remaining(rows: &[(ForeignUpdate, bool)], prog: &StageProg) -> Vec<ForeignUpdate> {
    let built = |n: &str| {
        prog.done.iter().any(|d| d == n)
            || (prog.ok == Some(true) && prog.names.iter().any(|x| x == n))
    };
    rows.iter()
        .filter(|(u, _)| !built(&u.name))
        .map(|(u, _)| u.clone())
        .collect()
}

/// Flatpak entries still pending after the flatpak stage.
pub fn flatpak_remaining(rows: &[(FlatpakUpdate, bool)], prog: &StageProg) -> Vec<FlatpakUpdate> {
    let updated = |u: &FlatpakUpdate| {
        prog.done.contains(&u.app)
            || (prog.ok == Some(true) && prog.names.contains(&format!("{}//{}", u.app, u.branch)))
    };
    rows.iter()
        .filter(|(u, _)| !updated(u))
        .map(|(u, _)| u.clone())
        .collect()
}

/// Non-empty, not an option (no leading `-`), no whitespace.
fn valid_ref(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nichy_core::aur::AurInfo;
    use std::collections::BTreeMap;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    fn info(name: &str) -> AurInfo {
        AurInfo {
            name: name.into(),
            base: name.into(),
            version: "1".into(),
            desc: None,
            url: None,
            depends: vec![],
            make_depends: vec![],
            check_depends: vec![],
            maintainer: None,
            last_modified: 0,
        }
    }
    fn bs(targets: &[&str], deps: &[(&str, &str)]) -> BuildSet {
        let mut needed_by = BTreeMap::new();
        for (d, by) in deps {
            needed_by.insert(d.to_string(), vec![by.to_string()]);
        }
        BuildSet {
            targets: targets.iter().map(|t| info(t)).collect(),
            new_deps: deps.iter().map(|(d, _)| info(d)).collect(),
            needed_by,
            missing: vec![],
        }
    }
    fn fu(name: &str) -> ForeignUpdate {
        ForeignUpdate {
            name: name.into(),
            old: "1".into(),
            new: "2".into(),
        }
    }
    fn fp(app: &str) -> FlatpakUpdate {
        FlatpakUpdate {
            app: app.into(),
            branch: "stable".into(),
            origin: "flathub".into(),
            old: "1".into(),
            new: "2".into(),
            installation: "system".into(),
        }
    }
    fn prog(names: &[&str], done: &[&str], ok: Option<bool>) -> StageProg {
        StageProg {
            total: names.len(),
            names: s(names),
            done: s(done),
            ok,
            ..Default::default()
        }
    }

    #[test]
    fn stage_plan_order() {
        use RunStage::*;
        assert_eq!(
            stages(3, &s(&["a"]), &s(&["org.x//stable"])),
            vec![Repo, Aur, Flatpak]
        );
        assert_eq!(stages(0, &s(&["a"]), &s(&["f"])), vec![Aur, Flatpak]);
        assert_eq!(stages(2, &[], &s(&["f"])), vec![Repo, Flatpak]);
        assert_eq!(stages(2, &[], &[]), vec![Repo]);
        assert_eq!(stages(0, &[], &s(&["f"])), vec![Flatpak]);
        assert!(stages(0, &[], &[]).is_empty());
    }

    #[test]
    fn package_names_that_could_be_options_or_paths_are_refused() {
        assert!(valid_pkg_name("paru-bin"));
        assert!(valid_pkg_name("lib32-foo+bar_1.2@x"));
        for bad in ["", "-Syu", "--config", "a/b", "a b", "a\tb", "a\n"] {
            assert!(!valid_pkg_name(bad), "{bad:?}");
        }
        assert_eq!(check_names(&s(&["a", "b"])), Ok(()));
        assert_eq!(
            check_names(&s(&["a", "--asroot", "c d"])),
            Err("Refusing to build --asroot: not a valid package name.".into())
        );
    }

    #[test]
    fn flatpak_refs_may_have_slashes_but_not_a_leading_dash() {
        assert!(valid_flatpak_ref("org.gnome.Maps//stable"));
        for bad in ["", "-y", "--system", "org.x //stable", "org.x\t"] {
            assert!(!valid_flatpak_ref(bad), "{bad:?}");
        }
        assert_eq!(check_refs(&s(&["org.x//stable"])), Ok(()));
        assert_eq!(
            check_refs(&s(&["org.x//stable", "--user"])),
            Err("Refusing to update --user: not a valid flatpak ref.".into())
        );
    }

    #[test]
    fn a_new_unreviewed_aur_dependency_refuses_the_build() {
        let approved = s(&["app", "libfoo"]);
        assert_eq!(unreviewed(&bs(&["app", "libfoo"], &[]), &approved), Ok(()));
        // A reviewed dependency resolved again is fine.
        assert_eq!(
            unreviewed(&bs(&["app"], &[("libfoo", "app")]), &approved),
            Ok(())
        );
        assert_eq!(
            unreviewed(&bs(&["app", "libfoo"], &[("libbar", "libfoo")]), &approved),
            Err(
                "libfoo now needs libbar from the AUR, which you haven't reviewed. \
                 Review it again before building."
                    .into()
            )
        );
    }

    #[test]
    fn verify_failure_skips_the_resolve() {
        let mut resolved = false;
        let r = prebuild_check(
            || {
                Err(
                    "aa changed on the AUR after you reviewed it. Review it again before building."
                        .into(),
                )
            },
            || {
                resolved = true;
                Ok(bs(&["aa"], &[]))
            },
            &s(&["aa"]),
        );
        assert_eq!(
            r,
            Err(
                "aa changed on the AUR after you reviewed it. Review it again before building."
                    .into()
            )
        );
        assert!(!resolved);
        // Verified: the re-resolved set decides; a failed resolve refuses too.
        assert_eq!(
            prebuild_check(|| Ok(()), || Ok(bs(&["aa"], &[])), &s(&["aa"])),
            Ok(())
        );
        let r = prebuild_check(|| Ok(()), || Ok(bs(&["aa"], &[("dep", "aa")])), &s(&["aa"]));
        assert!(r.unwrap_err().starts_with("aa now needs dep from the AUR"));
        let r = prebuild_check(|| Ok(()), || Err(anyhow::anyhow!("offline")), &s(&["aa"]));
        assert_eq!(
            r,
            Err("Couldn't check the AUR dependencies again: offline".into())
        );
    }

    #[test]
    fn aur_remaining_excludes_built_packages() {
        let rows = vec![(fu("aa"), true), (fu("ab"), true), (fu("held"), false)];
        // paru failed after building aa: ab and the unpicked one are still pending.
        let left = aur_remaining(&rows, &prog(&["aa", "ab"], &["aa"], Some(false)));
        assert_eq!(left, vec![fu("ab"), fu("held")]);
        // Success: everything asked for is done.
        let left = aur_remaining(&rows, &prog(&["aa", "ab"], &[], Some(true)));
        assert_eq!(left, vec![fu("held")]);
        // Refused before it started: nothing was built.
        let mut refused = prog(&["aa", "ab"], &[], Some(false));
        refused.error = Some("changed".into());
        assert_eq!(aur_remaining(&rows, &refused).len(), 3);
    }

    #[test]
    fn flatpak_remaining_after_success_and_failure() {
        let rows = vec![
            (fp("org.a"), true),
            (fp("org.b"), true),
            (fp("org.c"), false),
        ];
        let names = ["org.a//stable", "org.b//stable"];
        let left = flatpak_remaining(&rows, &prog(&names, &[], Some(true)));
        assert_eq!(left, vec![fp("org.c")]);
        // flatpak failed after updating org.a.
        let left = flatpak_remaining(&rows, &prog(&names, &["org.a"], Some(false)));
        assert_eq!(left, vec![fp("org.b"), fp("org.c")]);
        let left = flatpak_remaining(&rows, &prog(&names, &[], Some(false)));
        assert_eq!(left.len(), 3);
    }
}
