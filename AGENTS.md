# AGENTS.md — working on hyprspanso

hyprspanso is an espanso-compatible text expander for Hyprland/Wayland (Rust, MIT).
It reads espanso YAML read-only and expands triggers by typing through `wtype`
(`zwp_virtual_keyboard_v1`). Capture, decoding and injection all run in one user
service; there is no XWayland or uinput path.

```
/dev/input/event*  ──evdev──▶  xkbcommon (Hyprland keymap)  ──▶  trigger buffer
                                                                    │
                                          wtype (virtual keyboard) ◀─┘
```

## Layout

| File | Responsibility |
|---|---|
| `src/main.rs` | CLI dispatch (`daemon`, `init`, `config`, `check`, `list`, `search`, `picker`, `form`, `launcher`, `duplicates`, `export`, `setup-hyprland`, `reload/toggle/status/diag`) |
| `src/config.rs` | espanso YAML loader, `MatchSet`, `VarKind`, `FormSpec`, `config_dir` resolution + `config.json`, duplicate grouping |
| `src/matcher.rs` | suffix index, grapheme-aware backspace count, `render_with` (date/echo/choice/random), `render_form`, case propagation |
| `src/keymap.rs` | xkbcommon decoder: per-keyboard layout groups, xkb state reset, state summary for `diag` |
| `src/capture.rs` | evdev readers, keyboard filter, **one event node per physical keyboard**, hotplug rescan every 3 s |
| `src/hypr.rs` | `hyprctl` queries, socket2 listener (`activelayout`, `activewindowv2`/`activewindow`), keymap dump, focus |
| `src/inject.rs` | `wtype` typing, backspaces, clipboard fallback with restore, pending-job counter |
| `src/daemon.rs` | engine, IPC socket, config watcher, signals, `diag` counters |
| `src/tui.rs` / `picker.rs` / `form.rs` | ratatui windows: search (+`Ctrl-E` edit), disambiguation/choice picker, form |
| `src/export.rs` | phone export (LeanType bulk-editor format, TSV, JSON) |
| `contrib/hyprspanso.service` | systemd user unit (also used by the AUR package) |
| `contrib/omarchy/` | Omarchy bar widget + installer |
| `packaging/aur/` | mirror of the AUR repo files (source of truth is the AUR git repo) |

## Build, test, install

```bash
cargo build --release
cargo test                      # unit tests: config, matcher, keymap, capture, export, tui, hypr
./install.sh                    # binary → ~/.local/bin, unit, init, setup-hyprland; does NOT start the service
```

Do not start the daemon on a machine where espanso is active: both would expand the
same triggers.

## Invariants — do not break these

These each fixed a real failure seen in the field; keep them when touching the code.

### Capture (`capture.rs`)

- **One event node per physical keyboard.** Wireless dongles expose `input0` +
  `input2`; one of them may replay presses late. `NodeArbiter` lets the first node that
  emits a key own its physical group (parent of `/inputN`) and ignores siblings while the
  owner is active; another node takes over after 2 s of silence. Never read all nodes of
  one keyboard at once.
- Never `grab()` devices. Skip names containing `espanso virtual`, `ydotool`, `wtype`,
  `hyprspanso`.
- A reader that exits must remove its path from `opened` (devices re-enumerate under
  recycled `/dev/input/eventN` numbers after suspend/re-pair).
- `Event::DeviceChanged` is emitted when a reader starts or stops; the engine resets
  modifier state on it.

### Decoding (`keymap.rs`, `daemon.rs`)

- Keymap comes from `xkbcli dump-keymap-wayland` (fallback `hyprctl -j devices`).
- **Layout is per keyboard**: `groups: HashMap<normalized device name → (group, Instant)>`.
  `note_layout` updates the entry for that keyboard only and applies it only if it is the
  keyboard last typed on; `prepare_device` runs on every key (cache hit, no syscall) and
  is seeded from `hyprctl devices` with a 30 s TTL. `activelayout` names are full names
  (`Spanish (Latin American)`), events from `hl-virtual-keyboard-*` and names `error` /
  `unknown` must be ignored. An unmatched name re-dumps the keymap once, then keeps the
  current group — **never toggle blindly**.
- `activewindow` fires on title changes too. Focus changes are detected by address
  (`activewindowv2`) or class (fallback); a title-only update must not clear the buffer.
- Reset the whole xkb state (`Decoder::reset_state`, not just key-up) on focus change,
  on device change, and when a modifier has been "held" for 60 s. `state_summary()`
  (`S C T A M g<n> d<hex> l<hex> k<hex>`) is printed per event in `diag --keys`.
- Engine modifiers `Mods` (ctrl/alt/logo) gate matching; Shift is decoded by xkb.

### Engine (`daemon.rs`)

