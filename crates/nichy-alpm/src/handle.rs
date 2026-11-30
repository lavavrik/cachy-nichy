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
        ConfPaths { conf: PathBuf::from("/etc/pacman.conf"), dbpath_override: None }
    }
}

/// Parse the pacman config and build an alpm handle from it.
pub fn open(paths: &ConfPaths) -> Result<(alpm::Alpm, pacmanconf::Config)> {
    let mut conf = pacmanconf::Config::from_file(&paths.conf)
        .with_context(|| format!("parsing {}", paths.conf.display()))?;
    if let Some(p) = &paths.dbpath_override {
        conf.db_path = p.to_string_lossy().into_owned();
    }
    let alpm = alpm_utils::alpm_with_conf(&conf).context("initialising libalpm")?;
    Ok((alpm, conf))
}

pub fn libalpm_version() -> String {
    alpm::version().to_string()
}
