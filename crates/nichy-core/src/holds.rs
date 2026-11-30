use crate::paths::Paths;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holds {
    #[serde(default)]
    pub held: BTreeSet<String>,
}

impl Holds {
    fn file(p: &Paths) -> std::path::PathBuf {
        p.config_dir.join("holds.toml")
    }

    /// A missing file is an empty hold list; a corrupt one is an error (never reset).
    pub fn load(p: &Paths) -> anyhow::Result<Self> {
        let f = Self::file(p);
        match std::fs::read_to_string(&f) {
            Ok(text) => toml::from_str(&text)
                .with_context(|| format!("parsing {}", f.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", f.display())),
        }
    }

    /// Atomic write: temp file in the same dir, then rename.
    pub fn save(&self, p: &Paths) -> anyhow::Result<()> {
        std::fs::create_dir_all(&p.config_dir)
            .with_context(|| format!("creating {}", p.config_dir.display()))?;
        let f = Self::file(p);
        let tmp = f.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string(self)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &f).with_context(|| format!("replacing {}", f.display()))?;
        Ok(())
    }

    /// Returns true if the package is now held.
    pub fn toggle(&mut self, name: &str) -> bool {
        if self.held.remove(name) {
            false
        } else {
            self.held.insert(name.to_string());
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_empty() {
        let d = tempfile::tempdir().unwrap();
        let h = Holds::load(&Paths::in_dir(d.path())).unwrap();
        assert!(h.held.is_empty());
    }

    #[test]
    fn toggle_save_load_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        let mut h = Holds::load(&p).unwrap();
        assert!(h.toggle("mesa"));
        h.save(&p).unwrap();
        let mut h2 = Holds::load(&p).unwrap();
        assert!(h2.held.contains("mesa"));
        assert!(!h2.toggle("mesa"));
        h2.save(&p).unwrap();
        assert!(Holds::load(&p).unwrap().held.is_empty());
    }

    #[test]
    fn corrupt_file_is_an_error_not_a_reset() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::in_dir(d.path());
        std::fs::create_dir_all(&p.config_dir).unwrap();
        let f = p.config_dir.join("holds.toml");
        std::fs::write(&f, "held = 3").unwrap();
        assert!(Holds::load(&p).is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "held = 3");
    }
}
