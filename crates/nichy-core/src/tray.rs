use crate::paths::Paths;
use crate::post::{FlatpakUpdate, ForeignUpdate};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use std::collections::BTreeSet;
use std::fs;

const PACKAGES: &str = "last_updates_check_packages";
const AUR: &str = "last_updates_check_aur";
const FLATPAK: &str = "last_updates_check_flatpak";
const ALL: &str = "last_updates_check";
const ICON: &str = "tray_icon";
const LAST_RUN: &str = "last_update_run";
/// Unfiltered copy of `last_updates_check`, so cachy-update's "notify if the list
/// changed" compares against the real previous list, not our held-filtered one.
const UNFILTERED: &str = "last_updates_check.cachy-nichy-unfiltered";

fn read(p: &Paths, name: &str) -> Option<String> {
    fs::read_to_string(p.state_dir.join(name)).ok()
}

/// Atomic write (temp file + rename) so the tray never sees a partial file.
fn write_atomic(p: &Paths, name: &str, content: &str) -> Result<()> {
    fs::create_dir_all(&p.state_dir)?;
    let tmp = p.state_dir.join(format!(".{name}.nichy-tmp"));
    fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, p.state_dir.join(name)).with_context(|| format!("replacing {name}"))?;
    Ok(())
}

/// In-place write (truncate, one write, flush), as upstream's `echo > tray_icon`.
/// The tray watches this file's inode with inotify, so it must not be replaced.
fn write_in_place(p: &Paths, name: &str, content: &str) -> Result<()> {
    use std::io::Write;
    fs::create_dir_all(&p.state_dir)?;
    let path = p.state_dir.join(name);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    f.flush()?;
    Ok(())
}

fn first_word(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

fn keep_lines(content: &str, keep: impl Fn(&str) -> bool) -> String {
    content
        .lines()
        .filter(|l| !l.trim().is_empty() && keep(first_word(l)))
        .fold(String::new(), |mut a, l| {
            a.push_str(l);
            a.push('\n');
            a
        })
}

/// Date of the last successful update run, from `last_update_run`.
pub fn read_last_update_run(p: &Paths) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(read(p, LAST_RUN)?.trim(), "%Y-%m-%d").ok()
}

/// Style and colourblind flag from cachy-update's config file, as upstream does:
/// `TrayIconStyle = blue|light|dark` and a bare `ColorblindMode` line.
fn style_from_conf(conf: &str) -> (String, bool) {
    let mut style = "blue";
    let mut cb = false;
    for line in conf.lines() {
        let line = line.trim();
        if line == "ColorblindMode" {
            cb = true;
        } else if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            if k.trim() == "TrayIconStyle" && matches!(v, "blue" | "light" | "dark") {
                style = v;
            }
        }
    }
    (style.to_string(), cb)
}

/// Fallback when the config file is missing: derive from the current icon name.
fn style_from_icon(current: &str) -> (String, bool) {
    let current = current.trim();
    let rest = current
        .strip_prefix("cachy-update_updates-available-")
        .or_else(|| current.strip_prefix("cachy-update-"))
        .unwrap_or("");
    let (style, cb) = match rest.strip_suffix("-cb") {
        Some(s) => (s, true),
        None => (rest, false),
    };
    (
        if style.is_empty() { "blue" } else { style }.to_string(),
        cb,
    )
}

/// Update the tray icon from `last_updates_check`. Like upstream, the up-to-date
/// icon has no `-cb` suffix; the updates-available icon has it in colourblind mode.
fn set_icon(p: &Paths) -> Result<()> {
    let (style, cb) = match fs::read_to_string(&p.arch_update_conf) {
        Ok(conf) => style_from_conf(&conf),
        Err(_) => style_from_icon(&read(p, ICON).unwrap_or_default()),
    };
    let cb = if cb { "-cb" } else { "" };
    let has_updates = read(p, ALL).is_some_and(|s| !s.trim().is_empty());
    let icon = if has_updates {
        format!("cachy-update_updates-available-{style}{cb}\n")
    } else {
        format!("cachy-update-{style}\n")
    };
    write_in_place(p, ICON, &icon)
}

