# cachy-nichy — design

Date: 2026-11-30. Status: draft for review.

## Intent

`cachy-update` (CachyOS's rebrand of Antiz96's `arch-update`, ~1,400 lines of
bash) checks for updates from a tray icon and applies them as a fixed chain of
y/N prompts, handing the terminal to `pacman` and `paru` while they run. The
owner wants a nicer replacement they open the same way (tray icon turns red,
click it), with three problems fixed:

1. **Linearity.** Everything is a one-way sequence of prompts. The owner wants to
   see the whole picture at once and act on it in any order.
2. **Opacity.** Of 1,518 installed packages only 274 were installed explicitly.
   The owner often doesn't know what a package is or why it is on the system,
   and likes to keep the system clean.
3. **Broken restarts.** After restarting the services `cachy-update` offers,
   wifi and Bluetooth sometimes don't come back.

Visible progress is the headline improvement. The look and feel come from
**puppy** (the owner's own Rust/ratatui download manager at `../puppy`).

## Goals

- Opening the tool shows every available update (official repos, AUR, flatpak)
  on one screen, with a detail pane per package: description, old → new version,
  download size, **installed explicitly or as a dependency**, **required by**
  (reverse dependencies), optional-for, services that will need a restart,
  whether it triggers a reboot (kernel), upstream URL, and Arch news that names it.
- Arch news appears as a banner on the main screen, not as a step to get past.
- The update shows **live, accurate progress** per stage: download (per package
  and total bytes and speed), install (n/N, current package), hooks (which hook
  is running), AUR builds, flatpak. A full log is a keypress away.
- Prompts raised during a transaction (conflicts, replacements, provider choice,
  PGP key import, corrupted package) appear as popups with real choices.
- After the update, a summary screen offers the post-update work: reboot
  recommendation, service restarts, `.pacnew` files, cache cleanup, new orphans.
- A **cleanup view** reachable from the main screen at any time: orphans,
  optional-only dependencies, package cache, unused flatpaks. Each candidate
  shows what it is and why it is (or was) installed.
- Service restarts don't break networking (see Post-update).

## Non-goals (for now)

- A tray icon or update timer. `cachy-update`'s tray and its systemd user timer
  (`arch-update.timer`, daily) are kept as they are; we only replace what the
  tray launches.
- Configurable prompt defaults (decided by the owner: use `cachy-update`'s
  defaults, not overridable for now).
- Editing `/etc/pacman.conf`.
- A GUI. This is a terminal app.
- Translations. English only at first.
- Replacing `paru`: AUR builds still run through it.

## Anti-goals (a failure even if it "works")

- **The tool helps break the system.** A removal pulls in something essential,
  a partial upgrade leaves broken libraries, or the user loses network after
  following the tool's suggestion.
- A partial upgrade of official-repo packages happens without the user having
  explicitly held a package back and seen a warning.
- Something is removed that the user didn't see listed on screen first, cascade
  included.
- The tool disagrees with `pacman` about the system state (for example it shows
  an update as applied when the transaction failed).

## Constraints

- System: CachyOS, pacman 7.1.0, paru 2.2.1, flatpak 1.18, btrfs root with
  snapper, `snap-pac` and `limine-snapper-sync`. `snap-pac` is a pacman hook, so
  libalpm transactions get pre/post snapshots automatically.
- `kernel-modules-hook` is **not** installed, so after a kernel update the
  running kernel's module directory is gone until reboot.
- The user's locale is Ukrainian. Child processes we parse (`paru`, `flatpak`)
  run with `LC_ALL=C`.
- Root is needed for the transaction. The tool otherwise runs as the user.
- Arch does not support partial upgrades.

## Approaches considered

How the tool drives pacman, which decides how much progress can be shown.

- **A. Wrap pacman/paru in a pseudo-terminal and parse their output.** Same
  behaviour as today and the least code, but progress is coarse and brittle
  (download bars are drawn with terminal control codes; any wording change
  breaks parsing; detecting a prompt is a guess).
- **B. libalpm directly for official repos, paru for AUR (chosen by the owner).**
  A small root helper runs the transaction through libalpm (the `alpm` crate),
  emitting structured events: per-package download bytes, install progress,
  hook names, and questions as callbacks. Package info comes from libalpm
  unprivileged. Richest progress and real prompts. Costs more code, and each
  pacman major version needs a matching `alpm` crate release.
- **C. Hybrid:** libalpm for package info, pacman output for the update. Good
  info screens, but update progress is A-quality, which misses the main ask.

Package selection, chosen by the owner as **A+B**:
- Official-repo updates are all-or-nothing (no partial upgrades).
- AUR and flatpak updates can be picked individually.
- Any package can be **held back** (pacman's `IgnorePkg` semantics), with a clear
  warning.
- Rejected: free selection of individual repo packages.

## Design

### Shape

A Rust workspace with two binaries:

- `cachy-nichy`: the TUI. Runs as the user. ratatui + crossterm + tokio, same
  versions as puppy (ratatui 0.30, crossterm 0.29).
- `cachy-nichy-helper`: the privileged helper. Started by the TUI only when root
  is needed (sync + transaction, cache cleanup, removals, marking packages as
  explicit, service restarts, `.pacnew` merges). It speaks a versioned JSON-lines
  protocol over stdin/stdout, in the style of puppy's `puppy-proto`. The helper
  takes no free-form commands: each request is a typed operation it validates.
- A shared crate for the protocol types and libalpm read-only queries.

### Integration with cachy-update's tray

The tray binary opens `arch-update.desktop`, which runs `arch-update` in a
terminal. Installing the tool puts an override at
`~/.local/share/applications/arch-update.desktop` with `Exec=cachy-nichy`, so
the existing red tray icon opens the new tool.

The tray's colour comes from `~/.local/state/arch-update/tray_icon` (for
example `cachy-update_updates-available-blue`), written by the timer's
`arch-update --check`. *(Builder-check call)* A systemd user drop-in for
`arch-update.service` replaces its `ExecStart` with `cachy-nichy --check`, which
computes updates the same way as the main screen, **leaves held packages out**,
and writes the same state files (`last_updates_check*` and `tray_icon`) in the
same format. That way a held package doesn't turn the icon red every day. After
a successful update the tool rewrites those files too, so the icon goes back to
normal. Plain `pacman -Syu` or `paru` run by hand don't know about holds; the
hold's warning says so.

### Installation *(builder-check call)*

Shipped as a PKGBUILD installed through pacman, so the helper lives at a
root-owned path (`/usr/lib/cachy-nichy/cachy-nichy-helper`) and is never a file
the user can write to. The TUI only ever starts the helper from that fixed path.
The user-level pieces (desktop override, timer drop-in) are installed by
`cachy-nichy --setup` and removed by `cachy-nichy --unsetup`, which restores
`cachy-update` exactly.

If the helper fails to load or reports a libalpm version it wasn't built for
(for example after a pacman soname bump), the tool says so and offers a
**fallback**: run plain `sudo pacman -Syu` in the terminal, then return to the
summary screen. Updating is never blocked by the tool itself.

### Main screen

Puppy-style layout: list on the left, details on the right, footer with keys.

```
 Updates · 47 repo · 3 AUR · 2 flatpak            ⟳ checked 12 min ago
 ⓘ Arch news (Nov 28): ... (n to read)
┌──────────────────────────────────┬────────────────────────────────────┐
│ ★ linux-cachyos   7.3.6 → 7.3.7  │ mesa  25.2.4 → 25.3.0   (12.4 MiB) │
│   ⚠ kernel: reboot after         │ Open-source OpenGL/Vulkan drivers  │
│ ★ mesa           25.2.4 → 25.3.0 │                                    │
│ ↳ libxkbcommon    1.11 → 1.12    │ Why installed: dependency of       │
│ ⏸ some-pkg  held back            │   kwin, firefox, steam (+14)       │
│ ★ firefox        146.0 → 146.0.1 │ You installed: no                  │
│ ── AUR ──                        │ Services that restart: none        │
│ [x] paru-bin     2.2.1 → 2.2.2   │ Upstream: https://mesa3d.org       │
│ ── Flatpak ──                    │ Arch news mentioning it: —         │
└──────────────────────────────────┴────────────────────────────────────┘
 ★ you installed  ↳ dependency   u update  h hold  / filter  c cleanup  ? help
```

- **Finding updates without root:** like `checkupdates`, sync a copy of the sync
  databases into a user-writable temporary dbpath and compare with the local db.
  AUR: `paru -Qua`. Flatpak: `flatpak remote-ls --updates` (only if flatpak is
  installed).
- **Hold back** (`h`): stored in the tool's own config
  (`~/.config/cachy-nichy/`), applied to the transaction as ignored packages, and
  kept until released. Holding shows a warning naming what depends on the held
  package. If libalpm refuses the transaction because of the hold (a dependency
  needs the newer version), that error is shown plainly with the fix ("release
  the hold on X").
- **News:** fetched from the Arch news RSS feed. Unread news since the last
  successful update appears in a banner. A news item that names a package in the
  update list is linked from that package's detail pane.

### Running the update

```
 Updating · step 2 of 4: installing                          03:12 elapsed
 ┌ Download ── 47/47 ✓ ────────────────────────────── 412 MiB @ 38 MiB/s ┐
 ┌ Install ─── 31/47 ████████████████████░░░░░░░░░ ─ mesa 25.3.0 ────────┐
 │   ✓ linux-cachyos   ✓ firefox   ▸ mesa   · libxkbcommon   · …         │
 ┌ Hooks ───── waiting ──────────────────────────────────────────────────┐
 ┌ AUR ─────── 0/3 queued ───────────────────────────────────────────────┐
 ▾ log (l to expand)
   (3/47) upgrading mesa …
```

- Order: repo transaction (sync, download, install, hooks), then AUR via paru
  (only the picked packages), then flatpak (only the picked ones). The same order
  as `cachy-update`.
- Repo stage: helper does `-Syu` equivalent through libalpm, forwarding its
  download, progress, event and question callbacks as protocol messages.
- AUR review (owner's decision): before the AUR stage, the TUI shows each
  picked package's PKGBUILD and build-file changes since the installed version
  (a diff view; full files for first-time builds), fetched with paru's
  `--getpkgbuild`/clone cache. The user approves or drops each package. Only
  approved packages are built, and paru then runs with `--skipreview`. Nothing
  is built that wasn't shown.
- AUR stage: the user's `paru` is run with only the approved packages. Progress
  is per package (queued, building, installed) taken from paru's output, with
  the full build log in the log pane. If paru still needs input it can't take
  non-interactively (for example a sudo prompt), the TUI hands paru the terminal
  for that step and takes it back afterwards.
- On failure: the stage stops, the error stays on screen with the log, and
  later stages are not started. A repo-stage failure stops everything (as
  `cachy-update` does). AUR and flatpak failures are reported and the run
  continues to the summary.
- Ctrl-C during download cancels cleanly. During install it is refused, with an
  explanation (interrupting libalpm mid-transaction can leave a broken system).

### Post-update summary

One screen listing what's left to do, each item actionable on its own:

- **Kernel updated:** recommend a reboot.
- **Network and Bluetooth services are never offered for restart**
  (NetworkManager, iwd, wpa_supplicant, bluetooth, systemd-networkd,
  systemd-resolved, ModemManager), whether or not the kernel changed (owner left
  the choice to the designer; chosen as the safest). They are listed as
  "applies after reboot", with a line explaining why: restarting them mid-session
  is what used to leave the owner without wifi/Bluetooth.
- **`kernel-modules-hook` suggestion:** if it isn't installed and the kernel
  was updated, the summary suggests installing it (it keeps the running
  kernel's modules available until reboot, so audio/USB devices keep working).
  Shown as a suggestion with an install action, never installed automatically.
- **Services:** the list from `checkservices` (pacman-contrib), with the same
  display-manager exclusions `cachy-update` uses. Restarting: `systemctl
  daemon-reload` first, then restart each selected service, one at a time, then
  check each is `active` a few seconds later and show the result per service.
- **`.pacnew` files:** listed (`pacdiff -o`), with a diff view and the choice to
  merge (via the user's diff tool), replace or remove each. Note: CachyOS has
  this step switched off in its `cachy-update`; it is included here because the
  owner approved the summary screen with it, using upstream's default (Yes).
- **Package cache:** `paccache` with `cachy-update`'s keep counts.
- **New orphans:** link into the cleanup view.

### Cleanup view

Reachable any time with `c`. Groups, safest first:

1. True orphans (`pacman -Qtdq` equivalent).
2. Packages installed only as optional dependencies of something.
3. Package cache (old versions, uninstalled packages).
4. Unused flatpak runtimes.

Each candidate shows description, size, why it was installed, and what would be
removed with it (the full cascade). Actions: remove (after a confirmation that
lists everything going), or **keep** (`k`), which marks the package as
explicitly installed (`pacman -D --asexplicit`) so it no longer shows as an
orphan anywhere. Keep can be undone from the same view. Current orphans include
`libosmium` and `protozero`, which the owner uses (OpenStreetMap) and would keep.

A protected set is never offered for removal and is marked in the list.
*(Builder-check call)* It is a **fixed list of package names and patterns**, not
"anything from a cachyos repo" (almost every package here comes from
`cachyos-*-znver4` repos, so that would protect everything):
`base`, `linux*` kernels and their headers, `*-firmware`, `amd-ucode`/
`intel-ucode`, `mkinitcpio`, `limine*`/`grub`/`systemd-boot` tooling,
`snapper`/`snap-pac`, `networkmanager`, `iwd`, `wpa_supplicant`, `bluez*`,
`pipewire*`, `wireplumber`, the installed display manager, `sudo`, `pacman*`,
`paru`, and CachyOS's own system packages (`cachyos-settings`,
`cachyos-keyring`, `cachyos-mirrorlist`, `cachyos-*-mirrorlist`,
`cachyos-hooks`). Anything these depend on is never an orphan, so it is
protected by that alone. A removal whose cascade would include a protected
package is refused, with the reason shown.

Snapshots before removals come from `snap-pac`, which already runs as a pacman
hook in any libalpm transaction.

### Prompt defaults

Fixed to `cachy-update`'s defaults (owner's decision, not configurable for now).
Enter accepts the default.

| Prompt                        | Default       |
|-------------------------------|---------------|
| Proceed with update           | Yes           |
| Clean package cache           | Yes           |
| Process `.pacnew` files       | Yes           |
| Remove orphans                | No            |
| Remove unused flatpaks        | No            |
| Reboot now                    | No            |
| Restart services / read news  | none selected |

### Reuse from puppy

Copy `theme.rs` (dark/light themes, monochrome and 16-colour fallbacks),
`widgets/progress.rs`, `ui/popup.rs`, `ui/toast.rs`, `ui/footer.rs`, the
list/detail split and its resize handling, and `format.rs` into this project.
`widgets/pieces.rs` and `widgets/segments.rs` depend on puppy's core and are not
taken.

## Left to the builder

- Matching `alpm` crate version for pacman 7.1 (crates.io currently has 5.0.2);
  verify against the installed libalpm before writing code.
- How the TUI gets root: reuse `cachy-update`'s `su_cmd` choice (sudo by
  default), dropping out of the full-screen view for the password prompt, is the
  starting point.
- Exact protocol message set; how paru's output maps to per-package states.
- Locking: refuse to start a transaction if `/var/lib/pacman/db.lck` exists or
  another instance is running, with a clear message.
- Whether to copy puppy's UI code or extract a shared crate later (copy for now).
- Tests: protocol round-trips, update-list computation against fixture dbs,
  service-restart filtering after a kernel update, and the TUI rendered against
  fixed sample data in the style of puppy's `scripts/hero.sh`.

## Addendum (2026-11-30): safer `.pacnew` handling

Prompted by a real incident. A bulk `pacdiff` run from the summary replaced `pacman.conf`, `mirrorlist` and `resolv.conf` with their stock `.pacnew` versions. The result was no CachyOS repos, no mirrors, and an empty resolver config. Recovering needed snapper.

- **Merge is per file.** `m` opens only the selected file and its `.pacnew` in the user's diff tool, run as root (`DiffProg` from arch-update.conf, otherwise `vim -d`, as pacdiff does). The app never runs `pacdiff` over all files.
- **Every change is backed up.** Before any Replace, and before a merge, the helper copies the current file to `/var/lib/cachy-nichy/backups/<YYYYmmdd-HHMMSS>/<absolute path>` (root-only, mode 0700 dirs). Files changed in this session can be undone from the `.pacnew` list (`u`). Undo restores the backup; it keeps the backup.
- **Dangerous replacements are refused.** The helper refuses a Replace, giving the reason, when:
  - a mirrorlist (`/etc/pacman.d/*mirrorlist*`) would go from some active `Server =` lines to none;
  - `/etc/pacman.conf` would lose repositories (sections other than `[options]`) that the current file has;
  - the current file declares itself generated (`Generated by …` in its first 5 lines), e.g. NetworkManager's `resolv.conf`.
- **Each file gets a suggested action.** The `.pacnew` list shows `keep yours: <reason>` for those cases, otherwise `review the diff`. The TUI uses the same pure check as the helper.
