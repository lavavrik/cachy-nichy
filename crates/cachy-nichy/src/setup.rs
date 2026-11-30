//! `--setup` / `--unsetup`: the user-level pieces that make cachy-update's tray open
//! cachy-nichy and its timer run `cachy-nichy --check`, both through the launcher
//! (`/usr/lib/cachy-nichy/launch`) that falls back to cachy-update if cachy-nichy can't start.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The desktop file the tray launches, as shipped by cachy-update.
pub const SYSTEM_DESKTOP: &str = "/usr/share/applications/arch-update.desktop";

/// The wrapper that runs cachy-nichy and falls back to cachy-update if it can't start.
pub const LAUNCH: &str = "/usr/lib/cachy-nichy/launch";

/// Contents of the systemd drop-in for `arch-update.service`.
pub const DROPIN: &str = "[Service]\nExecStart=\nExecStart=/usr/lib/cachy-nichy/launch --check\n";

/// The drop-in older versions wrote (cachy-nichy without the wrapper); still ours.
const OLD_DROPIN: &str = "[Service]\nExecStart=\nExecStart=/usr/bin/cachy-nichy --check\n";

/// `Exec=` values of the desktop overrides this and older versions wrote.
const OUR_EXECS: [&str; 2] = [LAUNCH, "cachy-nichy"];

/// Suffix of the backup of a user's own desktop override.
pub const BACKUP_SUFFIX: &str = ".cachy-nichy-backup";

/// The XDG base directories the two files go under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// `$XDG_DATA_HOME` (default `~/.local/share`).
    pub data_home: PathBuf,
    /// `$XDG_CONFIG_HOME` (default `~/.config`).
    pub config_home: PathBuf,
}

impl Dirs {
    /// The defaults under `home`.
    pub fn from_home(home: &Path) -> Self {
        Self {
            data_home: home.join(".local/share"),
            config_home: home.join(".config"),
        }
    }

    /// From the XDG variables (absolute values only, as `Paths` does), else the defaults.
    pub fn from_env(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let pick = |var: &str, default: PathBuf| match env(var).map(PathBuf::from) {
            Some(p) if p.is_absolute() => p,
            _ => default,
        };
        let d = Self::from_home(home);
        Self {
            data_home: pick("XDG_DATA_HOME", d.data_home),
            config_home: pick("XDG_CONFIG_HOME", d.config_home),
        }
    }
}

/// `$XDG_DATA_HOME/applications/arch-update.desktop`
pub fn desktop_path(d: &Dirs) -> PathBuf {
    d.data_home.join("applications/arch-update.desktop")
}

/// Where a user's own desktop override is kept while ours is installed.
pub fn backup_path(d: &Dirs) -> PathBuf {
    let mut p = desktop_path(d).into_os_string();
    p.push(BACKUP_SUFFIX);
    p.into()
}

/// `$XDG_CONFIG_HOME/systemd/user/arch-update.service.d/cachy-nichy.conf`
pub fn dropin_path(d: &Dirs) -> PathBuf {
    d.config_home
        .join("systemd/user/arch-update.service.d/cachy-nichy.conf")
}

/// `shipped` with the `Exec=` line of the `[Desktop Entry]` section replaced by
/// `Exec=/usr/lib/cachy-nichy/launch`. Every other line (and other sections' `Exec=`) is kept.
pub fn rewrite_desktop(shipped: &str) -> String {
    let mut out = String::with_capacity(shipped.len());
    let mut in_entry = false;
    for line in shipped.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_entry = t == "[Desktop Entry]";
        }
        if in_entry && t.starts_with("Exec=") {
            out.push_str("Exec=");
            out.push_str(LAUNCH);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// Whether a desktop file is our override: its `[Desktop Entry]` runs the launcher, or
/// `cachy-nichy` directly as older versions wrote.
pub fn is_our_desktop(content: &str) -> bool {
    let mut in_entry = false;
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_entry = t == "[Desktop Entry]";
        } else if in_entry && let Some(exec) = t.strip_prefix("Exec=") {
            return OUR_EXECS.contains(&exec.trim());
        }
    }
    false
}

fn read_opt(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_file(path: &Path, content: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, content)
}

