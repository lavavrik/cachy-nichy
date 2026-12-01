# cachy-nichy cleanup view (plan 3 of 4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A cleanup view, opened with `c` from the main screen or from the summary's "no longer needed" item. It lists, safest first:
1. orphans
2. packages that are only optional dependencies
3. the package cache
4. unused flatpak runtimes

Each package shows what it is, why it's there, and everything its removal would take with it. Removal always asks for confirmation. `k` keeps a package (marks it explicitly installed) and can be undone. A fixed protected set is never offered for removal.

**Architecture:**
- **Reading (unprivileged):** a scan in `nichy-alpm` / `nichy-core` computes the candidates and their removal sets with pacman's `-Rs` semantics.
- **Root helper:** gains two operations.
  - `RemovePackages`: a libalpm remove transaction with the plan-1 Plan → Proceed flow. It re-checks the protected set against the actual plan.
  - `SetReason`: the `pacman -D --asexplicit` / `--asdeps` equivalent.
- **Flatpaks:** unused flatpaks are removed as the user with `flatpak uninstall --unused`, as cachy-update does.
- **Cache:** reuses plan 2's `CleanCache`.

**Tech Stack:** as before.

**Spec:** `.superpowers/specs/2026-11-30-cachy-nichy-design.md`, section "Cleanup view", plus "Prompt defaults" (Remove orphans: **No**; Remove unused flatpaks: **No**; Clean package cache: **Yes**).

## Global Constraints

- All earlier plans' Global Constraints still hold.
- **Orphans:** `nichy_alpm::orphans` (`pacman -Qtdq`: reason Depend, not required, not optionally required).
- **Optional-only:** reason Depend, `required_by` empty, `optional_for` non-empty (`pacman -Qttdq` minus `-Qtdq`). Each row shows `optional for: <names>`.
- **Removal set (`-Rs` semantics):** the targets, plus recursively every dependency that:
  - is installed with reason Depend;
  - is not required by any installed package outside the set;
  - is not in the protected set.

  Shown in full before any removal.
- **Protected set (fixed patterns, from the spec):**
  - **Exact names:** `base`, `amd-ucode`, `intel-ucode`, `mkinitcpio`, `grub`, `snapper`, `snap-pac`, `networkmanager`, `iwd`, `wpa_supplicant`, `wireplumber`, `sudo`, `paru`, `cachyos-settings`, `cachyos-keyring`, `cachyos-mirrorlist`, `cachyos-hooks`, `systemd`.
  - **Prefixes:** `linux`, `limine`, `bluez`, `pipewire`, `pacman`, `systemd-boot`.
  - **Suffix:** `-firmware`.
  - **Pattern:** `cachyos-*-mirrorlist`.
  - **Display managers:** the installed one, taken as the package that owns the enabled `display-manager.service`. If that lookup fails, use the fixed DM list from plan 2 (`sddm`, `gdm`, `lightdm`, `plasma-login`, `greetd`, `ly`, `lxdm`, `slim`, `xorg-xdm`, `nodm`, `lemurs`).
  - Protected packages are shown with a `🔒` marker. They are never selectable.
  - The helper refuses any removal whose final plan contains a protected package: `Refusing to remove <pkg>: it's part of the protected system set.`
- **Prompt defaults:**
  - Remove packages: **No**. The confirmation lists everything that goes, cascade included.
  - Remove unused flatpaks: **No**.
  - Clean package cache: **Yes**.
- **Keep (`k`):** `SetReason { names, explicit: true }`. Toast: `Kept <name>; it won't show up as unneeded any more.`
  - Kept packages appear in a `Kept this session` section.
  - `u` there undoes with `SetReason { names, explicit: false }`. Toast: `<name> is back to being a dependency.`
