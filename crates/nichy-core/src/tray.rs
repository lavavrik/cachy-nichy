use crate::paths::Paths;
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

fn first_word(line: &str) -> &str {
    line.split_whitespace().next().unwrap_or("")
}

fn keep_lines(content: &str, keep: impl Fn(&str) -> bool) -> String {
    content.lines().filter(|l| !l.trim().is_empty() && keep(first_word(l))).fold(String::new(), |mut a, l| {
        a.push_str(l);
        a.push('\n');
        a
    })
}

/// Date of the last successful update run, from `last_update_run`.
pub fn read_last_update_run(p: &Paths) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(read(p, LAST_RUN)?.trim(), "%Y-%m-%d").ok()
}

/// Update the tray icon from `last_updates_check`, keeping style and colourblind mode.
fn set_icon(p: &Paths) -> Result<()> {
    let current = read(p, ICON).unwrap_or_default();
    let current = current.trim();
    let rest = current
        .strip_prefix("cachy-update_updates-available-")
        .or_else(|| current.strip_prefix("cachy-update-"))
        .unwrap_or("");
    let (style, cb) = match rest.strip_suffix("-cb") {
        Some(s) => (s, "-cb"),
        None => (rest, ""),
    };
    let style = if style.is_empty() { "blue" } else { style };
    let has_updates = read(p, ALL).is_some_and(|s| !s.trim().is_empty());
    let icon = if has_updates {
        format!("cachy-update_updates-available-{style}{cb}\n")
    } else {
        format!("cachy-update-{style}\n")
    };
    write_atomic(p, ICON, &icon)
}

/// After a successful update: keep only still-held packages in the pending list,
/// rebuild the combined list, record today's date and refresh the icon.
pub fn after_successful_update(p: &Paths, today: NaiveDate, remaining_held: &[String]) -> Result<()> {
    let pkgs = keep_lines(&read(p, PACKAGES).unwrap_or_default(), |w| remaining_held.iter().any(|h| h == w));
    write_atomic(p, PACKAGES, &pkgs)?;
    let mut all = pkgs;
    for name in [AUR, FLATPAK] {
        if let Some(s) = read(p, name) {
            all.push_str(&keep_lines(&s, |_| true));
        }
    }
    write_atomic(p, ALL, &all)?;
    write_atomic(p, LAST_RUN, &format!("{}\n", today.format("%Y-%m-%d")))?;
    set_icon(p)
}

/// Drop held packages from the pending-update lists and refresh the icon.
pub fn filter_held(p: &Paths, held: &BTreeSet<String>) -> Result<()> {
    for name in [PACKAGES, AUR, ALL] {
        if let Some(s) = read(p, name) {
            write_atomic(p, name, &keep_lines(&s, |w| !held.contains(w)))?;
        }
    }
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
        w(&p, "last_updates_check_packages", "mesa 1 -> 2\nfoo 1 -> 2\n");
        w(&p, "last_updates_check_aur", "mesa-git 1 -> 2\n");
        w(&p, "last_updates_check", "mesa 1 -> 2\nfoo 1 -> 2\nmesa-git 1 -> 2\n");
        w(&p, "tray_icon", "cachy-update-green-cb\n");
        let held: BTreeSet<String> = ["mesa".to_string()].into();
        filter_held(&p, &held).unwrap();
        assert_eq!(r(&p, "last_updates_check"), "foo 1 -> 2\nmesa-git 1 -> 2\n");
        assert_eq!(r(&p, "tray_icon"), "cachy-update_updates-available-green-cb\n");
    }

    #[test]
    fn successful_update_keeps_held_and_records_date() {
        let (_d, p) = setup();
        w(&p, "last_updates_check_packages", "foo 1 -> 2\nbar 1 -> 2\n");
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
}
