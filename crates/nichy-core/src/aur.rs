//! AUR RPC v5 client and dependency resolution for the packages paru would build.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

mod review;
pub use review::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AurInfo {
    pub name: String,
    pub base: String,
    pub version: String,
    pub desc: Option<String>,
    pub url: Option<String>,
    pub depends: Vec<String>,
    pub make_depends: Vec<String>,
    pub check_depends: Vec<String>,
    pub maintainer: Option<String>,
    pub last_modified: i64,
}

pub trait AurApi {
    fn info(&self, names: &[String]) -> Result<Vec<AurInfo>>;
    /// AUR packages that provide `dep`. Search results carry no dependency fields;
    /// call `info` on the chosen name for those.
    fn search_provides(&self, dep: &str) -> Result<Vec<AurInfo>>;
}

const RPC_URL: &str = "https://aur.archlinux.org/rpc/v5/info";
const MAX_NAMES: usize = 150;

pub struct RpcApi;

#[derive(Deserialize)]
struct RpcResponse {
    #[serde(default)]
    results: Vec<RpcPkg>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RpcPkg {
    name: String,
    package_base: String,
    version: String,
    description: Option<String>,
    #[serde(rename = "URL")]
    url: Option<String>,
    #[serde(default)]
    depends: Vec<String>,
    #[serde(default)]
    make_depends: Vec<String>,
    #[serde(default)]
    check_depends: Vec<String>,
    maintainer: Option<String>,
    #[serde(default)]
    last_modified: i64,
}

/// Parse an RPC v5 `info` response body.
pub fn parse_info(json: &str) -> Result<Vec<AurInfo>> {
    let r: RpcResponse = serde_json::from_str(json).context("malformed AUR RPC response")?;
    if let Some(e) = r.error {
        bail!("AUR RPC error: {e}");
    }
    Ok(r.results
        .into_iter()
        .map(|p| AurInfo {
            name: p.name,
            base: p.package_base,
            version: p.version,
            desc: p.description,
            url: p.url,
            depends: p.depends,
            make_depends: p.make_depends,
            check_depends: p.check_depends,
            maintainer: p.maintainer,
            last_modified: p.last_modified,
        })
        .collect())
}

/// Split names into request-sized chunks.
fn chunk_names(names: &[String]) -> Vec<&[String]> {
    names.chunks(MAX_NAMES).collect()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent(concat!("cachy-nichy/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// Percent-encode everything but RFC 3986 unreserved characters.
fn encode_path_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl AurApi for RpcApi {
    fn search_provides(&self, dep: &str) -> Result<Vec<AurInfo>> {
        let body = agent()
            .get(format!(
                "https://aur.archlinux.org/rpc/v5/search/{}",
                encode_path_segment(dep)
            ))
            .query("by", "provides")
            .call()
            .context("searching the AUR")?
            .body_mut()
            .read_to_string()
            .context("reading AUR response")?;
        parse_info(&body)
    }

    fn info(&self, names: &[String]) -> Result<Vec<AurInfo>> {
        let agent = agent();
        let mut out = Vec::new();
        for chunk in chunk_names(names) {
            let body = agent
                .get(RPC_URL)
                .query_pairs(chunk.iter().map(|n| ("arg[]", n.as_str())))
                .call()
                .context("querying the AUR")?
                .body_mut()
                .read_to_string()
                .context("reading AUR response")?;
            out.extend(parse_info(&body)?);
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSet {
    pub targets: Vec<AurInfo>,
    pub new_deps: Vec<AurInfo>,
    pub needed_by: BTreeMap<String, Vec<String>>,
    /// Picked names the AUR doesn't know (removed or renamed); they are not built.
    pub missing: Vec<String>,
}

/// `foo>=1.2` -> `foo`.
fn strip_constraint(dep: &str) -> &str {
    let end = dep.find(['<', '>', '=']).unwrap_or(dep.len());
    dep[..end].trim()
}

/// Find every AUR package paru would build for `picked`: the picks plus AUR dependencies
/// not satisfied locally or in the repos, transitively.
pub fn resolve(
    api: &dyn AurApi,
    satisfied: &dyn Fn(&str) -> bool,
    picked: &[String],
) -> Result<BuildSet> {
    let targets = if picked.is_empty() {
        Vec::new()
    } else {
        api.info(picked)?
    };
    let missing: Vec<String> = picked
        .iter()
        .filter(|p| !targets.iter().any(|t| &t.name == *p))
        .cloned()
        .collect();
    let mut known: BTreeSet<String> = targets.iter().map(|t| t.name.clone()).collect();
    let mut queried: BTreeSet<String> = known.clone();
    let mut new_deps: Vec<AurInfo> = Vec::new();
    let mut needed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut frontier: Vec<AurInfo> = targets.clone();
    // Dependency name -> the single AUR package that provides it.
    let mut alias: BTreeMap<String, String> = BTreeMap::new();

    while !frontier.is_empty() {
        let mut to_query: BTreeMap<String, String> = BTreeMap::new(); // dep -> first requester
        for pkg in &frontier {
            let all = pkg
                .depends
                .iter()
                .chain(&pkg.make_depends)
                .chain(&pkg.check_depends);
            // check_depends is included because paru builds with checks by default
            // (no --nocheck), so those packages get built too.
            for dep in all {
                if satisfied(dep) {
                    continue;
                }
                let mut name = strip_constraint(dep).to_string();
                if let Some(p) = alias.get(&name) {
                    name = p.clone();
                }
                let by = needed_by.entry(name.clone()).or_default();
                if !by.contains(&pkg.name) {
                    by.push(pkg.name.clone());
                }
                if !queried.contains(&name) {
                    to_query.entry(name).or_insert_with(|| pkg.name.clone());
                }
            }
        }
        if to_query.is_empty() {
            break;
        }
        queried.extend(to_query.keys().cloned());
        let names: Vec<String> = to_query.keys().cloned().collect();
        let found = api.info(&names)?;
        frontier = Vec::new();
        for f in found {
            if to_query.contains_key(&f.name) && known.insert(f.name.clone()) {
                new_deps.push(f.clone());
                frontier.push(f);
            }
        }
        for (dep, requester) in &to_query {
            if known.contains(dep) {
                continue;
            }
            let mut providers: Vec<String> = api
                .search_provides(dep)?
                .into_iter()
                .map(|p| p.name)
                .collect();
            providers.sort();
            providers.dedup();
            let provider = match providers.as_slice() {
                [] => bail!("{requester} needs {dep}, which isn't in the repositories or the AUR"),
                [one] => one.clone(),
                many => bail!(
                    "{requester} needs {dep}, which several AUR packages provide ({}). \
                     Install the one you want first.",
                    many.join(", ")
                ),
            };
            alias.insert(dep.clone(), provider.clone());
            if let Some(by) = needed_by.remove(dep) {
                let e = needed_by.entry(provider.clone()).or_default();
                for b in by {
                    if !e.contains(&b) {
                        e.push(b);
                    }
                }
            }
            if queried.insert(provider.clone()) {
                // Search results lack dependency fields; fetch the real record.
                let got = api.info(std::slice::from_ref(&provider))?;
                let Some(f) = got.into_iter().find(|f| f.name == provider) else {
                    bail!("{requester} needs {dep}, which isn't in the repositories or the AUR");
                };
                if known.insert(f.name.clone()) {
                    new_deps.push(f.clone());
                    frontier.push(f);
                }
            }
        }
    }
    Ok(BuildSet {
        targets,
        new_deps,
        needed_by,
        missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn pkg(name: &str, deps: &[&str]) -> AurInfo {
        AurInfo {
            name: name.into(),
            base: name.into(),
            version: "1-1".into(),
            desc: None,
            url: None,
            depends: deps.iter().map(|s| s.to_string()).collect(),
            make_depends: vec![],
            check_depends: vec![],
            maintainer: None,
            last_modified: 0,
        }
    }

    struct Fake {
        pkgs: Vec<AurInfo>,
        provides: Vec<(&'static str, Vec<&'static str>)>,
        asked: RefCell<Vec<String>>,
    }
    impl Fake {
        fn new(pkgs: Vec<AurInfo>) -> Self {
            Fake {
                pkgs,
                provides: vec![],
                asked: RefCell::new(vec![]),
            }
        }
    }
    impl AurApi for Fake {
        fn search_provides(&self, dep: &str) -> Result<Vec<AurInfo>> {
            // Like the real search: no dependency fields.
            Ok(self
                .provides
                .iter()
                .filter(|(d, _)| *d == dep)
                .flat_map(|(_, ps)| ps.iter())
                .map(|n| pkg(n, &[]))
                .collect())
        }

        fn info(&self, names: &[String]) -> Result<Vec<AurInfo>> {
            self.asked.borrow_mut().extend(names.iter().cloned());
            Ok(self
                .pkgs
                .iter()
                .filter(|p| names.contains(&p.name))
                .cloned()
                .collect())
        }
    }

    fn glibc_only(d: &str) -> bool {
        d.starts_with("glibc")
    }

    #[test]
    fn new_aur_dependency_is_reviewed() {
        let api = Fake::new(vec![pkg("a", &["libx>=1.0", "glibc"]), pkg("libx", &[])]);
        let set = resolve(&api, &glibc_only, &["a".into()]).unwrap();
        assert_eq!(set.targets.len(), 1);
        assert_eq!(
            set.new_deps
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["libx"]
        );
        assert_eq!(set.needed_by["libx"], ["a"]);
        assert!(!set.needed_by.contains_key("glibc"));
    }

    #[test]
    fn transitive_and_dedup() {
        let mut a = pkg("a", &["b", "c"]);
        a.make_depends = vec!["d".into()];
        let api = Fake::new(vec![a, pkg("b", &["c"]), pkg("c", &["d"]), pkg("d", &[])]);
        let set = resolve(&api, &glibc_only, &["a".into()]).unwrap();
        let mut names: Vec<_> = set.new_deps.iter().map(|p| p.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["b", "c", "d"]);
        let asked = api.asked.borrow();
        for n in ["a", "b", "c", "d"] {
            assert_eq!(
                asked.iter().filter(|x| *x == n).count(),
                1,
                "{n} queried once"
            );
        }
        assert_eq!(set.needed_by["c"], ["a", "b"]);
        assert_eq!(set.needed_by["d"], ["a", "c"]);
    }

    #[test]
    fn unknown_dep_is_an_error() {
        let api = Fake::new(vec![pkg("a", &["ghost"])]);
        let e = resolve(&api, &glibc_only, &["a".into()]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a needs ghost, which isn't in the repositories or the AUR"
        );
    }

    #[test]
    fn parses_saved_rpc_response() {
        let json = include_str!("../tests/fixtures/aur_info.json");
        let v = parse_info(json).unwrap();
        assert_eq!(v.len(), 1);
        let p = &v[0];
        assert_eq!(p.name, "paru-bin");
        assert_eq!(p.base, "paru-bin");
        assert_eq!(p.version, "2.2.1-1");
        assert_eq!(p.desc.as_deref(), Some("Feature packed AUR helper"));
        assert_eq!(
            p.url.as_deref(),
            Some("https://github.com/morganamilo/paru")
        );
        assert_eq!(p.depends[0], "git>=2.40");
        assert!(p.make_depends.is_empty());
        assert_eq!(p.maintainer.as_deref(), Some("ralphptorres"));
        assert_eq!(p.last_modified, 1794958996);
    }

    #[test]
    fn rpc_error_is_reported() {
        let e = parse_info(r#"{"error":"Incorrect request type specified.","results":[],"type":"error","version":5}"#)
            .unwrap_err();
        assert!(e.to_string().contains("Incorrect request type"));
    }

    #[test]
    fn single_provider_is_resolved_and_fetched_with_info() {
        let mut api = Fake::new(vec![
            pkg("a", &["virt>=1"]),
            pkg("real-virt", &["deep"]),
            pkg("deep", &[]),
        ]);
        api.provides = vec![("virt", vec!["real-virt"])];
        let set = resolve(&api, &glibc_only, &["a".into()]).unwrap();
        let mut names: Vec<_> = set.new_deps.iter().map(|p| p.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["deep", "real-virt"]);
        assert_eq!(set.needed_by["real-virt"], ["a"]);
        assert!(!set.needed_by.contains_key("virt"));
        assert_eq!(set.needed_by["deep"], ["real-virt"]);
        let virt_asked = api.asked.borrow().iter().filter(|x| *x == "virt").count();
        assert_eq!(virt_asked, 1);
    }

    #[test]
    fn several_providers_is_an_error() {
        let mut api = Fake::new(vec![pkg("a", &["virt"])]);
        api.provides = vec![("virt", vec!["zeta", "alpha"])];
        let e = resolve(&api, &glibc_only, &["a".into()]).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a needs virt, which several AUR packages provide (alpha, zeta). Install the one you want first."
        );
    }

    #[test]
    fn missing_pick_is_reported_not_fatal() {
        let api = Fake::new(vec![pkg("a", &["libx"]), pkg("libx", &[])]);
        let set = resolve(&api, &glibc_only, &["gone".into(), "a".into()]).unwrap();
        assert_eq!(set.missing, ["gone"]);
        assert_eq!(set.targets.len(), 1);
        assert_eq!(set.new_deps.len(), 1);
    }

    #[test]
    fn constraint_operators_are_stripped() {
        for op in ["<=", ">=", "=", "<", ">"] {
            let dep = format!("libx{op}1.0");
            let api = Fake::new(vec![pkg("a", &[dep.as_str()]), pkg("libx", &[])]);
            let set = resolve(&api, &glibc_only, &["a".into()]).unwrap();
            assert_eq!(set.new_deps.len(), 1, "{op}");
            assert_eq!(set.needed_by["libx"], ["a"], "{op}");
        }
    }

    #[test]
    fn cycles_terminate_and_check_depends_count() {
        let mut a = pkg("a", &["b"]);
        a.check_depends = vec!["c".into()];
        let api = Fake::new(vec![a, pkg("b", &["a"]), pkg("c", &[])]);
        let set = resolve(&api, &glibc_only, &["a".into()]).unwrap();
        let mut names: Vec<_> = set.new_deps.iter().map(|p| p.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["b", "c"]);
        assert_eq!(set.needed_by["a"], ["b"]);
    }

    #[test]
    fn names_are_chunked_at_150() {
        let names: Vec<String> = (0..151).map(|i| i.to_string()).collect();
        let c = chunk_names(&names);
        assert_eq!(c.iter().map(|x| x.len()).collect::<Vec<_>>(), [150, 1]);
        assert!(chunk_names(&[]).is_empty());
    }

    #[test]
    fn path_segments_are_encoded() {
        assert_eq!(encode_path_segment("lib+x/y z"), "lib%2Bx%2Fy%20z");
    }
}
