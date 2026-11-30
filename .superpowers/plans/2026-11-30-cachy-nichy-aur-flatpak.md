# cachy-nichy AUR and flatpak updates (plan 4 of 4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** AUR and flatpak updates appear on the main screen next to repo updates and can be picked one by one. Picked AUR packages are reviewed inside the app (build-file diffs, or full files for new ones) before anything runs. The update then runs repo, then AUR (via paru, with per-package progress), then flatpak, then the plan-2 summary.

**Architecture:**
- AUR and flatpak work runs **as the user**, not through the root helper.
  - paru calls sudo itself for its pacman step.
  - flatpak uses polkit for system installs.
- `nichy-core` gains:
  - an AUR module: update list, AUR RPC, dependency resolution, review material, and build-time verification;
  - a runner module: spawns paru or flatpak and turns their output into stage events.
- The TUI gains AUR and Flatpak list sections, a review screen, and two more stage rows.
- The binary orchestrates the stages.

**Tech Stack:**
- as plans 1–2;
- `git` (via `std::process`) for review material;
- AUR RPC v5 (`https://aur.archlinux.org/rpc/v5/info`) through `ureq` (already a dependency).

**Spec:** `.superpowers/specs/2026-11-30-cachy-nichy-design.md`, sections "Main screen", "Running the update" (AUR review, AUR stage), and the package-selection rules.

## Global Constraints

- Plan 1 and plan 2 Global Constraints still hold.
- **Nothing is built that wasn't shown.**
  - The review shows every AUR package paru will build: the picked updates, plus new AUR dependencies they pull in. Those are found by resolving dependencies through the AUR RPC against the local and sync databases.
  - Each approved package is pinned to the git commit the user reviewed. Right before paru runs, the app fetches again. If any approved package's remote commit moved, the AUR stage is not started, and the screen shows: `<pkg> changed on the AUR after you reviewed it. Review it again before building.`
- **paru command (exact):** `paru -S --noconfirm --skipreview --sudoloop --color never <pkg…>`
  - `LC_ALL=C`, stdin null, stdout and stderr piped.
  - No `-y` and no `-u`: no database sync, so no partial upgrades.
  - Before spawning, run the plan-2 `sudo -n true` check, and re-authenticate if it fails.
- **If paru fails** (non-zero exit), the AUR row shows `✗ AUR build failed` with the last 20 log lines. The summary offers `Run paru in the terminal`: suspend the TUI, run the same paru command without `--noconfirm`, using inherited stdio, then wait for Enter. This is the spec's terminal hand-off for prompts paru can't answer non-interactively.
- **flatpak command (exact):** `flatpak update --noninteractive -y <ref…>`
  - `LC_ALL=C`, stdin null.
  - Refs are `<application>//<branch>`.
  - A failure is reported, and the run continues to the summary.
- **Stage order:** repo, then AUR, then flatpak.
  - A repo failure stops everything, as in plan 1.
  - AUR and flatpak failures are reported, and the run continues.
  - With no repo updates, the repo stage is skipped: no helper and no sudo for it.
- **Picking:** AUR and flatpak entries each have a checkbox, picked by default. `space` toggles the selected entry.
  - Repo packages are not pickable, as in plan 1.
  - Holds (`h`) also apply to AUR names. A held AUR package is unpicked and shows `⏸`.
- **Update checks (same as cachy-update):**
  - AUR: `paru -Qua --color never`, with `LC_ALL=C`, stdin null, and a 60 s timeout. Lines ending in `[ignored]` are dropped.
  - Flatpak: `flatpak remote-ls --updates --columns=application,version,branch,origin`, joined with `flatpak list --columns=application,version,branch,installation` to get the old version. Entries matching `flatpak mask` patterns are dropped.
  - Each check fails independently. A failed check shows `Couldn't check AUR updates: <reason>` or `Couldn't check flatpak updates: <reason>` in its section header. The other lists still work.
  - If paru or flatpak isn't installed, that section is hidden.
