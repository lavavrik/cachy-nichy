# cachy-nichy post-update summary (plan 2 of 4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the Done screen into an actionable summary of what's left after an update:
- reboot (new kernel)
- service restarts that never touch network or Bluetooth, checked afterwards
- a `kernel-modules-hook` suggestion
- `.pacnew` files
- package cache cleanup
- packages that are no longer needed

**Architecture:**
- Unprivileged facts (pacnew list, cache dry-run, orphans, kernel state) are gathered by the TUI.
- Everything that needs root goes through the existing helper. The helper now accepts one *operation* per process: `SysUpgrade` (existing), `ScanServices`, `RestartServices`, `CleanCache`, `InstallPackages` or `Pacnew`.
- The helper re-validates every operation against its own fresh scan. It never trusts names or paths from the TUI.
- Pure parsing lives in a new dependency-free crate, `nichy-post`, shared by the helper and the TUI side.

**Tech Stack:** as plan 1. pacman-contrib tools: `checkservices`, `paccache`, `pacdiff`.

**Spec:** `.superpowers/specs/2026-11-30-cachy-nichy-design.md`, section "Post-update summary". It also uses "Prompt defaults" and "Constraints".

## Global Constraints

- Everything in plan 1's Global Constraints still holds (`.superpowers/plans/2026-11-30-cachy-nichy-core.md`).
- **Network and Bluetooth services are never offered for restart and never restarted, whether or not the kernel changed.**
  - Units: `NetworkManager*`, `iwd`, `wpa_supplicant*`, `bluetooth`, `systemd-networkd`, `systemd-resolved`, `ModemManager`.
  - The TUI lists them as "applies after reboot" with the line: `Restarting these mid-session can leave you without wifi or Bluetooth, so they pick up the update when you reboot.`
  - The helper refuses them too, even if asked.
- **Display-manager services are excluded from the service scan**, as cachy-update does: `gdm plasmalogin sddm lightdm lxdm slim xdm greetd nodm ly lemurs` (each `.service`).
- **Service restarts:**
  - Run `systemctl daemon-reload` first.
  - Then restart each selected unit one at a time.
  - Then wait 3 s and check `systemctl is-active <unit>`.
  - Show ✓ or ✗ per unit, with the state text.
- **Prompt defaults (fixed):**
  - Clean package cache: **Yes**.
  - Process `.pacnew`: **Yes**.
  - Reboot now: **No**.
  - Services: **none selected**.
  - Replacing a *sensitive* config with its `.pacnew` (list in Task 1): **No**, with a warning.
- **Cache keep counts and diff program** come from `arch-update.conf`, parsed with upstream's rules (`/usr/share/arch-update/lib/config.sh:59-67, 90-91`):
  - `KeepOldPackages`, default `3`
  - `KeepUninstalledPackages`, default `0`
  - `DiffProg`, default unset
- **`kernel-modules-hook`** is only ever installed when the user asks. Only that one package name may be installed through the helper.
  - After installing it, the helper runs `systemctl enable linux-modules-cleanup.service`. A failure there is logged, not fatal.
- **Orphans** are only reported here, never removed. Removal is plan 3.
- **`.pacnew` merge** runs `pacdiff` (with `DiffProg`) over all pending files in the terminal, as cachy-update does; pacdiff has no single-file mode. Viewing the diff, replacing and removing are per file inside the app.
- `PROTO_VERSION` becomes `2`.

## Review Focus

