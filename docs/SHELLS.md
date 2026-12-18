# Writing a platform shell

The desktop app for each OS is a small native program around shared code.
`apps/windows` is the only one so far and is the reference: about 1300 lines
in `app.rs` (window, input, menus, tray), `native.rs` (folder picker,
clipboard, autostart) and `icon.rs`. A macOS or Linux shell goes in
`apps/macos` or `apps/linux`, as its own workspace member producing a binary
named `ferrite`.

Read [ARCHITECTURE.md](ARCHITECTURE.md) first. What the result should look and
behave like is in [DESIGN.md](DESIGN.md). The short version: the shell
owns a window and an event loop; `ferrite_ui::View` owns all UI state;
`ferrite_render::Canvas` draws what the view describes.

## The contract

### Startup

In this order (see `run()` in `apps/windows/src/app.rs`):

1. `ferrite_engine::runtime()`: the tokio runtime. Keep it alive for the
   life of the app.
2. `ferrite_config::Paths::detect()`: state directory, config file, default
   download directory. Already correct for macOS and Linux.
3. **Single instance.** If Ferrite already runs for this state directory,
   pass any torrent files or magnet links from the command line to it with
   `ferrite_api::server::forward_add`, ask it to show its window, and exit.
4. `Config::load`. If the file does not parse, start with defaults, leave the
   file alone and tell the user.
5. `Session::new(config.session_config(&paths.state_dir), handle)`.
6. `Controller::new(session, config, config_file)`, in an `Arc`.
7. `ferrite_api::server::start(...)` if `agents.enabled`, and
   `ferrite_api::web::start(...)` if `web.enabled` and a password is set.
8. Create the window, then
   `unsafe { Canvas::for_window(raw_window_handle, raw_display_handle, width, height) }`
   with the size in physical pixels.
9. `View::new(theme)`, `view.set_config(ctrl.config())`, `view.resize(w, h)`
   in logical pixels, and set `view.agent_command` and `view.config_path`
   (shown on the Settings page).
10. Add the sources from the command line.

### Every frame

```rust
let scene = view.scene();
canvas.render(&scene, scale);   // scale = physical pixels per logical pixel
```

Only draw when something changed. The view tells you: input methods return
`true` or an `Action` when a redraw is needed. An idle Ferrite must use no
CPU.

### Twice a second (a timer)

```rust
if ctrl.tick() { /* config changed on disk */ view.set_config(ctrl.config()); /* re-apply theme, tray, autostart */ }
let s = &ctrl.session;
let torrents = s.torrents();
// Categories and tags live in the controller, not the engine.
let labels = torrents.iter().map(|t| (t.info_hash, Labels { category: ctrl.category_of(&t.info_hash), tags: ctrl.tags_of(&t.info_hash) })).collect();
let relabelled = view.set_labels(labels, ctrl.categories().into_keys().collect(), ctrl.tags());
if view.set_data(torrents, s.dht_nodes(), s.listen_port()) || relabelled { redraw(); }
if view.tick() { redraw(); }    // notifications time out
// ...then run the view's requests, see "Panels" below
```

### Input

All coordinates are **logical pixels** (physical divided by the scale).

| Event | Call |
| --- | --- |
| Window resized | `canvas.resize(pw, ph)` (physical), `view.resize(w, h)` (logical) |
| Pointer moved / left the window | `view.mouse_move(x, y)`, `view.mouse_leave()` |
| Button pressed | `view.mouse_down(x, y, button, mods, double_click)` → `Action` |
| Button released | `view.mouse_up(x, y)` → `Action` |
| Scroll | `view.wheel(lines)`, positive is down |
| Navigation keys, Enter, Escape, Backspace, Tab, select-all | `view.key(Key::…, mods)` → `Action` |
| Typed text | `view.text_input(&str)`, only while `view.wants_text()` |