- **Tray state:** after the AUR or flatpak stage, rewrite `last_updates_check_aur` and `last_updates_check_flatpak`, keeping only the lines for entries that were not updated (unpicked, failed, or held). Use the existing plan-1 tray writers and the side-file rules.

## Review Focus

1. **An AUR package changes between review and build.** It must not be built. The stage must not start, and the user is told which package changed. Test: Task 3 `build_refused_when_remote_moved`.
2. **An update pulls in a new AUR dependency.** The dependency appears in the review as full files and is built only if approved. If it's dropped, the package needing it is dropped too, with the reason shown. Test: Task 2 `new_aur_dependency_is_reviewed`, Task 6 `dropping_a_dependency_drops_its_dependents`.
3. **paru needs input** (for example a conflict prompt). It must not hang. With stdin null, paru exits non-zero, the row shows the failure, and the terminal hand-off is offered. Test: Task 4 `runner_never_waits_for_input`.
4. **`paru -Qua` is slow or the network is down.** After 60 s the AUR section shows the check error, and the repo list is unaffected. Test: Task 5 `aur_check_timeout_isolated`.
5. **A flatpak update fails** (for example polkit is denied). The flatpak row shows ✗ with the error, the summary still appears, and the tray keeps the flatpak lines. Test: Task 8 `flatpak_failure_keeps_tray_lines`.

---

## File Structure

```
crates/nichy-post/src/lib.rs        + parse_paru_qua, parse_flatpak_*, paru/flatpak progress line parsers
crates/nichy-alpm/src/info.rs       + dep_satisfied(alpm, dep) -> bool
crates/nichy-core/src/aur.rs        NEW: RPC client, dep resolution, review material, verify
crates/nichy-core/src/runner.rs     NEW: spawn paru / flatpak, stream StageLine events
crates/nichy-core/src/foreign.rs    NEW: AUR + flatpak update checks
crates/nichy-tui/src/app.rs         foreign lists, picking, review flow, stage events
crates/nichy-tui/src/review.rs      NEW: ReviewState model
crates/nichy-tui/src/run_state.rs   AUR + flatpak stage progress
crates/nichy-tui/src/ui/{updates,detail,running,review,popup,footer}.rs
crates/cachy-nichy/src/main.rs      stage orchestration, hand-off, tray
```

---

### Task 1: Pure parsers for paru and flatpak output

**Files:** Modify `crates/nichy-post/src/lib.rs` (tests inline).

**Produces:**
- `pub struct ForeignUpdate { pub name: String, pub old: String, pub new: String }`
- `pub fn parse_paru_qua(stdout: &str) -> Vec<ForeignUpdate>`
  - Input lines look like `name old -> new`, possibly with leading spaces.
  - Lines whose last token is `[ignored]` are dropped.
  - Malformed lines are skipped.
- `pub struct FlatpakUpdate { pub app: String, pub branch: String, pub origin: String, pub old: String, pub new: String, pub installation: String }`
- `pub fn parse_flatpak_updates(remote_ls: &str, list: &str, masks: &[String]) -> Vec<FlatpakUpdate>`
  - Both inputs are tab-separated.
  - Join on `(app, branch)`. `old` is `""` when there is no installed match.
  - An empty `new` version falls back to the branch, and so does an empty `old`.
  - Drop an entry when any mask glob (`*` only) matches `app`.
- `pub fn parse_flatpak_mask(stdout: &str) -> Vec<String>`: one pattern per non-empty trimmed line.
- `pub enum AurLine { Building(String), Built(String), Installing(String), Other }`
- `pub fn parse_paru_line(line: &str) -> AurLine`
  - `==> Making package: NAME VER (…)` gives `Building(NAME)`.
  - `==> Finished making: NAME VER (…)` gives `Built(NAME)`.
  - `(i/n) installing NAME` and `(i/n) upgrading NAME` give `Installing(NAME)`.
  - Everything else gives `Other`.
