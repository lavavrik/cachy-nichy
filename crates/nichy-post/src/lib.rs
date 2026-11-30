//! Pure post-update helpers shared by the root helper and the TUI.

use std::path::Path;

pub const DM_UNITS: &[&str] = &[
    "gdm.service",
    "plasmalogin.service",
    "sddm.service",
    "lightdm.service",
    "lxdm.service",
    "slim.service",
    "xdm.service",
    "greetd.service",
    "nodm.service",
    "ly.service",
    "lemurs.service",
];

pub fn is_network_unit(unit: &str) -> bool {
    const NETWORK_STEMS: &[&str] = &[
        "NetworkManager",
        "iwd",
        "wpa_supplicant",
        "bluetooth",
        "systemd-networkd",
        "systemd-resolved",
        "ModemManager",
    ];
    let stem = unit.strip_suffix(".service").unwrap_or(unit);
    let stem = stem.split('@').next().unwrap_or(stem);
    NETWORK_STEMS
        .iter()
        .any(|n| stem == *n || stem.strip_prefix(n).is_some_and(|r| r.starts_with('-')))
}

/// The account databases: replacing one with its `.pacnew` would drop every user added
/// since the package's default, so only merging is offered.
pub const ACCOUNT_DBS: &[&str] = &["/etc/passwd", "/etc/shadow", "/etc/group", "/etc/gshadow"];

pub fn is_account_db(original: &str) -> bool {
    ACCOUNT_DBS.contains(&original)
}

/// Why Replace is refused for an account database (the helper's error and the TUI's toast).
pub fn account_db_refusal(original: &str) -> String {
    format!("Refusing to replace {original}: it holds your user accounts. Use m to merge it with pacdiff.")
}

pub fn is_sensitive_config(original: &str) -> bool {
    const SENSITIVE: &[&str] = &[
        "/etc/resolv.conf",
        "/etc/fstab",
        "/etc/passwd",
        "/etc/shadow",
        "/etc/group",
        "/etc/gshadow",
        "/etc/sudoers",
        "/etc/pacman.conf",
        "/etc/mkinitcpio.conf",
        "/etc/default/grub",
        "/etc/hosts",
        "/etc/locale.gen",
        "/etc/crypttab",
    ];
    SENSITIVE.contains(&original)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchUpdateConf {
    pub keep_old: u32,
    pub keep_uninstalled: u32,
    pub diff_prog: Option<String>,
}

impl Default for ArchUpdateConf {
    fn default() -> Self {
        Self {
            keep_old: 3,
            keep_uninstalled: 0,
            diff_prog: None,
        }
    }
}

pub fn parse_arch_update_conf(text: &str) -> ArchUpdateConf {
    let mut conf = ArchUpdateConf::default();
    for line in text.lines() {
        let line = line.trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim_end() {
            "KeepOldPackages" => {
                if let Some(n) = digits(value) {
                    conf.keep_old = n;
                }
            }
            "KeepUninstalledPackages" => {
                if let Some(n) = digits(value) {
                    conf.keep_uninstalled = n;
                }
            }
            "DiffProg" if !value.is_empty() => conf.diff_prog = Some(value.to_string()),
            _ => {}
        }
    }
    conf
}

fn digits(v: &str) -> Option<u32> {
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        v.parse().ok()
    } else {
        None
    }
}

