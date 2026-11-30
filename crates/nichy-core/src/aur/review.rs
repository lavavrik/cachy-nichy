//! Review material for the AUR packages paru will build, and the build-time check
//! that nothing changed on the AUR after it was reviewed.
//!
//! An existing paru clone (`<clone_root>/<base>`) is fetched, never merged: the review
//! shows `HEAD..<remote head>`, and paru merges at build time. A package that was never
//! built is cloned into `scratch` and shown in full. Either way the reviewed commit is
//! pinned, and [`verify_unchanged`] re-fetches the same clone right before the build.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const AUR_BASE_URL: &str = "https://aur.archlinux.org";
/// Files larger than this are not shown in a full review.
const MAX_SHOWN_BYTES: u64 = 256 * 1024;
pub const NOT_SHOWN: &str = "(binary or large file, not shown)";
pub const NO_CHANGES: &str = "(no changes since your last build)";
/// Remote refs naming the AUR default branch, in order of preference.
const REMOTE_HEADS: [&str; 2] = ["refs/remotes/origin/HEAD", "refs/remotes/origin/master"];

/// `$XDG_CACHE_HOME/paru/clone`, default `~/.cache/paru/clone`.
pub fn paru_clone_dir() -> PathBuf {
    let cache = match std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(".cache"),
    };
    cache.join("paru").join("clone")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewKind {
    /// One file, `("diff", <git diff since the last build>)`.
    Diff,
    /// Every tracked file but `.SRCINFO`, as `(path, text)`.
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewItem {
    pub base: String,
    /// The exact commit whose content is in `files`; the build is pinned to it.
    pub commit: String,
    pub kind: ReviewKind,
    pub files: Vec<(String, String)>,
}

pub trait Git {
    /// Run `git -C <dir> <args>`; stdout on success, an error carrying stderr otherwise.
    fn run(&self, dir: &Path, args: &[&str]) -> Result<String>;
}

/// The system `git`, with system config and pagers disabled and no prompts.
pub struct SystemGit;

impl Git for SystemGit {
    fn run(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .args(["--no-pager", "-c", "core.pager=cat", "-C"])
            .arg(dir)
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("couldn't run git")?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.first().copied().unwrap_or(""),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// AUR package bases are `[a-z0-9@._+-]`; refuse anything that could escape a
/// directory or be taken for a git option.
fn check_base(base: &str) -> Result<()> {
    let ok = !base.is_empty()
        && !base.starts_with(['.', '-'])
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'+' | b'-'));
    if !ok {
        bail!("invalid AUR package base {base:?}");
    }
    Ok(())
}

/// The full object name of `rev` as a commit, or `None` if it doesn't resolve.
fn resolve_commit(git: &dyn Git, dir: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = git
        .run(dir, &["rev-parse", "--verify", "--quiet", &spec])
        .ok()?;
    let sha = out.trim();
    let is_sha = matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    is_sha.then(|| sha.to_string())
}

/// The commit at the tip of the AUR default branch, as last fetched into `dir`.
/// `origin/HEAD` can be missing, so fall back to `origin/master`.
fn remote_head(git: &dyn Git, dir: &Path) -> Result<String> {
    REMOTE_HEADS
        .iter()
        .find_map(|r| resolve_commit(git, dir, r))
        .with_context(|| format!("no origin/HEAD or origin/master in {}", dir.display()))
}

/// Where `base` is reviewed and verified: paru's clone if there is one, else scratch.
fn review_dir(clone_root: &Path, scratch: &Path, base: &str) -> (PathBuf, bool) {
    let clone = clone_root.join(base);
    if clone.join(".git").exists() {
        (clone, true)
    } else {
        (scratch.join(base), false)
    }
}

/// Text of a checked-out file for a full review. Never follows symlinks.
fn shown_text(path: &Path) -> String {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => return format!("(couldn't read: {e})"),
    };
    if meta.file_type().is_symlink() {
        return match std::fs::read_link(path) {
            Ok(t) => format!("(symbolic link to {})", t.display()),
            Err(e) => format!("(couldn't read: {e})"),
        };
    }
    if !meta.is_file() || meta.len() > MAX_SHOWN_BYTES {
        return NOT_SHOWN.to_string();
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.contains(&0) => NOT_SHOWN.to_string(),
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_else(|_| NOT_SHOWN.to_string()),
        Err(e) => format!("(couldn't read: {e})"),
    }
}

/// Review material for `base`: the diff since paru last built it, or the full
/// files if it was never built.
pub fn prepare_review(
    git: &dyn Git,
    clone_root: &Path,
    scratch: &Path,
    base: &str,
) -> Result<ReviewItem> {
    prepare_review_with_url(git, clone_root, scratch, base, AUR_BASE_URL)
}

