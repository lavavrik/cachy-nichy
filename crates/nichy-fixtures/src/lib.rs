//! Fake pacman roots, packages and sync repos for tests (no root needed).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct FakePkg {
    pub name: &'static str,
    pub version: &'static str,
    pub depends: Vec<&'static str>,
    pub provides: Vec<&'static str>,
    pub optdepends: Vec<&'static str>,
    /// `%URL%`; `Some("")` writes an empty one, as some packages have.
    pub url: Option<&'static str>,
    pub files: Vec<(&'static str, &'static [u8])>,
    pub explicit: bool,
    pub desc: &'static str,
}

impl FakePkg {
    pub fn new(name: &'static str, version: &'static str) -> Self {
        // Leaked so the default path can live in a `&'static str`; fine for tests.
        let readme: &'static str = Box::leak(format!("usr/share/{name}/README").into_boxed_str());
        let desc: &'static str = Box::leak(format!("{name} test package").into_boxed_str());
        FakePkg {
            name,
            version,
            depends: Vec::new(),
            provides: Vec::new(),
            optdepends: Vec::new(),
            url: None,
            files: vec![(readme, b"fixture\n".as_slice())],
            explicit: true,
            desc,
        }
    }

    pub fn dep(mut self, d: &'static str) -> Self {
        self.depends.push(d);
        self
    }

    pub fn provides(mut self, p: &'static str) -> Self {
        self.provides.push(p);
        self
    }

    pub fn optdep(mut self, d: &'static str) -> Self {
        self.optdepends.push(d);
        self
    }

    pub fn url(mut self, u: &'static str) -> Self {
        self.url = Some(u);
        self
    }

    pub fn file(mut self, path: &'static str, bytes: &'static [u8]) -> Self {
        self.files.push((path, bytes));
        self
    }

    pub fn as_dep(mut self) -> Self {
        self.explicit = false;
        self
    }

    pub fn desc(mut self, d: &'static str) -> Self {
        self.desc = d;
        self
    }

    fn isize(&self) -> usize {
        self.files.iter().map(|(_, b)| b.len()).sum()
    }

    fn filename(&self) -> String {
        format!("{}-{}-x86_64.pkg.tar.zst", self.name, self.version)
    }
}

pub struct FakeSystem {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub dbpath: PathBuf,
    pub repo_dir: PathBuf,
    pub conf: PathBuf,
}

impl Default for FakeSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeSystem {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().to_path_buf();
        let root = base.join("root");
        let dbpath = base.join("db");
        let repo_dir = base.join("repo");
        let conf = base.join("pacman.conf");
        for d in [
            &root,
            &dbpath,
            &repo_dir,
            &base.join("cache"),
            &base.join("hooks"),
            &base.join("gnupg"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(dbpath.join("local")).unwrap();
        fs::write(dbpath.join("local/ALPM_DB_VERSION"), "9\n").unwrap();
        let b = base.display();
        let text = format!(
            "[options]\nRootDir = {b}/root\nDBPath = {b}/db\nCacheDir = {b}/cache\n\
             LogFile = {b}/pacman.log\nGPGDir = {b}/gnupg\nHookDir = {b}/hooks\n\
             Architecture = x86_64\nSigLevel = Never\nDisableSandbox\n"
        );
        fs::write(&conf, text).unwrap();
        FakeSystem {
            dir,
            root,
            dbpath,
            repo_dir,
            conf,
        }
    }

    /// Record `p` as installed: local db entry plus its files under `root`.
    pub fn install_local(&self, p: &FakePkg) {
        let d = self
            .dbpath
            .join("local")
            .join(format!("{}-{}", p.name, p.version));
        fs::create_dir_all(&d).unwrap();
        let mut desc = format!(
            "%NAME%\n{}\n\n%VERSION%\n{}\n\n%DESC%\n{}\n\n%ARCH%\nx86_64\n\n%SIZE%\n{}\n\n",
            p.name,
            p.version,
            p.desc,
            p.isize()
        );
        if !p.explicit {
            desc.push_str("%REASON%\n1\n\n");
        }
        if let Some(u) = p.url {
            desc.push_str(&format!("%URL%\n{u}\n\n"));
        }
        if !p.depends.is_empty() {
            desc.push_str(&format!("%DEPENDS%\n{}\n\n", p.depends.join("\n")));
        }
        if !p.provides.is_empty() {
            desc.push_str(&format!("%PROVIDES%\n{}\n\n", p.provides.join("\n")));
        }
        if !p.optdepends.is_empty() {
            desc.push_str(&format!("%OPTDEPENDS%\n{}\n\n", p.optdepends.join("\n")));
        }
        fs::write(d.join("desc"), desc).unwrap();
        let mut files = String::from("%FILES%\n");
        for (path, bytes) in &p.files {
            files.push_str(path);
            files.push('\n');
            let target = self.root.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, bytes).unwrap();
        }
        fs::write(d.join("files"), files).unwrap();
        fs::write(self.dbpath.join("local/ALPM_DB_VERSION"), "9\n").unwrap();
    }