fn parse_dry_rest(rest: &str) -> Option<CacheDry> {
    let rest = rest.trim();
    let (n, rest) = rest.split_once(" candidates")?;
    let candidates = n.trim().parse().ok()?;
    let (_, rest) = rest.split_once("disk space saved:")?;
    let rest = rest.trim().trim_end_matches(')').trim();
    let (num, unit) = rest.split_once(' ')?;
    let mult: f64 = match unit.trim() {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let x: f64 = num.parse().ok()?;
    Some(CacheDry {
        candidates,
        bytes: (x * mult) as u64,
    })
}

pub fn parse_checkservices(stdout: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in stdout.lines().filter(|l| l.contains(".service")) {
        let mut parts = line.splitn(3, '\'');
        if let (Some(_), Some(unit), Some(_)) = (parts.next(), parts.next(), parts.next())
            && unit.ends_with(".service")
            && !out.iter().any(|u| u == unit)
        {
            out.push(unit.to_string());
        }
    }
    out
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheDry {
    pub candidates: u32,
    pub bytes: u64,
}

pub fn parse_paccache_dry(stdout: &str) -> CacheDry {
    let Some(rest) = stdout
        .lines()
        .find_map(|l| l.split_once("finished dry run:").map(|(_, r)| r))
    else {
        return CacheDry::default();
    };
    parse_dry_rest(rest).unwrap_or_default()
}

/// Whether the running kernel's modules are gone (so it needs a reboot). A release that
/// is empty or contains `/` can't name a modules dir: treated as needing a reboot.
pub fn kernel_reboot_needed(modules_root: &Path, running_release: &str) -> bool {
    running_release.is_empty()
        || running_release.contains('/')
        || !modules_root.join(running_release).is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_units() {
        for u in [
            "NetworkManager.service",
            "NetworkManager-dispatcher.service",
            "wpa_supplicant@wlan0.service",
            "bluetooth.service",
            "iwd.service",
        ] {
            assert!(is_network_unit(u), "{u}");
        }
        assert!(!is_network_unit("sshd.service"));
        assert!(!is_network_unit("networkd-dispatcher-ish.service"));
    }

    #[test]
    fn account_dbs() {
        for f in ["/etc/passwd", "/etc/shadow", "/etc/group", "/etc/gshadow"] {
            assert!(is_account_db(f), "{f}");
        }
        assert!(!is_account_db("/etc/fstab"));
        assert!(!is_account_db("/etc/passwd-"));
        assert_eq!(
            account_db_refusal("/etc/shadow"),
            "Refusing to replace /etc/shadow: it holds your user accounts. Use m to merge it with pacdiff."
        );
    }

    #[test]
    fn sensitive() {
        assert!(is_sensitive_config("/etc/resolv.conf"));
        assert!(!is_sensitive_config("/etc/pacman.d/mirrorlist"));
    }

    #[test]
    fn conf_defaults_and_values() {
        let d = parse_arch_update_conf("");
        assert_eq!(
            d,
            ArchUpdateConf {
                keep_old: 3,
                keep_uninstalled: 0,
                diff_prog: None
            }
        );
        let c = parse_arch_update_conf(
            "KeepOldPackages = 1\nKeepUninstalledPackages=2\nDiffProg = meld\n",
        );
        assert_eq!(
            c,
            ArchUpdateConf {
                keep_old: 1,
                keep_uninstalled: 2,
                diff_prog: Some("meld".into())
            }
        );
        assert_eq!(parse_arch_update_conf("#KeepOldPackages=9").keep_old, 3);
        assert_eq!(parse_arch_update_conf("KeepOldPackages=x").keep_old, 3);
    }

    #[test]
    fn checkservices_lines() {
        let s = "-------8<---\nsystemctl restart 'cups.service'\nsystemctl restart 'sshd.service'\nsystemctl restart 'cups.service'\n-------8<---\n";
        assert_eq!(parse_checkservices(s), vec!["cups.service", "sshd.service"]);
    }

    #[test]
    fn checkservices_keeps_only_service_units() {
        let s = "systemctl restart 'cups.service'\n  -> 'foo.socket' mentions .service\n'x.service.d' .service\n";
        assert_eq!(parse_checkservices(s), vec!["cups.service"]);
    }

    #[test]
    fn kernel_reboot_for_odd_releases() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("a")).unwrap();
        // An empty release would check modules_root itself; a "/" escapes it.
        assert!(kernel_reboot_needed(t.path(), ""));
        assert!(kernel_reboot_needed(t.path(), "../tmp"));
        assert!(kernel_reboot_needed(t.path(), "a/"));
        assert!(!kernel_reboot_needed(t.path(), "a"));
    }

    #[test]
    fn paccache_dry() {
        let r =
            parse_paccache_dry("==> finished dry run: 5 candidates (disk space saved: 500.62 MiB)");
        assert_eq!(r.candidates, 5);
        assert_eq!(r.bytes, (500.62 * 1048576.0) as u64);
        assert_eq!(
            parse_paccache_dry("==> no candidate packages found for pruning"),
            CacheDry::default()
        );
        assert_eq!(parse_paccache_dry("garbage"), CacheDry::default());
    }

    #[test]
    fn kernel_reboot() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("6.18.65-1-cachyos-lts")).unwrap();
        assert!(kernel_reboot_needed(t.path(), "7.3.6-3-cachyos"));
        assert!(!kernel_reboot_needed(t.path(), "6.18.65-1-cachyos-lts"));
    }
}
