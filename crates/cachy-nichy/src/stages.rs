//! Pure decisions for the AUR and flatpak stages: which stages run, which names may go
//! into an argv, whether a re-resolved build set is still what was reviewed, and which
//! entries are still pending afterwards.

use std::collections::BTreeSet;

use nichy_alpm::ConfPaths;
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

/// An AUR package name that may go into paru's argv: the package-base charset
/// `[A-Za-z0-9@._+-]`, no leading `-` or `.`.
pub fn valid_pkg_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'+' | b'-'))
}

/// A flatpak ref (`app//branch`) that may go into flatpak's argv:
/// `[A-Za-z0-9._/-]`, no leading `-`.
pub fn valid_flatpak_ref(r: &str) -> bool {
    !r.is_empty()
        && !r.starts_with('-')
        && r.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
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
/// (`resolve`) still has every target, holds nothing unreviewed, and builds from the
/// reviewed bases. `resolve` runs only after `verify` passed. An empty target list
/// is refused too.
pub fn prebuild_check(
    verify: impl FnOnce() -> Result<(), String>,
    resolve: impl FnOnce() -> anyhow::Result<BuildSet>,
    approved: &[String],
    pinned_bases: &[String],
) -> Result<Vec<String>, String> {
    verify()?;
    let bs = resolve().map_err(|e| format!("Couldn't check the AUR dependencies again: {e:#}"))?;
    if let Some(gone) = bs.missing.first() {
        return Err(format!(
            "{gone} is no longer on the AUR. It was left out; review the rest again or skip it."
        ));
    }
    unreviewed(&bs, approved)?;
    let moved = bs
        .targets
        .iter()
        .chain(&bs.new_deps)
        .find(|p| !pinned_bases.contains(&p.base));
    if let Some(p) = moved {
        return Err(format!(
            "{} is now built from {} on the AUR, which you haven't reviewed. \
             Review it again before building.",
            p.name, p.base
        ));
    }
    if bs.targets.is_empty() {
        return Err("Nothing left to build.".into());
    }
    Ok(bs.targets.iter().map(|t| t.name.clone()).collect())
}

/// Why the AUR stage is skipped when no picked package is left to build.
pub const NOTHING_PICKED: &str = "Nothing left to build: every picked AUR package was dropped.";

/// paru's targets for a run: the approved names the user picked, and nothing else.
/// An approved dependency is built only because a target needs it (paru installs it
/// as a dependency); it is never a target itself.
pub fn run_targets(approved: &[String], picked: &[String]) -> Vec<String> {
    approved
        .iter()
        .filter(|n| picked.contains(n))
        .cloned()
        .collect()
}

/// Why the AUR stage is skipped: no target left (see [`run_targets`]).
pub fn aur_skip_reason(targets: &[String]) -> Option<&'static str> {
    targets.is_empty().then_some(NOTHING_PICKED)
}

/// The targets for the terminal hand-off of `pkgs`: refused unless every one was
/// approved in this run. The run's targets among `pkgs`, and nothing else; refused
/// with [`NOTHING_PICKED`] when none is left.
pub fn handoff_targets(
    pkgs: &[String],
    approved: &[String],
    run_targets: &[String],
) -> Result<Vec<String>, String> {
    if let Some(p) = pkgs.iter().find(|p| !approved.contains(p)) {
        return Err(format!(
            "Refusing to run paru: {p} wasn't approved in this run."
        ));
    }
    let t: Vec<String> = run_targets
        .iter()
        .filter(|n| pkgs.contains(n))
        .cloned()
        .collect();
    if t.is_empty() {
        return Err(NOTHING_PICKED.into());
    }
    Ok(t)
}

/// The AUR entries the local db shows at (or above) their new version, by `vercmp`.
/// Read right after the AUR stage. `None` when the db can't be read: then nothing is
/// known to be updated.
pub fn aur_updated(conf: &ConfPaths, rows: &[(ForeignUpdate, bool)]) -> Option<Vec<String>> {
    let (alpm, _) = nichy_alpm::open(conf).ok()?;
    Some(
        rows.iter()
            .filter(|(u, _)| nichy_alpm::installed_at_least(&alpm, &u.name, &u.new))
            .map(|(u, _)| u.name.clone())
            .collect(),
    )
}