- `pub enum FlatpakLine { Updating(String), Other }`
- `pub fn parse_flatpak_line(line: &str) -> FlatpakLine`
  - A line that starts with a 1-based index and an app id (e.g. ` 1. [✓] org.freedesktop.Platform …` or `Updating org.x/…`) gives `Updating(app)`.
  - Anything else gives `Other`.

- [ ] **Step 1: Failing tests:**
  - `paru_qua`: `"nct6687d-dkms-git r123-1 -> r130-1\nfoo 1-1 -> 2-1 [ignored]\n"` gives one entry.
  - `flatpak_join_and_masks`: use the real line shapes from this system, e.g. `org.freedesktop.Platform\tfreedesktop-sdk-26.08.5\t26.08\tflathub` joined with a list line holding `freedesktop-sdk-26.08.4`. Add a masked app and check it is dropped.
  - `paru_lines`: one case per variant.
  - `flatpak_lines`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(post): paru and flatpak output parsers`.

---

### Task 2: AUR RPC and dependency resolution

**Files:**
- Create `crates/nichy-core/src/aur.rs` (RPC and resolution parts).
- Modify `crates/nichy-alpm/src/info.rs`.

**Produces:**
- `nichy_alpm::dep_satisfied(alpm: &Alpm, dep: &str) -> bool`: true if the local db or any sync db has a satisfier for the dependency string, including version constraints and provides. Use alpm's `find_satisfier` on the local db, then on the sync dbs.
- `pub struct AurInfo { pub name: String, pub base: String, pub version: String, pub desc: Option<String>, pub url: Option<String>, pub depends: Vec<String>, pub make_depends: Vec<String>, pub check_depends: Vec<String>, pub maintainer: Option<String>, pub last_modified: i64 }`
- `pub trait AurApi { fn info(&self, names: &[String]) -> anyhow::Result<Vec<AurInfo>>; }`
  - `pub struct RpcApi;` implements it.
  - It calls `GET https://aur.archlinux.org/rpc/v5/info?arg[]=a&arg[]=b` with ≤ 150 names per request and a 15 s timeout.
  - Response fields: `Name`, `PackageBase`, `Version`, `Description`, `URL`, `Depends`, `MakeDepends`, `CheckDepends`, `Maintainer`, `LastModified`.
- `pub struct BuildSet { pub targets: Vec<AurInfo>, pub new_deps: Vec<AurInfo>, pub needed_by: BTreeMap<String, Vec<String>> }`
- `pub fn resolve(api: &dyn AurApi, satisfied: &dyn Fn(&str) -> bool, picked: &[String]) -> anyhow::Result<BuildSet>`
  - Breadth-first search over `depends + make_depends + check_depends` of the targets.
  - For each dependency not satisfied locally or in the repos, strip the version constraint and look it up on the AUR. If found, add it to `new_deps` and recurse.
  - Repeated names are never queried twice.
  - `needed_by[dep]` lists the packages requiring it.
  - A dependency found neither in the repos nor on the AUR is an error: `<pkg> needs <dep>, which isn't in the repositories or the AUR`.