/// After a successful update: keep only still-held packages in the pending list,
/// rebuild the combined list, record today's date and refresh the icon.
pub fn after_successful_update(
    p: &Paths,
    today: NaiveDate,
    remaining_held: &[String],
) -> Result<()> {
    let pkgs = keep_lines(&read(p, PACKAGES).unwrap_or_default(), |w| {
        remaining_held.iter().any(|h| h == w)
    });
    write_atomic(p, PACKAGES, &pkgs)?;
    let mut all = pkgs;
    for name in [AUR, FLATPAK] {
        if let Some(s) = read(p, name) {
            all.push_str(&keep_lines(&s, |_| true));
        }
    }
    write_atomic(p, ALL, &all)?;
    write_atomic(p, UNFILTERED, &all)?;
    write_atomic(p, LAST_RUN, &format!("{}\n", today.format("%Y-%m-%d")))?;
    set_icon(p)
}

/// Before `arch-update --check`: put the unfiltered list back as `last_updates_check`.
pub fn restore_unfiltered(p: &Paths) -> Result<()> {
    match read(p, UNFILTERED) {
        Some(s) => fs::write(p.state_dir.join(ALL), s).context("restoring last_updates_check"),
        None => Ok(()),
    }
}

/// After `arch-update --check`: keep an unfiltered copy of `last_updates_check`.
pub fn save_unfiltered(p: &Paths) -> Result<()> {
    match read(p, ALL) {
        Some(s) => write_atomic(p, UNFILTERED, &s),
        None => Ok(()),
    }
}

/// After holds were released: put the released packages' lines back from the unfiltered
/// copy (if there is one), then filter with the remaining holds and refresh the icon.
/// The unfiltered copy only has the combined list, so released lines go back into
/// `last_updates_check_packages` (holds are on repo packages) unless a sub-list has them.
pub fn release_holds(
    p: &Paths,
    released: &BTreeSet<String>,
    held: &BTreeSet<String>,
) -> Result<()> {
    if let Some(unfiltered) = read(p, UNFILTERED) {
        let present: BTreeSet<String> = [PACKAGES, AUR, FLATPAK]
            .iter()
            .filter_map(|n| read(p, n))
            .flat_map(|s| s.lines().map(str::to_string).collect::<Vec<_>>())
            .collect();
        let back = keep_lines(&unfiltered, |w| released.contains(w));
        let back: String = back
            .lines()
            .filter(|l| !present.contains(*l))
            .map(|l| format!("{l}\n"))
            .collect();
        if !back.is_empty() {
            let mut pkgs = keep_lines(&read(p, PACKAGES).unwrap_or_default(), |_| true);
            pkgs.push_str(&back);
            write_atomic(p, PACKAGES, &pkgs)?;
        }
        write_atomic(p, ALL, &unfiltered)?;
    }
    filter_held(p, held)
}

/// Drop held packages from the pending-update lists and refresh the icon.
/// Saves the unfiltered list first if there is no copy yet.
pub fn filter_held(p: &Paths, held: &BTreeSet<String>) -> Result<()> {
    if read(p, UNFILTERED).is_none() {
        save_unfiltered(p)?;
    }
    for name in [PACKAGES, AUR, ALL] {
        if let Some(s) = read(p, name) {
            write_atomic(p, name, &keep_lines(&s, |w| !held.contains(w)))?;
        }
    }
    set_icon(p)
}