The shell also owns the shortcuts that are not `Key`s: Delete → `Command::Remove`,
open-file (Ctrl/Cmd+O) → `Command::AddTorrent`, paste (Ctrl/Cmd+V, when
`!view.wants_text()`) → `Command::AddMagnet`, find (Ctrl/Cmd+F) →
`view.focus_search()`. Do not send them while a dialog, a panel or the
settings page is open (`view.dialog_open()`, `view.panel_open()`,
`view.settings_open()`), and do not send select-all while `view.wants_text()`.
On macOS, map Cmd to `Modifiers::ctrl`.

### Actions

Every `Action` the view can return, and what the shell does with it
(`perform()` in the Windows shell):

| Action | Shell does |
| --- | --- |
| `None` | nothing |
| `Redraw` | schedule a frame |
| `Command(cmd)` | see the next table |
| `ContextMenu { x, y }` | native menu at that point: Resume, Pause, Details… (`view.open_details()`), Open destination folder, Select files…, Category (a submenu of `ctrl.categories()`, calling `ctrl.set_category`), Check files again (`session.recheck`), Move to top/bottom of queue, Remove |
| `Set { key, value }` | `ctrl.set(key, &value)`; on `Ok` call `view.set_config(ctrl.config())`, on `Err(msg)` call `view.setting_rejected(key, msg)` |
| `Browse { key }` | native folder picker, then the same as `Set` |
| `CopyText(text)` | put it on the clipboard |
| `OpenConfigFile` | open `ctrl.config_path()` in the default editor |
| `DialogBrowse` | native folder picker, then `view.dialog_mut().unwrap().set_save_dir(dir)` |
| `DialogConfirm` / `DialogCancel` | `view.take_dialog()`, act on it, open the next queued one |
| `PanelBrowse` | native folder picker, then `view.panel_folder(dir)` |
| `PickTorrent` | native open-file panel for one `.torrent`, then `view.panel_torrent(path)` |

| Command | Shell does |
| --- | --- |
| `AddTorrent` | native open-file panel for `.torrent` files, then the add flow below |
| `AddMagnet` | read the clipboard; if it holds a magnet link or info-hash, the add flow |
| `Resume` / `Pause` | `session.resume` / `session.pause` for each of `view.selected()` |
| `Remove` | confirm natively if `interface.confirm_delete` (with a "delete files too" choice), then `session.remove` |
| `OpenFolder` | reveal the torrent's save directory in the file manager |
| `SelectFiles` | open an `AddDialog` of `DialogKind::SelectFiles` for the selected torrent |
| `QueueTop` / `QueueBottom` | `session.move_in_queue` for the selection, keeping its relative order |

**The add flow** (`add_sources`, `next_dialog`, `finish_dialog` in the
Windows shell): if `downloads.add_dialog` is off, add directly. Otherwise
queue the sources and show one `AddDialog` at a time through
`view.open_dialog(...)`, built from the parsed `Metainfo` (files and sizes)
or, for a magnet link, just its name. When it is confirmed, add the way the
control API does (`add_one` in the Windows shell), so that the desktop app
and the web interface treat a torrent alike:

1. The save path is the one typed in the dialog if it differs from the
   default that was offered, else `ctrl.category_save_path(&dialog.category)`,
   else the default.
2. `ctrl.destination(save)` gives where to download and, if a folder for
   incomplete torrents is set, where to move it when complete.
3. `session.add_torrent_with(bytes, AddOptions { save_dir, paused, skip, .. })`
   or `session.add_magnet(uri, save_dir)`.
4. `ctrl.move_when_complete`, `ctrl.add_tags` (the dialog's `tags`, split at
   commas) and `ctrl.set_category`.

### Panels

Details of a torrent, categories and tags, RSS and cross-seed results are
panels drawn by the view (`ferrite_ui::panels`, built from
`ferrite_ui::sheet`). The view opens them itself from its toolbar and from
Enter on a torrent, so a shell has nothing to lay out. What it must do is
carry their requests to the control API, the same one the web interface
uses:

```rust
// after every input event and every tick
for request in view.take_requests() {
    // On a worker thread, in order: reading a feed or searching indexers takes a while.
    let result = ferrite_api::call(&ctrl, request.method, &request.params);
    // Back on the UI thread:
    view.response(request.tag, result);
    // ...then take_requests() again, refresh the list and redraw.
}
```

