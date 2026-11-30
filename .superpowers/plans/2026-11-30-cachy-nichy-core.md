# cachy-nichy core (plan 1 of 4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A usable replacement for `cachy-update`'s repo-update path: the tray opens a puppy-style TUI listing official-repo updates with per-package details and Arch news, holds, and a libalpm-driven update with live per-stage progress, interactive prompts, a minimal summary, and a fallback to plain pacman.

**Architecture:** Rust workspace. The TUI (`cachy-nichy`) runs as the user, reads package info through libalpm unprivileged, and starts a root helper (`/usr/lib/cachy-nichy/cachy-nichy-helper`, via `sudo -n` after `sudo -v`) that runs the transaction through libalpm and streams JSON-lines events over stdout, taking requests on stdin. `cachy-update`'s tray and timer stay; we override what they launch.

**Tech Stack:** Rust 2024 edition, `alpm` 5.0.2 + `alpm-utils` 5.0.0 (libalpm 16 / pacman 7.1), `pacmanconf` 3.1, ratatui 0.30, crossterm 0.29 (`event-stream`), tokio 1, serde/serde_json, `ureq` + `quick-xml` (news), `chrono` (dates), `humantime`, `tar` + `zstd` + `flate2` (test fixtures), `tempfile`.

**Spec:** `.superpowers/specs/2026-11-30-cachy-nichy-design.md`

**Later plans (not here):** 2 = post-update summary (services, `kernel-modules-hook`, `.pacnew`, cache); 3 = cleanup view; 4 = AUR (in-app PKGBUILD review) and flatpak stages.

## Global Constraints

- License GPL-3.0-or-later (the `alpm` crate is GPL-3.0; `cachy-update` is GPL-3.0-or-later). Code copied from puppy (MIT/Apache) keeps a header comment naming its origin.
- Target: pacman 7.1.0 / libalpm 16.0.1, paru 2.2.1, CachyOS, btrfs + snapper + `snap-pac` (snapshots come from pacman hooks; do not create snapshots ourselves).
- The helper binary path is fixed: `/usr/lib/cachy-nichy/cachy-nichy-helper`. Only debug builds (`cfg(debug_assertions)`) honour the override env var `CACHY_NICHY_HELPER`.
- Never edit `/etc/pacman.conf`. Holds live in `~/.config/cachy-nichy/holds.toml`.
- Official-repo updates are all-or-nothing; the only exception is a hold.
- Nothing is installed or removed that the user didn't see listed first: the helper sends the prepared transaction (`Event::Plan`) and waits for `Request::Proceed`.
- Prompt defaults (fixed, not configurable): Proceed with update = Yes, Reboot now = No. Transaction questions use pacman's own defaults (see Task 9).
- Interrupting is allowed only before commit and during downloads; once packages are being installed the TUI refuses with: `Can't stop now: packages are being installed. Stopping here could leave the system broken.`
- State dir shared with `cachy-update`: `~/.local/state/arch-update/` (`tray_icon`, `last_updates_check`, `last_updates_check_packages`, `last_updates_check_aur`, `last_updates_check_flatpak`, `last_update_run`).
- Child processes whose output we read run with `LC_ALL=C`.
- Every user-visible string is English.

## Review Focus

1. **No network / dead mirror during the check** → the main screen shows `Couldn't check for updates: <reason>` with `r retry`, after at most 60 s; never hangs or panics. (Task 5 test `sync_times_out_and_reports`.)
2. **Pacman database locked** (another pacman running, or a stale `db.lck`) → `Another package manager is running (database locked: /var/lib/pacman/db.lck)`, no transaction started. (Task 6 test `locked_db_reports_lock`.)
3. **A hold blocks the upgrade** (an updated package needs the newer version of a held one) → prepare fails and the summary says `<dep> is held back but <pkg> needs it. Release the hold on <dep> (h) and try again.` (Task 6 test `hold_conflict_names_the_hold`.)
4. **Helper dies mid-transaction** (killed, sudo refused, crash) → Done screen in failed state with the last 20 log lines; tray state files are **not** reset. (Task 10 test `helper_exit_without_finished_is_failure`.)
5. **Tiny terminal / very long names / 2,000 updates** → rendering never panics; names truncate in the middle (`format::truncate_middle`). (Task 11 test `renders_at_20x5_and_with_2000_rows`.)

---

## File Structure

```
Cargo.toml                         workspace, shared deps
LICENSE                            GPL-3.0-or-later
crates/nichy-proto/src/lib.rs      Request/Event types, JSON-lines read/write
crates/nichy-fixtures/src/lib.rs   test-only: build fake roots, packages, repos
crates/nichy-alpm/src/
  lib.rs
  handle.rs                        Handle from pacman.conf (overridable path/root)
  info.rs                          PkgInfo: description, explicit, required_by, kernel…
  check.rs                         temp-db sync + compute Update list
crates/nichy-helper/src/
  main.rs                          stdin/stdout loop
  txn.rs                           sysupgrade transaction, callbacks → Events
  questions.rs                     alpm Question → proto Question, default answers
crates/nichy-core/src/
  lib.rs
  paths.rs                         config/state dirs
  holds.rs                         holds.toml
  tray.rs                          cachy-update state files
  news.rs                          Arch news RSS
  client.rs                        HelperClient: spawn, Hello check, event stream
crates/nichy-tui/src/
  lib.rs
  theme.rs format.rs progress.rs split.rs   copied from puppy
  app.rs                           App state + key handling (pure)
  run_state.rs                     reduces Events into stage progress
  ui/{mod,updates,detail,running,done,popup,footer}.rs
crates/cachy-nichy/src/
  main.rs                          CLI, terminal loop, sudo/fallback suspension
  setup.rs                         --setup / --unsetup / --check
packaging/PKGBUILD
```

---

### Task 1: Workspace and protocol