/// After the AUR and flatpak stages. `aur`/`flatpak` are the entries still pending
/// (unpicked, failed or held); `None` leaves that list alone (the stage didn't run).
/// The lists are rewritten in upstream's line format (`name old -> new` for AUR,
/// `app version` for flatpak) without held names, the combined list is rebuilt, and the
/// side file loses the lines of the entries that were updated (held ones stay there).
pub fn after_foreign_stages(
    p: &Paths,
    aur: Option<&[ForeignUpdate]>,
    flatpak: Option<&[FlatpakUpdate]>,
    held: &BTreeSet<String>,
) -> Result<()> {
    let mut updated: BTreeSet<String> = BTreeSet::new();
    let mut rewrite = |name: &str, left: Vec<(String, String)>| -> Result<()> {
        let keep: BTreeSet<&str> = left.iter().map(|(w, _)| w.as_str()).collect();
        for l in read(p, name).unwrap_or_default().lines() {
            let w = first_word(l);
            if !w.is_empty() && !keep.contains(w) && !held.contains(w) {
                updated.insert(w.to_string());
            }
        }
        let text: String = left
            .iter()
            .filter(|(w, _)| !held.contains(w))
            .map(|(_, l)| format!("{l}\n"))
            .collect();
        write_atomic(p, name, &text)
    };
    if let Some(a) = aur {
        let left = a
            .iter()
            .map(|u| (u.name.clone(), format!("{} {} -> {}", u.name, u.old, u.new)))
            .collect();
        rewrite(AUR, left)?;
    }
    if let Some(f) = flatpak {
        let left = f
            .iter()
            .map(|u| (u.app.clone(), format!("{} {}", u.app, u.new)))
            .collect();
        rewrite(FLATPAK, left)?;
    }
    let mut all = String::new();
    for name in [PACKAGES, AUR, FLATPAK] {
        if let Some(s) = read(p, name) {
            all.push_str(&keep_lines(&s, |_| true));
        }
    }
    write_atomic(p, ALL, &all)?;
    let side = match read(p, UNFILTERED) {
        Some(s) => keep_lines(&s, |w| !updated.contains(w)),
        None => all,
    };
    write_atomic(p, UNFILTERED, &side)?;
    set_icon(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(dir.path());
        fs::create_dir_all(&p.state_dir).unwrap();
        (dir, p)
    }
    fn w(p: &Paths, name: &str, s: &str) {
        fs::write(p.state_dir.join(name), s).unwrap();
    }
    fn r(p: &Paths, name: &str) -> String {
        fs::read_to_string(p.state_dir.join(name)).unwrap()
    }

    #[test]
    fn held_lines_are_filtered_and_icon_turns_up_to_date() {
        let (_d, p) = setup();
        w(&p, "last_updates_check_packages", "mesa 1 -> 2\n");
        w(&p, "last_updates_check", "mesa 1 -> 2\n");
        w(&p, "tray_icon", "cachy-update_updates-available-blue-cb\n");
        let held: BTreeSet<String> = ["mesa".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "");
        assert_eq!(r(&p, "last_updates_check_packages"), "");
        assert_eq!(r(&p, "tray_icon"), "cachy-update-blue\n");
    }

    #[test]
    fn filter_held_keeps_others_and_colourblind() {
        let (_d, p) = setup();
        w(
            &p,
            "last_updates_check_packages",
            "mesa 1 -> 2\nfoo 1 -> 2\n",
        );
        w(&p, "last_updates_check_aur", "mesa-git 1 -> 2\n");
        w(
            &p,
            "last_updates_check",
            "mesa 1 -> 2\nfoo 1 -> 2\nmesa-git 1 -> 2\n",
        );
        w(&p, "tray_icon", "cachy-update_updates-available-light-cb\n");
        let held: BTreeSet<String> = ["mesa".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "foo 1 -> 2\nmesa-git 1 -> 2\n");
        assert_eq!(
            r(&p, "tray_icon"),
            "cachy-update_updates-available-light-cb\n"
        );
    }

    #[test]
    fn successful_update_keeps_held_and_records_date() {
        let (_d, p) = setup();
        w(
            &p,
            "last_updates_check_packages",
            "foo 1 -> 2\nbar 1 -> 2\n",
        );
        w(&p, "last_updates_check", "foo 1 -> 2\nbar 1 -> 2\n");
        w(&p, "tray_icon", "cachy-update-blue\n");
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        after_successful_update(&p, today, &["foo".to_string()]).unwrap();
        assert_eq!(r(&p, "last_updates_check_packages"), "foo 1 -> 2\n");
        assert_eq!(r(&p, "last_updates_check"), "foo 1 -> 2\n");
        assert_eq!(r(&p, "last_update_run"), "2026-11-30\n");
        assert_eq!(r(&p, "tray_icon"), "cachy-update_updates-available-blue\n");
        assert_eq!(read_last_update_run(&p), Some(today));
    }

    #[test]
    fn successful_update_with_nothing_held_turns_up_to_date() {
        let (_d, p) = setup();
        w(&p, "last_updates_check_packages", "foo 1 -> 2\n");
        w(&p, "last_updates_check_aur", "aur 1 -> 2\n");
        w(&p, "last_updates_check_flatpak", "org.x 1.0\n");
        w(&p, "tray_icon", "cachy-update_updates-available-blue\n");
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        after_successful_update(&p, today, &[]).unwrap();
        // AUR/flatpak lines are untouched, so the rebuilt list still has them.
        assert_eq!(r(&p, "last_updates_check"), "aur 1 -> 2\norg.x 1.0\n");
        assert_eq!(r(&p, "tray_icon"), "cachy-update_updates-available-blue\n");
    }

    #[test]
    fn missing_files_default_sensibly() {
        let (_d, p) = setup();
        assert_eq!(read_last_update_run(&p), None);
        filter_held(&p, &BTreeSet::new()).unwrap();
        assert_eq!(r(&p, "tray_icon"), "cachy-update-blue\n");
    }

    #[test]
    fn config_sets_style_and_colourblind() {
        let (_d, p) = setup();
        fs::create_dir_all(p.arch_update_conf.parent().unwrap()).unwrap();
        fs::write(
            &p.arch_update_conf,
            "# c\nTrayIconStyle = dark\nColorblindMode\n",
        )
        .unwrap();
        w(&p, "tray_icon", "cachy-update-blue\n");
        w(
            &p,
            "last_updates_check_packages",
            "mesa 1 -> 2\nfoo 1 -> 2\n",
        );
        w(&p, "last_updates_check", "mesa 1 -> 2\nfoo 1 -> 2\n");
        let held: BTreeSet<String> = ["mesa".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(
            r(&p, "tray_icon"),
            "cachy-update_updates-available-dark-cb\n"
        );
        let held: BTreeSet<String> = ["mesa".to_string(), "foo".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(r(&p, "tray_icon"), "cachy-update-dark\n");
    }

    #[test]
    fn tray_icon_is_rewritten_in_place() {
        use std::os::unix::fs::MetadataExt;
        let (_d, p) = setup();
        let ino = |p: &Paths| fs::metadata(p.state_dir.join("tray_icon")).unwrap().ino();
        w(&p, "tray_icon", "cachy-update_updates-available-blue\n");
        w(&p, "last_updates_check_packages", "mesa 1 -> 2\n");
        w(&p, "last_updates_check", "mesa 1 -> 2\n");
        let before = ino(&p);
        set_icon(&p).unwrap();
        assert_eq!(ino(&p), before, "set_icon");
        let held: BTreeSet<String> = ["mesa".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(ino(&p), before, "filter_held");
        assert_eq!(r(&p, "tray_icon"), "cachy-update-blue\n");
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        after_successful_update(&p, today, &[]).unwrap();
        assert_eq!(ino(&p), before, "after_successful_update");
    }

    #[test]
    fn filter_held_saves_the_unfiltered_list_once() {
        let (_d, p) = setup();
        w(&p, "last_updates_check", "mesa 1 -> 2\nfoo 1 -> 2\n");
        let held: BTreeSet<String> = ["mesa".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(r(&p, UNFILTERED), "mesa 1 -> 2\nfoo 1 -> 2\n");
        // An existing side file is the truth; filtering again doesn't overwrite it.
        let held: BTreeSet<String> = ["mesa".to_string(), "foo".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(r(&p, UNFILTERED), "mesa 1 -> 2\nfoo 1 -> 2\n");
        assert_eq!(r(&p, "last_updates_check"), "");
    }

    #[test]
    fn save_and_restore_unfiltered() {
        let (_d, p) = setup();
        restore_unfiltered(&p).unwrap(); // no side file: nothing happens
        assert!(!p.state_dir.join(ALL).exists());
        w(&p, "last_updates_check", "a 1 -> 2\nb 1 -> 2\n");
        save_unfiltered(&p).unwrap();
        assert_eq!(r(&p, UNFILTERED), "a 1 -> 2\nb 1 -> 2\n");
        w(&p, "last_updates_check", "b 1 -> 2\n");
        restore_unfiltered(&p).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "a 1 -> 2\nb 1 -> 2\n");
    }

    #[test]
    fn successful_update_rewrites_the_side_file() {
        let (_d, p) = setup();
        w(
            &p,
            "last_updates_check_packages",
            "foo 1 -> 2\nbar 1 -> 2\n",
        );
        w(&p, UNFILTERED, "foo 1 -> 2\nbar 1 -> 2\nbaz 1 -> 2\n");
        let today = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        after_successful_update(&p, today, &["foo".to_string()]).unwrap();
        assert_eq!(r(&p, UNFILTERED), "foo 1 -> 2\n");
        assert_eq!(r(&p, UNFILTERED), r(&p, "last_updates_check"));
    }

    #[test]
    fn released_holds_come_back_from_the_side_file() {
        let (_d, p) = setup();
        w(
            &p,
            "last_updates_check_packages",
            "mesa 1 -> 2\nfoo 1 -> 2\nlinux 1 -> 2\n",
        );
        w(&p, "last_updates_check_aur", "yay 1 -> 2\n");
        w(
            &p,
            "last_updates_check",
            "mesa 1 -> 2\nfoo 1 -> 2\nlinux 1 -> 2\nyay 1 -> 2\n",
        );
        w(&p, "tray_icon", "cachy-update_updates-available-blue\n");
        let all: BTreeSet<String> =
            ["mesa".to_string(), "foo".to_string(), "linux".to_string()].into();
        let yay: BTreeSet<String> = ["yay".to_string()].into();
        let both: BTreeSet<String> = all.union(&yay).cloned().collect();
        filter_held(&p, &both).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "");
        assert_eq!(r(&p, "tray_icon"), "cachy-update-blue\n");

        let released: BTreeSet<String> = ["mesa".to_string()].into();
        let held: BTreeSet<String> =
            ["foo".to_string(), "linux".to_string(), "yay".to_string()].into();
        release_holds(&p, &released, &held).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "mesa 1 -> 2\n");
        assert_eq!(r(&p, "last_updates_check_packages"), "mesa 1 -> 2\n");
        assert_eq!(r(&p, "tray_icon"), "cachy-update_updates-available-blue\n");
        // The side file still holds the full list.
        assert_eq!(
            r(&p, UNFILTERED),
            "mesa 1 -> 2\nfoo 1 -> 2\nlinux 1 -> 2\nyay 1 -> 2\n"
        );

        let released: BTreeSet<String> = ["linux".to_string()].into();
        let held: BTreeSet<String> = ["foo".to_string(), "yay".to_string()].into();
        release_holds(&p, &released, &held).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "mesa 1 -> 2\nlinux 1 -> 2\n");
        assert_eq!(
            r(&p, "last_updates_check_packages"),
            "mesa 1 -> 2\nlinux 1 -> 2\n"
        );
    }

    #[test]
    fn release_without_a_side_file_just_filters() {
        let (_d, p) = setup();
        w(&p, "last_updates_check_packages", "foo 1 -> 2\n");
        w(&p, "last_updates_check", "foo 1 -> 2\n");
        let released: BTreeSet<String> = ["mesa".to_string()].into();
        release_holds(&p, &released, &BTreeSet::new()).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "foo 1 -> 2\n");
        assert_eq!(r(&p, "tray_icon"), "cachy-update_updates-available-blue\n");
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
            old: "1.0".into(),
            new: "2.0".into(),
            installation: "system".into(),
        }
    }

    #[test]
    fn flatpak_failure_keeps_tray_lines() {
        let (_d, p) = setup();
        w(&p, "last_updates_check_packages", "foo 1 -> 2\n");
        w(&p, "last_updates_check_aur", "aa 1 -> 2\nab 1 -> 2\n");
        w(&p, "last_updates_check_flatpak", "org.a 2.0\norg.b 2.0\n");
        let all = "foo 1 -> 2\naa 1 -> 2\nab 1 -> 2\norg.a 2.0\norg.b 2.0\n";
        w(&p, "last_updates_check", all);
        w(&p, UNFILTERED, all);
        w(&p, "tray_icon", "cachy-update-blue\n");
        // aa was built; flatpak failed, so both apps are still pending.
        after_foreign_stages(
            &p,
            Some(&[fu("ab")]),
            Some(&[fp("org.a"), fp("org.b")]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(r(&p, "last_updates_check_aur"), "ab 1 -> 2\n");
        assert_eq!(
            r(&p, "last_updates_check_flatpak"),
            "org.a 2.0\norg.b 2.0\n"
        );
        let left = "foo 1 -> 2\nab 1 -> 2\norg.a 2.0\norg.b 2.0\n";
        assert_eq!(r(&p, "last_updates_check"), left);
        assert_eq!(r(&p, UNFILTERED), left);
        assert_eq!(r(&p, "tray_icon"), "cachy-update_updates-available-blue\n");
    }

    #[test]
    fn foreign_stages_done_turn_the_icon_up_to_date() {
        let (_d, p) = setup();
        w(&p, "last_updates_check_aur", "aa 1 -> 2\n");
        w(&p, "last_updates_check_flatpak", "org.a 2.0\n");
        w(&p, "last_updates_check", "aa 1 -> 2\norg.a 2.0\n");
        w(&p, "tray_icon", "cachy-update_updates-available-blue\n");
        after_foreign_stages(&p, Some(&[]), Some(&[]), &BTreeSet::new()).unwrap();
        assert_eq!(r(&p, "last_updates_check_aur"), "");
        assert_eq!(r(&p, "last_updates_check_flatpak"), "");
        assert_eq!(r(&p, "last_updates_check"), "");
        assert_eq!(r(&p, UNFILTERED), "");
        assert_eq!(r(&p, "tray_icon"), "cachy-update-blue\n");
    }

    #[test]
    fn foreign_stages_keep_held_out_of_the_count_but_in_the_side_file() {
        let (_d, p) = setup();
        // `--check` already filtered the held AUR name; the side file has it.
        w(&p, "last_updates_check_aur", "aa 1 -> 2\n");
        w(&p, "last_updates_check_flatpak", "org.a 2.0\n");
        w(&p, "last_updates_check", "aa 1 -> 2\norg.a 2.0\n");
        w(&p, UNFILTERED, "aa 1 -> 2\nheld 1 -> 2\norg.a 2.0\n");
        let held: BTreeSet<String> = ["held".to_string()].into();
        // Only the AUR stage ran: the flatpak list is left alone.
        after_foreign_stages(&p, Some(&[fu("held")]), None, &held).unwrap();
        assert_eq!(r(&p, "last_updates_check_aur"), "");
        assert_eq!(r(&p, "last_updates_check_flatpak"), "org.a 2.0\n");
        assert_eq!(r(&p, "last_updates_check"), "org.a 2.0\n");
        assert_eq!(r(&p, UNFILTERED), "held 1 -> 2\norg.a 2.0\n");
    }

    #[test]
    fn invalid_config_style_defaults_to_blue() {
        assert_eq!(
            style_from_conf("TrayIconStyle = red\n"),
            ("blue".to_string(), false)
        );
        assert_eq!(
            style_from_conf("#ColorblindMode\n"),
            ("blue".to_string(), false)
        );
    }
}