- [ ] **Step 1: Failing tests:**
  - `dep_satisfied_checks_versions_and_provides`: use FakeSystem. If `provides` is missing from FakePkg, add it the same way plan-2 Task 3 added `optdep`.
  - `new_aur_dependency_is_reviewed`: a fake `AurApi` where `a` depends on `libx` (AUR) and `glibc` (satisfied). Expect `new_deps == [libx]` and `needed_by[libx] == [a]`.
  - `transitive_and_dedup`
  - `unknown_dep_is_an_error`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(core): AUR RPC and dependency resolution`.

---

### Task 3: Review material and build-time verification

**Files:** Modify `crates/nichy-core/src/aur.rs` (review part).

**Produces:**
- `pub fn paru_clone_dir() -> PathBuf`: `$XDG_CACHE_HOME/paru/clone`, default `~/.cache/paru/clone`.
- `pub struct ReviewItem { pub base: String, pub commit: String, pub kind: ReviewKind, pub files: Vec<(String, String)> }`
  - `pub enum ReviewKind { Diff, Full }`
  - `files` holds `(path, text)`. For `Diff` it is one entry, `("diff", <git diff output>)`. For `Full` it holds every tracked text file except `.SRCINFO`. Binary files and files over 256 KiB show as `(binary or large file, not shown)`.
- `pub trait Git { fn run(&self, dir: &Path, args: &[&str]) -> anyhow::Result<String>; }`
  - `pub struct SystemGit;` runs `git -C <dir> <args>` with `LC_ALL=C`, `GIT_TERMINAL_PROMPT=0`, and stdin null.
- `pub fn prepare_review(git: &dyn Git, clone_root: &Path, scratch: &Path, base: &str) -> anyhow::Result<ReviewItem>`
  - **When `clone_root/base/.git` exists:**
    - `fetch --quiet origin`
    - `commit = rev-parse origin/HEAD`
    - `Diff` of `diff HEAD..origin/HEAD -- . ':(exclude).SRCINFO'`
    - If HEAD already equals origin/HEAD, it is a `Diff` with the text `(no changes since your last build)`.
  - **Otherwise** (first build of this package):
    - `clone --quiet https://aur.archlinux.org/<base>.git scratch/<base>`
    - `commit = rev-parse HEAD`
    - `Full`
- `pub fn verify_unchanged(git: &dyn Git, clone_root: &Path, scratch: &Path, approved: &[(String /*base*/, String /*commit*/)]) -> Result<(), String>`
  - Re-fetch each package in the same location used for its review and compare commits.
  - On the first mismatch, return `Err(<base> changed on the AUR after you reviewed it. Review it again before building.)`.

- [ ] **Step 1: Failing tests.** Use a real local git repo as "origin" in a tempdir, and `file://` URLs via a test-only base-URL parameter. Add `prepare_review_with_url(…, aur_base_url: &str)`; the public function passes `https://aur.archlinux.org`.
  - `existing_clone_shows_diff_since_head`
  - `first_build_shows_full_files_without_srcinfo`
  - `no_changes_message`
  - `build_refused_when_remote_moved`: commit to origin after the review, and `verify_unchanged` must return the exact message.
  - `binary_file_not_shown`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(core): AUR review material and verification`.

---

### Task 4: Stage runners (paru, flatpak)

**Files:** Create `crates/nichy-core/src/runner.rs`.

**Produces:**
- `pub enum StageLine { Aur(AurLine, String /*raw*/), Flatpak(FlatpakLine, String), Done { ok: bool, code: Option<i32> } }`
- `pub fn paru_args(pkgs: &[String], interactive: bool) -> Vec<String>`: the exact argv from Global Constraints. When `interactive`, `--noconfirm` is omitted.
- `pub fn flatpak_args(refs: &[String]) -> Vec<String>`
- `pub async fn run_stage(program: &str, args: &[String], kind: StageKind) -> tokio::sync::mpsc::Receiver<StageLine>`
  - Spawns the program with `LC_ALL=C`, stdin null, and stdout and stderr merged line-wise.
  - Each line is parsed with the Task 1 parser for `kind` (`StageKind::{Aur, Flatpak}`).
  - Ends with `Done` once the child exits, and never waits for EOF from grandchildren: use plan 1's client approach, a grace period after exit.
  - Never kills the child on drop.

- [ ] **Step 1: Failing tests:**
  - `paru_args_exact`
  - `flatpak_args_exact`
  - `runner_streams_parsed_lines`: a shell script prints `==> Making package: foo 1-1 (x)` then exits 0. Expect `Building(foo)`, then `Done{ok:true}`.
  - `runner_never_waits_for_input`: the script runs `read x; exit 3`. Expect `Done{ok:false, code:Some(3)}` within 2 s.
  - `runner_done_even_if_grandchild_holds_stdout`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(core): paru and flatpak stage runners`.