**Files:**
- Create: `Cargo.toml`, `LICENSE`, `.gitignore`, `crates/nichy-proto/{Cargo.toml,src/lib.rs}`
- Test: `crates/nichy-proto/src/lib.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces (all `#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]`, `#[serde(tag = "type", rename_all = "snake_case")]` on enums):
  - `pub const PROTO_VERSION: u32 = 1;`
  - `pub enum Request { SysUpgrade { ignore: Vec<String> }, Proceed, Abort, Answer { id: u64, answer: Answer }, Cancel }`
  - `pub enum Answer { Yes, No, Choice(usize) }`
  - `pub enum Event { Hello { proto: u32, helper_version: String, libalpm: String }, Log { level: LogLevel, line: String }, Stage { stage: Stage }, DbSync { repo: String, done: u64, total: u64 }, Plan { install: Vec<Planned>, remove: Vec<String>, download_total: u64 }, Download { file: String, done: u64, total: u64 }, DownloadDone { file: String, ok: bool }, Progress { op: Op, pkg: String, percent: u8, current: usize, howmany: usize }, Hook { name: String, desc: Option<String>, pos: usize, total: usize }, Question { id: u64, q: Question }, Finished { ok: bool, error: Option<String>, upgraded: Vec<Planned> } }`
  - `pub struct Planned { name: String, old: Option<String>, new: String, download_size: u64 }`
  - `pub enum Stage { Sync, Prepare, Download, Install, Hooks, Done }` (also derive `PartialOrd, Ord, Eq, Copy`)
  - `pub enum Op { Install, Upgrade, Downgrade, Reinstall, Remove, Conflicts, Integrity, Keyring, Load, DiskSpace }`
  - `pub enum LogLevel { Error, Warning, Info, Debug }`
  - `pub enum Question { InstallIgnorepkg { pkg: String }, Replace { old: String, new: String, repo: String }, Conflict { pkg1: String, pkg2: String, reason: String }, Corrupted { file: String, reason: String }, ImportKey { fingerprint: String, uid: String }, SelectProvider { dep: String, providers: Vec<String> }, RemovePkgs { pkgs: Vec<String> } }`
  - `pub fn write_line<W: std::io::Write, T: Serialize>(w: &mut W, msg: &T) -> std::io::Result<()>` (one JSON object + `\n`, then flush)
  - `pub fn read_line<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error>`

- [ ] **Step 1: `git init`, workspace `Cargo.toml` (members `crates/*`, `edition = "2024"`, `license = "GPL-3.0-or-later"`, `[workspace.dependencies]` with the Tech Stack versions), `LICENSE` (GPL-3.0 text), `.gitignore` (`/target`).**

- [ ] **Step 2: Write the failing tests**

```rust
#[test] fn every_event_round_trips() {
    let evs = vec![
        Event::Hello { proto: PROTO_VERSION, helper_version: "0.1.0".into(), libalpm: "16.0.1".into() },
        Event::Question { id: 7, q: Question::SelectProvider { dep: "java-runtime".into(), providers: vec!["jre-openjdk".into(), "jre21-openjdk".into()] } },
        Event::Finished { ok: false, error: Some("boom".into()), upgraded: vec![] },
    ];
    for e in evs { let mut buf = Vec::new(); write_line(&mut buf, &e).unwrap();
        assert!(buf.ends_with(b"\n")); assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(read_line::<Event>(std::str::from_utf8(&buf).unwrap().trim_end()).unwrap(), e); }
}
#[test] fn request_wire_format_is_stable() {
    let mut buf = Vec::new(); write_line(&mut buf, &Request::Answer { id: 3, answer: Answer::Choice(1) }).unwrap();
    assert_eq!(String::from_utf8(buf).unwrap(), "{\"type\":\"answer\",\"id\":3,\"answer\":{\"choice\":1}}\n");
}
#[test] fn stages_are_ordered() { assert!(Stage::Sync < Stage::Download && Stage::Install < Stage::Hooks); }
```

- [ ] **Step 3: Run `cargo test -p nichy-proto` → FAIL (types missing).**
- [ ] **Step 4: Implement the types and two functions in `crates/nichy-proto/src/lib.rs`.** `Answer` uses serde's default externally-tagged form with `rename_all = "snake_case"` (that's what makes `{"choice":1}`).
- [ ] **Step 5: `cargo test -p nichy-proto` → PASS.**
- [ ] **Step 6: Commit** `feat(proto): helper wire protocol`

---

### Task 2: Test fixtures (fake root, packages, repos)

**Files:**
- Create: `crates/nichy-fixtures/{Cargo.toml,src/lib.rs}` (`publish = false`; deps `tar`, `zstd`, `flate2`, `tempfile`)

**Interfaces:**
- Produces:
  - `pub struct FakePkg { pub name: &'static str, pub version: &'static str, pub depends: Vec<&'static str>, pub files: Vec<(&'static str, &'static [u8])>, pub explicit: bool, pub desc: &'static str }` with `FakePkg::new(name, version) -> Self` (defaults: no deps, one file `usr/share/<name>/README`, explicit true, desc `"<name> test package"`) and builder methods `.dep(&str)`, `.file(path, bytes)`, `.as_dep()`, `.desc(&str)`.
  - `pub struct FakeSystem { pub dir: tempfile::TempDir, pub root: PathBuf, pub dbpath: PathBuf, pub repo_dir: PathBuf, pub conf: PathBuf }`
  - `impl FakeSystem { pub fn new() -> Self; pub fn install_local(&self, p: &FakePkg); pub fn publish(&self, repo: &str, pkgs: &[FakePkg]); pub fn add_server(&self, repo: &str, url: &str); }` (`add_server` appends a `[<repo>]` section with that `Server` and no packages; used for timeout tests)
  - `FakeSystem::new` writes `conf` = a `pacman.conf` with `RootDir`, `DBPath`, `CacheDir`, `LogFile`, `GPGDir` inside `dir`, `SigLevel = Never`, `Architecture = x86_64`, `HookDir = <dir>/hooks` (empty), no `[options]` hooks; `publish` builds `.pkg.tar.zst` files (with `.PKGINFO`: `pkgname`, `pkgver`, `pkgdesc`, `arch = x86_64`, `size`, `depend` lines; `.MTREE` omitted) and `<repo>.db` (gzip tar of `<name>-<ver>/desc` entries with `%FILENAME%`, `%NAME%`, `%VERSION%`, `%DESC%`, `%CSIZE%`, `%ISIZE%`, `%ARCH%`, `%DEPENDS%`) into `repo_dir`, and appends `[<repo>]\nServer = file://<repo_dir>` to `conf` once per repo. `install_local` writes `<dbpath>/local/<name>-<ver>/{desc,files}` (desc includes `%REASON%\n1` when `!explicit`) and the files under `root`, and `<dbpath>/local/ALPM_DB_VERSION` = `9`.