/// AUR entries still pending after the AUR stage: all but those the local db showed
/// updated when the stage ended (see [`aur_updated`]). Scraped output never counts.
pub fn aur_remaining(rows: &[(ForeignUpdate, bool)], prog: &StageProg) -> Vec<ForeignUpdate> {
    rows.iter()
        .filter(|(u, _)| !prog.updated.contains(&u.name))
        .map(|(u, _)| u.clone())
        .collect()
}

/// The picked flatpak refs (`app//branch`) a fresh update check no longer lists: the
/// ones the flatpak stage updated, whatever flatpak printed. `None` when the check
/// failed (or flatpak is gone): then nothing is known to be updated.
pub fn flatpak_updated(
    picked: &[String],
    fresh: Option<Result<Vec<FlatpakUpdate>, String>>,
) -> Option<Vec<String>> {
    let Some(Ok(still)) = fresh else {
        return None;
    };
    let still: BTreeSet<String> = still.iter().map(flatpak_ref).collect();
    Some(
        picked
            .iter()
            .filter(|r| !still.contains(*r))
            .cloned()
            .collect(),
    )
}

fn flatpak_ref(u: &FlatpakUpdate) -> String {
    format!("{}//{}", u.app, u.branch)
}

/// Flatpak entries still pending after the flatpak stage: all but the refs the fresh
/// check after the stage showed updated (see [`flatpak_updated`]). flatpak's output
/// never counts.
pub fn flatpak_remaining(rows: &[(FlatpakUpdate, bool)], prog: &StageProg) -> Vec<FlatpakUpdate> {
    rows.iter()
        .filter(|(u, _)| !prog.updated.contains(&flatpak_ref(u)))
        .map(|(u, _)| u.clone())
        .collect()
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

    /// The order a run actually takes: `stages` decides the repo stage, and the
    /// TUI's `RunState` walks the foreign ones with `pending_foreign`.
    fn run_order(repo_count: usize, aur: &[String], flatpak: &[String]) -> Vec<RunStage> {
        use nichy_tui::run_state::{ForeignStage, RunState};
        let plan = stages(repo_count, aur, flatpak);
        let mut rs = RunState::for_run(plan.contains(&RunStage::Repo), aur, flatpak);
        let mut order: Vec<RunStage> = plan
            .iter()
            .filter(|s| **s == RunStage::Repo)
            .copied()
            .collect();
        while let Some(f) = rs.pending_foreign() {
            order.push(match f {
                ForeignStage::Aur => RunStage::Aur,
                ForeignStage::Flatpak => RunStage::Flatpak,
            });
            rs.prog_mut(f).unwrap().ok = Some(false);
        }
        assert_eq!(order, plan, "stages() and the run disagree");
        order
    }

    #[test]
    fn stage_plan_order() {
        use RunStage::*;
        assert_eq!(
            run_order(3, &s(&["a"]), &s(&["org.x//stable"])),
            vec![Repo, Aur, Flatpak]
        );
        assert_eq!(run_order(0, &s(&["a"]), &s(&["f"])), vec![Aur, Flatpak]);
        assert_eq!(run_order(2, &[], &s(&["f"])), vec![Repo, Flatpak]);
        assert_eq!(run_order(2, &[], &[]), vec![Repo]);
        assert_eq!(run_order(0, &[], &s(&["f"])), vec![Flatpak]);
        assert!(run_order(0, &[], &[]).is_empty());
    }

    #[test]
    fn package_names_that_could_be_options_or_paths_are_refused() {
        assert!(valid_pkg_name("paru-bin"));
        assert!(valid_pkg_name("lib32-foo+bar_1.2@x"));
        for bad in [
            "",
            "-Syu",
            "--config",
            "a/b",
            "a b",
            "a\tb",
            "a\n",
            ".hidden",
            "..",
            "a;b",
            "a$(x)",
            "a=b",
            "ä",
            "a\u{202e}b",
        ] {
            assert!(!valid_pkg_name(bad), "{bad:?}");
        }
        assert!(valid_pkg_name("Foo.Bar"));
        assert_eq!(check_names(&s(&["a", "b"])), Ok(()));
        assert_eq!(
            check_names(&s(&["a", "--asroot", "c d"])),
            Err("Refusing to build --asroot: not a valid package name.".into())
        );
    }

    #[test]
    fn flatpak_refs_may_have_slashes_but_not_a_leading_dash() {
        assert!(valid_flatpak_ref("org.gnome.Maps//stable"));
        for bad in [
            "",
            "-y",
            "--system",
            "org.x //stable",
            "org.x\t",
            "org.x//st@ble",
            "org.x+y//stable",
            "org.x//$(id)",
            "org.é//stable",
        ] {
            assert!(!valid_flatpak_ref(bad), "{bad:?}");
        }
        assert!(valid_flatpak_ref(
            "org.freedesktop.Platform.GL.default//24.08extra"
        ));
        assert!(valid_flatpak_ref("org.x_y-z.App//stable"));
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

    fn bs_bases(targets: &[(&str, &str)], deps: &[(&str, &str, &str)]) -> BuildSet {
        let with = |n: &str, b: &str| AurInfo {
            base: b.into(),
            ..info(n)
        };
        let mut needed_by = BTreeMap::new();
        for (d, _, by) in deps {
            needed_by.insert(d.to_string(), vec![by.to_string()]);
        }
        BuildSet {
            targets: targets.iter().map(|(n, b)| with(n, b)).collect(),
            new_deps: deps.iter().map(|(n, b, _)| with(n, b)).collect(),
            needed_by,
            missing: vec![],
        }
    }

    #[test]
    fn verify_failure_skips_the_resolve() {
        let changed =
            "aa changed on the AUR after you reviewed it. Review it again before building.";
        let mut resolved = false;
        let r = prebuild_check(
            || Err(changed.into()),
            || {
                resolved = true;
                Ok(bs(&["aa"], &[]))
            },
            &s(&["aa"]),
            &s(&["aa"]),
        );
        assert_eq!(r, Err(changed.into()));
        assert!(!resolved);
        assert_eq!(
            prebuild_check(|| Ok(()), || Ok(bs(&["aa"], &[])), &s(&["aa"]), &s(&["aa"])),
            Ok(s(&["aa"]))
        );
        let r = prebuild_check(
            || Ok(()),
            || Ok(bs(&["aa"], &[("dep", "aa")])),
            &s(&["aa"]),
            &s(&["aa", "dep"]),
        );
        assert!(r.unwrap_err().starts_with("aa now needs dep from the AUR"));
        let r = prebuild_check(
            || Ok(()),
            || Err(anyhow::anyhow!("offline")),
            &s(&["aa"]),
            &s(&["aa"]),
        );
        assert_eq!(
            r,
            Err("Couldn't check the AUR dependencies again: offline".into())
        );
    }

    #[test]
    fn a_package_now_built_from_an_unreviewed_base_refuses_the_build() {
        // x was reviewed (and pinned) under base b1; the AUR now builds it from b2.
        let r = prebuild_check(
            || Ok(()),
            || Ok(bs_bases(&[("x", "b2")], &[])),
            &s(&["x"]),
            &s(&["b1"]),
        );
        assert_eq!(
            r,
            Err(
                "x is now built from b2 on the AUR, which you haven't reviewed. \
                 Review it again before building."
                    .into()
            )
        );
        // A reviewed dependency moved to another base is refused too.
        let r = prebuild_check(
            || Ok(()),
            || Ok(bs_bases(&[("x", "b1")], &[("d", "d2", "x")])),
            &s(&["x", "d"]),
            &s(&["b1", "d1"]),
        );
        assert!(
            r.unwrap_err()
                .starts_with("d is now built from d2 on the AUR")
        );
    }

    #[test]
    fn a_target_gone_from_the_aur_refuses_the_build() {
        let mut gone = bs(&["aa"], &[]);
        gone.missing = s(&["bb"]);
        assert_eq!(
            prebuild_check(|| Ok(()), || Ok(gone), &s(&["aa", "bb"]), &s(&["aa", "bb"])),
            Err(
                "bb is no longer on the AUR. It was left out; review the rest again or skip it."
                    .into()
            )
        );
    }

    #[test]
    fn an_empty_target_list_refuses_the_build() {
        assert_eq!(
            prebuild_check(|| Ok(()), || Ok(bs(&[], &[])), &s(&["aa"]), &s(&["aa"])),
            Err("Nothing left to build.".into())
        );
    }

    #[test]
    fn paru_gets_only_the_approved_targets() {
        // Approved dependencies are built by paru itself (installed as dependencies).
        let r = prebuild_check(
            || Ok(()),
            || Ok(bs_bases(&[("app", "app")], &[("libfoo", "foo", "app")])),
            &s(&["app", "libfoo"]),
            &s(&["app", "foo"]),
        );
        assert_eq!(r, Ok(s(&["app"])));
        assert_eq!(
            args_for(&r.unwrap()),
            s(&[
                "-S",
                "--noconfirm",
                "--skipreview",
                "--sudoloop",
                "--color",
                "never",
                "app"
            ])
        );
    }

    fn args_for(targets: &[String]) -> Vec<String> {
        nichy_core::runner::paru_args(targets, false)
    }

    #[test]
    fn targets_are_the_picked_approved_names() {
        assert_eq!(
            run_targets(
                &s(&["app", "libfoo", "other"]),
                &s(&["other", "app", "dropped"])
            ),
            s(&["app", "other"])
        );
        // No fallback: approved names nobody picked are never targets.
        assert!(run_targets(&s(&["a"]), &[]).is_empty());
    }

    /// Pick `a`; `d` is a new dependency; approve `d`, drop `a`: nothing may be built,
    /// `d` least of all (paru would install it as explicit).
    #[test]
    fn an_approved_dependency_alone_is_never_built() {
        let approved = s(&["d"]);
        let targets = run_targets(&approved, &s(&["a"]));
        assert!(targets.is_empty());
        assert_eq!(aur_skip_reason(&targets), Some(NOTHING_PICKED));
        assert_eq!(
            NOTHING_PICKED,
            "Nothing left to build: every picked AUR package was dropped."
        );
        assert_eq!(aur_skip_reason(&s(&["a"])), None);
        // The hand-off refuses the same way.
        assert_eq!(
            handoff_targets(&s(&["d"]), &approved, &targets),
            Err(NOTHING_PICKED.to_string())
        );
    }

    #[test]
    fn handoff_builds_only_approved_packages() {
        let approved = s(&["app", "libfoo", "tool"]);
        let targets = s(&["app", "tool"]);
        assert_eq!(
            handoff_targets(&s(&["libfoo", "app"]), &approved, &targets),
            Ok(s(&["app"]))
        );
        // Only a dependency is left: no fallback to the run's targets.
        assert_eq!(
            handoff_targets(&s(&["libfoo"]), &approved, &targets),
            Err(NOTHING_PICKED.to_string())
        );
        assert_eq!(
            handoff_targets(&s(&["app", "evil"]), &approved, &targets),
            Err("Refusing to run paru: evil wasn't approved in this run.".into())
        );
    }

    fn fu_v(name: &str, new: &str) -> ForeignUpdate {
        ForeignUpdate {
            name: name.into(),
            old: "1-1".into(),
            new: new.into(),
        }
    }

    /// A fake system where `aa` was built and installed (now at its new version) and
    /// `foo` was built but never installed (still the old version).
    fn after_stage_db() -> nichy_fixtures::FakeSystem {
        use nichy_fixtures::{FakePkg, FakeSystem};
        let sys = FakeSystem::new();
        sys.install_local(&FakePkg::new("aa", "2-1"));
        sys.install_local(&FakePkg::new("foo", "1-1"));
        sys.install_local(&FakePkg::new("newer", "3-1"));
        sys
    }

    fn conf_of(sys: &nichy_fixtures::FakeSystem) -> nichy_alpm::ConfPaths {
        nichy_alpm::ConfPaths {
            conf: sys.conf.clone(),
            dbpath_override: None,
        }
    }

    #[test]
    fn aur_remaining_comes_from_the_local_db() {
        let sys = after_stage_db();
        let rows = vec![
            (fu_v("aa", "2-1"), true),
            (fu_v("foo", "2-1"), true),
            (fu_v("newer", "2-1"), true),
            (fu_v("gone", "2-1"), true),
            (fu_v("held", "2-1"), false),
        ];
        let updated = aur_updated(&conf_of(&sys), &rows).unwrap();
        assert_eq!(updated, s(&["aa", "newer"]));
        // Both were built; only what the local db shows at the new version is removed.
        let mut p = prog(&["aa", "foo"], &["aa", "foo"], Some(false));
        p.installed = s(&["aa", "foo"]);
        p.updated = updated;
        assert_eq!(
            aur_remaining(&rows, &p),
            vec![fu_v("foo", "2-1"), fu_v("gone", "2-1"), fu_v("held", "2-1")]
        );
        // Refused before it started: nothing was checked, so everything stays.
        let mut refused = prog(&["aa"], &[], Some(false));
        refused.error = Some("changed".into());
        assert_eq!(aur_remaining(&rows, &refused).len(), 5);
        // An unreadable db: nothing is known to be updated.
        let bad = nichy_alpm::ConfPaths {
            conf: sys.dir.path().join("missing.conf"),
            dbpath_override: None,
        };
        assert_eq!(aur_updated(&bad, &rows), None);
    }

    fn fpb(app: &str, branch: &str) -> FlatpakUpdate {
        FlatpakUpdate {
            branch: branch.into(),
            ..fp(app)
        }
    }

    #[test]
    fn flatpaks_updated_are_the_picked_refs_gone_from_a_fresh_check() {
        let picked = s(&["org.a//stable", "org.b//stable", "org.c//stable"]);
        // A failed stage: flatpak's table listed all 3, the fresh check still lists 2.
        let fresh = Some(Ok(vec![fp("org.b"), fp("org.c"), fp("org.unpicked")]));
        assert_eq!(flatpak_updated(&picked, fresh), Some(s(&["org.a//stable"])));
        // Per ref: another branch of the same app still listed doesn't count.
        let fresh = Some(Ok(vec![fpb("org.a", "beta")]));
        assert_eq!(
            flatpak_updated(&picked, fresh),
            Some(s(&["org.a//stable", "org.b//stable", "org.c//stable"]))
        );
        // The re-check failed, or flatpak is gone: nothing is known to be updated.
        assert_eq!(flatpak_updated(&picked, Some(Err("down".into()))), None);
        assert_eq!(flatpak_updated(&picked, None), None);
    }

    #[test]
    fn flatpak_remaining_comes_from_the_fresh_check() {
        let rows = vec![
            (fp("org.a"), true),
            (fp("org.b"), true),
            (fp("org.c"), true),
            (fp("org.d"), false),
        ];
        let names = ["org.a//stable", "org.b//stable", "org.c//stable"];
        // flatpak's table named all three, but only org.a is gone from the fresh check.
        let mut p = prog(&names, &[], Some(false));
        p.installed = s(&names);
        p.updated = s(&["org.a//stable"]);
        assert_eq!(
            flatpak_remaining(&rows, &p),
            vec![fp("org.b"), fp("org.c"), fp("org.d")]
        );
        // A successful stage whose re-check failed counts nothing.
        let mut p = prog(&names, &[], Some(true));
        p.installed = s(&names);
        assert_eq!(flatpak_remaining(&rows, &p).len(), 4);
        // Per ref: one branch of org.a updated, the other stays.
        let rows = vec![(fpb("org.a", "stable"), true), (fpb("org.a", "beta"), true)];
        let mut p = prog(&["org.a//stable", "org.a//beta"], &[], Some(false));
        p.updated = s(&["org.a//stable"]);
        assert_eq!(flatpak_remaining(&rows, &p), vec![fpb("org.a", "beta")]);
    }
}