---

### Task 5: Foreign update checks

**Files:** Create `crates/nichy-core/src/foreign.rs`.

**Produces:**
- `pub struct ForeignLists { pub aur: Option<Result<Vec<ForeignUpdate>, String>>, pub flatpak: Option<Result<Vec<FlatpakUpdate>, String>> }`. `None` means the tool isn't installed and the section is hidden.
- `pub fn check(r: &dyn post::Runner, timeout: Duration) -> ForeignLists`
  - Uses plan 2's `Runner`. Commands are as in Global Constraints.
  - `paru -Qua` exits 1 with empty output when there are no updates. Treat that as `Ok(vec![])`. Read paru's behaviour; any other non-zero exit is an error.
  - The tool is detected through the runner returning `NotFound`.
  - Each tool gets its own timeout. Run each on its own thread with `recv_timeout`. A timeout gives `Err("timed out after 60s")`.
- [ ] **Step 1: Failing tests** with a fake Runner:
  - `both_lists_parsed`
  - `aur_check_timeout_isolated`: the fake sleeps 3 s on paru, with a 1 s timeout. The AUR result is Err and the flatpak result is Ok.
  - `missing_tools_hide_sections`
  - `paru_exit_1_empty_is_no_updates`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(core): AUR and flatpak update checks`.

---

### Task 6: TUI model: lists, picking, review flow, stages

**Files:**
- Modify `crates/nichy-tui/src/app.rs` and `run_state.rs`.
- Create `crates/nichy-tui/src/review.rs`.

**Produces:**
- `App` gains:
  - `pub aur: Option<Result<Vec<(ForeignUpdate, bool /*picked*/)>, String>>`
  - `pub flatpak: Option<Result<Vec<(FlatpakUpdate, bool)>, String>>`
  - `pub aur_info: BTreeMap<String, AurInfo>`
  - `pub fn set_foreign(&mut self, l: ForeignLists)`: everything starts picked, except held AUR names.
- **Main screen:**
  - `visible()` and selection run across three sections: repo, `── AUR ──`, `── Flatpak ──`. Header rows can't be selected.
  - `space` toggles `picked` on an AUR or flatpak row.
  - `h` on an AUR row toggles the hold and unpicks it. Holds are saved through the same `SaveHolds` effect.
- **ConfirmUpdate** text reflects all three sources, e.g. `Update 47 repo packages, 2 AUR, 3 flatpak?`.
  - Enter with any AUR picked gives `Effect::PrepareReview(Vec<String> /*picked AUR names*/)`. Otherwise it goes to `StartUpgrade` as before.
- **`ReviewState`:**
  - `items: Vec<ReviewEntry { info: AurInfo, item: Option<Result<ReviewItem, String>>, decision: Option<bool>, is_dep: bool, needed_by: Vec<String> }>`
  - `sel`
  - `file_idx`
  - `scroll`
- **`Screen::Review(ReviewState)`.** Setters:
  - `set_build_set(BuildSet)`
  - `set_review_item(base, Result<ReviewItem,String>)`
- **Keys on Review:**
  - ↑/↓ choose a package.
  - Tab or ←/→ switch files.
  - PgUp/PgDn and j/k scroll.
  - `a` approves and `x` drops the selected package.
  - `A` approves all packages whose material has loaded.
  - Enter is allowed only when every entry is decided. It gives `Effect::StartUpgrade { ignore, aur: approved, flatpak: picked refs }`, so `StartUpgrade` gains the `aur` and `flatpak` fields.
  - Esc returns to Updates.
  - **Dropping a dependency** drops every package in its `needed_by` (transitively), and they show `dropped: needs <dep>`. Approving a dependent re-approves nothing automatically. Test: `dropping_a_dependency_drops_its_dependents`.
- **`RunState`:**
  - Gains `aur: Option<StageProg { total, done: Vec<String>, current: Option<String>, ok: Option<bool> }>` and `flatpak: Option<StageProg>`.
  - It is fed by `App::on_stage_line(StageLine)` via `Building`, `Built`, `Installing` and `Updating`.
  - `Done{ok}` closes the stage.
  - `pub enum Stage` (proto) is unchanged. The TUI tracks `pub foreign_stage: Option<ForeignStage::{Aur, Flatpak}>` for the step line, which becomes `step <i> of 6: building AUR packages` / `updating flatpaks`.
- **`DoneState`** gains `aur_failed: Option<Vec<String>>`. When set, the summary has an item `ItemKind::RunParu`: `▶ Run paru in the terminal to finish <pkgs>`, with Enter giving `Effect::RunParuInteractive(pkgs)`.

- [ ] **Step 1: Failing tests:**
  - `sections_and_picking`
  - `held_aur_unpicked`
  - `confirm_with_aur_goes_to_review`
  - `enter_needs_every_decision`
  - `dropping_a_dependency_drops_its_dependents`
  - `approved_set_reaches_start_upgrade`
  - `stage_lines_drive_progress`
  - `aur_failure_offers_terminal_handoff`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(tui): AUR and flatpak model, review flow`.