1. **The sudo timestamp has expired** by the time the user acts on the summary. Starting a helper operation must re-authenticate (suspend, then `sudo -v`, then retry once). It must not show the "helper couldn't start" fallback. Test: Task 8 `op_launch_reauthenticates_once`.
2. **Replacing `/etc/resolv.conf` with its `.pacnew`** would break DNS. Sensitive files get a warning, and their confirm defaults to No. Test: Task 6 `sensitive_pacnew_replace_defaults_to_no`.
3. **A restarted service doesn't come back.** The result shows ✗ with the unit's state, and the services item stays open rather than reading "done". Test: Task 4 `restart_reports_inactive_unit`.
4. **pacman-contrib tools are missing**, or one of them fails. The affected item shows `pacman-contrib isn't installed` (or the tool's error). The other items still work. Test: Task 3 `missing_tool_marks_only_that_item`.
5. **A tampered request from the TUI**: a unit not in the helper's own scan, a network unit, or a path not in `pacdiff -o`. The helper refuses it, with the reason. Tests: Task 4 `restart_refuses_unlisted_and_network_units`, `pacnew_refuses_unlisted_path`.

---

## File Structure

```
crates/nichy-post/src/lib.rs        NEW: pure: unit classes, sensitive configs, conf + tool-output parsers
crates/nichy-proto/src/lib.rs       new Requests/Events, PROTO_VERSION 2
crates/nichy-alpm/src/info.rs       + orphans(), is_installed()
crates/nichy-core/src/post.rs       NEW: Runner trait, unprivileged scan → PostFacts
crates/nichy-helper/src/ops.rs      NEW: Sys trait; scan/restart services, clean cache, pacnew action
crates/nichy-helper/src/txn.rs      sysupgrade → run_transaction(Kind)  (+ Install)
crates/nichy-helper/src/main.rs     dispatch on the first request; Services event after upgrade
crates/nichy-tui/src/summary.rs     NEW: PostState model (items, busy, results)
crates/nichy-tui/src/app.rs         Done carries PostState; new popups, effects, event routing
crates/nichy-tui/src/ui/summary.rs  NEW: summary screen; popup.rs gains the new popups
crates/cachy-nichy/src/main.rs      post scan, helper-op launcher w/ re-auth, reboot, pacdiff merge
packaging/PKGBUILD, README.md       depends += pacman-contrib; docs
```

---

### Task 1: `nichy-post`, the pure post-update helpers

**Files:** Create `crates/nichy-post/{Cargo.toml,src/lib.rs}`. No dependencies. The tests go in `lib.rs`.

**Interfaces (Produces):**
- `pub fn is_network_unit(unit: &str) -> bool`
  - Take the stem: drop `.service`, then anything from `@`.
  - True if the stem equals one of `NetworkManager`, `iwd`, `wpa_supplicant`, `bluetooth`, `systemd-networkd`, `systemd-resolved`, `ModemManager`, or starts with one of them followed by `-`.
- `pub const DM_UNITS: &[&str]`: the eleven display-manager units from Global Constraints, each with `.service`.
- `pub fn is_sensitive_config(original: &str) -> bool`, for these exact paths: `/etc/resolv.conf`, `/etc/fstab`, `/etc/passwd`, `/etc/shadow`, `/etc/group`, `/etc/gshadow`, `/etc/sudoers`, `/etc/pacman.conf`, `/etc/mkinitcpio.conf`, `/etc/default/grub`, `/etc/hosts`, `/etc/locale.gen`, `/etc/crypttab`.
- `pub struct ArchUpdateConf { pub keep_old: u32, pub keep_uninstalled: u32, pub diff_prog: Option<String> }`, with `Default` = `3, 0, None`.
  - `pub fn parse_arch_update_conf(text: &str) -> ArchUpdateConf`.
  - Line rules follow upstream: `^\s*Key\s*=\s*<digits>\s*$`. `DiffProg` takes the trimmed value after `=`, which must be non-empty. Commented lines are ignored.
- `pub fn parse_checkservices(stdout: &str) -> Vec<String>`
  - Use lines containing `.service` and take the text between the first pair of `'`.
  - Remove duplicates and keep the order.
- `pub struct CacheDry { pub candidates: u32, pub bytes: u64 }`, `Default` = zero.
  - `pub fn parse_paccache_dry(stdout: &str) -> CacheDry`.
  - Parse `finished dry run: N candidates (disk space saved: X UNIT)`, where UNIT is one of `B KiB MiB GiB TiB`, 1024-based.
  - `no candidate packages found` gives zero.
  - Anything else gives zero.
- `pub fn kernel_reboot_needed(modules_root: &Path, running_release: &str) -> bool`: `!modules_root.join(running_release).is_dir()`.

- [ ] **Step 1: Failing tests:**
  - `network_units`: true for `NetworkManager.service`, `NetworkManager-dispatcher.service`, `wpa_supplicant@wlan0.service`, `bluetooth.service`, `iwd.service`. False for `sshd.service` and `networkd-dispatcher-ish.service`.
  - `sensitive`: true for `/etc/resolv.conf`, false for `/etc/pacman.d/mirrorlist`.
  - `conf_defaults_and_values`:
    - empty text gives `3,0,None`;
    - `KeepOldPackages = 1\nKeepUninstalledPackages=2\nDiffProg = meld\n` gives `1,2,Some("meld")`;
    - `#KeepOldPackages=9` is ignored;
    - `KeepOldPackages=x` is ignored.
  - `checkservices_lines`: the input `"-------8<---\nsystemctl restart 'cups.service'\nsystemctl restart 'sshd.service'\nsystemctl restart 'cups.service'\n-------8<---\n"` gives `["cups.service","sshd.service"]`.
  - `paccache_dry`:
    - `"==> finished dry run: 5 candidates (disk space saved: 500.62 MiB)"` gives `5` and `(500.62*1048576.0) as u64`;
    - `"==> no candidate packages found for pruning"` gives zero.
  - `kernel_reboot`: in a tempdir containing `6.18.65-1-cachyos-lts/`, release `7.3.6-3-cachyos` gives true and `6.18.65-1-cachyos-lts` gives false.
- [ ] **Step 2:** `cargo test -p nichy-post` should FAIL.
- [ ] **Step 3:** Implement. Hand-written parsing; no regex dependency.
- [ ] **Step 4:** `cargo test -p nichy-post` should PASS.
- [ ] **Step 5:** Commit `feat(post): pure post-update helpers`.

---

### Task 2: Protocol v2

**Files:** Modify `crates/nichy-proto/src/lib.rs`.

**Interfaces (Produces):**
- `PROTO_VERSION = 2`.
- `Request` gains:
  - `ScanServices`
  - `RestartServices { units: Vec<String> }`
  - `CleanCache { keep_old: u32, keep_uninstalled: u32 }`
  - `InstallPackages { names: Vec<String> }`
  - `Pacnew { path: String, action: PacnewAction }`
- `pub enum PacnewAction { Replace, Remove }`: serde `snake_case`, same derives as `Answer`.
- `Event` gains:
  - `Services { units: Vec<String> }`
  - `ServiceResult { unit: String, active: bool, state: String }`
- `Finished` ends every operation. `upgraded` is empty for operations that aren't transactions.

- [ ] **Step 1:** Extend `every_event_round_trips` with `Services` and `ServiceResult`. Add `request_v2_wire_format`, asserting `Request::Pacnew{path:"/etc/x.pacnew".into(), action: PacnewAction::Replace}` serializes to exactly `{"type":"pacnew","path":"/etc/x.pacnew","action":"replace"}\n`. Assert `PROTO_VERSION == 2`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** `cargo test --workspace` PASS. Update any test that hard-codes `proto: 1`.
- [ ] **Step 5:** Commit `feat(proto): v2 post-update operations`.

---

### Task 3: Unprivileged post-update scan

**Files:**
- Modify `crates/nichy-alpm/src/info.rs` and its tests.
- Create `crates/nichy-core/src/post.rs`. nichy-core depends on nichy-post and re-exports it as `nichy_core::post::*` for convenience.

**Interfaces:**
- Consumes: Task 1 (all).
- Produces:
  - `nichy_alpm::orphans(alpm: &Alpm) -> BTreeSet<String>`: local packages whose reason is Depend and whose `required_by` is empty. This matches `pacman -Qtdq`.
  - `nichy_alpm::is_installed(alpm: &Alpm, name: &str) -> bool`.
  - `pub trait Runner { fn run(&self, argv: &[&str]) -> std::io::Result<std::process::Output>; }` and `pub struct SystemRunner;`. `SystemRunner` sets `LC_ALL=C` and inherits nothing on stdin.
  - `pub struct PostFacts { pub kernel_reboot: bool, pub hook_installed: bool, pub pacnew: Result<Vec<String>, String>, pub cache: Result<CacheDry, String>, pub new_orphans: Vec<String> }`
  - `pub fn scan(r: &dyn Runner, conf: &ArchUpdateConf, kernel_updated: bool, modules_root: &Path, release: &str, hook_installed: bool, orphans_before: &BTreeSet<String>, orphans_after: &BTreeSet<String>) -> PostFacts`
    - `kernel_reboot = kernel_updated || kernel_reboot_needed(modules_root, release)`
    - `pacnew` comes from `pacdiff -o` lines.
    - `cache` is the sum of `paccache -dk<keep_old>` and `paccache -duk<keep_uninstalled>`.
    - `new_orphans = after − before`, sorted.
    - A spawn error of kind NotFound gives `Err("pacman-contrib isn't installed")`. A non-zero exit gives `Err(<first stderr line>)`.
  - `pub fn running_release() -> String`: reads `/proc/sys/kernel/osrelease`, trimmed.

- [ ] **Step 1: Failing tests:**
  - nichy-alpm `orphans_match_pacman_qtd`: a FakeSystem with `lib` (as dep, unrequired), `app` (explicit) and `libused` (dep, required by `app`) gives `{"lib"}`.
  - `is_installed`.
  - core `scan_collects_everything`: a fake Runner maps argv to canned stdout, and the test asserts each field.
  - core `missing_tool_marks_only_that_item`: the Runner returns NotFound for `pacdiff` only. Then `pacnew` is Err("pacman-contrib isn't installed") and `cache` is Ok.
  - core `new_orphans_are_the_difference`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** `cargo test -p nichy-alpm -p nichy-core` PASS.
- [ ] **Step 5:** Commit `feat(core): unprivileged post-update scan`.

---

### Task 4: Helper operations: services, cache, pacnew

**Files:**
- Create `crates/nichy-helper/src/ops.rs`.
- Modify `crates/nichy-helper/src/main.rs` (dispatch).

**Interfaces:**
- Consumes: Tasks 1 and 2.
- Produces:
  - `pub trait Sys { fn run(&self, argv: &[&str]) -> io::Result<Output>; fn sleep(&self, d: Duration); }` and `pub struct RealSys;`, which sets `LC_ALL=C`.
  - `pub fn scan_services(sys: &dyn Sys) -> Result<Vec<String>, String>`
    - argv: `checkservices -F -P -R -L -A -Z`, then `-i <dm>` for each of `DM_UNITS`. `-L` means no daemon-reload during a scan.
    - Output goes through `parse_checkservices`.
  - `pub fn restart_services(sys: &dyn Sys, units: &[String], out: &dyn Fn(Event)) -> Result<bool, String>`
    - Fresh scan first.
    - Refuse the whole request if any unit is not in the scan: `Refusing to restart <unit>: it isn't in the list of services that need a restart`.
    - Refuse a network unit: `Refusing to restart <unit>: network and Bluetooth services only pick up updates on reboot`.
    - Then run `systemctl daemon-reload`.
    - For each unit: `systemctl restart <unit>`, `sleep(3s)`, then `systemctl is-active <unit>`. Emit `ServiceResult{unit, active: stdout.trim()=="active", state: stdout.trim()}`.
    - Return Ok(all active).
  - `pub fn clean_cache(sys: &dyn Sys, keep_old: u32, keep_uninstalled: u32, out: &dyn Fn(Event)) -> Result<(), String>`
    - Values above 100 give `Err("Invalid keep count")`.
    - Run `paccache -rk<keep_old>`, then `paccache -ruk<keep_uninstalled>`. Each output line becomes an Info `Log`.
  - `pub fn pacnew(sys: &dyn Sys, path: &str, action: PacnewAction) -> Result<(), String>`
    - The path must be in `pacdiff -o` output and end with `.pacnew`. Otherwise `Err("Refusing: <path> isn't a pending .pacnew file")`.
    - Replace: `fs::rename(path, path.strip_suffix(".pacnew"))`, which matches pacdiff's overwrite.
    - Remove: `fs::remove_file(path)`.
  - Dispatch in `main.rs` `run`:
    - The first request decides the operation. `SysUpgrade` and `InstallPackages` take the transaction path (Task 5).
    - `ScanServices` emits `Services{units}`.
    - The others run their op.
    - Every op ends with exactly one `Finished{ok, error, upgraded: vec![]}`.
    - Signals and Cancel during an op: the phase is `Committing` for RestartServices, CleanCache and Pacnew (they ignore stop requests). ScanServices may be cancelled.
  - After a successful `SysUpgrade` commit, before `Finished`: if `geteuid()==0`, call `scan_services(&RealSys)`. On Ok, emit `Services{units}`. On Err, emit a Warning Log. When not root (as in tests), emit an Info Log `service scan skipped (not root)` and no `Services` event.

- [ ] **Step 1: Failing unit tests in `ops.rs`.** Use a `FakeSys` that records argv, returns canned outputs keyed by argv[0..2], and records sleeps.
  - `scan_passes_dm_excludes_and_no_reload`: argv contains `-L` and `-i sddm.service`.
  - `restart_refuses_unlisted_and_network_units`: two refusals, each with its exact message. No `systemctl` call was recorded.
  - `restart_reloads_then_restarts_one_at_a_time`: the order is daemon-reload, then restart a, sleep 3s, is-active a, then restart b, and so on.
  - `restart_reports_inactive_unit`: is-active prints `failed`. The result is `ServiceResult{active:false, state:"failed"}` and `Ok(false)`.
  - `clean_cache_runs_both_with_counts`: `paccache -rk3`, then `paccache -ruk0`.
  - `clean_cache_rejects_huge_counts`.
  - `pacnew_refuses_unlisted_path`.
  - `pacnew_replace_and_remove`: a tempdir file and its `.pacnew`; FakeSys lists that path.
- [ ] **Step 2:** FAIL. **Step 3:** implement ops plus dispatch.
- [ ] **Step 4:** `cargo test -p nichy-helper` PASS. That includes plan 1's integration tests, so the SysUpgrade path is unchanged. The only difference they see is the extra `service scan skipped (not root)` log line.
- [ ] **Step 5:** Commit `feat(helper): post-update service, cache and pacnew operations`.

---

### Task 5: Helper `InstallPackages` (kernel-modules-hook)

**Files:**
- Modify `crates/nichy-helper/src/txn.rs` and `main.rs`.
- Test `crates/nichy-helper/tests/txn.rs`.

**Interfaces:**
- Consumes: plan 1's `txn::sysupgrade` machinery (Plan, Proceed, events, signals).
- Produces:
  - `pub enum Kind { SysUpgrade { ignore: Vec<String> }, Install { names: Vec<String> } }`.
  - `pub fn run_transaction(conf, kind: Kind, out, shared, rx) -> Result<Vec<Planned>, String>`. `sysupgrade` becomes the `Kind::SysUpgrade` case, with its behaviour unchanged.
  - Install:
    - Allow-list `pub const INSTALLABLE: &[&str] = &["kernel-modules-hook"];`. Any other name gives `Err("Refusing to install <name>: only kernel-modules-hook can be installed from here")`.
    - Sync dbs (as for an upgrade).
    - `trans_init(TransFlag::NEEDED)`, then `trans_add_pkg` for each name found in the sync dbs. A missing name gives `Err("<name> wasn't found in the repositories")`.
    - Prepare, Plan, Proceed and commit as in plan 1.
    - After a successful commit, if `kernel-modules-hook` was installed: run `systemctl enable linux-modules-cleanup.service`. Log its outcome (Info on success, Warning on failure). Its result doesn't change `ok`.

- [ ] **Step 1: Failing integration tests with FakeSystem:**
  - `installs_allowed_package_after_plan`: publish `kernel-modules-hook 1-1`, send `InstallPackages{names:["kernel-modules-hook"]}`, then Proceed at Plan. Expect `Finished{ok:true}` and the package present in the local db. The enable step runs systemctl against the real system, so gate it behind the same `geteuid()==0` check as other root-only behaviour and log `skipped (not root)` otherwise. The test asserts that log line.
  - `refuses_other_packages`: name `foo` gives the refusal message, and nothing changes.
  - `missing_from_repos_reports`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** `cargo test -p nichy-helper` PASS, 5 times in a row.
- [ ] **Step 5:** Commit `feat(helper): install kernel-modules-hook on request`.

---

### Task 6: Summary model (TUI state)

**Files:**
- Create `crates/nichy-tui/src/summary.rs`.
- Modify `crates/nichy-tui/src/app.rs` and `run_state.rs`.

**Interfaces:**
- Consumes: `PostFacts` (Task 3), proto v2 (Task 2), `nichy_post::{is_network_unit, is_sensitive_config}`.
- Produces:
  - `pub enum ItemKind { Reboot, Services, Pacnew, Cache, Orphans, ModulesHook }`
  - `pub enum ItemState { Pending, Busy, Done(String), Failed(String) }`
  - `pub struct PostState { pub facts: Option<PostFacts>, pub services: Option<Vec<String>>, pub service_results: Vec<(String, bool, String)>, pub items: Vec<(ItemKind, ItemState)>, pub sel: usize }`
  - `impl PostState { pub fn rebuild_items(&mut self) }`
    - Items appear in this order. Each one only if it applies:
      1. Reboot, if `kernel_reboot`.
      2. Services, if the non-network list is non-empty or a network unit is pending.
      3. Pacnew, if non-empty or Err.
      4. Cache, if candidates > 0 or Err.
      5. Orphans, if non-empty.
      6. ModulesHook, if `kernel_reboot && !hook_installed`.
    - Existing items keep their states.
  - `pub fn restartable(&self) -> Vec<String>`: services filtered with `!is_network_unit`.
  - `pub fn after_reboot(&self) -> Vec<String>`: services filtered with `is_network_unit`.
  - `Screen::Done(DoneState)` stays. `DoneState` gains `pub post: PostState`.
  - New `Popup` variants:
    - `ServicesPick { checked: Vec<bool>, sel: usize }`: default all false.
    - `PacnewList { sel: usize, diff: Option<String> }`
    - `ConfirmPacnew { path: String, action: PacnewAction, sensitive: bool }`: default Yes, or **No** if `sensitive`.
    - `ConfirmCache`: default Yes.
    - `ConfirmReboot`: default No.
    - `ConfirmModulesHook`: default Yes.
  - New `Effect` variants:
    - `PostScan`
    - `HelperOp(Request)`
    - `Reboot`
    - `MergePacnew`
    - `LoadDiff(String)`
  - Keys on the Done screen (when `post.items` is non-empty):
    - ↑/↓ move.
    - Enter acts on the selected item:
      - Reboot opens ConfirmReboot.
      - Services opens ServicesPick.
      - Pacnew opens PacnewList.
      - Cache opens ConfirmCache.
      - ModulesHook opens ConfirmModulesHook.
      - Orphans does nothing.
    - `l`, `q` and Ctrl-C behave as before.
  - In ServicesPick:
    - Space toggles a unit.
    - `a` toggles all.
    - Enter with at least one unit checked gives `HelperOp(RestartServices{units})` and marks Services as Busy.
    - Esc closes.
  - In PacnewList:
    - `d` gives `LoadDiff(path)`.
    - `r` opens ConfirmPacnew Replace.
    - `x` opens ConfirmPacnew Remove.
    - `m` gives `MergePacnew`.
    - Esc closes.
  - Confirm outcomes:
    - Cache gives `HelperOp(CleanCache{keep_old, keep_uninstalled})`, with the counts taken from `App.conf: ArchUpdateConf`. That is a new App field, default `ArchUpdateConf::default()`.
    - ModulesHook gives `HelperOp(InstallPackages{names:["kernel-modules-hook"]})`.
    - Reboot gives `Reboot`.
  - `App::on_event` while on the Done screen:
    - `Services` sets `post.services` and rebuilds.
    - `ServiceResult` is pushed.
    - The `Finished` of an op marks the busy item `Done("…")` or `Failed(error)`, then returns `PostScan` (a rescan).
    - The Services item becomes `Done` only if every result is active. Otherwise it is `Failed("<n> didn't come back: a, b")`.
  - `App::finish_upgrade` (the existing Finished handling for SysUpgrade) also returns `Effect::PostScan` when `ok`. RecordSuccess stays: the main loop handles both. Add `Effect::Many(Vec<Effect>)` for this.
  - Setters the main loop calls with results:
    - `pub fn set_post_facts(&mut self, f: PostFacts)`: stores the facts and rebuilds items; a no-op unless on Done.
    - `pub fn set_pacnew_diff(&mut self, path: &str, text: String)`: fills `PacnewList.diff` if that popup is open for that path.
    - `pub fn post_op_failed(&mut self, msg: String)`: marks the Busy item `Failed(msg)`.
  - Telling an op's `Finished` from the upgrade's: App tracks `pub post_op: Option<ItemKind>`, set when it emits `HelperOp` and cleared on that op's `Finished`. While it is `Some`, `Finished` goes to the item; otherwise to the existing upgrade handling.

- [ ] **Step 1: Failing tests:**
  - `items_follow_facts_in_order`
  - `network_units_never_restartable`
  - `services_pick_defaults_to_none_and_sends_selected`
  - `sensitive_pacnew_replace_defaults_to_no`: `/etc/resolv.conf.pacnew` with Enter on the confirm closes without an effect.
  - `cache_confirm_defaults_yes_with_conf_counts`
  - `reboot_defaults_no`
  - `failed_restart_keeps_item_failed`
  - `upgrade_ok_triggers_post_scan_and_record_success`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** `cargo test -p nichy-tui` PASS.
- [ ] **Step 5:** Commit `feat(tui): post-update summary model`.

---

### Task 7: Summary screen and popups (rendering)

**Files:**
- Create `crates/nichy-tui/src/ui/summary.rs`.
- Modify `ui/done.rs` (it delegates to summary when items exist), `ui/popup.rs` and `ui/footer.rs`.
- Test `tests/render.rs`.

**Fixed strings (exact):**
- Header: the existing Done header (`✓ System updated: <n> packages` / `✗ Update failed`). Below it, a pane titled ` After the update `.
- Rows: a glyph, then text, with ` · <state>` appended when the state isn't Pending (`· working…`, `· done`, `· <failure>`).
  - `⟳ Reboot to start the new kernel`
  - `⚙ <n> services use old files: <first 3>, (+N)`. On the next line, when non-empty: `  <names> apply after reboot`. On the line after that, dim: `  Restarting these mid-session can leave you without wifi or Bluetooth, so they pick up the update when you reboot.`
  - `≡ <n> .pacnew files to review`, or `≡ .pacnew check failed: <err>`
  - `⌫ Package cache: <bytes> can be freed (<n> packages)`, or `⌫ Package cache check failed: <err>`
  - `ⓘ No longer needed by anything: <names>`
  - `⚑ Install kernel-modules-hook so the next kernel update doesn't break drivers until you reboot`
- With no items: `Nothing else to do.`
- Popups:
  - ServicesPick: lines `[x] unit` / `[ ] unit`, with the network units listed below as dim `(after reboot) unit`. Footer: `space toggle  a all  enter restart  esc close`.
  - PacnewList: a list of paths, with the diff shown under the list when loaded.
  - ConfirmPacnew: `Replace /etc/x with the new version?` or `Delete /etc/x.pacnew and keep your version?`. When sensitive, add a Warn line: `This file matters for booting, logging in, networking or pacman. Check the diff first.`
  - ConfirmCache: `Remove <n> old package files and free <bytes>?`
  - ConfirmReboot: `Reboot now?`
  - ConfirmModulesHook: `Install kernel-modules-hook? It keeps the running kernel's modules available until you reboot.`
  - Service results go into the summary: a line per unit under the Services item, `✓ unit active` or `✗ unit <state>`.

- [ ] **Step 1: Failing render tests:**
  - `summary_lists_items_with_exact_text`: every item present.
  - `network_units_shown_as_after_reboot`
  - `sensitive_confirm_shows_warning`
  - `service_results_render`
  - `nothing_else_to_do`
  - `summary_renders_at_20x5`: no panic.
- [ ] **Step 2:** FAIL. **Step 3:** implement, reusing `pane`, popup padding and scrolling. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(tui): post-update summary screen`.

---

### Task 8: Wiring in the binary

**Files:**
- Modify `crates/cachy-nichy/src/main.rs`.
- Modify `packaging/PKGBUILD` (`depends` += `pacman-contrib`; bump `pkgrel`) and `README.md`.

**Interfaces:**
- Consumes: everything above.
- Behaviour:
  - **At startup**, alongside the update check: compute `orphans_before` from the real local db (`nichy_alpm::open` with the default conf, then `orphans`). Parse `ArchUpdateConf` from `paths.arch_update_conf` into `app.conf`. A missing file gives the defaults.
  - **`Effect::PostScan`** runs on `spawn_blocking`: open the real local db, take `orphans_after` and `is_installed("kernel-modules-hook")`, call `post::scan(&SystemRunner, …, running_release())`, then put the facts into `DoneState.post` and rebuild items.
    - After the fallback path (plain pacman), also start `HelperOp(ScanServices)`, since no helper scan happened.
  - **`Effect::HelperOp(req)`** goes through a generalized launcher (factor `start_upgrade`):
    - `HelperClient::start(default_launch(), &[])`.
    - **If start fails, re-authenticate once:** suspend the TUI, run `sudo_validate()`, resume, and retry once. This covers sudo `-n` failing because the timestamp expired, which the client reports as a Mismatch whose noise contains `password`; the start failure must be detected through that `password` text.
    - If the retry also fails, mark the busy item `Failed("Couldn't start the helper: <reason>")`. Never open the Fallback popup for post-update ops.
    - Send `req`. Events then flow into `App::on_event` as usual.
  - **`Effect::Reboot`** runs `systemctl reboot` (no sudo; logind allows the active session). On failure, show a toast with the error.
  - **`Effect::MergePacnew`** suspends the TUI and runs `sudo env DIFFPROG=<conf.diff_prog> pacdiff`, or plain `sudo pacdiff` when `diff_prog` is None, with inherited stdio. It then waits for Enter, resumes, and triggers `PostScan`.
  - **`Effect::LoadDiff(path)`** runs `diff -u <original> <path>` as the user, with `LC_ALL=C` and a 2 s timeout. The output goes into `PacnewList.diff`. On a permission error: `Can't read this file without root. Use m to review it with pacdiff.`
- Tests (pure seams): `op_launch_reauthenticates_once`. Use a launcher closure, failing first with a Mismatch containing `a password is required`, and a validate closure. Assert exactly one validate and one retry. Also test `merge_command_uses_diff_prog` (argv building) and `conf_loaded_from_arch_update_conf`.
- [ ] **Step 1:** Failing tests. **Step 2:** FAIL. **Step 3:** implement.
- [ ] **Step 4:** Both commands must be clean:
  - `cargo test --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] **Step 5:** Smoke test the real TUI unprivileged in a pty (`script -qc`): start and quit. Never press `u` or act on summary items.
- [ ] **Step 6:** Commit `feat: post-update summary wiring`.

---

### Task 9: Verify on the real system (owner)

There is no code in this task. **The owner runs these steps.** The controller only lists them.
- [ ] `makepkg -si`. `pacman-contrib` is pulled in if missing.
- [ ] Run an update with `u`. The summary shows the expected items, including the currently pending `.pacnew` files (`/etc/resolv.conf.pacnew` and others).
- [ ] Open `.pacnew`, then `d` on `resolv.conf.pacnew`. The diff shows. `r` shows the sensitive warning and defaults to No.
- [ ] Services: the network units appear only as "apply after reboot". Restart one harmless unit. It shows ✓ active.
- [ ] Cache: clean it, and the freed amount matches the dry run.
- [ ] If the kernel was updated: install kernel-modules-hook from the summary. Check `systemctl is-enabled linux-modules-cleanup.service`.
