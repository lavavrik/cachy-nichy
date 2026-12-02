# cachy-nichy

A terminal updater for CachyOS that takes over the update step of `cachy-update`
(CachyOS's `arch-update`). The tray icon and its daily check stay as they are; clicking
the red icon opens cachy-nichy instead of the chain of y/N prompts.

cachy-nichy is an independent project. It is not affiliated with or endorsed by
CachyOS or the cachy-update / arch-update developers; please report its bugs here, not
to them.

- Every pending update on one screen, with a detail pane: what the package is, whether
  you installed it or it is a dependency (and of what), its size, and Arch news that
  names it.
- Hold a package back (`h`). Held packages are skipped by the update and kept out of the
  tray icon's count. Holds live in `~/.config/cachy-nichy/holds.toml`.
- The update runs through libalpm in a small root helper, with live progress for
  downloads, installs and hooks. Questions (conflicts, replacements, keys) appear as
  popups with pacman's own defaults preselected, except installing an ignored package,
  which defaults to No here (pacman defaults to Yes). Nothing is installed or removed
  before you have seen the full list and confirmed it.
- AUR updates (through `paru`) and flatpak updates are listed in their own sections,
  each entry picked by default (`space` toggles it; a held AUR package stays unpicked).
  They run after the repo update: AUR, then flatpak. Before anything is built you
  review every AUR package paru will build, including new AUR dependencies: the diff
  since paru last built it, or all its build files. Each approved package is pinned
  to the commit you saw; if the AUR has changed it by the time the build starts, or
  the build now needs an AUR package you haven't seen, nothing is built and you are
  asked to review again. If paru fails, the summary offers to finish it with paru in
  the terminal. A failed AUR or flatpak stage is reported and the run goes on. Without
  `paru` or `flatpak` installed, that section is hidden.
- If the helper can't start (for example after a pacman update changed libalpm, when
  sudo won't run it, or when it is missing), cachy-nichy offers to run
  `sudo pacman -Syu` in the terminal instead. Holds still apply there: every held
  package is passed to `--ignore`.
- After a successful update, a summary lists what still needs doing, each item acted on
  with Enter: reboot (after a kernel update; network and Bluetooth services wait for it
  too), restart services that run outdated code, review `.pacnew` files (view a diff,
  replace or delete one, or press `m` to merge one in the terminal with `sudo <DiffProg>
  <file> <file>.pacnew`, using arch-update's `DiffProg`, `vim -d` by default), clean
  the package cache (keeping arch-update's `KeepOldPackages` and
  `KeepUninstalledPackages`), new orphans (only reported), and installing
  `kernel-modules-hook`. Nothing runs unless you confirm it. If sudo's timestamp has
  expired by then, cachy-nichy asks for your password once in the terminal.

  For `.pacnew` files, the list suggests `keep yours` when replacing would be risky (a
  mirrorlist with no active servers, a `pacman.conf` that drops repositories, a
  generated file) and refuses such a replace. A symlinked file is never replaced or
  merged. Before replacing or merging, the original is backed up under
  `/var/lib/cachy-nichy/backups/`, and `u` restores it for files changed this session.
  Undoing a replace keeps the replaced version as the `.pacnew` (unless one is already
  there), so it can be merged later.

- Cleanup view (`c` on the main screen, or from the summary): orphans, packages that are
  only optional dependencies, the package cache and unused flatpaks. Pick packages with
  `space`; `Enter` lists everything that would go (the `-Rns` cascade included, with an
  exact total size) and asks, defaulting to No. `k` keeps a package (marks it as
  explicitly installed) and `u` undoes that. Protected system packages (boot, firmware,
  network, audio, display manager and similar) are shown with a lock and are never
  selectable, and the helper refuses to remove them; so is a package whose removal would
  take a protected one with it. Removal goes through the same plan
  popup and re-authentication as an update; unused flatpaks are removed as your user.

## Install

```sh
cd packaging
makepkg -si
cachy-nichy --setup
```

The package installs `/usr/bin/cachy-nichy`, the root helper at
`/usr/lib/cachy-nichy/cachy-nichy-helper` and a small launcher script at
`/usr/lib/cachy-nichy/launch`. The TUI runs as your user and starts the helper only
through `sudo`, from that fixed path.

The tray and the daily check run cachy-nichy through the launcher. If cachy-nichy can't
start at all (exit status 127, for example because a pacman update moved libalpm to a
new major version and the loader fails before cachy-nichy runs), the launcher prints
`cachy-nichy can't start (libalpm mismatch?); falling back to cachy-update.` and runs
`arch-update` (or `arch-update --check`) instead. Any other exit status is passed on.

`cachy-nichy --setup` writes two files in your home and reloads the user systemd manager:

- `$XDG_DATA_HOME/applications/arch-update.desktop` (default `~/.local/share/…`):
  cachy-update's launcher with `Exec=/usr/lib/cachy-nichy/launch`, so the tray opens
  cachy-nichy. If you
  already had your own override there, it is kept as
  `arch-update.desktop.cachy-nichy-backup`.
- `$XDG_CONFIG_HOME/systemd/user/arch-update.service.d/cachy-nichy.conf` (default
  `~/.config/…`): makes the daily check run `/usr/lib/cachy-nichy/launch --check`.

`cachy-nichy --unsetup` removes those two files (only if they are still unchanged from
`--setup`, including the ones older versions wrote with `cachy-nichy` in place of the
launcher), puts a backed-up override back, and gives cachy-update its own behaviour back.

## Usage

| Command | What it does |
| --- | --- |
| `cachy-nichy` | Open the updater. |
| `cachy-nichy --check` | Run `arch-update --check` (notifications, AUR, flatpak), then leave held packages out of the tray state. Exits with arch-update's status. |
| `cachy-nichy --setup` / `--unsetup` | See above. |

Keys on the main screen: `u` update, `space` pick an AUR or flatpak entry, `h` hold, `/` filter, `n` news, `o` open the
package's website, `c` cleanup, `r` check again, `?` help, `q` quit.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Debug builds start the helper from `$CACHY_NICHY_HELPER` instead of the fixed path,
without sudo. Release builds ignore that variable.

## License

GPL-3.0-or-later. See `LICENSE`. Some terminal handling is adapted from puppy
(MIT OR Apache-2.0); those files say so.