---

### Task 7: TUI rendering

**Files:**
- Modify `crates/nichy-tui/src/ui/{updates,detail,running,popup,footer}.rs`.
- Create `ui/review.rs`.
- Test `tests/render.rs`.

**Fixed strings:**
- **Section headers:**
  - `── AUR (<n>) ──` and `── Flatpak (<n>) ──`
  - On a check failure, the header is followed by the error text from Global Constraints.
- **Rows:**
  - AUR rows: `[x] name  old → new` or `[ ] …`. A held AUR row shows `⏸ name  old → new`.
  - Flatpak rows: `[x] app (branch)  old → new`.
- **Detail pane:**
  - For AUR: `name  old → new`, the description, `From the AUR · maintainer <m>` (or `orphaned`), `Last updated <YYYY-MM-DD>`, and `Upstream: <url>`.
  - For flatpak: `app  old → new`, `Branch <b> · from <origin> · <installation> install`.
- **Review screen:**
  - Title: ` Review AUR build files `.
  - The left list shows `[✓]` approved, `[✗]` dropped or `[ ]` undecided, then the name, and ` (new dependency of a, b)` when `is_dep`.
  - The right pane shows the current file name as a tab strip, then the text, scrollable.
  - `Diff` text colours `+` lines `Ok` and `-` lines `Err`.
  - The footer reads `a approve  x drop  A approve all  tab next file  enter build  esc back`.
  - While material is loading, the pane shows `Fetching build files…`. On an error it shows `Couldn't fetch build files: <e>`, and the item can only be dropped.
- **Running:**
  - Extra rows: `┌ AUR ─ <done>/<total> ─ building <pkg>` and `┌ Flatpak ─ <done>/<total>`.
  - These rows appear only when the stage is part of the run.
  - Use ✓ or ✗ when finished.
- **Summary:** the `▶ Run paru in the terminal to finish <pkgs>` item.

- [ ] **Step 1: Failing render tests:**
  - `aur_and_flatpak_sections`
  - `check_error_in_header`
  - `review_screen_diff_colours_and_footer`
  - `review_shows_dependency_note`
  - `running_shows_aur_and_flatpak_rows`
  - `run_paru_item`
  - `renders_small`
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** Commit `feat(tui): AUR and flatpak screens`.

---

### Task 8: Orchestration in the binary