- [ ] **Step 1: Write the failing test** `fake_system_is_readable_by_pacman`: build a system with local `foo 1.0-1`, publish `core` with `foo 2.0-1`; run `pacman --config <conf> -Qi foo` and `pacman --config <conf> --dbpath <dbpath> -Sy` then `-Qu` with `LC_ALL=C`; assert stdout of `-Qu` is `foo 1.0-1 -> 2.0-1\n`. (Uses the system's pacman read-only against the temp dbpath; `-Sy` into a temp dbpath doesn't need root.)
- [ ] **Step 2: `cargo test -p nichy-fixtures` → FAIL.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: `cargo test -p nichy-fixtures` → PASS.**
- [ ] **Step 5: Commit** `test: fake pacman systems for tests`

---

### Task 3: libalpm handle and package info

**Files:**
- Create: `crates/nichy-alpm/{Cargo.toml,src/lib.rs,src/handle.rs,src/info.rs}`
- Test: `crates/nichy-alpm/tests/info.rs`

**Interfaces:**
- Produces:
  - `pub struct ConfPaths { pub conf: PathBuf, pub dbpath_override: Option<PathBuf> }` with `Default` = `/etc/pacman.conf`, no override.
  - `pub fn open(paths: &ConfPaths) -> anyhow::Result<(alpm::Alpm, pacmanconf::Config)>`: parse with `pacmanconf::Config::from_file`, apply override to `db_path`, build via `alpm_utils::alpm_with_conf`.
  - `pub fn libalpm_version() -> String` (`alpm::version()`).
  - `pub struct PkgInfo { pub name: String, pub version: String, pub desc: String, pub url: Option<String>, pub explicit: bool, pub required_by: Vec<String>, pub optional_for: Vec<String>, pub installed_size: u64, pub is_kernel: bool }`
  - `pub fn local_info(alpm: &alpm::Alpm, name: &str) -> Option<PkgInfo>`
  - `pub fn is_kernel(files: impl IntoIterator<Item = impl AsRef<str>>) -> bool`: true iff some path matches `usr/lib/modules/<anything>/vmlinuz`.

- [ ] **Step 1: Write failing tests** (with `nichy-fixtures` as dev-dep):

```rust
#[test] fn info_reports_reason_and_reverse_deps() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("libfoo", "1.0-1").as_dep());
    s.install_local(&FakePkg::new("app", "2.0-1").dep("libfoo"));
    let (alpm, _) = open(&ConfPaths { conf: s.conf.clone(), dbpath_override: None }).unwrap();
    let i = local_info(&alpm, "libfoo").unwrap();
    assert!(!i.explicit); assert_eq!(i.required_by, vec!["app"]); assert_eq!(i.desc, "libfoo test package");
    assert!(local_info(&alpm, "app").unwrap().explicit);
    assert!(local_info(&alpm, "nope").is_none());
}
#[test] fn kernel_detection() {
    assert!(is_kernel(["usr/lib/modules/7.3.7-1-cachyos/vmlinuz"]));
    assert!(!is_kernel(["usr/lib/modules/7.3.7-1-cachyos/kernel/foo.ko.zst", "usr/src/linux/vmlinuz"]));
}
#[test] fn libalpm_is_16() { assert!(libalpm_version().starts_with("16.")); }
```

- [ ] **Step 2: `cargo test -p nichy-alpm` → FAIL.** If it fails to *build* because `alpm`'s `checkver` rejects libalpm 16.0.1, switch the dependency to the `alpm.rs` git revision that supports libalpm 16 and note the rev in `Cargo.toml`.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: `cargo test -p nichy-alpm` → PASS.**
- [ ] **Step 5: Commit** `feat(alpm): handle from pacman.conf and package info`

---

### Task 4: Holds and paths

**Files:**
- Create: `crates/nichy-core/{Cargo.toml,src/lib.rs,src/paths.rs,src/holds.rs}`

**Interfaces:**
- Produces:
  - `pub struct Paths { pub config_dir: PathBuf, pub state_dir: PathBuf }`, `Paths::from_env() -> Self` (`$XDG_CONFIG_HOME/cachy-nichy`, default `~/.config/cachy-nichy`; `$XDG_STATE_HOME/arch-update`, default `~/.local/state/arch-update`), and `Paths::in_dir(root: &Path) -> Self` for tests.
  - `pub struct Holds { pub held: BTreeSet<String> }` serialized as TOML `held = ["a", "b"]`.
  - `impl Holds { pub fn load(p: &Paths) -> anyhow::Result<Self>; pub fn save(&self, p: &Paths) -> anyhow::Result<()>; pub fn toggle(&mut self, name: &str) -> bool /* true = now held */; }`
  - `load` of a missing file → empty. `save` writes atomically (temp file + rename), creating the dir.

