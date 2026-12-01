use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use alpm::Alpm;
use anyhow::{Context, Result, anyhow};

use crate::handle::{ConfPaths, open};
use crate::info::{PkgInfo, local_info};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub name: String,
    pub old: String,
    pub new: String,
    pub repo: String,
    pub download_size: u64,
    pub info: PkgInfo,
    pub held: bool,
}

/// checkupdates-style: sync all repos into `tmp/db` (never the real DBPath) as a normal user.
///
/// The caller must keep `tmp` alive: after a timeout the background sync thread may still be
/// using it.
pub fn sync_temp(conf: &Path, tmp: &Path, timeout: Duration) -> Result<PathBuf> {
    let (_, pconf) = open(&ConfPaths {
        conf: conf.to_path_buf(),
        dbpath_override: None,
    })?;
    let real = PathBuf::from(&pconf.db_path);
    let db = tmp.join("db");
    let sync = db.join("sync");
    std::fs::create_dir_all(&sync).with_context(|| format!("creating {}", sync.display()))?;
    let local = db.join("local");
    if std::fs::symlink_metadata(&local).is_err() {
        std::os::unix::fs::symlink(real.join("local"), &local).context("linking local db")?;
    }
    // Do not seed from the real sync dir: a copied .db without a matching .sig makes
    // libalpm skip the download (not modified) and then fail signature verification.
    let conf = conf.to_path_buf();
    let dbp = db.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = (|| -> Result<()> {
            let (mut alpm, _) = open(&ConfPaths {
                conf,
                dbpath_override: Some(dbp),
            })?;
            // Unprivileged: libalpm cannot drop to DownloadUser, so disable the sandbox.
            alpm.set_sandbox_user(None::<String>)
                .context("disabling sandbox user")?;
            alpm.set_disable_sandbox_filesystem(true);
            alpm.set_disable_sandbox_syscalls(true);
            let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let l2 = log.clone();
            alpm.set_log_cb(
                l2,
                |level, msg, l: &mut std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
                    if level.intersects(alpm::LogLevel::ERROR | alpm::LogLevel::WARNING) {
                        l.lock().unwrap().push(msg.trim().to_string());
                    }
                },
            );
            let res = alpm.syncdbs_mut().update(false);
            res.map_err(|e| {
                let detail = log.lock().unwrap().join("; ");
                if detail.is_empty() {
                    anyhow!("syncing databases: {e}")
                } else {
                    anyhow!("syncing databases: {e} ({detail})")
                }
            })?;
            Ok(())
        })();
        let _ = tx.send(r);
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => r.map(|()| db),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(anyhow!("timed out after {}s", timeout.as_secs()))
        }
        Err(_) => Err(anyhow!("sync thread died")),
    }
}

/// Every installed package with a newer version in the sync dbs, sorted by name.
pub fn compute(alpm: &Alpm, held: &BTreeSet<String>) -> Vec<Update> {
    let mut v: Vec<Update> = alpm
        .localdb()
        .pkgs()
        .iter()
        .filter_map(|p| {
            let n = p.sync_new_version(alpm.syncdbs())?;
            Some(Update {
                name: p.name().to_string(),
                old: p.version().to_string(),
                new: n.version().to_string(),
                repo: n.db().map(|d| d.name().to_string()).unwrap_or_default(),
                download_size: n.download_size().max(0) as u64,
                info: local_info(alpm, p.name())?,
                held: held.contains(p.name()),
            })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}
