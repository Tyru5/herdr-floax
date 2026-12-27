# herdr-floax

A floating scratch shell for the current [herdr](https://herdr.dev) workspace —
inspired by [`tmux-floax`](https://github.com/omerxx/tmux-floax).

One keybinding toggles a floating shell: **open → dismiss**, one session per
workspace. It is your real login shell (herdr's `terminal.default_shell`, then
`$SHELL`, then `/bin/sh`), fully interactive, and its session
persists across toggles. On herdr 0.7.4 or newer it opens in herdr's native
popup, floating over your live workspace; on older herdr it falls back to a
zoomed split that draws its own box (see [Display modes](#display-modes)).

![Floax floating shell open over a herdr workspace after install (prefix+f)](docs/screenshots/floating-shell.png)

**Demo:** open with `prefix+f`, hide it while a build keeps running, bring it
back, then jump to another workspace's detached shell with `prefix+i`
([MP4](docs/media/demo.mp4)).

![herdr-floax demo: toggle, persistence, and the instance picker](docs/media/demo.gif)

## Try the demos

These captioned recordings use Floax 0.7.0, herdr 0.9.5, and tmux on Linux.
With herdr's default prefix, `prefix+f` means press **Ctrl+B**, release it,
then press **f**.

- [Sessions and presets (MP4, 34s)](docs/media/sessions.mp4): hide a running
  command, open `btop` with `prefix+m`, and watch for the finish notification
  at 0:19. Reopen the shell in the new directory, then end only `btop` in the
  picker. [Use the demo configuration](#demo-configuration) to try it yourself.
- [Resize and fullscreen (MP4, 21s)](docs/media/resize.mp4): shrink the popup
  to 70% × 75%, reopen it at the saved size, then go fullscreen and reset it
  with **r** in resize mode.

## Instance picker

**`prefix+i` opens the instance picker.** It shows the total number of running
shell sessions in the connected Herdr server, including dismissed sessions,
with each workspace's name and ID, open/detached state, backend, and launch
directory. Use **↑/↓** or **j/k** to select, **Enter** to jump or reattach,
**x** to end a session, **r** to refresh, and **Esc** or **q** to close (in
popup mode, `prefix+i` again also closes it). The directory is where the
session started, not necessarily the shell's current directory.

**x** asks first, and **y** confirms. It ends the selected session's shell
and everything running in it, as closing its terminal would; an open view of
it closes. On a nested tmux row it closes only that window. This is also how
to end a session whose workspace was closed. A dtach or abduco session started
by Floax 0.6 or older has to be exited from its own shell.

With the tmux backend, extra windows (`C-b c`) and extra sessions (`C-b :new`)
created inside a Floax shell appear as nested rows under their workspace's
entry, with each window's name, directory, and which one is showing. Selecting
a nested row shows that window in the view, reopening the view first when it
is detached. A session stays listed while any of its windows is alive, even
after its first shell exits. A view opened before upgrading does not tag the
sessions it creates; dismiss and reopen it once. If another workspace's view
switches into a nested session, that session moves under the other workspace.
Orphaned sessions, whose root session has ended, are not listed.

## Resize and fullscreen

The floating window has two buttons: **⤡** in its top-left corner resizes it,
and **⛶** in its top-right corner fills the workspace with it (**❐** then
restores it). The fullscreen binding, **`prefix+ctrl+f`** by default, does the
same as ⛶, from inside the window or anywhere in its workspace; with no window
open, it opens one fullscreen.

- **Resizing:** click ⤡ to enter resize mode. Drag ⤡ to move the box's
  top-left corner (the box stays centered), or use **←↑↓→** / **hjkl** to
  move it 5% at a time. **Enter** or clicking ⤡ again applies the size;
  **Esc** cancels; **r** resets to the configured size. In split mode you can also drag ⤡ straight away, without
  entering resize mode first; releasing applies the size.
- **Saved:** the size and fullscreen state are saved in `view.json` in the
  plugin state directory and used on every open, in either mode, until
  changed. A saved size replaces `width_pct`/`height_pct` from `floax.conf`;
  press **r** in resize mode to go back to them, windowed. `HERDR_FLOAX_*`
  env overrides still win.
- **Popup mode:** herdr cannot resize an open popup, so applying a size or
  toggling fullscreen reopens the popup at the new size. Its shell keeps
  running in its detached session, as when hiding it; with the tmux backend,
  the reopened popup shows the session's root session. Without `dtach`,
  `abduco`, or `tmux`, the shell restarts, as it does on every reopen. While
  resizing, the popup fills the workspace and draws the box being resized
  inside it.
- **Mouse:** to make the buttons clickable, Floax captures the mouse in its
  window. Clicks, drags, and the wheel still reach apps that ask for the mouse
  (tmux with `mouse on`, vim, htop), translated to the shell's coordinates.
  Elsewhere the wheel scrolls back through the window's own history, or
  sends arrow keys to full-screen apps. Herdr's own drag-to-select does not
  work inside a split-mode window; select and copy with the app or tmux
  instead.

## Finish notifications

Hide the window while a build runs, and Floax tells you when it is done: a
herdr toast such as `cargo finished in api's floating shell after 2m 10s`.

- **When:** a command that ran for at least `notify_after` seconds (default
  10) returned to the prompt, and you were not looking at it: no view of that
  shell was open in the focused workspace. Set `notify = off` in `floax.conf`
  to turn it off. Both are read when a command finishes, so a change applies
  to running sessions.
- **How:** no shell integration. Once a second, the session checks whether
  the shell or a command holds its terminal. `a && b` is one run, named after
  its last command; a command that ends between two checks of a longer list
  can go unnamed (`A command finished ...`).
- **Limits:** only foreground commands count, not background jobs or loops
  the shell runs itself. With the tmux backend, only the session's first
  window is watched. Sessions started by Floax 0.6 or older do not notify;
  exit their shell and reopen. Toasts show when herdr's `ui.toast.delivery`
  is not `off`.

## Following your directory

By default a session stays in the directory it started in. With
`follow_cwd = on`, opening the window with the toggle moves a running shell
to the focused pane's directory, as tmux-floax's `@floax-change-path` does.

Floax types ` cd '<directory>'` into the shell, so it only does that when it
is safe: the shell is waiting at its prompt and is somewhere else. A running
command, an editor, or a REPL is never typed into; the window then opens as
you left it. The leading space keeps the line out of your history in shells
set up to skip such lines.

- It applies when the toggle opens a window, not when the picker, a resize,
  or fullscreen does. In split mode, revealing a window you had focused away
  from does not move it either.
- With the tmux backend, the window the view shows is the one that follows.
- dtach and abduco sessions need `ps` and, outside Linux, `lsof`, and must
  have been started by Floax 0.7 or newer. A shell not on Floax's list (sh,
  bash, zsh, fish, dash, ksh, mksh, tcsh, csh, ash, or your login shell) is
  left alone under tmux.
- A plain shell (no `dtach`, `abduco`, or `tmux`) starts fresh in the focused
  pane's directory on every open, with or without this.

## Presets

A preset is a floating window that runs a command instead of a shell:
`lazygit`, `btop`, an agent CLI. Each workspace gets its own session per
preset, next to its shell, so `lazygit` opens on the repository you are in and
keeps running while hidden.

The [demo configuration](#demo-configuration) binds `prefix+m` to `btop`.
You can set up to four presets per workspace. Here the picker shows one shell
and four presets, with `sleep` standing in for three long-running tools.

![Floax picker with one shell, btop, and three sleep commands in separate tmux sessions](docs/screenshots/four-presets.png)

- **The command** runs in your login shell (`<shell> -l -c '<command>'`),
  starting in the focused pane's directory. The rest of the line is the
  command, `#` included. When it exits, its session ends and its window
  closes. A changed command applies to the preset's next session; end a
  running one with **x** in the picker.
- **Toggling:** a preset's key works like the shell's: open → dismiss, with
  the session kept by `dtach`, `abduco`, or `tmux`. Without one, the command
  starts again on every open.
- **Popup mode:** herdr has one popup, so opening one window closes another
  (its session keeps running). Inside a popup, the key of the window it shows
  hides it, and the key of another, the shell's toggle included, switches to
  that one. Floax reads the preset bindings from herdr's config as it does the
  others.
- **Split mode:** opening a window dismisses the workspace's other Floax
  windows, except one running a plain shell, which would end with it.
- **Picker:** presets are listed after their workspace's shell, as
  `preset 1: btop`; **Enter** and **x** work on them.
- **Size:** all windows share the saved size and fullscreen state. The
  fullscreen binding acts on the window it is pressed in.
- **Not for presets:** finish notifications and `follow_cwd` apply to the
  shell only.

## Display modes

Set `mode` in `floax.conf` (or `HERDR_FLOAX_MODE`):

- **`auto`** (default): `popup` on herdr 0.7.4 or newer, `split` otherwise.
- **`popup`**: herdr's native session-modal popup, sized by
  `width_pct`/`height_pct` (default 80%×80%) and drawn over your live panes.
- **`split`**: the original zoomed split described under
  [How it works](#how-it-works), with a solid backdrop.

On herdr 0.7.3, `auto` chose split mode. The matching process IDs below show
that tmux kept the same shell running across dismissal and reopening.

![Floax in a zoomed split on herdr 0.7.3, showing shell PID 17811 before and after reopening](docs/screenshots/split.png)

### Popup mode

- **Hiding:** a herdr popup receives every key, including herdr's prefix, so
  herdr never sees your Floax bindings while the popup is open. Floax handles
  them instead: it reads `keys.prefix` (one key or a list) and your
  `herdr-floax.toggle`, `herdr-floax.instances`, and `herdr-floax.fullscreen`
  bindings from `~/.config/herdr/config.toml`. The toggle binding hides the
  popup; the instances binding replaces it with the picker; the fullscreen
  binding toggles fullscreen. Every other key, including
  other prefix combinations, reaches the shell unchanged. This works whether the
  app inside uses legacy keys, the kitty keyboard protocol, or
  modifyOtherKeys. The backend's own detach key (`Ctrl-\` for dtach and
  abduco, `C-b d` for tmux) also hides it.
- **Bindings:** any key herdr's binding syntax accepts works: letters,
  digits, named punctuation (`plus`, `minus`, `backtick`, ...), `space`,
  `tab`, `enter`, `esc`, `backspace`, arrows, and `f1`–`f12`, with `ctrl`,
  `alt`, and `shift`. `cmd`/`super` is only seen when the app inside uses the
  kitty keyboard protocol. The binding is read when the popup opens; after
  changing it, hide and reopen the popup.
- **Pastes:** a bracketed paste goes to the shell verbatim, even if it
  contains your toggle or instances binding. Herdr brackets a paste only once
  the app inside has asked for it. dtach and abduco do not replay that request
  on reattach, so right after reopening, until the shell draws its next
  prompt, a pasted binding still acts (hiding the popup, or opening the
  picker), as it would trigger herdr's own bindings outside the popup.
- **Remote:** with `herdr --remote` and local keybindings (the default),
  Floax reads the server's `config.toml`, so it matches the server's toggle,
  instances, and fullscreen bindings, not your local ones.
- **One popup per server:** herdr allows one popup at a time. Switching
  workspaces hides it, and focusing its workspace again shows it. Toggling in
  another workspace closes the hidden Floax popup (its shell keeps running)
  and opens that workspace's own. Floax never closes a popup or dialog that
  isn't its own; it shows a herdr toast instead (visible when
  `ui.toast.delivery` is not `off`).
- **All clients:** like every herdr popup, it shows on every attached client
  and takes input from each of them.
- **Picker:** the picker opens in a popup too, at the same size. It takes
  herdr's one popup slot, so opening it closes a Floax popup (the shell keeps
  running) and lists that session as `detached`. Like
  the shell popup, it receives every key, so it reads your instances binding
  the same way: pressing it again closes the picker, as do **Esc** and **q**.
  After the prefix, any other key keeps its usual picker meaning. Selecting a detached session closes the
  picker, focuses that session's workspace, and opens its popup there. A
  session's existing view is reused whichever mode is set, so a split view
  left from split mode or Floax 0.4 is focused rather than duplicated.
- **Leftover split view:** in popup mode, toggling from inside that split view
  dismisses it. Toggling from elsewhere opens the popup, then closes the split
  view; its shell keeps running in its detached session. A split view running
  a plain shell (no `dtach`, `abduco`, or `tmux`) keeps toggling as a split,
  since closing it would end the shell.

## How it works

In split mode, pressing the key toggles one floating pane per workspace:

- **no floating pane yet** → opens a centered, sized popup (default 98%×96% —
  generous, since the backdrop is dead space; see
  [Limitations](#limitations)) hosting your login shell, over a dimmed backdrop
- **focused on it** → dismisses it (closes the pane; the shell session survives)
- **exists but you focused away** → reveals + re-maximizes it
- **a Floax popup is open in this workspace** (left from popup mode) →
  dismisses it, whichever mode is set

Under the hood the pane runs a small Rust TUI (`ratatui` + `portable-pty` +
`vt100`) that draws the floating box and embeds a real shell PTY inside it —
the same way herdr-file-viewer draws its help overlay, except the box hosts a
live terminal instead of static text. Popup mode uses the same TUI, with a
toolbar row for the buttons in place of the box, since herdr draws the
popup's border. Most of what you do in a normal pane works in the box: vim,
REPLs, paste, colors, mouse, resize. Keys are raw byte passthrough, so no key
handling is lost in translation. Terminal queries the emulator cannot answer
(device attributes, colors, pixel sizes, the kitty keyboard protocol,
modifyOtherKeys, cursor shape, clipboard writes) pass through to herdr, as do
bells, window titles, and desktop notifications (OSC 9/777), and
cursor position reports are answered from the emulator. Hyperlinks (OSC 8) and
inline images (kitty graphics, sixel) are not shown in the box, in either
mode.

The host pane itself is a herdr **split** that the toggle action immediately
zooms, so the box appears centered over the whole workspace. herdr's
`overlay`/`zoomed` placements can't be used from a keybinding — herdr tears
those transient views down the instant the invoking action finishes — and the
app-drawn box is what restores floax's sized-popup look on top of that
constraint.

- **Scope:** per workspace. Toggling in workspace A and workspace B gives you two
  independent floating shells.
- **Persistence:** dismiss *closes* the pane, so the embedded shell runs inside a
  per-workspace detached session when a multiplexer (`dtach`, `abduco`, or
  `tmux`) is on your `PATH` — anything running in it survives dismiss/reopen.
  Without one, it degrades to a plain login shell (fresh each reopen).
- **Backdrop:** see [Limitations](#limitations) — the area around the box uses
  your terminal background, not your live panes dimmed behind it.

In split mode the picker uses the same split-then-zoom approach, so it works
without the newer Herdr popup API. It never creates a shell just by opening the list.
Selecting an open session focuses and maximizes its pane. Selecting a detached
session opens a view in its original workspace and reattaches the running
shell. Closing the picker removes only its temporary split.
Herdr's public focus API navigates all attached UI clients in the same server;
it cannot target only the client that invoked the plugin.

Session supervisors hold OS file locks while their shells run. Unlocked
records do not count, even after a crash. Pane ownership uses pane and terminal
IDs rather than titles, so renaming a Floax pane does not break discovery.
Sessions are namespaced by Herdr socket identity and workspace ID. Other
Herdr servers and sessions left behind by a restarted server are not included.
A still-running shell whose workspace was closed is listed as `workspace
closed`, but cannot be navigated to; **x** ends it. Without a multiplexer, plain shells count
only while running and cannot survive dismissal.

**Upgrading from 0.2.0's original session naming:** exit existing Floax shells
before upgrading. Old detached sessions are not adopted automatically because
their workspace-only names cannot safely identify the owning Herdr server.
Reopening after the upgrade starts tracked, server-scoped sessions. Re-run the
keybinding installer to add the picker binding; it preserves the existing
toggle binding. If the preserved toggle already uses `prefix+i`, choose another
picker key with the installer's second argument.

## Limitations

These apply to split mode. Popup mode, the default on herdr 0.7.4 or newer,
floats over your real workspace.

**The backdrop is not your real workspace.** In tmux-floax, the popup floats
over your *live* session — you see your actual panes, dimmed, behind the box.
herdr-floax cannot replicate that: the plugin only controls its own pane's
canvas. herdr owns the other panes' PTYs and provides no primitive for a plugin
to composite a persistent popup over them (its only true-overlay placement is
transient — it is torn down the moment the invoking keybinding action
completes). So the area around the floating box is a solid fill matching your
terminal's background, not your dimmed workspace showing through.

Related version-specific quirks this plugin works around (herdr 0.7.1):

- `overlay`/`zoomed` pane placements vanish when opened from a keybinding
  action — hence the split-then-zoom approach.
- `plugin pane open --cwd <path>` makes the new pane exit immediately — hence
  the starting directory travels via the `HERDR_FLOAX_CWD` env var and the
  shell script `cd`s itself.

herdr 0.7.4 added that primitive, the popup placement; popup mode uses it.

## Configuration

Copy `floax.conf.example` to the plugin config dir
(`herdr plugin config-dir herdr-floax`, i.e.
`~/.config/herdr/plugins/config/herdr-floax/floax.conf`):

```conf
mode = auto       # auto, popup, or split (see Display modes)
# width_pct = 80  # box width, % (20..100); default 80 popup, 98 split
# height_pct = 80 # box height, % (20..100); default 80 popup, 96 split
key_hint = prefix+f   # split mode: shown in the bottom border (display only)
# backdrop = #102030  # split mode: optional; defaults to the terminal background
notify = on           # toast when a command finishes in a shell you left
notify_after = 10     # ... if it ran at least this many seconds
follow_cwd = off      # on: the toggle moves a waiting shell to your directory
# preset_1 = lazygit  # a window that runs this instead of a shell (see Presets)
```

A value ends at a ` # ` comment, except a preset's, whose command is the rest
of the line.

The size and fullscreen state set with the window's buttons are saved
separately and replace `width_pct`/`height_pct` (see
[Resize and fullscreen](#resize-and-fullscreen)).

Env overrides per invocation: `HERDR_FLOAX_MODE`, `HERDR_FLOAX_WIDTH_PCT`,
`HERDR_FLOAX_HEIGHT_PCT`, `HERDR_FLOAX_KEY_HINT`, `HERDR_FLOAX_BACKDROP`,
`HERDR_FLOAX_NOTIFY`, `HERDR_FLOAX_NOTIFY_AFTER`, `HERDR_FLOAX_FOLLOW_CWD`,
`HERDR_FLOAX_PRESET_1` to `HERDR_FLOAX_PRESET_4`.
Popup mode reads your toggle key from herdr's config, so `key_hint` does not
affect it.

### Demo configuration

After [installing Floax and the default bindings](#install), make sure `btop`
and one of `tmux`, `dtach`, or `abduco` are on your `PATH`. The recording uses
only the first preset. Keep the others if you use those tools, or replace
them with your own commands.

In `~/.config/herdr/plugins/config/herdr-floax/floax.conf`, set:

```conf
mode = auto
width_pct = 80
height_pct = 80
notify = on
notify_after = 10
follow_cwd = on

preset_1 = btop
preset_2 = lazygit
preset_3 = claude
preset_4 = amp
```

In `~/.config/herdr/config.toml`, enable in-app notifications and add a
binding for each preset you kept. If `[ui.toast]` already exists, update its
`delivery` setting instead of adding a second section. The installer doesn't
bind presets, so choose different keys if these are already in use.

```toml
[ui.toast]
delivery = "herdr"

[[keys.command]]
key = "prefix+m"
type = "plugin_action"
command = "herdr-floax.preset-1"
description = "Toggle floating btop"

[[keys.command]]
key = "prefix+t"
type = "plugin_action"
command = "herdr-floax.preset-2"
description = "Toggle floating lazygit"

[[keys.command]]
key = "prefix+u"
type = "plugin_action"
command = "herdr-floax.preset-3"
description = "Toggle floating Claude Code"

[[keys.command]]
key = "prefix+y"
type = "plugin_action"
command = "herdr-floax.preset-4"
description = "Toggle floating Amp"
```

Reload herdr's config with `herdr server reload-config`, then try the
[sessions demo](docs/media/sessions.mp4):

1. Press `prefix+f`, run `sleep 12`, then press `prefix+f` again to hide it.
2. Change directories in your main pane. Press `prefix+m` to open `btop`
   and again to hide it. Wait for the `sleep` notification.
3. Press `prefix+f`. The idle shell follows your main pane's directory.
4. Press `prefix+i`, select `preset 1: btop`, and press **x**. Confirm with
   **y** to end that preset. Select the original shell and press **Enter**
   to return to it.

## Install

From GitHub (builds with `cargo` at install time):

```sh
herdr plugin install Tyru5/herdr-floax

# Then install the default keybind (prefix+f) and reload herdr config:
bash "$(herdr plugin list --plugin herdr-floax --json | jq -r '.result.plugins[0].plugin_root')/scripts/install-keybinding.sh"
```

Or for local development:

```sh
# 1. Link the plugin (no GitHub round-trip):
herdr plugin link /path/to/herdr-floax

# 2. Install the default keybind (prefix+f), then reload herdr config:
bash /path/to/herdr-floax/scripts/install-keybinding.sh
```

Requires Rust 1.89 or newer (`cargo`) to build. The GitHub installation command
above uses [`jq`](https://jqlang.github.io/jq/); runtime actions do not need it.
For session persistence, install `dtach`, `abduco`, or tmux 3.2 or newer.

## Keybinding

The defaults are **`prefix+f`** for toggle, **`prefix+i`** for the picker, and
**`prefix+ctrl+f`** for fullscreen. If you installed Floax before it had
fullscreen, re-run the installer to add that binding; it keeps your existing
ones. Change them any of these ways:

```sh
scripts/install-keybinding.sh prefix+g          # pass a key
HERDR_FLOAX_KEY=prefix+g scripts/install-keybinding.sh
scripts/install-keybinding.sh prefix+g prefix+G # toggle, then picker
HERDR_FLOAX_INSTANCES_KEY=prefix+G scripts/install-keybinding.sh
scripts/install-keybinding.sh prefix+f prefix+i prefix+ctrl+z # then fullscreen
HERDR_FLOAX_FULLSCREEN_KEY=prefix+ctrl+z scripts/install-keybinding.sh
```

…or add/edit the block by hand in `~/.config/herdr/config.toml`:

```toml
[[keys.command]]
key = "prefix+f"
type = "plugin_action"
command = "herdr-floax.toggle"
description = "Toggle floating pane"

[[keys.command]]
key = "prefix+i"
type = "plugin_action"
command = "herdr-floax.instances"
description = "List and navigate Floax sessions"

[[keys.command]]
key = "prefix+ctrl+f"
type = "plugin_action"
command = "herdr-floax.fullscreen"
description = "Toggle floating pane fullscreen"
```

The installer uses the built plugin binary to parse TOML and preserves existing
bindings by command, including hand-written blocks without marker comments.
It refuses assigned keys before appending anything and leaves existing config
text unchanged. Inline-array keybinding layouts cannot be extended automatically;
add the missing binding to that array by hand instead. If you installed the earlier picker
default `prefix+F`, edit its `herdr-floax.instances` block to use `prefix+i`.

Reload herdr's config (or restart herdr) after changing it.

## Files

| File | Purpose |
|---|---|
| `herdr-plugin.toml` | Manifest: popup, split, and picker panes, toggle, instances, fullscreen, and preset actions, build. |
| `src/` | View host for both modes (embedded shell PTY, resize and fullscreen buttons), session inventory, toggle, picker navigation, and finish notifications. |
| `scripts/floating-shell.sh` | The embedded program: a login shell (detach-wrapped when possible). |
| `scripts/install-keybinding.sh` | Idempotently installs the three overridable keybinds, including upgrades. |
| `floax.conf.example` | Configuration template. |
