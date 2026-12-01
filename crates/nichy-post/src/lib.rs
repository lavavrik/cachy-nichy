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
    format!("Refusing to replace {original}: it holds your user accounts. Use m to merge it.")
}

/// Why Replace (and the backup before a merge) is refused for a symlinked original: a
/// rename would replace the link itself, and a merge would edit through it (the helper's
/// error and the TUI's toast).
pub fn symlink_refusal(original: &str) -> String {
    format!(
        "Refusing to replace {original}: it's a symlink. Delete the .pacnew to keep yours, or edit the file it points to."
    )
}

/// The helper's Info log line when Replace found no original: the `.pacnew` was moved
/// into place and nothing was backed up, so there is nothing to undo. The TUI matches it
/// exactly to leave the file unmarked.
pub fn placed_without_backup(pacnew: &str, original: &str) -> String {
    format!("Put {pacnew} in place as {original} (there was no file to back up).")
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignUpdate {
    pub name: String,
    pub old: String,
    pub new: String,
}

/// Parses `paru -Qua` output (`name old -> new`), dropping `[ignored]` and malformed lines.
pub fn parse_paru_qua(stdout: &str) -> Vec<ForeignUpdate> {
    stdout
        .lines()
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            if t.last() == Some(&"[ignored]") {
                return None;
            }
            match t.as_slice() {
                [name, old, "->", new] => Some(ForeignUpdate {
                    name: (*name).into(),
                    old: (*old).into(),
                    new: (*new).into(),
                }),
                _ => None,
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatpakUpdate {
    pub app: String,
    pub branch: String,
    pub origin: String,
    pub old: String,
    pub new: String,
    pub installation: String,
}

/// One pattern per non-empty line of `flatpak mask`.
pub fn parse_flatpak_mask(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// Glob match where `*` matches any run of characters.
fn glob_match(pat: &str, text: &str) -> bool {
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) {
        return false;
    }
    let mut rest = &text[first.len()..];
    for p in &parts[1..parts.len() - 1] {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

pub fn parse_flatpak_updates(remote_ls: &str, list: &str, masks: &[String]) -> Vec<FlatpakUpdate> {
    let installed: Vec<Vec<&str>> = list.lines().map(|l| l.split('\t').collect()).collect();
    remote_ls
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let app = f.first().copied().unwrap_or("").trim();
            if app.is_empty() || f.len() < 3 {
                return None;
            }
            if masks.iter().any(|m| glob_match(m, app)) {
                return None;
            }
            let branch = f[2].trim();
            let origin = f.get(3).copied().unwrap_or("").trim();
            let inst = installed
                .iter()
                .find(|i| i.len() >= 3 && i[0].trim() == app && i[2].trim() == branch);
            let old_v = inst.map_or("", |i| i[1].trim());
            let pick = |v: &str| if v.is_empty() { branch } else { v }.to_string();
            Some(FlatpakUpdate {
                app: app.into(),
                branch: branch.into(),
                origin: origin.into(),
                old: if inst.is_some() {
                    pick(old_v)
                } else {
                    String::new()
                },
                new: pick(f[1].trim()),
                installation: inst
                    .and_then(|i| i.get(3))
                    .map_or(String::new(), |s| s.trim().to_string()),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AurLine {
    Building(String),
    Built(String),
    Installing(String),
    Other,
}

pub fn parse_paru_line(line: &str) -> AurLine {
    let l = line.trim();
    let name = |rest: &str| rest.split_whitespace().next().map(String::from);
    if let Some(r) = l.strip_prefix("==> Making package:") {
        return name(r).map_or(AurLine::Other, AurLine::Building);
    }
    if let Some(r) = l.strip_prefix("==> Finished making:") {
        return name(r).map_or(AurLine::Other, AurLine::Built);
    }
    if let Some(r) = l.strip_prefix('(')
        && let Some((prog, rest)) = r.split_once(')')
        && let Some((i, n)) = prog.split_once('/')
        && i.chars().all(|c| c.is_ascii_digit())
        && n.chars().all(|c| c.is_ascii_digit())
        && !i.is_empty()
        && !n.is_empty()
    {
        let rest = rest.trim_start();
        for verb in ["installing ", "upgrading "] {
            if let Some(r) = rest.strip_prefix(verb) {
                return name(r).map_or(AurLine::Other, AurLine::Installing);
            }
        }
    }
    // Without a tty on stdout (paru's output is piped) pacman prints `<verb> <pkg>...`.
    for verb in ["installing ", "upgrading ", "reinstalling ", "downgrading "] {
        if let Some(r) = l.strip_prefix(verb)
            && let Some(pkg) = r.strip_suffix("...")
            && !pkg.is_empty()
            && !pkg.chars().any(char::is_whitespace)
        {
            return AurLine::Installing(pkg.into());
        }
    }
    AurLine::Other
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlatpakLine {
    /// The ref being updated: `app//branch` when the line names the branch, else the
    /// bare app id.
    Updating(String),
    Other,
}

/// Recognises flatpak's per-ref lines: `Updating org.x/<arch>/<branch>` and table rows
/// such as ` 1. [✓] org.x <branch> ...` or ` 1.     org.x <branch> ...`.
pub fn parse_flatpak_line(line: &str) -> FlatpakLine {
    let l = line.trim();
    let is_app = |s: &str| {
        s.contains('.')
            && !s.starts_with('.')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    // A table's Op column holds one letter (i/u/r); a branch is never that short.
    let is_branch = |s: &str| {
        s.len() > 1
            && !s.starts_with(['-', '.'])
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    let with_branch = |app: &str, branch: Option<&str>| match branch.filter(|b| is_branch(b)) {
        Some(b) => FlatpakLine::Updating(format!("{app}//{b}")),
        None => FlatpakLine::Updating(app.into()),
    };
    if let Some(r) = l.strip_prefix("Updating ")
        && let Some(t) = r.split_whitespace().next()
    {
        let parts: Vec<&str> = t.split('/').collect();
        if is_app(parts[0]) {
            return with_branch(parts[0], parts.get(2).copied());
        }
    }
    let digits = l.chars().take_while(char::is_ascii_digit).count();
    if digits > 0
        && let Some(r) = l[digits..].strip_prefix('.')
    {
        let mut toks = r.split_whitespace();
        let mut t = toks.next();
        if t.is_some_and(|x| x.starts_with('[') && x.ends_with(']')) {
            t = toks.next();
        }
        if let Some(t) = t
            && is_app(t)
        {
            return with_branch(t, toks.next());
        }
    }
    FlatpakLine::Other
}

/// The program named by a `Generated by <program>` header in the first 5 lines, without
/// trailing `#`, `*`, `-`, `=`, `.` or whitespace.
fn generated_by(text: &str) -> Option<String> {
    const MARK: &str = "generated by";
    for line in text.lines().take(5) {
        let lower = line.to_ascii_lowercase();
        if let Some(i) = lower.find(MARK) {
            // ASCII lowercasing keeps byte offsets identical.
            // Trailing decoration (`#####`, `-*-`, `===`, a full stop) isn't part of it.
            let rest = line[i + MARK.len()..]
                .trim_end_matches(|c: char| c.is_whitespace() || "#*-=.".contains(c))
                .trim();
            return Some(rest.to_string());
        }
    }
    None
}

fn active_servers(text: &str) -> usize {
    text.lines()
        .filter(|l| {
            l.trim_start()
                .strip_prefix("Server")
                .is_some_and(|r| r.trim_start().starts_with('='))
        })
        .count()
}

/// Section names `[x]` (whole line), without `options`, in file order.
fn conf_sections(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|l| {
            let (inner, after) = l.trim().strip_prefix('[')?.split_once(']')?;
            let after = after.trim();
            if !(after.is_empty() || after.starts_with('#')) {
                return None;
            }
            (!inner.is_empty() && !inner.contains(']') && inner != "options").then_some(inner)
        })
        .collect()
}

/// Why replacing `original` with its `.pacnew` would break the system, if it would.
/// `original` is the file's path, `current` its contents, `new` the `.pacnew` contents.
pub fn replace_risk(original: &str, current: &str, new: &str) -> Option<String> {
    if let Some(program) = generated_by(current) {
        let program = if program.is_empty() {
            "another program"
        } else {
            program.as_str()
        };
        return Some(format!("it is generated by {program}"));
    }
    let name = original.strip_prefix("/etc/pacman.d/");
    if name.is_some_and(|n| n.contains("mirrorlist"))
        && active_servers(current) >= 1
        && active_servers(new) == 0
    {
        return Some(
            "the new version has no active servers, so its repositories would have no mirrors"
                .to_string(),
        );
    }
    if original == "/etc/pacman.conf" {
        let kept = conf_sections(new);
        let mut missing: Vec<&str> = Vec::new();
        for s in conf_sections(current) {
            if !kept.contains(&s) && !missing.contains(&s) {
                missing.push(s);
            }
        }
        if !missing.is_empty() {
            return Some(format!(
                "the new version drops these repositories: {}",
                missing.join(", ")
            ));
        }
    }
    None
}

/// The list's suggestion for a `.pacnew`.
pub fn pacnew_suggestion(original: &str, current: &str, new: &str) -> String {
    match replace_risk(original, current, new) {
        Some(reason) => format!("keep yours: {reason}"),
        None => "review the diff".to_string(),
    }
}

/// Display-manager packages, used when the installed one can't be looked up.
const DM_PACKAGES: &[&str] = &[
    "sddm",
    "gdm",
    "lightdm",
    "plasma-login",
    "greetd",
    "ly",
    "lxdm",
    "slim",
    "xorg-xdm",
    "nodm",
    "lemurs",
];

/// Packages the cleanup view never removes. `display_manager` is the package owning the
/// enabled `display-manager.service`; without it the fixed display-manager list applies.
pub fn is_protected(name: &str, display_manager: Option<&str>) -> bool {
    const EXACT: &[&str] = &[
        "base",
        "amd-ucode",
        "intel-ucode",
        "mkinitcpio",
        "grub",
        "snapper",
        "snap-pac",
        "networkmanager",
        "iwd",
        "wpa_supplicant",
        "wireplumber",
        "sudo",
        "paru",
        "cachyos-settings",
        "cachyos-keyring",
        "cachyos-mirrorlist",
        "cachyos-hooks",
        "systemd",
    ];
    const PREFIXES: &[&str] = &[
        "linux",
        "limine",
        "bluez",
        "pipewire",
        "pacman",
        "systemd-boot",
    ];
    EXACT.contains(&name)
        || PREFIXES.iter().any(|p| name.starts_with(p))
        || name.ends_with("-firmware")
        || (name.starts_with("cachyos-") && name.ends_with("-mirrorlist"))
        || match display_manager {
            Some(dm) => name == dm,
            None => DM_PACKAGES.contains(&name),
        }
}

/// Why a removal is refused when its plan contains a protected package.
pub fn protected_refusal(pkg: &str) -> String {
    format!("Refusing to remove {pkg}: it's part of the protected system set.")
}

/// Whether `name` matches one of pacman.conf's `HoldPkg` entries. pacman matches them
/// with fnmatch; package names have no `/` or `[`, so `*` and `?` are enough.
pub fn is_held_pkg(name: &str, hold: &[String]) -> bool {
    // Iterative, backtracking only to the last star: linear-ish, never exponential.
    fn glob(p: &[u8], n: &[u8]) -> bool {
        let (mut pi, mut ni) = (0, 0);
        // Position just after the last star, and the name position it was tried at.
        let mut star: Option<(usize, usize)> = None;
        while ni < n.len() {
            match p.get(pi) {
                Some(b'*') => {
                    pi += 1;
                    star = Some((pi, ni));
                }
                Some(&c) if c == b'?' || c == n[ni] => {
                    pi += 1;
                    ni += 1;
                }
                _ => match star {
                    // Let the last star take one more character and retry from there.
                    Some((sp, sn)) => {
                        pi = sp;
                        ni = sn + 1;
                        star = Some((sp, sn + 1));
                    }
                    None => return false,
                },
            }
        }
        p[pi..].iter().all(|&c| c == b'*')
    }
    hold.iter().any(|h| glob(h.as_bytes(), name.as_bytes()))
}

/// Why a removal is refused when its plan contains a pacman.conf `HoldPkg` entry.
pub fn hold_pkg_refusal(pkg: &str) -> String {
    format!("Refusing to remove {pkg}: pacman.conf lists it in HoldPkg.")
}

/// Why marking a pacman.conf `HoldPkg` entry as a dependency is refused.
pub fn hold_pkg_reason_refusal(pkg: &str) -> String {
    format!("Refusing to change {pkg}: pacman.conf lists it in HoldPkg.")
}

/// Package names from the TUI end up in the root helper's log lines: refuse any with a
/// control character or whitespace before using them at all.
pub fn check_package_names(names: &[String]) -> Result<(), String> {
    match names
        .iter()
        .find(|n| n.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        Some(bad) => Err(format!(
            "Refusing: {} isn't a valid package name.",
            bad.escape_debug()
        )),
        None => Ok(()),
    }
}

/// Why marking a protected package as a dependency is refused (it would then show up as
/// something the cleanup view can remove).
pub fn protected_reason_refusal(pkg: &str) -> String {
    format!("Refusing to change {pkg}: it's part of the protected system set.")
}

/// The ids from `flatpak uninstall --unused` output: the numbered table rows
/// (`^\s*\d+\.\s+(\S+)`). `Nothing unused to uninstall` has none.
pub fn parse_flatpak_unused(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start();
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let rest = rest[digits..].strip_prefix('.')?;
            if digits == 0 || !rest.starts_with(char::is_whitespace) {
                return None;
            }
            rest.split_whitespace().next().map(str::to_string)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn hold_pkg_globs_like_pacman() {
        let hold = vec!["glibc".to_string(), "linux*".to_string(), "a?c".to_string()];
        for n in ["glibc", "linux", "linux-zen", "abc"] {
            assert!(is_held_pkg(n, &hold), "{n}");
        }
        for n in ["glibc2", "xlinux", "ac", "abcd"] {
            assert!(!is_held_pkg(n, &hold), "{n}");
        }
        assert!(!is_held_pkg("x", &[]));
        // `?` still matches exactly one character, also next to a star.
        let hold = ["*-?z".to_string(), "?*".to_string()];
        assert!(is_held_pkg("a-bz", &hold[..1]));
        assert!(!is_held_pkg("a-z", &hold[..1]));
        assert!(is_held_pkg("q", &hold[1..]));
        assert!(!is_held_pkg("", &hold[1..]));
    }

    #[test]
    fn hold_pkg_glob_is_not_exponential() {
        // Many stars against a long name that almost matches: recursive backtracking
        // takes exponential time here.
        let hold = vec![format!("{}b", "*a".repeat(16))];
        let name = "a".repeat(200);
        let t = std::time::Instant::now();
        assert!(!is_held_pkg(&name, &hold));
        assert!(
            t.elapsed() < std::time::Duration::from_millis(100),
            "{:?}",
            t.elapsed()
        );
        assert!(is_held_pkg(&format!("{name}b"), &hold));
    }

    use super::*;

    #[test]
    fn protected_names() {
        for n in [
            "base",
            "amd-ucode",
            "intel-ucode",
            "mkinitcpio",
            "grub",
            "snapper",
            "snap-pac",
            "networkmanager",
            "iwd",
            "wpa_supplicant",
            "wireplumber",
            "sudo",
            "paru",
            "cachyos-settings",
            "cachyos-keyring",
            "cachyos-mirrorlist",
            "cachyos-hooks",
            "systemd",
        ] {
            assert!(is_protected(n, None), "{n}");
        }
        for n in [
            "linux-cachyos",
            "linux",
            "limine-snapper-sync",
            "bluez-utils",
            "pipewire-pulse",
            "pacman-contrib",
            "systemd-boot-friend",
            "linux-firmware",
            "amd-firmware",
            "cachyos-v3-mirrorlist",
            "cachyos-rate-mirrors-mirrorlist",
            // documented: the `linux` prefix also covers this unrelated package
            "linuxqq",
        ] {
            assert!(is_protected(n, None), "{n}");
        }
        for n in [
            "libx11",
            "firmware-manager",
            "firefox",
            "cachyos-foo",
            "mirrorlist",
        ] {
            assert!(!is_protected(n, None), "{n}");
        }
    }

    #[test]
    fn display_manager_param() {
        assert!(is_protected("sddm", Some("sddm")));
        assert!(is_protected("sddm", None));
        assert!(is_protected("ly", None));
        assert!(is_protected("gdm", Some("gdm")));
        assert!(!is_protected("firefox", Some("sddm")));
    }

    #[test]
    fn protected_refusal_text() {
        assert_eq!(
            protected_refusal("sudo"),
            "Refusing to remove sudo: it's part of the protected system set."
        );
    }

    #[test]
    fn flatpak_unused_parsing() {
        let out = "Info: runtime org.x.Platform branch 23.08 is end-of-life\n\n        ID                          Branch   Op\n 1.     org.x.Platform              23.08    r\n 2.     org.y.Locale  \t       stable   r\n\nProceed with these changes to the system installation? [Y/n]: ";
        assert_eq!(
            parse_flatpak_unused(out),
            vec!["org.x.Platform", "org.y.Locale"]
        );
        assert!(parse_flatpak_unused("Nothing unused to uninstall\n").is_empty());
        assert!(parse_flatpak_unused("garbage\n1 no dot\nx. y\n").is_empty());
        assert!(parse_flatpak_unused("").is_empty());
    }

    #[test]
    fn section_header_with_trailing_comment_counts() {
        let cur = "[options]\n[cachyos] # x\nInclude = a\n";
        let new = "[options]\n";
        assert_eq!(
            replace_risk("/etc/pacman.conf", cur, new).as_deref(),
            Some("the new version drops these repositories: cachyos")
        );
        assert_eq!(replace_risk("/etc/pacman.conf", cur, cur), None);
    }

    #[test]
    fn duplicate_sections_are_listed_once() {
        let cur = "[a]\n[b]\n[a]\n";
        assert_eq!(
            replace_risk("/etc/pacman.conf", cur, "").as_deref(),
            Some("the new version drops these repositories: a, b")
        );
    }

    #[test]
    fn generated_by_trims_trailing_decoration() {
        assert_eq!(
            generated_by("# Generated by Reflector #####\n").as_deref(),
            Some("Reflector")
        );
        assert_eq!(
            generated_by("## Generated by foo -*= . \n").as_deref(),
            Some("foo")
        );
        assert_eq!(generated_by("# Generated by ####\n").as_deref(), Some(""));
    }

    #[test]
    fn generated_by_without_a_program_name() {
        assert_eq!(
            replace_risk("/etc/x", "# Generated by\n", "").as_deref(),
            Some("it is generated by another program")
        );
    }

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
            "Refusing to replace /etc/shadow: it holds your user accounts. Use m to merge it."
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

    #[test]
    fn paru_qua() {
        let r = parse_paru_qua(
            "  nct6687d-dkms-git r123-1 -> r130-1\nfoo 1-1 -> 2-1 [ignored]\njunk\n",
        );
        assert_eq!(
            r,
            vec![ForeignUpdate {
                name: "nct6687d-dkms-git".into(),
                old: "r123-1".into(),
                new: "r130-1".into()
            }]
        );
    }

    #[test]
    fn flatpak_join_and_masks() {
        let remote = "org.freedesktop.Platform\tfreedesktop-sdk-26.08.5\t26.08\tflathub\n\
org.freedesktop.Platform.VAAPI.nvidia\t\t26.08\tflathub\n\
com.discordapp.Discord\t1.0.172\tstable\tflathub\n\
org.gtk.Gtk3theme.Adwaita\t3.22\t3.22\tflathub\n";
        let list = "org.freedesktop.Platform\tfreedesktop-sdk-26.08.4\t26.08\tsystem\n\
org.freedesktop.Platform.VAAPI.nvidia\t\t26.08\tsystem\n";
        let r = parse_flatpak_updates(
            remote,
            list,
            &[
                "org.gtk.*".to_string(),
                "com.discordapp.Discord".to_string(),
            ],
        );
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].old, "freedesktop-sdk-26.08.4");
        assert_eq!(r[0].new, "freedesktop-sdk-26.08.5");
        assert_eq!(r[0].installation, "system");
        assert_eq!(r[0].origin, "flathub");
        assert_eq!((r[1].old.as_str(), r[1].new.as_str()), ("26.08", "26.08"));
        let r = parse_flatpak_updates(remote, "", &[]);
        assert_eq!(r[2].old, "");
        assert_eq!(r[2].new, "1.0.172");
        assert_eq!(parse_flatpak_mask("a.b*\n\n  c.d \n"), vec!["a.b*", "c.d"]);
    }

    #[test]
    fn paru_lines() {
        use AurLine::*;
        assert_eq!(
            parse_paru_line("==> Making package: foo-git r1-1 (Mon 01 Jan)"),
            Building("foo-git".into())
        );
        assert_eq!(
            parse_paru_line("==> Finished making: foo-git r1-1 (Mon 01 Jan)"),
            Built("foo-git".into())
        );
        assert_eq!(
            parse_paru_line("(1/2) installing foo-git"),
            Installing("foo-git".into())
        );
        assert_eq!(
            parse_paru_line("(2/2) upgrading bar"),
            Installing("bar".into())
        );
        assert_eq!(parse_paru_line("(1/2) checking keys"), Other);
        assert_eq!(parse_paru_line("hello"), Other);
    }

    /// pacman without a tty on stdout (paru's output is piped): `<verb> <pkg>...`.
    #[test]
    fn paru_lines_without_a_tty() {
        use AurLine::*;
        for verb in ["installing", "upgrading", "reinstalling", "downgrading"] {
            assert_eq!(
                parse_paru_line(&format!("{verb} foo-git...")),
                Installing("foo-git".into()),
                "{verb}"
            );
        }
        assert_eq!(parse_paru_line("upgrading foo"), Other);
        assert_eq!(parse_paru_line("upgrading ..."), Other);
        assert_eq!(parse_paru_line("upgrading foo bar..."), Other);
        assert_eq!(parse_paru_line("removing foo..."), Other);
    }

    #[test]
    fn flatpak_lines() {
        use FlatpakLine::*;
        // The branch is part of the line: the ref is `app//branch`.
        assert_eq!(
            parse_flatpak_line(" 1. [✓] org.freedesktop.Platform 26.08"),
            Updating("org.freedesktop.Platform//26.08".into())
        );
        assert_eq!(
            parse_flatpak_line(" 2.     com.x.App  stable  u  flathub"),
            Updating("com.x.App//stable".into())
        );
        assert_eq!(
            parse_flatpak_line("Updating org.x.App/x86_64/stable"),
            Updating("org.x.App//stable".into())
        );
        // Without a branch on the line: the bare app id.
        assert_eq!(
            parse_flatpak_line("Updating org.x.App"),
            Updating("org.x.App".into())
        );
        assert_eq!(
            parse_flatpak_line(" 3. org.x.App"),
            Updating("org.x.App".into())
        );
        // A one-letter op is not a branch.
        assert_eq!(
            parse_flatpak_line(" 4. org.x.App u flathub"),
            Updating("org.x.App".into())
        );
        assert_eq!(parse_flatpak_line("Installing… 50%"), Other);
        assert_eq!(
            parse_flatpak_line("Proceed with these changes? [Y/n]:"),
            Other
        );
        assert_eq!(parse_flatpak_line("1. nodots"), Other);
    }

    const MIRROR_REASON: &str =
        "the new version has no active servers, so its repositories would have no mirrors";

    #[test]
    fn generated_resolv_conf() {
        let cur = "# Generated by NetworkManager\nnameserver 127.0.0.53\n";
        let new = "# Resolver configuration file.\n# See resolv.conf(5) for details.\n";
        assert_eq!(
            replace_risk("/etc/resolv.conf", cur, new).as_deref(),
            Some("it is generated by NetworkManager")
        );
        let cur2 = "# generated by resolvconf.\nnameserver 1.1.1.1\n";
        assert_eq!(
            replace_risk("/etc/resolv.conf", cur2, new).as_deref(),
            Some("it is generated by resolvconf")
        );
        // Only the first 5 lines count.
        let late = "a\nb\nc\nd\ne\n# Generated by X\n";
        assert_eq!(replace_risk("/etc/foo", late, "x"), None);
    }

    #[test]
    fn mirrorlist_without_servers() {
        let cur = "## Germany\nServer = https://a.example/$repo/os/$arch\n  Server=https://b.example/$repo\nServer = https://c.example/$repo\n";
        let new = "#Server = https://a.example/$repo/os/$arch\n#Server = https://b.example/$repo\n";
        let o = "/etc/pacman.d/mirrorlist";
        assert_eq!(replace_risk(o, cur, new).as_deref(), Some(MIRROR_REASON));
        assert_eq!(
            replace_risk("/etc/pacman.d/cachyos-v3-mirrorlist", cur, new).as_deref(),
            Some(MIRROR_REASON)
        );
        let new_ok = "Server = https://z.example/$repo\n#Server = https://a.example\n";
        assert_eq!(replace_risk(o, cur, new_ok), None);
        // Current has none: nothing to lose.
        assert_eq!(replace_risk(o, new, new), None);
        // Not under /etc/pacman.d.
        assert_eq!(replace_risk("/etc/other/mirrorlist", cur, new), None);
    }

    #[test]
    fn pacman_conf_drops_repos() {
        let cur = "[options]\nHoldPkg = pacman\n[cachyos-znver4]\nInclude = x\n[cachyos-core-znver4]\n[cachyos-extra-znver4]\n[cachyos]\n[core]\n[extra]\n[multilib]\n";
        let new = "[options]\n[core]\n[extra]\n#[multilib]\n#Include = y\n";
        assert_eq!(
            replace_risk("/etc/pacman.conf", cur, new).as_deref(),
            Some(
                "the new version drops these repositories: cachyos-znver4, cachyos-core-znver4, cachyos-extra-znver4, cachyos, multilib"
            )
        );
        assert_eq!(replace_risk("/etc/other.conf", cur, new), None);
        assert_eq!(replace_risk("/etc/pacman.conf", new, cur), None);
    }

    #[test]
    fn identical_is_not_risky() {
        for o in ["/etc/pacman.conf", "/etc/pacman.d/mirrorlist", "/etc/hosts"] {
            let t = "[options]\n[core]\nServer = https://a\n";
            assert_eq!(replace_risk(o, t, t), None, "{o}");
        }
    }

    #[test]
    fn suggestion_texts() {
        let cur = "# Generated by NetworkManager\nnameserver 1.1.1.1\n";
        assert_eq!(
            pacnew_suggestion("/etc/resolv.conf", cur, "x\n"),
            "keep yours: it is generated by NetworkManager"
        );
        assert_eq!(
            pacnew_suggestion("/etc/hosts", "a\n", "b\n"),
            "review the diff"
        );
    }
}