    /// Build package files and `<repo>.db` in `repo_dir`; register the repo in `conf` once.
    pub fn publish(&self, repo: &str, pkgs: &[FakePkg]) {
        let mut db = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for p in pkgs {
            let pkg_bytes = build_package(p);
            let filename = p.filename();
            fs::write(self.repo_dir.join(&filename), &pkg_bytes).unwrap();
            let mut desc = format!(
                "%FILENAME%\n{filename}\n\n%NAME%\n{}\n\n%VERSION%\n{}\n\n%DESC%\n{}\n\n\
                 %CSIZE%\n{}\n\n%ISIZE%\n{}\n\n%ARCH%\nx86_64\n\n",
                p.name,
                p.version,
                p.desc,
                pkg_bytes.len(),
                p.isize()
            );
            if !p.depends.is_empty() {
                desc.push_str(&format!("%DEPENDS%\n{}\n\n", p.depends.join("\n")));
            }
            if !p.provides.is_empty() {
                desc.push_str(&format!("%PROVIDES%\n{}\n\n", p.provides.join("\n")));
            }
            append(
                &mut db,
                &format!("{}-{}/desc", p.name, p.version),
                desc.as_bytes(),
            );
        }
        let gz = db.into_inner().unwrap().finish().unwrap();
        fs::write(self.repo_dir.join(format!("{repo}.db")), gz).unwrap();
        let url = format!("file://{}", self.repo_dir.display());
        self.add_server(repo, &url);
    }

    /// Sets pacman.conf's `HoldPkg` to `names`.
    pub fn hold_pkg(&self, names: &[&str]) {
        let text = fs::read_to_string(&self.conf).unwrap();
        let line = format!("[options]\nHoldPkg = {}\n", names.join(" "));
        fs::write(&self.conf, text.replacen("[options]\n", &line, 1)).unwrap();
    }

    /// Append a `[repo]` section with the given `Server` (no-op if already present).
    pub fn add_server(&self, repo: &str, url: &str) {
        let text = fs::read_to_string(&self.conf).unwrap();
        let header = format!("\n[{repo}]\n");
        if text.contains(&header) {
            return;
        }
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&self.conf)
            .unwrap();
        writeln!(f, "{header}Server = {url}").unwrap();
    }
}

fn append<W: Write>(b: &mut tar::Builder<W>, path: &str, data: &[u8]) {
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_mtime(0);
    h.set_cksum();
    b.append_data(&mut h, Path::new(path), data).unwrap();
}

fn build_package(p: &FakePkg) -> Vec<u8> {
    let mut info = format!(
        "pkgname = {}\npkgbase = {}\npkgver = {}\npkgdesc = {}\nbuilddate = 0\npackager = nichy-fixtures\n\
         size = {}\narch = x86_64\n",
        p.name,
        p.name,
        p.version,
        p.desc,
        p.isize()
    );
    for d in &p.depends {
        info.push_str(&format!("depend = {d}\n"));
    }
    for d in &p.provides {
        info.push_str(&format!("provides = {d}\n"));
    }
    let enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    let mut tb = tar::Builder::new(enc);
    append(&mut tb, ".PKGINFO", info.as_bytes());
    for (path, bytes) in &p.files {
        append(&mut tb, path, bytes);
    }
    tb.into_inner().unwrap().finish().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn pacman(sys: &FakeSystem, args: &[&str]) -> std::process::Output {
        Command::new("pacman")
            .env("LC_ALL", "C")
            .arg("--config")
            .arg(&sys.conf)
            .args(args)
            .output()
            .unwrap()
    }

    #[test]
    fn fake_system_is_readable_by_pacman() {
        let sys = FakeSystem::new();
        sys.install_local(&FakePkg::new("foo", "1.0-1"));
        sys.publish("core", &[FakePkg::new("foo", "2.0-1")]);
        let qi = pacman(&sys, &["-Qi", "foo"]);
        assert!(
            qi.status.success(),
            "{}",
            String::from_utf8_lossy(&qi.stderr)
        );
        let dbpath = sys.dbpath.to_str().unwrap();
        // pacman refuses -Sy without root even on a temp dbpath; fakeroot (as checkupdates does).
        let sy = Command::new("fakeroot")
            .env("LC_ALL", "C")
            .args(["--", "pacman", "--config"])
            .arg(&sys.conf)
            .args(["--dbpath", dbpath, "-Sy"])
            .output()
            .unwrap();
        assert!(
            sy.status.success(),
            "{}",
            String::from_utf8_lossy(&sy.stderr)
        );
        let qu = pacman(&sys, &["-Qu"]);
        assert_eq!(String::from_utf8_lossy(&qu.stdout), "foo 1.0-1 -> 2.0-1\n");
    }

    #[test]
    fn published_package_installs() {
        let sys = FakeSystem::new();
        sys.publish(
            "core",
            &[FakePkg::new("bar", "1.0-1")
                .dep("baz")
                .file("usr/bin/bar", b"x")],
        );
        sys.publish("extra", &[FakePkg::new("baz", "1.0-1")]);
        let c = sys.conf.to_str().unwrap();
        let run = |a: &[&str]| {
            Command::new("fakeroot")
                .env("LC_ALL", "C")
                .args(["--", "pacman", "--config", c, "--noconfirm"])
                .args(a)
                .output()
                .unwrap()
        };
        assert!(run(&["-Sy"]).status.success());
        let o = run(&["-S", "bar"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(sys.root.join("usr/bin/bar").exists());
        assert!(sys.root.join("usr/share/baz/README").exists());
    }
}
