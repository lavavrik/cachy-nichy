//! Post-update summary model: which follow-up items apply and what state each is in.

use nichy_core::post::{PostFacts, is_network_unit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// paru failed: finish the AUR packages in the terminal.
    RunParu,
    Reboot,
    Services,
    Pacnew,
    Cache,
    Orphans,
    ModulesHook,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemState {
    Pending,
    Busy,
    Done(String),
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct PostState {
    pub facts: Option<PostFacts>,
    pub services: Option<Vec<String>>,
    pub service_results: Vec<(String, bool, String)>,
    pub items: Vec<(ItemKind, ItemState)>,
    pub sel: usize,
    /// The AUR packages to finish with paru in the terminal, after paru failed.
    pub run_paru: Option<Vec<String>>,
    /// The suggested action per `.pacnew` path.
    pub pacnew_suggest: std::collections::BTreeMap<String, String>,
    /// Originals changed in this session, which `u` can restore.
    pub changed_this_session: std::collections::BTreeSet<String>,
}

impl PostState {
    /// Services that are safe to restart: everything but network and Bluetooth units.
    pub fn restartable(&self) -> Vec<String> {
        self.services
            .iter()
            .flatten()
            .filter(|u| !is_network_unit(u))
            .cloned()
            .collect()
    }

    /// Network and Bluetooth units, which only pick up the update on reboot.
    pub fn after_reboot(&self) -> Vec<String> {
        self.services
            .iter()
            .flatten()
            .filter(|u| is_network_unit(u))
            .cloned()
            .collect()
    }

    /// Recomputes the applicable items in display order, keeping each one's state.
    pub fn rebuild_items(&mut self) {
        let mut kinds = Vec::new();
        if self.run_paru.as_ref().is_some_and(|p| !p.is_empty()) {
            kinds.push(ItemKind::RunParu);
        }
        if let Some(f) = &self.facts
            && f.kernel_reboot
        {
            kinds.push(ItemKind::Reboot);
        }
        // Kept while it shows restart results, even once no service uses old files.
        if !self.restartable().is_empty()
            || !self.after_reboot().is_empty()
            || !self.service_results.is_empty()
        {
            kinds.push(ItemKind::Services);
        }
        if let Some(f) = &self.facts {
            if f.pacnew.as_ref().map_or(true, |p| !p.is_empty())
                || !self.changed_this_session.is_empty()
            {
                kinds.push(ItemKind::Pacnew);
            }
            if f.cache.as_ref().map_or(true, |c| c.candidates > 0) {
                kinds.push(ItemKind::Cache);
            }
            if !f.new_orphans.is_empty() {
                kinds.push(ItemKind::Orphans);
            }
            if f.kernel_reboot && !f.hook_installed {
                kinds.push(ItemKind::ModulesHook);
            }
        }
        let selected = self.items.get(self.sel).map(|(k, _)| *k);
        let old = std::mem::take(&mut self.items);
        self.items = kinds
            .into_iter()
            .map(|k| {
                let st = old
                    .iter()
                    .find(|(ok, _)| *ok == k)
                    .map_or(ItemState::Pending, |(_, s)| s.clone());
                (k, st)
            })
            .collect();
        if let Some(i) = selected.and_then(|k| self.items.iter().position(|(ik, _)| *ik == k)) {
            self.sel = i;
        }
        self.sel = self.sel.min(self.items.len().saturating_sub(1));
    }

    pub fn set_state(&mut self, kind: ItemKind, st: ItemState) {
        if let Some((_, s)) = self.items.iter_mut().find(|(k, _)| *k == kind) {
            *s = st;
        }
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use nichy_core::post::CacheDry;

    fn facts() -> PostFacts {
        PostFacts {
            kernel_reboot: false,
            hook_installed: true,
            pacnew: Ok(vec![]),
            cache: Ok(CacheDry::default()),
            new_orphans: vec![],
        }
    }

    fn kinds(p: &PostState) -> Vec<ItemKind> {
        p.items.iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn items_follow_facts_in_order() {
        let mut p = PostState::default();
        p.facts = Some(PostFacts {
            kernel_reboot: true,
            hook_installed: false,
            pacnew: Ok(vec!["/etc/a.pacnew".into()]),
            cache: Ok(CacheDry {
                candidates: 4,
                bytes: 10,
            }),
            new_orphans: vec!["x".into()],
        });
        p.services = Some(vec!["sshd.service".into()]);
        p.rebuild_items();
        assert_eq!(
            kinds(&p),
            vec![
                ItemKind::Reboot,
                ItemKind::Services,
                ItemKind::Pacnew,
                ItemKind::Cache,
                ItemKind::Orphans,
                ItemKind::ModulesHook
            ]
        );
        // Nothing applies: nothing listed. Errors still show.
        let mut q = PostState::default();
        q.facts = Some(facts());
        q.rebuild_items();
        assert!(q.items.is_empty());
        let mut f = facts();
        f.pacnew = Err("boom".into());
        f.cache = Err("boom".into());
        q.facts = Some(f);
        q.rebuild_items();
        assert_eq!(kinds(&q), vec![ItemKind::Pacnew, ItemKind::Cache]);
    }

    #[test]
    fn rebuild_keeps_states() {
        let mut p = PostState::default();
        let mut f = facts();
        f.new_orphans = vec!["x".into()];
        p.facts = Some(f);
        p.rebuild_items();
        p.set_state(ItemKind::Orphans, ItemState::Done("ok".into()));
        p.rebuild_items();
        assert_eq!(p.items[0].1, ItemState::Done("ok".into()));
    }

    #[test]
    fn selection_follows_the_item() {
        let mut p = PostState::default();
        let mut f = facts();
        f.kernel_reboot = true;
        f.new_orphans = vec!["x".into()];
        p.facts = Some(f);
        p.rebuild_items();
        p.sel = 1;
        assert_eq!(p.items[1].0, ItemKind::Orphans);
        let mut f = facts();
        f.new_orphans = vec!["x".into()];
        p.facts = Some(f);
        p.rebuild_items();
        assert_eq!(p.items[p.sel].0, ItemKind::Orphans);
    }

    #[test]
    fn network_units_never_restartable() {
        let mut p = PostState::default();
        p.services = Some(vec![
            "NetworkManager.service".into(),
            "sshd.service".into(),
            "bluetooth.service".into(),
        ]);
        assert_eq!(p.restartable(), vec!["sshd.service".to_string()]);
        assert_eq!(
            p.after_reboot(),
            vec![
                "NetworkManager.service".to_string(),
                "bluetooth.service".to_string()
            ]
        );
        // Only network units pending still yields a Services item.
        p.services = Some(vec!["iwd.service".into()]);
        p.facts = Some(facts());
        p.rebuild_items();
        assert_eq!(kinds(&p), vec![ItemKind::Services]);
    }
}