- Buffer: last 64 chars; clear on navigation/Enter/Tab/Esc keys and on Ctrl/Alt/Logo;
  Backspace pops one char; ignore printable text while a modifier is held.
- **Do not match while `shared.pending > 0`** (an injection is queued or running): the
  buffer is cleared instead, otherwise fast retries interleave two insertions.
- Longest matching trigger wins; `word: true` requires a non-alphanumeric before it.
- Order in `check_match`: `choice` var → picker; duplicate trigger group (`len > 1`) →
  disambiguation picker; form → form window; else render + inject.
- **Erase the trigger synchronously (`inject::erase`) before launching a picker/form
  window.** An async erase races the new window's focus and leaves the last characters
  behind (e.g. `ingr`).
- **Forms and choice flows must carry the group index.** The form TUI sends
  `FORM\t<trigger>\t<index>\t<json>` and `form_submit` renders `entries_for(trigger)[index]`.
  `ChoiceFlow.index` is `relation_of(hit.entry)`; `pick_var` renders that variant. Without
  the index a bilingual group always inserts its first variant.
- Picker remembers the chosen row in `$XDG_STATE_HOME/hyprspanso/choices.json` keyed by
  trigger, `{index, sig}` where `sig = config::entry_signature(entry)` (first 80 chars of
  the body). Match by signature first, index second.

### Injection (`inject.rs`)

- `wtype` text is positional — there is **no `-t` flag**. Options must precede `-- TEXT`.
  Newlines become `-k Return`; tabs are replaced by 4 spaces; a lone `-` line is typed as
  `-k minus`.
- `> 120` chars or `force_clipboard` → `wl-copy` + `wtype -M ctrl -k v -m ctrl`
  (`ctrl+shift+v` in terminals), then restore the previous clipboard.
- `pending` counts queued + running jobs; the worker decrements after `run`.
- `diag` `inserted` counts `wtype` calls, not matches (erase + insert = 2).

### Config (`config.rs`)

- Espanso match files are read-only; the only files written in the config dir are
  `hyprspanso-snippets.txt` (export) and the TUI-owned `match/hyprspanso.yml`
  (appended by `Ctrl-A` in the search window, validated as YAML before writing).
- Resolution: `HYPRSPANSO_CONFIG` > `~/.config/hyprspanso/config.json` `config_dir` >
  `$XDG_CONFIG_HOME/espanso`. Reject empty/relative env values. `paths` are expanded
  (`~/x`, relative → cwd). `config set|unset` save the setting, print matches and restart an
  active/enabled `hyprspanso.service` in the same command (`--no-restart` opts out).
- Duplicate triggers are kept (disambiguation groups); unknown vars/forms are skipped with
  a reason printed by `check`. Trailing newlines of `replace:` block scalars are stripped.
- Supported: `trigger(s)`, `replace`, `word`, `propagate_case`, `force_clipboard`, `label`,
  `vars: date {format, offset} | echo | choice {values|choices} | random`, `form` +
  `form_fields` (`text`, `multiline`, `choice`, `list`). `vars: shell`, `script`,
  `vars: type: form`, non-text `type:` stay skipped.

### IPC protocol (`$XDG_RUNTIME_DIR/hyprspanso.sock`, line-based)

| Client → daemon | Effect |
|---|---|
| `SEARCH` | pause expansion while the connection is open (search/picker/form windows) |
| `TARGET\t<address>` | window to focus before inserting |
| `SELECT\t<trigger>\t<rel>` | choose entry `rel` of the trigger group (search TUI) |
| `PICK\t<trigger>\t<index>` | disambiguation picker choice |
| `PICKVAR\t<trigger>\t<var>\t<index>` | `choice` variable value |
| `FORM\t<trigger>\t<index>\t<json>` | form values `{field: value}` |
| `RELOAD` / `TOGGLE` / `STATUS` / `DIAG` / `DIAG_KEYS` | control / counters |

`STATUS`, `DIAG`, `DIAG_KEYS` are answered from atomics so they work even if the engine
thread is blocked.

### Systemd unit (`contrib/hyprspanso.service`)

`ProtectSystem=strict`, `ProtectHome=read-only`, `ReadWritePaths=%t %h/.local/state`.
Keep the `%h/.local/state` in `ReadWritePaths` (the picker writes `choices.json` there);
any new write under `$HOME` needs the same treatment. The daemon never runs as root.

### Export (`export.rs`)

- Default output `<config_dir>/hyprspanso-snippets.txt`; `--stdout` prints, `--output`
  overrides. Status and the skip report go to **stderr** so `export > file` is clean data.
- LeanType format: `=== trigger ===\n<body>\n\n`. Triggers have all whitespace removed
  (`clean_trigger`); duplicate triggers and each `choice`/`random` value get numbered
  variants (`airfm`, `airfm2`, …; `rerere`, `rerere2`, …).