- **Removal flags:** remove with `TransFlag::RECURSE | TransFlag::NO_SAVE` (`pacman -Rns` semantics, as cachy-update uses). snap-pac makes the snapshot.
- **Unused flatpaks:**
  - **Listing:** `flatpak uninstall --unused` with stdin null and `LC_ALL=C`. Parse the table rows between the header and the prompt, as upstream does: lines `^\s*\d+\.\s+(\S+)`. The output `Nothing unused to uninstall` means an empty list.
  - **Removing:** `flatpak uninstall --unused --noninteractive -y` as the user, through plan 4's `run_stage` (flatpak kind).
- `PROTO_VERSION` becomes `4`.

## Review Focus

1. **A removal set that would take a protected package.** It is refused both in the TUI (row not selectable, or reason shown) and by the helper against the real plan. Test: Task 3 `remove_refuses_protected_in_plan`.
2. **An optional-only package whose removal disables a feature.** The row and the confirmation say which packages lose the optional feature. Test: Task 4 `optional_only_lists_optional_for`.
3. **Packages that changed between scan and removal** (for example, now required by something). The helper's own prepare is authoritative. The Plan popup shows the real list, and the user confirms that list. Test: Task 3 `plan_reflects_current_state`.
4. **`flatpak uninstall --unused` output when nothing is unused, or when flatpak is missing.** The group is hidden or empty, never an error spam. Test: Task 1 `flatpak_unused_parsing`.
5. **Kept packages.** They vanish from the orphan list after the rescan, and undo returns them. Test: Task 5 `keep_then_undo`.

---

### Task 1: Pure helpers: protected set, flatpak unused parsing

**Files:** Modify `crates/nichy-post/src/lib.rs`.

**Produces:**
- `pub fn is_protected(name: &str, display_manager: Option<&str>) -> bool`, implementing the Global Constraints set.
- `pub fn parse_flatpak_unused(stdout: &str) -> Vec<String>`.
- `pub const PROTECTED_REFUSAL`: a format helper, `protected_refusal(pkg)`, returning the exact text.

- [ ] **Step 1: Failing tests:**
  - `protected_names`: cover each exact name, prefix, suffix and the cachyos mirrorlist pattern. Negatives: `linuxqq`? It starts with `linux`, so it is protected by the prefix rule. That's acceptable, and the test documents it. `libx11` is not protected. `firmware-manager` (no `-firmware` suffix) is not protected.
  - `display_manager_param`: `is_protected("sddm", Some("sddm"))` is true; `is_protected("sddm", None)` is true via the fallback list.
  - `flatpak_unused_parsing`:
    - realistic table text with 2 rows gives 2 ids;
    - `Nothing unused to uninstall` gives empty;
    - garbage gives empty.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(post): protected set and flatpak unused parser`.

### Task 2: Unprivileged cleanup scan

**Files:**
- Modify `crates/nichy-alpm/src/info.rs`.
- Create `crates/nichy-core/src/cleanup.rs`.

**Produces:**
- `nichy_alpm::optional_only(alpm) -> BTreeSet<String>`.
- `nichy_alpm::removal_set(alpm, targets: &[String], protected: &dyn Fn(&str) -> bool) -> Vec<String>`, using the `-Rs` rules. Targets first, then the cascade, sorted.
- `pub struct Candidate { pub name: String, pub desc: String, pub size: u64 /* installed */, pub cascade: Vec<String> /* excluding name */, pub cascade_size: u64, pub optional_for: Vec<String>, pub protected: bool }`
- `pub struct CleanupFacts { pub orphans: Vec<Candidate>, pub optional_only: Vec<Candidate>, pub cache: Result<CacheDry, String>, pub flatpak_unused: Option<Result<Vec<String>, String>> }`
- `pub fn scan(alpm: &Alpm, r: &dyn post::Runner, conf: &ArchUpdateConf, dm: Option<&str>) -> CleanupFacts`.
  - The cache dry run is the same as plan 2's.
  - `flatpak_unused`: `None` if flatpak isn't installed.
- `pub fn display_manager_package(alpm: &Alpm) -> Option<String>`.
  - Read the symlink `/etc/systemd/system/display-manager.service` and take the unit file name.
  - Find the package that owns `usr/lib/systemd/system/<unit>`.

**Tests (FakeSystem):**
- `removal_set_follows_rs_semantics`:
  - `a` (orphan) depends on `b` (dep, only needed by `a`) and `c` (dep, also needed by explicit `x`). The result is `[a, b]`.
  - A protected dep is never in the set.
- `optional_only_lists_optional_for`.
- `scan_builds_candidates`, using a fake Runner for cache and flatpak.
- `dm_package_lookup`, with a temp root symlink. Make the path a parameter for the test.

Commit `feat(core): cleanup scan`.

### Task 3: Helper: RemovePackages and SetReason

**Files:**
- Modify `crates/nichy-proto/src/lib.rs`: add `Request::RemovePackages { names }` and `Request::SetReason { names, explicit: bool }`, and set `PROTO_VERSION = 4`. Update every `proto: 3` to 4.
- Modify `crates/nichy-helper/src/txn.rs`: add `Kind::Remove { names }`.
- Modify `crates/nichy-helper/src/main.rs`: dispatch the new requests.
- Modify `crates/nichy-helper/src/ops.rs`: add `set_reason`.

**Behaviour:**
- **`Kind::Remove`:**
  - No db sync.
  - `trans_init(RECURSE | NO_SAVE)`.
  - Call `trans_remove_pkg` for each name, using local packages only. A missing name gives `<name> isn't installed.`
  - Prepare. Then refuse if any package in `trans_remove()` is protected, using `is_protected` with the DM from `display_manager_package`. The refusal uses the exact text.
  - Plan event (remove list), then Proceed, then commit, exactly as plan 1. Signals and Cancel behave as plan 1.