/// [`prepare_review`] against another AUR git host (tests use `file://`).
pub(crate) fn prepare_review_with_url(
    git: &dyn Git,
    clone_root: &Path,
    scratch: &Path,
    base: &str,
    aur_base_url: &str,
) -> Result<ReviewItem> {
    check_base(base)?;
    let (dir, existing) = review_dir(clone_root, scratch, base);
    if existing {
        diff_review(git, &dir, base)
    } else {
        full_review(git, scratch, &dir, base, aur_base_url)
    }
}

fn diff_review(git: &dyn Git, dir: &Path, base: &str) -> Result<ReviewItem> {
    git.run(dir, &["fetch", "--quiet", "origin"])
        .with_context(|| format!("fetching {base} from the AUR"))?;
    // Resolve to a SHA once and diff against that SHA, so the pinned commit is
    // exactly the one shown even if the ref moves meanwhile.
    let commit = remote_head(git, dir)?;
    let head = resolve_commit(git, dir, "HEAD")
        .with_context(|| format!("no HEAD in {}", dir.display()))?;
    let text = if head == commit {
        String::new()
    } else {
        let range = format!("{head}..{commit}");
        git.run(
            dir,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                &range,
                "--",
                ".",
                ":(exclude).SRCINFO",
            ],
        )?
    };
    let text = if text.trim().is_empty() {
        NO_CHANGES.to_string()
    } else {
        text
    };
    Ok(ReviewItem {
        base: base.to_string(),
        commit,
        kind: ReviewKind::Diff,
        files: vec![("diff".to_string(), text)],
    })
}