fn daemon_reload(systemctl: &dyn Fn(&[&str]) -> io::Result<()>) -> io::Result<()> {
    systemctl(&["--user", "daemon-reload"])
}

/// Writes the desktop override (a copy of `system_desktop` with `Exec=` the launcher)
/// and the drop-in, then runs `systemctl --user daemon-reload`. A desktop override of
/// the user's own is moved to [`backup_path`] first.
pub fn setup_from(
    dirs: &Dirs,
    system_desktop: &Path,
    systemctl: &dyn Fn(&[&str]) -> io::Result<()>,
) -> io::Result<()> {
    let shipped = fs::read_to_string(system_desktop).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("reading {}: {e}", system_desktop.display()),
        )
    })?;
    let desktop = desktop_path(dirs);
    if let Some(existing) = read_opt(&desktop)?
        && !is_our_desktop(&existing)
    {
        fs::rename(&desktop, backup_path(dirs))?;
    }
    write_file(&desktop, &rewrite_desktop(&shipped))?;
    write_file(&dropin_path(dirs), DROPIN)?;
    daemon_reload(systemctl)
}

/// [`setup_from`] with cachy-update's shipped desktop file.
pub fn setup(dirs: &Dirs, systemctl: &dyn Fn(&[&str]) -> io::Result<()>) -> io::Result<()> {
    setup_from(dirs, Path::new(SYSTEM_DESKTOP), systemctl)
}

/// Undoes [`setup_from`]: removes the desktop override and the drop-in only if they are
/// ours (unchanged), puts a backed-up user override back, then runs `daemon-reload`.
pub fn unsetup(dirs: &Dirs, systemctl: &dyn Fn(&[&str]) -> io::Result<()>) -> io::Result<()> {
    let desktop = desktop_path(dirs);
    // The desktop path is free for the backup unless the user's own file is there.
    let free = match read_opt(&desktop)? {
        Some(c) if is_our_desktop(&c) => {
            fs::remove_file(&desktop)?;
            true
        }
        Some(_) => false,
        None => true,
    };
    let backup = backup_path(dirs);
    if free && backup.exists() {
        fs::rename(&backup, &desktop)?;
    }
    let dropin = dropin_path(dirs);
    if read_opt(&dropin)?.is_some_and(|c| c == DROPIN || c == OLD_DROPIN) {
        fs::remove_file(&dropin)?;
    }
    daemon_reload(systemctl)
}