- [ ] **Step 1: Failing tests:** `missing_file_is_empty`, `toggle_save_load_round_trip` (toggle "mesa" → true, save, load → contains "mesa"; toggle again → false), `corrupt_file_is_an_error_not_a_reset` (write `held = 3`, `load` returns `Err`, file untouched).
- [ ] **Step 2: Run `cargo test -p nichy-core holds` → FAIL.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(core): holds`

---

### Task 5: Update check (no root)

**Files:**
- Create: `crates/nichy-alpm/src/check.rs`
- Test: `crates/nichy-alpm/tests/check.rs`

**Interfaces:**
- Consumes: `open`, `ConfPaths`, `local_info`, `is_kernel` (Task 3).
- Produces:
  - `pub struct Update { pub name: String, pub old: String, pub new: String, pub repo: String, pub download_size: u64, pub info: PkgInfo, pub held: bool }`
  - `pub fn sync_temp(conf: &Path, tmp: &Path, timeout: Duration) -> anyhow::Result<PathBuf>`: checkupdates-style. Creates `tmp/db`, symlinks `tmp/db/local` → the real `<DBPath>/local`, copies existing `<DBPath>/sync/*.db` into `tmp/db/sync` (speeds up), then syncs all repos into it. Returns the temp dbpath. Errors after `timeout` with message `timed out after <n>s`.
  - `pub fn compute(alpm: &alpm::Alpm, held: &BTreeSet<String>) -> Vec<Update>`: for every local package with `pkg.sync_new_version(alpm.syncdbs())`, sorted by name. `download_size` = `new.download_size()`.
  - The caller runs the sync on a blocking thread (`tokio::task::spawn_blocking`); the TUI calls it with `timeout = 60s`.

- [ ] **Step 1: Failing tests:**

```rust
#[test] fn finds_updates_and_marks_holds() {
    let s = FakeSystem::new();
    s.install_local(&FakePkg::new("foo", "1.0-1")); s.install_local(&FakePkg::new("bar", "1.0-1"));
    s.install_local(&FakePkg::new("linux-test", "7.3.6-1").file("usr/lib/modules/7.3.6/vmlinuz", b"k"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1"), FakePkg::new("bar", "1.0-1"),
        FakePkg::new("linux-test", "7.3.7-1").file("usr/lib/modules/7.3.7/vmlinuz", b"k")]);
    let tmp = tempfile::tempdir().unwrap();
    let db = sync_temp(&s.conf, tmp.path(), Duration::from_secs(10)).unwrap();
    let (alpm, _) = open(&ConfPaths { conf: s.conf.clone(), dbpath_override: Some(db) }).unwrap();
    let ups = compute(&alpm, &["foo".to_string()].into());
    assert_eq!(ups.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), ["foo", "linux-test"]);
    assert!(ups[0].held && ups[0].old == "1.0-1" && ups[0].new == "2.0-1" && ups[0].repo == "core");
    assert!(ups[1].info.is_kernel);
    // the real local db is never written to
    assert!(!s.dbpath.join("sync").join("core.db").exists());
}
#[test] fn sync_times_out_and_reports() {
    // Server pointing at a TCP listener that accepts and never answers.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let s = FakeSystem::new(); s.add_server("core", &format!("http://{}", l.local_addr().unwrap()));
    let tmp = tempfile::tempdir().unwrap();
    let err = sync_temp(&s.conf, tmp.path(), Duration::from_secs(2)).unwrap_err();
    assert!(err.to_string().contains("timed out after 2s"));
}
```

  Note on `is_kernel` for the *new* version: use the old (local) package's file list. That's what is installed now, and sync dbs don't carry file lists.

- [ ] **Step 2: Run `cargo test -p nichy-alpm --test check` → FAIL.**
- [ ] **Step 3: Implement.** For the timeout, run the alpm sync on a thread and wait on a channel with `recv_timeout`; on timeout return the error and let the thread finish in the background (it only touches `tmp`).
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(alpm): checkupdates-style update check`

---

### Task 6: Root helper: sysupgrade transaction

**Files:**
- Create: `crates/nichy-helper/{Cargo.toml,src/main.rs,src/txn.rs,src/questions.rs}` (bin name `cachy-nichy-helper`)
- Test: `crates/nichy-helper/tests/txn.rs`

**Interfaces:**
- Consumes: `nichy-proto` (all), `nichy-alpm::{open, ConfPaths}`.
- Produces: binary `cachy-nichy-helper [--config <pacman.conf>]` (default `/etc/pacman.conf`). Behaviour:
  1. Writes `Event::Hello { proto: PROTO_VERSION, helper_version: env!("CARGO_PKG_VERSION"), libalpm: alpm::version() }`.
  2. Waits for `Request::SysUpgrade { ignore }`. Builds the handle, adds every `ignore` name to the ignore list, registers callbacks (download, progress, event, question, log), and calls `log_action("cachy-nichy", "starting full system upgrade\n")`.
  3. `Stage::Sync`: updates sync dbs, emitting `DbSync`.
  4. `Stage::Prepare`: `trans_init(TransFlag::NONE)`, `sync_sysupgrade(false)`, `trans_prepare`. Then emits `Plan` (install = `trans_add` list with old version from localdb; remove = `trans_remove`). If the plan is empty: `Finished { ok: true, error: None, upgraded: [] }`, then exit.
  5. Waits for `Proceed` or `Abort`. On `Abort`: release the transaction, then `Finished { ok: false, error: Some("Cancelled".into()), upgraded: [] }`.
  6. `Stage::Download`, then `Stage::Install`, then `Stage::Hooks` (emitted when the corresponding alpm events arrive), all inside `trans_commit`. Then `Finished { ok: true, upgraded: <plan.install> }` and `Stage::Done`.
  7. A `Cancel` request during the download phase calls `alpm_sys::alpm_trans_interrupt` on the raw handle pointer. A stdin reader thread does this, holding the pointer in an `Arc<AtomicPtr<_>>` that is set only between `trans_init` and `trans_release`. After the install phase has started, a `Cancel` is ignored and logged.
  8. Error messages (`Finished.error`), mapped from alpm errors in `txn.rs::describe(err, held: &[String]) -> String`:
     - `HandleLock` → `Another package manager is running (database locked: <dbpath>/db.lck)`
     - prepare `UnsatisfiedDeps` where the missing dep's name is in `ignore` → `<dep> is held back but <pkg> needs it. Release the hold on <dep> (h) and try again.`
     - other `UnsatisfiedDeps` → `<pkg> needs <dep>, which can't be installed` (one line each)
     - `ConflictingDeps` → `<a> and <b> conflict`
     - `FileConflicts` → `<file> exists in both <a> and <b>` (or `... already exists on disk (owned by nothing)`)
     - anything else → alpm's own message
- Questions (`questions.rs`): `fn to_proto(q: &alpm::AnyQuestion) -> Question` and `fn apply(q: &mut alpm::AnyQuestion, a: &Answer)`. An `InstallIgnorepkg` question whose package is in `ignore` is answered `No` by the helper without asking (a hold always holds). Any other question is sent as `Event::Question` with an increasing id. The helper then blocks on the answer channel for a matching `Answer`. If stdin closes, it applies the default answer (Task 9 table) and continues to a clean failure.

- [ ] **Step 1: Failing integration tests.** They run the built binary (`env!("CARGO_BIN_EXE_cachy-nichy-helper")`) as the current user against a `FakeSystem` root; libalpm doesn't require root itself. A small driver `fn drive(conf, script: impl FnMut(&Event) -> Option<Request>) -> Vec<Event>` lives in the test file.

```rust
#[test] fn upgrades_and_streams_events() {
    let s = FakeSystem::new(); s.install_local(&FakePkg::new("foo", "1.0-1"));
    s.publish("core", &[FakePkg::new("foo", "2.0-1")]);
    let evs = drive(&s.conf, |e| match e { Event::Hello{..} => Some(Request::SysUpgrade{ ignore: vec![] }),
                                           Event::Plan{..} => Some(Request::Proceed), _ => None });
    assert!(matches!(&evs[0], Event::Hello { proto: 1, .. }));
    let plan = evs.iter().find_map(|e| if let Event::Plan{install, ..} = e { Some(install.clone()) } else { None }).unwrap();
    assert_eq!(plan, vec![Planned{ name: "foo".into(), old: Some("1.0-1".into()), new: "2.0-1".into(), download_size: plan[0].download_size }]);
    assert!(evs.iter().any(|e| matches!(e, Event::Progress { op: Op::Upgrade, pkg, .. } if pkg == "foo")));
    assert!(matches!(evs.iter().rev().find(|e| matches!(e, Event::Finished{..})), Some(Event::Finished { ok: true, .. })));
    assert!(s.root.join("usr/share/foo/README").exists());
    assert!(s.dbpath.join("local/foo-2.0-1").exists());
}
#[test] fn abort_at_plan_changes_nothing() { /* answer Abort; Finished{ok:false, error:Some("Cancelled")}; local/foo-1.0-1 still present */ }
#[test] fn locked_db_reports_lock() { /* touch <dbpath>/db.lck; Finished.error starts with "Another package manager is running" */ }
#[test] fn hold_conflict_names_the_hold() {
    // local: libbar 1.0-1 (dep), app 1.0-1 (dep libbar). repo: libbar 2.0-1, app 2.0-1 depends "libbar>=2.0".
    // SysUpgrade{ignore:["libbar"]} → Finished.error == "libbar is held back but app needs it. Release the hold on libbar (h) and try again."
}
#[test] fn held_package_is_not_upgraded() { /* foo held, bar not: plan contains only bar; foo stays 1.0-1 */ }
#[test] fn closed_stdin_at_plan_is_clean_failure() { /* drop stdin after Plan; Finished{ok:false}; nothing installed */ }
```

- [ ] **Step 2: Run `cargo test -p nichy-helper` → FAIL.**
- [ ] **Step 3: Implement `main.rs` (I/O threads, request loop), `txn.rs`, `questions.rs`.** stdout writes go through one `Mutex<Stdout>` via `write_line`. alpm's `Alpm` handle stays on the main thread.
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(helper): libalpm sysupgrade with streamed events`