- **`set_reason(alpm, names, explicit)`:**
  - Validate that each name is installed.
  - Call `pkg.set_reason(Explicit/Depend)` through the local db. This needs the db lock, which the helper has.
  - The op ends with `Finished`.
  - Refuse to mark a protected package as a dependency: `Refusing to change <pkg>: it's part of the protected system set.` Marking it explicit is allowed.

**Tests (FakeSystem integration, plan-1 `drive` style):**
- `remove_orphan_and_cascade_after_plan`
- `remove_refuses_protected_in_plan`: an orphan whose cascade includes a protected name (fixture named `sudo`). Expect the refusal and nothing removed.
- `plan_reflects_current_state`: a package required by something cannot be removed; the prepare fails with alpm's message.
- `set_reason_explicit_and_back`
- `abort_at_plan_changes_nothing`

Commit `feat(helper): remove packages and set install reason`.

### Task 4: TUI: cleanup model

**Files:**
- Create `crates/nichy-tui/src/cleanup.rs`.
- Modify `app.rs`.

**Produces:**
- `Screen::Cleanup(CleanupState)`.
- `CleanupState { facts: Option<CleanupFacts>, rows: Vec<Row>, sel, selected: BTreeSet<String>, kept_this_session: BTreeSet<String>, op: Option<CleanupOp> }`.
- **Rows, in order:**
  - group headers (not selectable): `No longer needed (<n>)`, `Only optional for something (<n>)`, `Package cache`, `Unused flatpak runtimes (<n>)`, `Kept this session (<n>)`;
  - candidate rows;
  - a cache row;
  - a flatpak row;
  - kept rows.
- **Keys:**
  - ↑/↓ move.
  - `space` toggles selection on a non-protected package row. On a protected row, the toast is `<pkg> is part of the protected system set.`
  - `k` keeps the selected package, or all checked ones. The effect is `HelperOp(SetReason{explicit:true})`.
  - `u` on a kept row: `HelperOp(SetReason{explicit:false})`.
  - `Enter`:
    - with packages checked, opens `ConfirmRemove { names, all: union of cascades }`, default **No**, listing every package;
    - on the cache row, opens `ConfirmCache` (default Yes, as in plan 2);
    - on the flatpak row, opens `ConfirmFlatpakUnused { ids }`, default **No**.
  - `Esc` / `q` returns to where the view was opened from.