/// The real `systemctl`, with inherited stdio; a non-zero exit is an error.
pub fn systemctl(args: &[&str]) -> io::Result<()> {
    let status = std::process::Command::new("systemctl")
        .args(args)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "systemctl {} failed ({status})",
            args.join(" ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    const SHIPPED: &str = "[Desktop Entry]\nName=Cachy-Update\nComment=An interactive update notifier\nIcon=cachy-update-blue\nType=Application\nTerminal=true\nExec=arch-update\nCategories=Utility\n";

    type Calls = RefCell<Vec<Vec<String>>>;

    /// A fake `systemctl` that records its arguments.
    fn record(calls: &Calls, args: &[&str]) -> io::Result<()> {
        calls
            .borrow_mut()
            .push(args.iter().map(|s| s.to_string()).collect());
        Ok(())
    }

    #[test]
    fn setup_writes_desktop_and_dropin() {
        let d = tempfile::tempdir().unwrap();
        let home = Dirs::from_home(&d.path().join("home"));
        let shipped = d.path().join("arch-update.desktop");
        fs::write(&shipped, SHIPPED).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();

        let desktop = fs::read_to_string(desktop_path(&home)).unwrap();
        let lines: Vec<&str> = desktop.lines().collect();
        assert!(
            lines.contains(&"Exec=/usr/lib/cachy-nichy/launch"),
            "{desktop}"
        );
        assert!(!lines.contains(&"Exec=arch-update"), "{desktop}");
        assert!(lines.contains(&"Icon=cachy-update-blue"));
        assert!(lines.contains(&"Terminal=true"));
        assert!(lines.contains(&"Name=Cachy-Update"));
        assert_eq!(
            desktop,
            SHIPPED.replace("Exec=arch-update", "Exec=/usr/lib/cachy-nichy/launch")
        );

        let dropin = fs::read_to_string(dropin_path(&home)).unwrap();
        assert_eq!(
            dropin,
            "[Service]\nExecStart=\nExecStart=/usr/lib/cachy-nichy/launch --check\n"
        );
        assert_eq!(
            *calls.borrow(),
            vec![vec!["--user".to_string(), "daemon-reload".to_string()]]
        );
    }

    #[test]
    fn setup_is_idempotent() {
        let d = tempfile::tempdir().unwrap();
        let home = Dirs::from_home(&d.path().join("home"));
        let shipped = d.path().join("arch-update.desktop");
        fs::write(&shipped, SHIPPED).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        let desktop = fs::read_to_string(desktop_path(&home)).unwrap();
        assert_eq!(desktop.matches("Exec=").count(), 1);
        // Our own override is not mistaken for the user's.
        assert!(!backup_path(&home).exists());
    }

    #[test]
    fn setup_without_shipped_desktop_fails_before_writing() {
        let d = tempfile::tempdir().unwrap();
        let home = Dirs::from_home(&d.path().join("home"));
        let calls = Calls::default();
        let r = setup_from(&home, &d.path().join("missing.desktop"), &|a| {
            record(&calls, a)
        });
        assert!(r.is_err());
        assert!(!desktop_path(&home).exists());
        assert!(!dropin_path(&home).exists());
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn unsetup_removes_only_ours() {
        let d = tempfile::tempdir().unwrap();
        let home = Dirs::from_home(&d.path().join("home"));
        let shipped = d.path().join("arch-update.desktop");
        fs::write(&shipped, SHIPPED).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        let other_desktop = desktop_path(&home).with_file_name("other.desktop");
        let other_dropin = dropin_path(&home).with_file_name("other.conf");
        fs::write(&other_desktop, "x").unwrap();
        fs::write(&other_dropin, "y").unwrap();

        unsetup(&home, &|a| record(&calls, a)).unwrap();
        assert!(!desktop_path(&home).exists());
        assert!(!dropin_path(&home).exists());
        assert_eq!(fs::read_to_string(&other_desktop).unwrap(), "x");
        assert_eq!(fs::read_to_string(&other_dropin).unwrap(), "y");
        assert_eq!(calls.borrow().len(), 2);
        assert_eq!(
            calls.borrow()[1],
            vec!["--user".to_string(), "daemon-reload".to_string()]
        );
    }

    #[test]
    fn only_the_main_entry_exec_is_rewritten() {
        let shipped = "[Desktop Entry]\nExec=arch-update\n\n[Desktop Action check]\nExec=arch-update --check\n";
        assert_eq!(
            rewrite_desktop(shipped),
            "[Desktop Entry]\nExec=/usr/lib/cachy-nichy/launch\n\n[Desktop Action check]\nExec=arch-update --check\n"
        );
    }

    #[test]
    fn unsetup_when_not_set_up_is_fine() {
        let d = tempfile::tempdir().unwrap();
        let calls = Calls::default();
        unsetup(&Dirs::from_home(d.path()), &|a| record(&calls, a)).unwrap();
        assert_eq!(calls.borrow().len(), 1);
    }

    fn set_up(d: &tempfile::TempDir) -> (Dirs, std::path::PathBuf) {
        let home = Dirs::from_home(&d.path().join("home"));
        let shipped = d.path().join("arch-update.desktop");
        fs::write(&shipped, SHIPPED).unwrap();
        (home, shipped)
    }

    const USERS_OWN: &str = "[Desktop Entry]\nName=Mine\nExec=my-updater\n";

    #[test]
    fn xdg_dirs_are_used_when_absolute() {
        let env = |k: &str| match k {
            "XDG_DATA_HOME" => Some("/x/data".to_string()),
            "XDG_CONFIG_HOME" => Some("relative/conf".to_string()),
            _ => None,
        };
        let d = Dirs::from_env(Path::new("/h"), &env);
        assert_eq!(
            desktop_path(&d),
            Path::new("/x/data/applications/arch-update.desktop")
        );
        assert_eq!(
            dropin_path(&d),
            Path::new("/h/.config/systemd/user/arch-update.service.d/cachy-nichy.conf")
        );
        let d = Dirs::from_env(Path::new("/h"), &|_| None);
        assert_eq!(
            desktop_path(&d),
            Path::new("/h/.local/share/applications/arch-update.desktop")
        );
        assert_eq!(
            backup_path(&d),
            Path::new("/h/.local/share/applications/arch-update.desktop.cachy-nichy-backup")
        );
    }

    #[test]
    fn ours_is_recognised_by_the_main_exec() {
        assert!(is_our_desktop(&rewrite_desktop(SHIPPED)));
        assert!(!is_our_desktop(SHIPPED));
        assert!(!is_our_desktop(
            "[Desktop Action a]\nExec=cachy-nichy\n[Desktop Entry]\nExec=x\n"
        ));
        // Older setups ran cachy-nichy directly.
        assert!(is_our_desktop(
            &SHIPPED.replace("Exec=arch-update", "Exec=cachy-nichy")
        ));
    }

    #[test]
    fn unsetup_cleans_up_an_older_setup() {
        let d = tempfile::tempdir().unwrap();
        let home = Dirs::from_home(&d.path().join("home"));
        let desktop = desktop_path(&home);
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        fs::write(
            &desktop,
            SHIPPED.replace("Exec=arch-update", "Exec=cachy-nichy"),
        )
        .unwrap();
        fs::create_dir_all(dropin_path(&home).parent().unwrap()).unwrap();
        fs::write(
            dropin_path(&home),
            "[Service]\nExecStart=\nExecStart=/usr/bin/cachy-nichy --check\n",
        )
        .unwrap();
        let calls = Calls::default();
        unsetup(&home, &|a| record(&calls, a)).unwrap();
        assert!(!desktop.exists());
        assert!(!dropin_path(&home).exists());
    }

    #[test]
    fn setup_backs_up_a_users_own_override() {
        let d = tempfile::tempdir().unwrap();
        let (home, shipped) = set_up(&d);
        fs::create_dir_all(desktop_path(&home).parent().unwrap()).unwrap();
        fs::write(desktop_path(&home), USERS_OWN).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        assert_eq!(fs::read_to_string(backup_path(&home)).unwrap(), USERS_OWN);
        assert!(is_our_desktop(
            &fs::read_to_string(desktop_path(&home)).unwrap()
        ));
    }

    #[test]
    fn unsetup_restores_the_backup() {
        let d = tempfile::tempdir().unwrap();
        let (home, shipped) = set_up(&d);
        fs::create_dir_all(desktop_path(&home).parent().unwrap()).unwrap();
        fs::write(desktop_path(&home), USERS_OWN).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        unsetup(&home, &|a| record(&calls, a)).unwrap();
        assert_eq!(fs::read_to_string(desktop_path(&home)).unwrap(), USERS_OWN);
        assert!(!backup_path(&home).exists());
        assert!(!dropin_path(&home).exists());
    }

    #[test]
    fn unsetup_keeps_a_desktop_file_that_is_not_ours() {
        let d = tempfile::tempdir().unwrap();
        let (home, shipped) = set_up(&d);
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        // The user replaced our override afterwards, and an old backup exists too.
        fs::write(desktop_path(&home), USERS_OWN).unwrap();
        fs::write(backup_path(&home), "old").unwrap();
        unsetup(&home, &|a| record(&calls, a)).unwrap();
        assert_eq!(fs::read_to_string(desktop_path(&home)).unwrap(), USERS_OWN);
        assert_eq!(fs::read_to_string(backup_path(&home)).unwrap(), "old");
    }

    #[test]
    fn unsetup_keeps_an_edited_dropin() {
        let d = tempfile::tempdir().unwrap();
        let (home, shipped) = set_up(&d);
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        let edited = format!("{DROPIN}Environment=X=1\n");
        fs::write(dropin_path(&home), &edited).unwrap();
        unsetup(&home, &|a| record(&calls, a)).unwrap();
        assert_eq!(fs::read_to_string(dropin_path(&home)).unwrap(), edited);
        assert!(!desktop_path(&home).exists());
    }
}