---

### Task 7: Helper client

**Files:**
- Create: `crates/nichy-core/src/client.rs`
- Test: `crates/nichy-core/tests/client.rs`

**Interfaces:**
- Consumes: `nichy-proto`; the helper binary (Task 6).
- Produces:
  - `pub const HELPER_PATH: &str = "/usr/lib/cachy-nichy/cachy-nichy-helper";`
  - `pub enum Launch { Sudo, Direct(PathBuf) }`. `Sudo` runs `sudo -n <helper>`. `Direct` (tests, debug builds) runs the path as is. `pub fn default_launch() -> Launch`: in debug builds, `CACHY_NICHY_HELPER=<path>` → `Direct(path)`; otherwise `Sudo`.
  - `pub fn sudo_validate() -> std::io::Result<bool>`: runs `sudo -v` with inherited stdio (the caller has left the TUI); `Ok(false)` if refused.
  - `pub struct HelperClient { pub events: tokio::sync::mpsc::Receiver<Event>, tx: ... }` with `pub async fn start(launch: Launch, extra_args: &[String]) -> Result<Self, ClientError>` and `pub async fn send(&self, r: Request) -> Result<(), ClientError>`.
  - `start` reads the first event within 10 s. It must be `Hello` with `proto == PROTO_VERSION` and `libalpm` major equal to `nichy_alpm::libalpm_version()`'s major, otherwise `ClientError::Mismatch { expected, got }`. A spawn failure gives `ClientError::Spawn(io::Error)`.
  - When the helper's stdout closes without a `Finished`, the client synthesizes `Event::Finished { ok: false, error: Some("The helper stopped unexpectedly (exit status <code>)".into()), upgraded: vec![] }` before closing `events`.
  - All helper stderr lines are forwarded as `Event::Log { level: Warning, line }`.

