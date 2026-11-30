# cachy-nichy

A terminal updater for CachyOS that takes over the update step of `cachy-update`
(CachyOS's `arch-update`). The tray icon and its daily check stay as they are; clicking
the red icon opens cachy-nichy instead of the chain of y/N prompts.

- Every pending update on one screen, with a detail pane: what the package is, whether
  you installed it or it is a dependency (and of what), its size, and Arch news that
  names it.
- Hold a package back (`h`). Held packages are skipped by the update and kept out of the
  tray icon's count. Holds live in `~/.config/cachy-nichy/holds.toml`.
- The update runs through libalpm in a small root helper, with live progress for
  downloads, installs and hooks. Questions (conflicts, replacements, keys) appear as
  popups with pacman's own defaults. Nothing is installed or removed before you have
  seen the full list and confirmed it.
- If the helper doesn't match the system (for example after a pacman update changed
  libalpm), cachy-nichy offers to run a plain `sudo pacman -Syu` in the terminal instead.

## Install

```sh
cd packaging
makepkg -si
cachy-nichy --setup
```

The package installs `/usr/bin/cachy-nichy` and the root helper at
`/usr/lib/cachy-nichy/cachy-nichy-helper`. The TUI runs as your user and starts the
helper only through `sudo`, from that fixed path.

`cachy-nichy --setup` writes two files in your home and reloads the user systemd manager:

- `~/.local/share/applications/arch-update.desktop`: cachy-update's launcher with
  `Exec=cachy-nichy`, so the tray opens cachy-nichy.
- `~/.config/systemd/user/arch-update.service.d/cachy-nichy.conf`: makes the daily check
  run `cachy-nichy --check`.

`cachy-nichy --unsetup` removes exactly those two files and gives cachy-update its own
behaviour back.

## Usage

| Command | What it does |
| --- | --- |
| `cachy-nichy` | Open the updater. |
| `cachy-nichy --check` | Run `arch-update --check` (notifications, AUR, flatpak), then leave held packages out of the tray state. Exits with arch-update's status. |
| `cachy-nichy --setup` / `--unsetup` | See above. |

Keys on the main screen: `u` update, `h` hold, `/` filter, `n` news, `o` open the
package's website, `r` check again, `?` help, `q` quit.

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