**Files:**
- Modify `crates/cachy-nichy/src/main.rs`.
- Modify `crates/nichy-core/src/tray.rs`: add a writer for the `_aur`/`_flatpak` remainder.
- Modify `README.md` and `packaging/PKGBUILD`: bump `pkgrel`, add `optdepends=('paru: AUR updates' 'flatpak: flatpak updates')`, and drop the README's "still use cachy-update for AUR/flatpak" note.

**Behaviour:**
- **Startup:** run `foreign::check` (60 s) on `spawn_blocking`, alongside the repo check. Then `app.set_foreign`. Also fetch `AurInfo` for the AUR names, which fills the detail pane. A failure here is silent.
- **`Effect::PrepareReview(names)`:**
  - On a blocking thread: `resolve(&RpcApi, &|d| dep_satisfied(alpm,d), names)`, then `app.set_build_set`.
  - Then, for each package: `prepare_review(&SystemGit, paru_clone_dir(), scratch, base)`, then `app.set_review_item`.
  - `scratch` is a `TempDir` kept for the session.
- **`Effect::StartUpgrade { ignore, aur, flatpak }`:**
  1. **Repo stage.** Run it as in plans 1–2 if there are repo updates. It is skipped when there are none.
  2. **AUR stage.** Runs on repo success, or when the repo stage was skipped, and only if `aur` is non-empty.
     - `verify_unchanged`. On `Err`, set the AUR row to failed with that message, skip the stage, and don't offer the hand-off: the user must review again.
     - Then the plan-2 sudo check (re-authenticate if needed).
     - Then `run_stage("paru", paru_args(aur,false), Aur)`.
     - Stage lines go to `app.on_stage_line`.
     - On failure, set `DoneState.aur_failed`.
  3. **Flatpak stage**, if `flatpak` is non-empty: `run_stage("flatpak", flatpak_args(refs), Flatpak)`.
  4. **Then** the existing Done, RecordSuccess and PostScan flow.
     - Record tray state with `tray::after_foreign_stages(paths, aur_remaining, flatpak_remaining)`. It rewrites `_aur` and `_flatpak` from the remaining entries, in upstream's line format (`name old -> new` for AUR, `app version` for flatpak), then rebuilds `last_updates_check` and the side file.
     - `RecordSuccess` still applies only to the repo outcome.
- **`Effect::RunParuInteractive(pkgs)`:** suspend, run the plan-2 sudo check, run `paru` with `paru_args(pkgs, true)` and inherited stdio, wait for Enter, resume. Then rerun `foreign::check` and `PostScan`.
- **Tests (pure seams):**
  - `stage_plan_order`: a pure function `stages(repo_count, aur, flatpak) -> Vec<StageKind>`.
  - `verify_failure_skips_aur_without_handoff`
  - `flatpak_failure_keeps_tray_lines`: tray writer test.
  - `aur_remaining_excludes_built_packages`
- [ ] **Step 1:** Failing tests. **Step 2:** FAIL. **Step 3:** implement.
- [ ] **Step 4:** `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` are both clean.
- [ ] **Step 5:** Smoke test: run the real TUI unprivileged in a pty. The AUR and Flatpak sections should render from the real checks. Quit with `q`. Never press `u`, approve, or build anything.
- [ ] **Step 6:** Commit `feat: AUR and flatpak stages`.

---

### Task 9: Verify on the real system (owner)

The owner does every step in this task. The controller only lists them.

- [ ] `makepkg -si`.
- [ ] The Flatpak section lists the pending runtime updates. The AUR section lists any pending AUR updates; if there are none, it shows `── AUR (0) ──` or is empty without an error.
- [ ] Run an update with flatpaks picked. The Flatpak row progresses and the summary appears.
- [ ] When an AUR update is pending:
  - the review screen shows the PKGBUILD diff;
  - approve it, and the build progresses on the AUR row;
  - `pacman -Q <pkg>` shows the new version afterwards.
- [ ] Once cachy-nichy covers everything, cachy-update is no longer needed. The tray and timer stay as they are.
