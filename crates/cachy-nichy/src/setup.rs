//! `--setup` / `--unsetup`: the user-level pieces that make cachy-update's tray open
//! cachy-nichy and its timer run `cachy-nichy --check`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The desktop file the tray launches, as shipped by cachy-update.
pub const SYSTEM_DESKTOP: &str = "/usr/share/applications/arch-update.desktop";

/// Contents of the systemd drop-in for `arch-update.service`.
pub const DROPIN: &str = "[Service]\nExecStart=\nExecStart=/usr/bin/cachy-nichy --check\n";

/// `~/.local/share/applications/arch-update.desktop`
pub fn desktop_path(home: &Path) -> PathBuf {
    home.join(".local/share/applications/arch-update.desktop")
}

/// `~/.config/systemd/user/arch-update.service.d/cachy-nichy.conf`
pub fn dropin_path(home: &Path) -> PathBuf {
    home.join(".config/systemd/user/arch-update.service.d/cachy-nichy.conf")
}

/// `shipped` with the `Exec=` line of the `[Desktop Entry]` section replaced by
/// `Exec=cachy-nichy`. Every other line (and other sections' `Exec=`) is kept.
pub fn rewrite_desktop(shipped: &str) -> String {
    let mut out = String::with_capacity(shipped.len());
    let mut in_entry = false;
    for line in shipped.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_entry = t == "[Desktop Entry]";
        }
        if in_entry && t.starts_with("Exec=") {
            out.push_str("Exec=cachy-nichy");
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn write_file(path: &Path, content: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, content)
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn daemon_reload(systemctl: &dyn Fn(&[&str]) -> io::Result<()>) -> io::Result<()> {
    systemctl(&["--user", "daemon-reload"])
}

/// Writes the desktop override (a copy of `system_desktop` with `Exec=cachy-nichy`)
/// and the drop-in, then runs `systemctl --user daemon-reload`.
pub fn setup_from(
    home: &Path,
    system_desktop: &Path,
    systemctl: &dyn Fn(&[&str]) -> io::Result<()>,
) -> io::Result<()> {
    let shipped = fs::read_to_string(system_desktop).map_err(|e| {
        io::Error::new(e.kind(), format!("reading {}: {e}", system_desktop.display()))
    })?;
    write_file(&desktop_path(home), &rewrite_desktop(&shipped))?;
    write_file(&dropin_path(home), DROPIN)?;
    daemon_reload(systemctl)
}

/// [`setup_from`] with cachy-update's shipped desktop file.
pub fn setup(home: &Path, systemctl: &dyn Fn(&[&str]) -> io::Result<()>) -> io::Result<()> {
    setup_from(home, Path::new(SYSTEM_DESKTOP), systemctl)
}

/// Removes exactly the two files [`setup_from`] writes, then runs `daemon-reload`.
pub fn unsetup(home: &Path, systemctl: &dyn Fn(&[&str]) -> io::Result<()>) -> io::Result<()> {
    remove_file(&desktop_path(home))?;
    remove_file(&dropin_path(home))?;
    daemon_reload(systemctl)
}

/// The real `systemctl`, with inherited stdio; a non-zero exit is an error.
pub fn systemctl(args: &[&str]) -> io::Result<()> {
    let status = std::process::Command::new("systemctl").args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("systemctl {} failed ({status})", args.join(" "))))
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
        calls.borrow_mut().push(args.iter().map(|s| s.to_string()).collect());
        Ok(())
    }

    #[test]
    fn setup_writes_desktop_and_dropin() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let shipped = d.path().join("arch-update.desktop");
        fs::write(&shipped, SHIPPED).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();

        let desktop = fs::read_to_string(desktop_path(&home)).unwrap();
        let lines: Vec<&str> = desktop.lines().collect();
        assert!(lines.contains(&"Exec=cachy-nichy"), "{desktop}");
        assert!(!lines.contains(&"Exec=arch-update"), "{desktop}");
        assert!(lines.contains(&"Icon=cachy-update-blue"));
        assert!(lines.contains(&"Terminal=true"));
        assert!(lines.contains(&"Name=Cachy-Update"));
        assert_eq!(desktop, SHIPPED.replace("Exec=arch-update", "Exec=cachy-nichy"));

        let dropin = fs::read_to_string(dropin_path(&home)).unwrap();
        assert_eq!(dropin, "[Service]\nExecStart=\nExecStart=/usr/bin/cachy-nichy --check\n");
        assert_eq!(*calls.borrow(), vec![vec!["--user".to_string(), "daemon-reload".to_string()]]);
    }

    #[test]
    fn setup_is_idempotent() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let shipped = d.path().join("arch-update.desktop");
        fs::write(&shipped, SHIPPED).unwrap();
        let calls = Calls::default();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        setup_from(&home, &shipped, &|a| record(&calls, a)).unwrap();
        let desktop = fs::read_to_string(desktop_path(&home)).unwrap();
        assert_eq!(desktop.matches("Exec=").count(), 1);
    }

    #[test]
    fn setup_without_shipped_desktop_fails_before_writing() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let calls = Calls::default();
        let r = setup_from(&home, &d.path().join("missing.desktop"), &|a| record(&calls, a));
        assert!(r.is_err());
        assert!(!desktop_path(&home).exists());
        assert!(!dropin_path(&home).exists());
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn unsetup_removes_only_ours() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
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
        assert_eq!(calls.borrow()[1], vec!["--user".to_string(), "daemon-reload".to_string()]);
    }

    #[test]
    fn only_the_main_entry_exec_is_rewritten() {
        let shipped = "[Desktop Entry]\nExec=arch-update\n\n[Desktop Action check]\nExec=arch-update --check\n";
        assert_eq!(
            rewrite_desktop(shipped),
            "[Desktop Entry]\nExec=cachy-nichy\n\n[Desktop Action check]\nExec=arch-update --check\n"
        );
    }

    #[test]
    fn unsetup_when_not_set_up_is_fine() {
        let d = tempfile::tempdir().unwrap();
        let calls = Calls::default();
        unsetup(d.path(), &|a| record(&calls, a)).unwrap();
        assert_eq!(calls.borrow().len(), 1);
    }
}
