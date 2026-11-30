//! libalpm questions <-> wire protocol questions.

use alpm::{AnyQuestion, Question as AQ};
use nichy_proto::{Answer, Question};

/// The question as the TUI sees it.
pub fn to_proto(q: &AnyQuestion) -> Question {
    match q.question() {
        AQ::InstallIgnorepkg(x) => Question::InstallIgnorepkg {
            pkg: x.pkg().name().to_string(),
        },
        AQ::Replace(x) => Question::Replace {
            old: x.oldpkg().name().to_string(),
            new: x.newpkg().name().to_string(),
            repo: x.newdb().name().to_string(),
        },
        AQ::Conflict(x) => {
            let c = x.conflict();
            Question::Conflict {
                pkg1: c.package1().name().to_string(),
                pkg2: c.package2().name().to_string(),
                reason: c.reason().to_string(),
            }
        }
        AQ::Corrupted(x) => Question::Corrupted {
            file: x.filepath().to_string(),
            reason: x.reason().to_string(),
        },
        AQ::ImportKey(x) => Question::ImportKey {
            fingerprint: x.fingerprint().to_string(),
            uid: x.uid().to_string(),
        },
        AQ::SelectProvider(x) => Question::SelectProvider {
            dep: x.depend().to_string(),
            providers: x.providers().iter().map(|p| p.name().to_string()).collect(),
        },
        AQ::RemovePkgs(x) => Question::RemovePkgs {
            pkgs: x.packages().iter().map(|p| p.name().to_string()).collect(),
        },
    }
}

/// The default answer for each question (the same table the TUI preselects). These are
/// pacman's own defaults except `InstallIgnorepkg`: pacman defaults to Yes there, but a
/// held package must stay held, so ours is No.
pub fn default_answer(q: &Question) -> Answer {
    match q {
        Question::InstallIgnorepkg { .. } => Answer::No,
        Question::Replace { .. } => Answer::Yes,
        Question::Conflict { .. } => Answer::No,
        Question::Corrupted { .. } => Answer::Yes,
        Question::ImportKey { .. } => Answer::Yes,
        Question::SelectProvider { .. } => Answer::Choice(0),
        Question::RemovePkgs { .. } => Answer::No,
    }
}

/// Writes the answer into libalpm's question. An answer of the wrong shape (a choice for
/// a yes/no question or the reverse, or an out-of-range choice) gets [`default_answer`].
pub fn apply(q: &mut AnyQuestion, a: &Answer) {
    let a = match (to_proto(q), a) {
        (Question::SelectProvider { providers, .. }, Answer::Choice(i)) if *i < providers.len() => {
            a.clone()
        }
        (p @ Question::SelectProvider { .. }, _) => default_answer(&p),
        (p, Answer::Choice(_)) => default_answer(&p),
        (_, a) => a.clone(),
    };
    let yes = matches!(a, Answer::Yes);
    match q.question() {
        AQ::InstallIgnorepkg(mut x) => x.set_install(yes),
        AQ::Replace(x) => x.set_replace(yes),
        AQ::Conflict(mut x) => x.set_remove(yes),
        AQ::Corrupted(mut x) => x.set_remove(yes),
        AQ::ImportKey(mut x) => x.set_import(yes),
        AQ::RemovePkgs(mut x) => x.set_skip(yes),
        AQ::SelectProvider(mut x) => {
            let i = if let Answer::Choice(i) = a { i } else { 0 };
            x.set_index(i32::try_from(i).unwrap_or(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_pacmans_except_ignorepkg_no() {
        let d = |q| default_answer(&q);
        assert_eq!(
            d(Question::InstallIgnorepkg { pkg: "a".into() }),
            Answer::No
        );
        assert_eq!(
            d(Question::Replace {
                old: "a".into(),
                new: "b".into(),
                repo: "c".into()
            }),
            Answer::Yes
        );
        assert_eq!(
            d(Question::Conflict {
                pkg1: "a".into(),
                pkg2: "b".into(),
                reason: "c".into()
            }),
            Answer::No
        );
        assert_eq!(
            d(Question::Corrupted {
                file: "a".into(),
                reason: "b".into()
            }),
            Answer::Yes
        );
        assert_eq!(
            d(Question::ImportKey {
                fingerprint: "a".into(),
                uid: "b".into()
            }),
            Answer::Yes
        );
        assert_eq!(
            d(Question::SelectProvider {
                dep: "a".into(),
                providers: vec![]
            }),
            Answer::Choice(0)
        );
        assert_eq!(d(Question::RemovePkgs { pkgs: vec![] }), Answer::No);
    }
}