- **Confirm Yes:**
  - remove → `HelperOp(RemovePackages{names: checked})`. The helper's Plan popup then shows the real list, and the user confirms again.
  - flatpak → `Effect::RemoveUnusedFlatpaks`.
- Opened with `c` from Updates, which gives `Effect::CleanupScan`, and from the summary's Orphans item, which plan 2 made a no-op. Enter there now opens the view.
- One operation at a time, with the toast rule from plan 2.

**Tests:**
- `open_from_updates_and_summary`
- `protected_not_selectable`
- `confirm_lists_cascade_default_no`
- `keep_then_undo`
- `cache_and_flatpak_confirms_defaults`
- `one_op_at_a_time`

Commit `feat(tui): cleanup model`.

### Task 5: TUI: cleanup rendering

**Files:**
- Create `ui/cleanup.rs`.
- Modify `ui/popup.rs` and `ui/footer.rs`.
- Add render tests.

**Strings (exact):**
- **Package rows:** `[x] name  <size>  <desc>`.
  - Optional-only rows get the suffix ` · optional for <a, b>`.
  - Protected rows: `🔒 name  <size>  <desc>`.
- **Detail line** under the selected row, dim:
  - `Removing it also removes: <cascade> (<total size>)`, or `Nothing else goes with it.`
- **Cache row:** `⌫ <bytes> can be freed (<n> packages)`.
- **Flatpak row:** `<n> runtimes no app uses: <ids…>`.
- **ConfirmRemove:**
  - `Remove <n> packages (<total size>)?`, then the full list, then the dim line `A snapshot is taken first if snap-pac is installed.`
  - Default No.
- **Footer:** `space select  k keep  enter remove  u undo  esc back`, showing only the keys that apply.

**Tests:**
- `rows_render_with_markers`
- `cascade_detail`
- `confirm_remove_lists_all`
- `renders_small`

All text goes through `display_safe`.

Commit `feat(tui): cleanup screen`.

### Task 6: Wiring

**Files:**
- Modify `crates/cachy-nichy/src/main.rs`.
- Update `README.md`.
- Bump `pkgrel` in `PKGBUILD`.

**Behaviour:**
- **`Effect::CleanupScan`:**
  - On a blocking thread, open the real db and run `cleanup::scan(... SystemRunner ...)`.
  - Then set the facts.
  - Rescan after every op finishes.
- **`HelperOp`** for RemovePackages and SetReason goes through the existing launcher with re-auth. RemovePackages uses the plan-1 Plan popup and Running screen? **No.** Ruling:
  - The removal runs in place. While the op runs, the cleanup view shows a `Removing…` status line.
  - The Plan event opens the existing Plan popup over the cleanup view. Proceed and Abort are as in plan 1.
  - Finished gives a toast `Removed <n> packages.` or the error.
  - The App routes these events while on `Screen::Cleanup`.
- **`Effect::RemoveUnusedFlatpaks`:** `run_stage("flatpak", ["uninstall","--unused","--noninteractive","-y"], Flatpak)`, then a toast with the result and a rescan.
- **Tests:** pure seams for the routing (Plan during Cleanup) and the flatpak argv.

Commit `feat: cleanup view wiring`.

### Task 7: Owner verification

- [ ] `makepkg -si`. Press `c`.
- [ ] Orphans: `cmake`, `electron41`, `libosmium`, `lua54`, `protozero`. Optional-only: `imagemagick`, `ntfsprogs`, `pigz`.
- [ ] `k` on `libosmium` and `protozero`. They move to "Kept this session". After the rescan they're no longer orphans. `u` on one of them works.
- [ ] Select `cmake`, press Enter. Check that the confirmation lists everything, then answer No.
