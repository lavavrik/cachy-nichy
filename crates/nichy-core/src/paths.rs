use std::path::{Path, PathBuf};

/// Locations of cachy-nichy's config and the state shared with `cachy-update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    /// `$XDG_CONFIG_HOME/arch-update/arch-update.conf` (read-only; cachy-update's config).
    pub arch_update_conf: PathBuf,
}

impl Paths {
    /// `$XDG_CONFIG_HOME/cachy-nichy` (default `~/.config/cachy-nichy`) and
    /// `$XDG_STATE_HOME/arch-update` (default `~/.local/state/arch-update`).
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let base = |var: &str, default: &[&str]| match std::env::var_os(var).map(PathBuf::from) {
            Some(p) if p.is_absolute() => p,
            _ => default.iter().fold(home.clone(), |a, s| a.join(s)),
        };
        let config_home = base("XDG_CONFIG_HOME", &[".config"]);
        Self {
            arch_update_conf: config_home.join("arch-update").join("arch-update.conf"),
            config_dir: config_home.join("cachy-nichy"),
            state_dir: base("XDG_STATE_HOME", &[".local", "state"]).join("arch-update"),
        }
    }

    /// For tests: `root/config/cachy-nichy` and `root/state/arch-update`.
    pub fn in_dir(root: &Path) -> Self {
        Self {
            config_dir: root.join("config").join("cachy-nichy"),
            state_dir: root.join("state").join("arch-update"),
            arch_update_conf: root
                .join("config")
                .join("arch-update")
                .join("arch-update.conf"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_dir_layout() {
        let p = Paths::in_dir(Path::new("/r"));
        assert_eq!(p.config_dir, Path::new("/r/config/cachy-nichy"));
        assert_eq!(p.state_dir, Path::new("/r/state/arch-update"));
    }
}