fn full_review(
    git: &dyn Git,
    scratch: &Path,
    dir: &Path,
    base: &str,
    aur_base_url: &str,
) -> Result<ReviewItem> {
    // A previous review of this package (reviewing again) is replaced.
    if std::fs::symlink_metadata(dir).is_ok() {
        std::fs::remove_dir_all(dir)
            .with_context(|| format!("removing old review clone {}", dir.display()))?;
    }
    std::fs::create_dir_all(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let url = format!("{aur_base_url}/{base}.git");
    git.run(scratch, &["clone", "--quiet", "--", &url, base])
        .with_context(|| format!("cloning {base} from the AUR"))?;
    let commit = resolve_commit(git, dir, "HEAD")
        .with_context(|| format!("{base} has no commits on the AUR"))?;
    let listing = git.run(dir, &["ls-files", "-z"])?;
    let files = listing
        .split('\0')
        .filter(|p| !p.is_empty() && *p != ".SRCINFO")
        .map(|p| (p.to_string(), shown_text(&dir.join(p))))
        .collect();
    Ok(ReviewItem {
        base: base.to_string(),
        commit,
        kind: ReviewKind::Full,
        files,
    })
}

/// Right before the build: re-fetch every approved package where it was reviewed and
/// check the AUR still has the reviewed commit. Any doubt refuses the build.
pub fn verify_unchanged(
    git: &dyn Git,
    clone_root: &Path,
    scratch: &Path,
    approved: &[(String, String)],
) -> Result<(), String> {
    for (base, commit) in approved {
        let changed = || {
            format!(
                "{base} changed on the AUR after you reviewed it. Review it again before building."
            )
        };
        check_base(base).map_err(|e| e.to_string())?;
        let (dir, _) = review_dir(clone_root, scratch, base);
        if !dir.join(".git").exists() {
            return Err(changed());
        }
        git.run(&dir, &["fetch", "--quiet", "origin"])
            .map_err(|e| format!("Couldn't check {base} on the AUR: {e:#}"))?;
        let now = remote_head(git, &dir)
            .map_err(|e| format!("Couldn't check {base} on the AUR: {e:#}"))?;
        if now != *commit {
            return Err(changed());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use tempfile::TempDir;

    /// Test-side git (plays the AUR and paru): hermetic config, fixed identity.
    fn tgit(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=master",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    struct Fx {
        _tmp: TempDir,
        aur: PathBuf,
        url: String,
        clone_root: PathBuf,
        scratch: PathBuf,
    }

    impl Fx {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let aur = tmp.path().join("aur");
            let clone_root = tmp.path().join("paru-clone");
            let scratch = tmp.path().join("scratch");
            for d in [&aur, &clone_root] {
                std::fs::create_dir_all(d).unwrap();
            }
            Self {
                url: format!("file://{}", aur.display()),
                _tmp: tmp,
                aur,
                clone_root,
                scratch,
            }
        }

        /// The AUR-side repo for `base` (created on first use).
        fn origin(&self, base: &str) -> PathBuf {
            let d = self.aur.join(format!("{base}.git"));
            if !d.exists() {
                std::fs::create_dir_all(&d).unwrap();
                tgit(&d, &["init", "-q"]);
            }
            d
        }

        /// Commit `files` to the AUR repo for `base`; returns the new commit.
        fn push(&self, base: &str, files: &[(&str, &[u8])], msg: &str) -> String {
            let d = self.origin(base);
            for (p, data) in files {
                std::fs::write(d.join(p), data).unwrap();
            }
            tgit(&d, &["add", "-A"]);
            tgit(&d, &["commit", "-q", "-m", msg]);
            tgit(&d, &["rev-parse", "HEAD"]).trim().to_string()
        }

        /// What paru leaves behind after building `base`.
        fn paru_clone(&self, base: &str) -> PathBuf {
            let url = format!("{}/{base}.git", self.url);
            tgit(&self.clone_root, &["clone", "-q", &url, base]);
            self.clone_root.join(base)
        }

        fn review(&self, base: &str) -> ReviewItem {
            prepare_review_with_url(&SystemGit, &self.clone_root, &self.scratch, base, &self.url)
                .unwrap()
        }

        fn verify(&self, approved: &[(&str, &str)]) -> Result<(), String> {
            let a: Vec<(String, String)> = approved
                .iter()
                .map(|(b, c)| (b.to_string(), c.to_string()))
                .collect();
            verify_unchanged(&SystemGit, &self.clone_root, &self.scratch, &a)
        }
    }

    fn changed_msg(base: &str) -> String {
        format!("{base} changed on the AUR after you reviewed it. Review it again before building.")
    }

    #[test]
    fn existing_clone_shows_diff_since_head() {
        let fx = Fx::new();
        fx.push(
            "foo",
            &[("PKGBUILD", b"pkgver=1\n"), (".SRCINFO", b"v1\n")],
            "1",
        );
        let clone = fx.paru_clone("foo");
        let built = tgit(&clone, &["rev-parse", "HEAD"]);
        let new = fx.push(
            "foo",
            &[("PKGBUILD", b"pkgver=2\n"), (".SRCINFO", b"v2\n")],
            "2",
        );

        let r = fx.review("foo");
        assert_eq!(r.base, "foo");
        assert_eq!(r.kind, ReviewKind::Diff);
        assert_eq!(r.commit, new);
        assert_eq!(r.files.len(), 1);
        let (name, diff) = &r.files[0];
        assert_eq!(name, "diff");
        assert!(diff.contains("-pkgver=1"), "{diff}");
        assert!(diff.contains("+pkgver=2"), "{diff}");
        assert!(!diff.contains(".SRCINFO"), "{diff}");
        // Review only fetches; paru does the merge.
        assert_eq!(tgit(&clone, &["rev-parse", "HEAD"]), built);
        assert!(!fx.scratch.join("foo").exists());
    }

    #[test]
    fn existing_clone_without_origin_head_falls_back_to_master() {
        let fx = Fx::new();
        fx.push("foo", &[("PKGBUILD", b"pkgver=1\n")], "1");
        let clone = fx.paru_clone("foo");
        tgit(&clone, &["remote", "set-head", "origin", "-d"]);
        let new = fx.push("foo", &[("PKGBUILD", b"pkgver=2\n")], "2");

        let r = fx.review("foo");
        assert_eq!(r.commit, new);
        assert!(r.files[0].1.contains("+pkgver=2"));
        assert_eq!(fx.verify(&[("foo", &new)]), Ok(()));
    }

    #[test]
    fn first_build_shows_full_files_without_srcinfo() {
        let fx = Fx::new();
        let head = fx.push(
            "bar",
            &[
                ("PKGBUILD", b"pkgname=bar\n"),
                ("bar.install", b"post_install() { :; }\n"),
                (".SRCINFO", b"pkgbase = bar\n"),
            ],
            "init",
        );

        let r = fx.review("bar");
        assert_eq!(r.base, "bar");
        assert_eq!(r.kind, ReviewKind::Full);
        assert_eq!(r.commit, head);
        assert_eq!(
            r.files,
            vec![
                ("PKGBUILD".to_string(), "pkgname=bar\n".to_string()),
                (
                    "bar.install".to_string(),
                    "post_install() { :; }\n".to_string()
                ),
            ]
        );
        assert!(fx.scratch.join("bar/.git").exists());
        assert!(!fx.clone_root.join("bar").exists());
    }

    #[test]
    fn reviewing_again_replaces_the_scratch_clone() {
        let fx = Fx::new();
        fx.push("bar", &[("PKGBUILD", b"pkgver=1\n")], "1");
        fx.review("bar");
        let new = fx.push("bar", &[("PKGBUILD", b"pkgver=2\n")], "2");
        let r = fx.review("bar");
        assert_eq!(r.commit, new);
        assert_eq!(r.files[0].1, "pkgver=2\n");
    }

    #[test]
    fn no_changes_message() {
        let fx = Fx::new();
        let head = fx.push("foo", &[("PKGBUILD", b"pkgver=1\n")], "1");
        fx.paru_clone("foo");

        let r = fx.review("foo");
        assert_eq!(r.kind, ReviewKind::Diff);
        assert_eq!(r.commit, head);
        assert_eq!(
            r.files,
            vec![(
                "diff".to_string(),
                "(no changes since your last build)".to_string()
            )]
        );
    }

    #[test]
    fn build_refused_when_remote_moved() {
        let fx = Fx::new();
        // Existing paru clone.
        fx.push("foo", &[("PKGBUILD", b"pkgver=1\n")], "1");
        fx.paru_clone("foo");
        fx.push("foo", &[("PKGBUILD", b"pkgver=2\n")], "2");
        let foo = fx.review("foo");
        // First build, reviewed in scratch.
        fx.push("bar", &[("PKGBUILD", b"pkgver=1\n")], "1");
        let bar = fx.review("bar");

        let approved = [("foo", foo.commit.as_str()), ("bar", bar.commit.as_str())];
        assert_eq!(fx.verify(&approved), Ok(()));

        fx.push("bar", &[("PKGBUILD", b"pkgver=1\nevil\n")], "sneaky");
        assert_eq!(fx.verify(&approved), Err(changed_msg("bar")));

        fx.push("foo", &[("PKGBUILD", b"pkgver=3\n")], "3");
        assert_eq!(fx.verify(&approved), Err(changed_msg("foo")));
    }

    #[test]
    fn verify_refuses_package_never_reviewed() {
        let fx = Fx::new();
        fx.push("foo", &[("PKGBUILD", b"x\n")], "1");
        let r = fx.verify(&[("foo", "0123456789abcdef0123456789abcdef01234567")]);
        assert!(r.is_err());
    }

    #[test]
    fn binary_file_not_shown() {
        let fx = Fx::new();
        let big = vec![b'a'; 256 * 1024 + 1];
        let fits = vec![b'b'; 256 * 1024];
        fx.push(
            "baz",
            &[
                ("PKGBUILD", b"pkgname=baz\n"),
                ("icon.png", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
                ("latin1.txt", b"caf\xe9\n"),
                ("big.txt", &big),
                ("fits.txt", &fits),
            ],
            "init",
        );

        let r = fx.review("baz");
        let get = |p: &str| {
            r.files
                .iter()
                .find(|(n, _)| n == p)
                .map(|(_, t)| t.clone())
                .unwrap()
        };
        let hidden = "(binary or large file, not shown)";
        assert_eq!(get("icon.png"), hidden);
        assert_eq!(get("latin1.txt"), hidden);
        assert_eq!(get("big.txt"), hidden);
        assert_eq!(get("fits.txt").len(), 256 * 1024);
        assert_eq!(get("PKGBUILD"), "pkgname=baz\n");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_not_followed() {
        let fx = Fx::new();
        let d = fx.origin("lnk");
        std::os::unix::fs::symlink("/etc/hostname", d.join("host")).unwrap();
        fx.push("lnk", &[("PKGBUILD", b"x\n")], "1");
        let r = fx.review("lnk");
        let host = r.files.iter().find(|(n, _)| n == "host").unwrap();
        assert_eq!(host.1, "(symbolic link to /etc/hostname)");
    }

    #[test]
    fn bad_package_bases_are_rejected() {
        let fx = Fx::new();
        for b in ["", ".", "..", "../x", "a/b", "-x", ".hidden", "a b"] {
            assert!(
                prepare_review_with_url(&SystemGit, &fx.clone_root, &fx.scratch, b, &fx.url)
                    .is_err(),
                "{b:?}"
            );
            assert!(
                verify_unchanged(
                    &SystemGit,
                    &fx.clone_root,
                    &fx.scratch,
                    &[(b.to_string(), "x".to_string())]
                )
                .is_err()
            );
        }
    }

    #[test]
    fn git_failure_is_an_error() {
        let fx = Fx::new();
        let e = prepare_review_with_url(&SystemGit, &fx.clone_root, &fx.scratch, "nope", &fx.url)
            .unwrap_err();
        assert!(format!("{e:#}").contains("git"), "{e:#}");
    }

    #[test]
    fn clone_dir_is_under_cache() {
        assert!(paru_clone_dir().ends_with("paru/clone"));
    }
}