The Windows shell does this with one worker thread, a channel and a posted
window message (`start_worker`, `send_requests`, `take_answers`).

### Native features

These come from settings in `interface.*`; re-apply them whenever the config
changes:

- **Theme** `system` / `dark` / `light`: pick `Theme::dark()` or
  `Theme::light()`, follow the OS when `system`, and tint the title bar to match.
- **Tray / menu bar icon** with Open, Pause all, Resume all, Exit; shown when
  `minimize_to_tray` or `close_to_tray` is on. Closing or minimizing the
  window then hides it instead.
- **Start on login** (`start_on_login`), launching with `--minimized`, which
  starts hidden (`start_minimized` does the same for normal starts).
- **Files dropped on the window** and **file/URL associations** go through
  the add flow.
- **Window icon** from `ferrite.svg`.

### Shutdown

`ctrl.session.shutdown()`, `ferrite_api::server::stop(&state_dir)`, then give
the runtime about half a second before the process exits, so trackers hear
"stopped" and resume data is flushed.

## Before the first non-Windows shell works

Two things in the shared code are still Windows-shaped. Fix them as part of
the first port, in the shared crates, not in the shell:

1. **Icons.** `Font::Icon` text uses code points from Segoe Fluent Icons /
   Segoe MDL2 Assets (`crates/ui/src/view.rs`, `settings.rs`, `dialog.rs`;
   the family is chosen in `crates/render/src/lib.rs`). Those fonts exist only
   on Windows. Options: bundle one open-licensed icon font and load it into
   the `FontSystem` on every platform (simplest, and makes all platforms look
   the same), or map the icons to SF Symbols code points on macOS.
2. **UI font.** `UI_FAMILY` in `crates/render/src/lib.rs` falls back to
   "Helvetica Neue" on macOS and "Cantarell" elsewhere. Check that the
   system font is found and that `Font::Semibold` resolves to a real weight.

Also expect to touch `backend_preference()` in the renderer if a backend
misbehaves (`WGPU_BACKEND=metal|vulkan|gl` forces one for testing).

## Platform notes

**macOS.** AppKit through the `objc2` crates: `NSApplication`, an `NSWindow`
with a layer-backed `NSView` (wgpu wants a view whose layer is a
`CAMetalLayer`; `raw-window-handle`'s `AppKitWindowHandle` takes the
`NSView` pointer). `NSStatusItem` for the menu-bar icon, `NSOpenPanel` for
pickers, `NSPasteboard` for the clipboard, `SMAppService` for start on login,
`NSTextInputClient` or `keyDown:`/`insertText:` for typing. A real Mac app
also wants a main menu (Ferrite / File / Edit / Window) and an `Info.plist`
declaring `.torrent` and `magnet:` handling; packaging as `Ferrite.app` and
signing are part of the job.

**Linux.** Decide between a toolkit window (GTK4, as Ghostty does) and raw
Wayland/X11. Either way: a Vulkan surface with a GL fallback, portal-based
file pickers (`org.freedesktop.portal.FileChooser`), StatusNotifierItem for
the tray, an XDG autostart `.desktop` file for start on login, and a
`.desktop` file with `MimeType=application/x-bittorrent;x-scheme-handler/magnet`.

## Checking your work

- `cargo test --workspace`: the UI and engine tests do not need a window.
- `cargo run --release -p ferrite-render --example snapshot -- <dir>` renders
  the main view, settings pages and add dialog to PNGs offscreen with your
  platform's fonts and GPU backend. Do this first: if those images look
  right, the renderer works on your platform and only the shell remains.
- Use a scratch profile so you do not touch your real one:
  `FERRITE_STATE_DIR=/tmp/ferrite-test FERRITE_DOWNLOAD_DIR=/tmp/ferrite-dl`.
- Compare against the Windows app's behaviour for: adding by file, magnet,
  drag and drop and second launch; the add dialog; every Settings control;
  tray behaviour; idle CPU at zero.