- `{{date}}` → `%date:<java pattern>%`; literals/emoji stay outside the token
  (`date_placeholders`). `--forms placeholder|clipboard|empty` controls form fields;
  choice form fields use their first value. `--duplicates skip` restores first-wins.
- `-v` lists every skipped match.

## Testing without touching the live session

The daemon injects into whatever window is focused, so unit tests and isolated rigs are
mandatory for anything touching capture/injection.

- **Temp config + socket**: `HYPRSPANSO_CONFIG=/tmp/.../config HYPRSPANSO_SOCKET=/tmp/.../sock`
  and a `match/m.yml` with the cases under test.
- **Fake `wtype`**: prepend a `bin/` dir containing `wtype` that writes `"$@"` to a file.
  Verifies the exact text/backspaces without typing.
- **Fake `omarchy-launch-tui`**: logs its args; verifies `--trigger/--index/--target` for
  picker/form launches.
- **Synthetic keyboard**: `python-evdev` `UInput({EV_KEY: [...]}, name="test-keyboard-hs")`;
  include `KEY_A`, `KEY_SPACE`, `KEY_ENTER` so `is_keyboard` accepts it; wait ≥4 s for the
  3 s rescan. uinput requires the `input` group.
- **Live end-to-end**: focus a scratch `foot --app-id=probe -e 'stty raw -echo; cat >> file'`
  (raw mode so backspaces appear as `\x7f`), assert focus first, clean up windows with
  `hyprctl dispatch 'hl.dsp.window.close({ window = "address:0x…" })'`.
- **TUIs**: `tmux new-session -d -x 140 -y 40 …`, `tmux capture-pane -p`, `send-keys`;
  feed a fake socket listener with `HYPRSPANSO_SOCKET` when only the wire format matters.

`diag --keys` semantics are documented in the installed skill
(`~/.agents/skills/hyprspanso/SKILL.md`) — read it before diagnosing a user report.

## Changing behaviour / docs

- New YAML feature → update `support` table in `README.md`, `INSTALL.md` if user-visible,
  and `--help` in `main.rs`.
- New failure mode → add a row to the troubleshooting table in `INSTALL.md`.
- Bump `version` in `Cargo.toml` (minor for features, patch for fixes) and cut a release.

## Release checklist

```bash
cd ~/Work/hyprspanso
# 1. tests + build
cargo test && cargo build --release
# 2. commit, tag, push
git add -A && git commit -m "…" && git push origin main
git tag -a vX.Y.Z -m "vX.Y.Z" && git push origin vX.Y.Z
# 3. GitHub release + binary asset
gh release create vX.Y.Z --title vX.Y.Z --notes-file /tmp/notes.md
# asset = target/release/hyprspanso + README.md INSTALL.md LICENSE install.sh
#         + contrib/ + examples/, tarred as hyprspanso-x86_64-linux.tar.gz
gh release upload vX.Y.Z /tmp/hyprspanso-x86_64-linux.tar.gz
# 4. AUR (repo at ~/Work/aur/hyprspanso, remote aur = ssh://aur@aur.archlinux.org/hyprspanso.git)
cd ~/Work/aur/hyprspanso
sha=$(curl -sL https://github.com/letoloke/hyprspanso/archive/refs/tags/vX.Y.Z.tar.gz | sha256sum | cut -d' ' -f1)
sed -i "s/^pkgver=.*/pkgver=X.Y.Z/" PKGBUILD
sed -i "s/^sha256sums=.*/sha256sums=('$sha')/" PKGBUILD
makepkg --printsrcinfo > .SRCINFO
makepkg -f                      # sanity build
git add -A && git commit -m "hyprspanso X.Y.Z-1" && git push aur master
# 5. mirror packaging files back into the project repo
cp ~/Work/aur/hyprspanso/{PKGBUILD,.SRCINFO,hyprspanso.install} ~/Work/hyprspanso/packaging/aur/
cd ~/Work/hyprspanso && git add packaging && git commit -m "packaging: AUR X.Y.Z-1" && git push origin main
```

The GitHub tag tarball hash is computed **after** tagging; the `packaging/aur` copy lands in
a follow-up commit, so it lags the tag by one commit — that is expected.

AUR publishing needs an account with the SSH key registered (`ssh -T aur@aur.archlinux.org`).
The AUR repo is not pushed automatically by the steps above unless `git push aur master`
succeeds.

## Style

- Rust 2024 edition, `anyhow` for fallible paths, no new dependencies unless necessary.
- Diagnostics behind `HYPRSPANSO_DEBUG` (events, scans, matches) and
  `HYPRSPANSO_DEBUG_KEYS` (decoded buffer / raw keys) — never log keystrokes by default.
- Keep modules single-purpose; protocol additions go in the table above first.