- [ ] **Step 1: Failing tests** (helper started `Direct` against a `FakeSystem`): `client_runs_a_full_upgrade` (Hello is consumed by `start`; send `SysUpgrade`, `Proceed`; receive `Finished{ok:true}`); `mismatch_is_reported` (`Direct` to a script that prints a Hello with `proto: 99` → `ClientError::Mismatch`); `helper_crash_synthesizes_failure` (`Direct` to a script that prints a valid Hello and exits 3 → last event `Finished{ok:false}` whose error mentions `exit status 3`).
- [ ] **Step 2: Run `cargo test -p nichy-core --test client` → FAIL.**
- [ ] **Step 3: Implement with `tokio::process::Command`** (`stdin`/`stdout`/`stderr` piped, `kill_on_drop(false)`: the helper must never be killed mid-transaction because the TUI went away).
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(core): helper client`

---

### Task 8: Arch news and tray state

**Files:**
- Create: `crates/nichy-core/src/news.rs`, `crates/nichy-core/src/tray.rs`
- Test: `crates/nichy-core/tests/fixtures/news.xml` (a saved copy of the RSS with 3 items), inline unit tests.

**Interfaces:**
- Produces:
  - `pub struct NewsItem { pub title: String, pub link: String, pub date: chrono::NaiveDate, pub body_text: String }` (`body_text`: the HTML description reduced to plain text, paragraphs kept).
  - `pub fn parse_rss(xml: &str) -> anyhow::Result<Vec<NewsItem>>`, `pub async fn fetch() -> anyhow::Result<Vec<NewsItem>>` (`https://archlinux.org/feeds/news/`, 15 s timeout, run in `spawn_blocking` with `ureq`).
  - `pub fn unread(items: &[NewsItem], last_update_run: Option<NaiveDate>) -> Vec<&NewsItem>` (`date >= last_update_run`; all items if `None`).
  - `pub fn mentions<'a>(items: &'a [NewsItem], pkg: &str) -> Vec<&'a NewsItem>`: the title contains `pkg` as a whole word (case-insensitive; word chars are `[A-Za-z0-9+._-]`). Only for names of 3+ chars.
  - `tray`: `pub fn read_last_update_run(p: &Paths) -> Option<NaiveDate>`; `pub fn after_successful_update(p: &Paths, today: NaiveDate, remaining_held: &[String]) -> anyhow::Result<()>`; `pub fn filter_held(p: &Paths, held: &BTreeSet<String>) -> anyhow::Result<()>`.
  - `after_successful_update`: writes `last_updates_check_packages` with only the lines whose first word is in `remaining_held`; rebuilds `last_updates_check` as the concatenation of `_packages`, `_aur`, `_flatpak` (missing = empty); writes `last_update_run` = `YYYY-MM-DD\n`; then sets the icon.
  - `filter_held`: removes lines whose first word is held from `_packages`, `_aur` and `last_updates_check`, then sets the icon.
  - Setting the icon: style and colourblind suffix come from the current `tray_icon` content. `cachy-update_updates-available-<style><cb>` or `cachy-update-<style>`, where `<cb>` is `-cb` or empty; default style `blue`. Write `cachy-update_updates-available-<style><cb>\n` if `last_updates_check` is non-empty, else `cachy-update-<style>\n`.

- [ ] **Step 1: Failing tests:** `parses_fixture_rss` (3 items, first title/date as in the fixture); `unread_since_last_run`; `mentions_whole_words_only` (`"mesa"` matches `"Mesa 25.3 requires manual intervention"`, not `"mesamorph"`; `"gc"` never matches); `held_lines_are_filtered_and_icon_turns_up_to_date` (packages file `mesa 1 -> 2\n`, held `{mesa}`, icon `cachy-update_updates-available-blue-cb` → `last_updates_check` empty, icon `cachy-update-blue`); `successful_update_keeps_held_and_records_date` (held `foo` remains listed, icon stays updates-available, `last_update_run` = `2026-11-30`).
- [ ] **Step 2: Run `cargo test -p nichy-core` → FAIL.**
- [ ] **Step 3: Implement** (`quick-xml` for RSS; a small tag-stripper for the description: `<p>`/`<br>` become newlines, entities decoded).
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(core): Arch news and cachy-update tray state`

---

### Task 9: TUI foundation and app state

**Files:**
- Create: `crates/nichy-tui/{Cargo.toml,src/lib.rs}`, copy from `../puppy/crates/puppy-tui/src/`: `theme.rs`, `format.rs`, `widgets/progress.rs` → `progress.rs`, `app/split.rs` → `split.rs` (fix `crate::` paths; add a header `// Adapted from puppy (MIT OR Apache-2.0), crates/puppy-tui/src/<file>`; drop the puppy-only `SegActive/SegDone/SegTodo` tokens if unused).
- Create: `crates/nichy-tui/src/app.rs`

**Interfaces:**
- Consumes: `Update`, `PkgInfo` (Task 5), `NewsItem` (Task 8), `Question`, `Answer`, `Event` (Task 1).
- Produces:
  - `pub enum Screen { Checking, CheckFailed(String), Updates, Running(RunState), Done(DoneState) }`. `RunState` and `DoneState` come from Task 10.
  - `pub enum Popup { ConfirmUpdate, News { idx: usize }, HoldWarning { pkg: String, required_by: Vec<String> }, Question { id: u64, q: Question, sel: usize }, Plan { install: Vec<Planned>, remove: Vec<String>, download_total: u64 }, CantStop, Fallback { reason: String }, Help }`
  - `pub enum Effect { None, Quit, Recheck, StartUpgrade { ignore: Vec<String> }, Send(Request), SaveHolds, RunFallback, OpenUrl(String), RecordSuccess }`
  - `pub struct App { pub screen: Screen, pub popup: Option<Popup>, pub updates: Vec<Update>, pub sel: usize, pub filter: Option<String>, pub holds: Holds, pub news: Vec<NewsItem>, pub unread_news: usize, pub checked_at: Option<std::time::SystemTime>, pub theme: Theme, pub split: Split }`
  - `impl App { pub fn handle_key(&mut self, k: crossterm::event::KeyEvent) -> Effect; pub fn on_event(&mut self, e: Event) -> Effect; pub fn visible(&self) -> Vec<usize> /* indexes after filter */ }`
  - Keys on Updates: `↑/↓/j/k/PgUp/PgDn/g/G` move; `u` → `Popup::ConfirmUpdate`; `h` toggles the hold on the selected package. Holding a package with non-empty `required_by` first shows `HoldWarning`; on confirm (`y`) → `Effect::SaveHolds`. `/` starts a filter; `n` opens the first unread news; `r` → `Recheck`; `o` → `OpenUrl(info.url)`; `?` → Help; `q` → Quit.
  - `ConfirmUpdate`: Enter or `y` → `StartUpgrade { ignore: held names }` (default Yes); `n`/Esc closes.
  - `Plan` popup: Enter or `y` → `Send(Proceed)`; `n`/Esc → `Send(Abort)`.
  - `Question` popup: Enter → `Send(Answer{id, answer})` with the selection. The initial selection is the pacman default:

    | Question            | Default         |
    |---------------------|-----------------|
    | InstallIgnorepkg    | No              |
    | Replace             | Yes             |
    | Conflict            | No              |
    | Corrupted (delete)  | Yes             |
    | ImportKey           | Yes             |
    | SelectProvider      | `Choice(0)`     |
    | RemovePkgs          | No              |

  - Ctrl-C/`q` while Running: `CantStop` popup if `RunState.stage >= Stage::Install`, else `Send(Cancel)`.
  - **Interrupting** is allowed only before commit and during downloads (see Global Constraints for the copy).

