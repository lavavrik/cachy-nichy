use std::path::PathBuf;

use anyhow::{Context, Result};

/// Where to read pacman configuration from.
#[derive(Debug, Clone)]
pub struct ConfPaths {
    pub conf: PathBuf,
    /// Replaces `DBPath` from the config (e.g. a private copy of the sync dbs).
    pub dbpath_override: Option<PathBuf>,
}

impl Default for ConfPaths {
    fn default() -> Self {
        ConfPaths {
            conf: PathBuf::from("/etc/pacman.conf"),
            dbpath_override: None,
        }
    }
}

/// Parse the pacman config and build an alpm handle from it.
pub fn open(paths: &ConfPaths) -> Result<(alpm::Alpm, pacmanconf::Config)> {
    let mut conf = pacmanconf::Config::from_file(&paths.conf)
        .with_context(|| format!("parsing {}", paths.conf.display()))?;
    if let Some(p) = &paths.dbpath_override {
        conf.db_path = p.to_string_lossy().into_owned();
    }
    let mut alpm = alpm_utils::alpm_with_conf(&conf).context("initialising libalpm")?;
    // alpm_utils replaces the hook dir list with pacman.conf's HookDir, which drops the
    // <root>/usr/share/libalpm/hooks/ that libalpm (and pacman) put first. Without it no
    // system hooks run (snap-pac, mkinitcpio, dkms, depmod...). Same order as pacman: the
    // system dir first, so HookDir entries override hooks of the same name.
    let sys_hooks = format!(
        "{}/usr/share/libalpm/hooks/",
        conf.root_dir.trim_end_matches('/')
    );
    let hookdirs: Vec<&str> = std::iter::once(sys_hooks.as_str())
        .chain(conf.hook_dir.iter().map(String::as_str))
        .collect();
    alpm.set_hookdirs(hookdirs.iter())
        .context("setting hook dirs")?;
    // alpm_utils does not apply IgnoreGroup either.
    alpm.set_ignoregroups(conf.ignore_group.iter())
        .context("setting IgnoreGroup")?;
    Ok((alpm, conf))
}

pub fn libalpm_version() -> String {
    alpm::version().to_string()
}