- [ ] **Step 1: Failing unit tests** in `app.rs`: `enter_on_confirm_starts_upgrade_with_holds`; `hold_with_dependents_warns_first`; `question_defaults_match_pacman` (one assert per row of the table); `ctrl_c_during_install_refuses`; `ctrl_c_during_download_cancels`; `filter_narrows_and_clamps_selection`.
- [ ] **Step 2: Run `cargo test -p nichy-tui` → FAIL.**
- [ ] **Step 3: Copy the puppy files, implement `app.rs`.**
- [ ] **Step 4: Run → PASS** (puppy's own unit tests in the copied files must pass too).
- [ ] **Step 5: Commit** `feat(tui): app state and puppy theme`

---

### Task 10: Run-state reducer and done state

**Files:**
- Create: `crates/nichy-tui/src/run_state.rs`

**Interfaces:**
- Consumes: `Event`, `Stage`, `Planned`.
- Produces:
  - `pub struct RunState { pub stage: Stage, pub started: Instant, pub dbs: Vec<(String, u64, u64)>, pub plan: Option<(Vec<Planned>, u64)>, pub downloads: BTreeMap<String, (u64, u64)>, pub downloaded: u64, pub speed: Meter, pub pkgs_done: usize, pub pkgs_total: usize, pub current: Option<(Op, String, u8)>, pub hook: Option<(String, usize, usize)>, pub log: VecDeque<String> /* cap 2000 */ }`
  - `pub fn apply(&mut self, e: &Event)`. `Meter` is a small moving average over the last 3 s of download bytes.
  - `pub struct DoneState { pub ok: bool, pub error: Option<String>, pub upgraded: Vec<Planned>, pub kernel_updated: bool, pub log_tail: Vec<String> /* last 20 */ }`
  - `pub fn finish(rs: &RunState, e: &Event /* Finished */, kernels: &BTreeSet<String>) -> DoneState`. `kernel_updated` is true iff an upgraded name is in `kernels` (names whose `info.is_kernel`).
  - `App::on_event` routes events into `RunState::apply`. `Plan` and `Question` open popups. `Finished` → `Screen::Done(finish(..))`, returning `Effect::RecordSuccess` if `ok` (the main loop then calls `tray::after_successful_update`), else `Effect::None`.

- [ ] **Step 1: Failing tests:** `download_progress_accumulates` (two files, partial events → `downloaded` = sum of `done`); `install_progress_tracks_current_and_count`; `hooks_set_stage`; `helper_exit_without_finished_is_failure` (feed the client's synthesized `Finished{ok:false, error:"The helper stopped unexpectedly…"}` → `DoneState.ok == false`, `log_tail` has the last 20 lines, and the `Effect` is **not** `RecordSuccess`); `kernel_upgrade_sets_flag`.
- [ ] **Step 2: Run → FAIL.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(tui): run progress reducer`

---

### Task 11: Screens

**Files:**
- Create: `crates/nichy-tui/src/ui/{mod.rs,updates.rs,detail.rs,running.rs,done.rs,popup.rs,footer.rs}`
- Test: `crates/nichy-tui/tests/render.rs` (ratatui `TestBackend`, buffer-to-string snapshots compared against literal expected lines for the key rows)

**Interfaces:**
- Consumes: `App`, `RunState`, `DoneState`, `Theme`, `ProgressBar`, `Split`, `format::*`.
- Produces: `pub fn draw(f: &mut ratatui::Frame, app: &App)`.
- Layouts (follow the spec's sketches; these are the fixed strings):
  - Title bar: ` Updates · <n> repo` + (`· <h> held` if any) on the left; on the right `⟳ checked <humantime> ago`.
  - News banner (when `unread_news > 0`): ` ⓘ Arch news (<Mon DD>): <title> (n to read)`.
  - List row: marker `●` (explicit) or `○` (dependency), or `⏸` when held, then name, then `old → new`. Kernel rows get a second line `  ⚠ kernel: reboot after`.
  - Detail pane: `<name>  <old> → <new>   (<bytes>)`, the description, a blank line, `Why installed: you installed it` / `Why installed: dependency of <first 3>, (+N)`, `Optional for: …` (omitted if empty), `Upstream: <url>`, `Arch news mentioning it: <title>` or `—`. If held: `⏸ Held back. Release with h.`
  - Running: the step line ` Updating · step <i> of 4: <stage>`, where the steps are 1 sync, 2 download, 3 install, 4 hooks. Then one bordered row per stage with its own `ProgressBar`, and a log pane showing the last lines (`l` toggles full height).
  - Done: `✓ System updated: <n> packages` or `✗ Update failed`, followed by the error and the log tail. With `kernel_updated`: `A new kernel was installed. Reboot when convenient to start using it.` and `Network and Bluetooth will pick up their updates after the reboot.` Footer: `q quit`.
  - `Checking`: `Checking for updates…` with an indeterminate bar. `CheckFailed`: `Couldn't check for updates: <reason>` and `r retry`. Zero updates: `Your system is up to date.`
- Footer: key hints for the current screen/popup, in puppy's footer style.

- [ ] **Step 1: Failing render tests:** `updates_screen_shows_list_and_detail` (sample app with mesa, libxkbcommon dep, linux-cachyos kernel, one held; assert specific row substrings and the detail lines above); `running_screen_shows_stages`; `done_screen_kernel_message`; `check_failed_shows_retry`; `renders_at_20x5_and_with_2000_rows` (no panic; long names truncated with `…`).
- [ ] **Step 2: Run `cargo test -p nichy-tui --test render` → FAIL.**
- [ ] **Step 3: Implement the screens.** Popups use the same centered-box approach as puppy's `ui/popup.rs` (rewritten for this App; don't copy its puppy-specific body).
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit** `feat(tui): updates, running and done screens`

---

### Task 12: The binary: event loop, sudo, fallback, setup

**Files:**
- Create: `crates/cachy-nichy/{Cargo.toml,src/main.rs,src/setup.rs}`, `packaging/PKGBUILD`, `README.md`

**Interfaces:**
- Consumes: everything above.
- Produces the CLI:
  - `cachy-nichy`: the TUI.
  - `cachy-nichy --check`: runs `arch-update --check` (inherits its notifications, AUR and flatpak checks), then `tray::filter_held`, and exits with its status.
  - `cachy-nichy --setup` writes:
    - `~/.local/share/applications/arch-update.desktop`: a copy of `/usr/share/applications/arch-update.desktop` with `Exec=cachy-nichy`.
    - `~/.config/systemd/user/arch-update.service.d/cachy-nichy.conf`, containing `[Service]\nExecStart=\nExecStart=/usr/bin/cachy-nichy --check\n`.
    - Then runs `systemctl --user daemon-reload`.
  - `cachy-nichy --unsetup`: removes exactly those two files and runs `daemon-reload`.
  - `setup.rs` functions take a `home: &Path` and a `systemctl: &dyn Fn(&[&str]) -> io::Result<()>` so they can be tested in a temp dir.
- Main loop: tokio `select!` over the crossterm `EventStream`, helper events, and the check/news futures. Draw at most every 50 ms and on each input. The startup check runs `sync_temp` + `compute` (60 s timeout) and the news fetch in parallel; a news failure is silent (no banner).
- `Effect::StartUpgrade` does the following:
  1. Leave the alternate screen and raw mode, then print `Authenticating to update the system…`.
  2. `sudo_validate()`. If refused, return to the Updates screen with a toast `Authentication failed`.
  3. Re-enter the TUI and call `HelperClient::start(default_launch(), &[])`.
  4. Send `SysUpgrade { ignore }`.
  - On `ClientError::Mismatch` or `Spawn` → `Popup::Fallback { reason }` with the text `The updater helper doesn't match this system (<reason>). Run a plain "sudo pacman -Syu" in the terminal instead?`. The default is Yes. `RunFallback` leaves the TUI, runs `sudo pacman -Syu` with inherited stdio, waits for a key, and comes back to a Done screen built from its exit status.
- `Effect::RecordSuccess` → `tray::after_successful_update(paths, today, held_names_still_pending)`.
- The terminal is restored on panic (install a panic hook, as puppy does).
- PKGBUILD: `pkgname=cachy-nichy`, `depends=(pacman cachy-update sudo)`, `makedepends=(cargo)`, installs `/usr/bin/cachy-nichy` and `/usr/lib/cachy-nichy/cachy-nichy-helper` (mode 755, root-owned), `license=(GPL-3.0-or-later)`, built from the local checkout (`source=()`, `build()` uses `$startdir`).

- [ ] **Step 1: Failing tests** in `setup.rs`: `setup_writes_desktop_and_dropin` (Exec line rewritten; other lines like `Icon=cachy-update-blue` and `Terminal=true` kept; drop-in content exact; `daemon-reload` called); `unsetup_removes_only_ours` (an unrelated file in the same dirs survives).
- [ ] **Step 2: Run `cargo test -p cachy-nichy` → FAIL.**
- [ ] **Step 3: Implement `setup.rs`, then `main.rs`.**
- [ ] **Step 4: Run `cargo test --workspace` → all PASS. `cargo clippy --workspace -- -D warnings` → clean.**
- [ ] **Step 5: Commit** `feat: cachy-nichy binary, setup and packaging`

---

### Task 13: Verify on the real system

No code. Each step is a check with an expected result. Report anything that differs.

- [ ] **Step 1:** `cd packaging && makepkg -si`. Expected: the package installs; `ls -l /usr/lib/cachy-nichy/cachy-nichy-helper` shows `root root` and mode `-rwxr-xr-x`.
- [ ] **Step 2:** `cachy-nichy` (without `--setup`). Expected: within 60 s the list matches `checkupdates` output (same names and versions); detail pane for a dependency shows "dependency of …"; `q` quits; terminal restored.
- [ ] **Step 3:** Hold a package (`h`), quit, run `cachy-nichy --check`. Expected: the held package is absent from `~/.local/state/arch-update/last_updates_check`; with only held updates pending, `tray_icon` reads `cachy-update-blue`.
- [ ] **Step 4:** `cachy-nichy --setup`, then click the tray icon. Expected: a terminal opens with cachy-nichy.
- [ ] **Step 5: Stop and ask the owner** before running a real update (`u`): it changes their system. With their go-ahead: run it. Expected:
  - Every stage shows progress.
  - `/var/log/pacman.log` shows the transaction under `[ALPM]`, plus the `cachy-nichy` log line.
  - snapper shows a pre/post pair from `snap-pac`.
  - The tray icon goes green.
  - `last_update_run` is today.
- [ ] **Step 6:** `cachy-nichy --unsetup`. Expected: the tray click opens `cachy-update` again.
