# Writing a platform shell

The desktop app for each OS is a small native program around shared code.
There are two so far. `apps/windows` is the reference: about 1300 lines
in `app.rs` (window, input, menus, tray), `native.rs` (folder picker,
clipboard, autostart) and `icon.rs`. `apps/macos` is the same on AppKit, and
the one to read before a port to a toolkit made of objects and callbacks. A
Linux shell goes in `apps/linux`, as its own workspace member.

Cargo cannot build two binaries of one name in a workspace, so only the
Windows app's is called `ferrite`. The others are named after their package
(`ferrite-macos`) and get their name when they are packaged.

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
// The view does not measure text; the renderer tells it where the caret of
// a text field ended up and which character the pointer was put on.
if view.edited(canvas.edited()) { redraw(); }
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
| Left, Right, Delete, while `view.wants_text()` | `view.key(Key::Left / Right / Delete, mods)` |
| Typed text | `view.text_input(&str)`, only while `view.wants_text()` |

### Text fields

Every text field of the view is the same editor (`ferrite_ui::edit`), so a
shell gets all of them at once:

- **Keys.** While `view.wants_text()`, send Left, Right, Home, End,
  Backspace, Delete and select-all with their modifiers: Shift selects,
  `Modifiers::ctrl` moves and deletes by word. Forward by word stops
  where the platform's own fields do: at the end of the word on a Mac, at
  the start of the next one elsewhere. Up and Down still go to the
  list. Where the platform's own keys differ (on a Mac, Option moves by
  word and Command goes to the start or end of the line), translate them
  to these.
- **Clipboard.** Copy is `view.selected_text()`, Cut is `view.cut_text()`
  (redraw after it), Paste is `view.text_input(text)`. Offer them only while
  `view.wants_text()`.
- **Pointer.** Nothing more than the pointer events above: a press puts
  the caret, Shift extends, a double click selects all, dragging selects.
  Keep delivering `mouse_move` while the button is held. The caret arrives
  a frame after the press, through `view.edited` (see Rendering). A drag
  that comes before that frame still selects from where the press was, so
  the shell need not draw in between.
- **Input methods.** `view.caret()` is where the caret was last drawn, in
  logical pixels: put the candidate window there. A composition in
  progress is not drawn yet.

Typed text is what the platform's text input makes of the keys, not what a
key event says: with a dead key one character takes two presses, and on
many keyboard layouts `~`, `^` and the accents are typed that way. That is
`WM_CHAR` on Windows and `insertText:` on macOS.

The shell also owns the shortcuts that are not `Key`s: Delete → `Command::Remove`,
open-file (Ctrl/Cmd+O) → `Command::AddTorrent`, paste (Ctrl/Cmd+V, when
`!view.wants_text()`) → `Command::AddMagnet`, find (Ctrl/Cmd+F) →
`view.focus_search()`. Do not send them while a dialog, a panel or the
settings page is open (`view.dialog_open()`, `view.panel_open()`,
`view.settings_open()`). Find is the exception on the settings page, which
has a search field of its own: there `view.focus_search()` goes to that
field. Select-all can always be sent: the view gives it to
the text field when there is one. On macOS, map Cmd to `Modifiers::ctrl`.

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
- **Default app** (`default_app`): while on, register the app with the
  system as the one that opens `.torrent` files and `magnet:` links; while
  off, take the registration away, leaving another client's alone. If the
  system only lets the user change the default (Windows, once another client
  was chosen), register and show them the system's page for it. macOS has no
  registration to take away: an app that names the types in `Info.plist` is
  always a candidate. There, switching the setting on takes the two defaults
  and notes who had them (`default-app.json` in the state directory), and
  switching it off hands them back. In between nothing is touched, so a
  default the user has since changed in the Finder stays as they chose.

### Updates

`ferrite_api::update` does everything that is the same everywhere: it looks
at the latest release (after 20 seconds, then every six hours, unless
`interface.updates` is `off`), reads `update.json` only if its signature
holds against the key compiled in (`crates/api/src/update.pub`), ignores a
version that is not newer, and checks the download against the signed
SHA-256. A shell supplies the rest:

```rust
let target = update::Target {
    asset: "Ferrite-Setup-x86_64.exe",      // this platform's release file
    dir: paths.state_dir.join("update"),    // where the download is kept
    apply: can_replace_itself.then(|| Box::new(install) as update::Apply),
};
let updater = Updater::start(rt.handle(), move || ctrl.config().interface.updates, target);
```

- `apply` gets the path of the verified download and installs it, on a
  blocking thread, while the app keeps running; the new version runs from
  the next start. Leave it `None` for a copy that cannot replace itself (a
  portable folder, a read-only volume): it is then only told about the
  version.
- On the refresh tick, turn `updater.state()` into the notice in the status
  bar with `view.set_update(Some((text, clickable)))`, and show
  `updater.take_error()` as a toast.
- `Action::Update` is a click on the notice: `updater.install()` when a
  version is `Available` and `can_install()`, the releases page when it
  cannot, and a restart of the app when the state is `Ready`.

On Windows `apply` runs the downloaded setup program with `--update`, which
moves the running programs aside (`*.exe.old`) and writes the new ones; the
app deletes the leftovers at its next start. Only a copy in the folder the
setup program installs to updates itself.

On macOS `apply` unpacks `Ferrite-macos.zip` in the update directory and
checks the app in it the way `codesign --verify --deep --strict` does,
against the designated requirement of the app that is running: the same
identifier, signed by the same Developer ID. Only then does it exchange the
new app with the running one, in one rename, and delete the old one; the
programs already loaded run on until the restart, which starts the app again
with `open` once the process has ended. A copy updates itself only if it is
an app bundle signed by someone, in a folder the user may change, and not
run from App Translocation (opened straight from the download folder). What
`bundle.sh` makes by itself is signed ad hoc, by nobody, so it is only told
about the version.

### Shutdown

`ctrl.session.shutdown()`, `ferrite_api::server::stop(&state_dir)`, then give
the runtime about half a second before the process exits, so trackers hear
"stopped" and resume data is flushed.

## What the shared code needs from a platform

Two things in the shared code depend on the fonts a system has. The macOS
port settled how; a Linux port has to check them:

1. **Icons.** `Font::Icon` text uses the code points the icons have in Segoe
   Fluent Icons / Segoe MDL2 Assets (`mod icon` in `crates/ui/src/*.rs`).
   Those fonts exist only on Windows, so the renderer loads its own on every
   platform: `crates/render/fonts/ferrite-icons.ttf`, a subset of Fluent
   System Icons with each glyph at the code point the UI code uses. A new
   icon in `crates/ui` needs a row in `fonts/subset.py` and a rebuilt font,
   or it is missing wherever Segoe's icon fonts are not installed.
2. **UI font.** `UI_FAMILY` in `crates/render/src/lib.rs` names the family:
   "Helvetica Neue" on macOS, "Cantarell" elsewhere. The text shaper only
   takes a weight the family really has, so `semibold_weight` picks what
   `Font::Semibold` gets from the weights that are installed. Check both for
   your platform's font. San Francisco is not used on macOS yet: it is one
   variable font, of which this version of the shaper draws only the regular
   weight.

Metal also needed two fixes in the renderer: a shader field renamed (`half`
is a type in the Metal Shading Language), and the texture limit raised to
the adapter's, since a window on a 2x display is wider than the default
2048 pixels. Expect the same kind of thing from a backend that is new.

Also expect to touch `backend_preference()` in the renderer if a backend
misbehaves (`WGPU_BACKEND=metal|vulkan|gl` forces one for testing).

## Platform notes

**macOS** (`apps/macos`). AppKit through the `objc2` crates. `window.rs`
has the three classes there are: an `NSView` that takes the input and that
the surface is drawn in (`AppKitWindowHandle` takes the `NSView` pointer,
and wgpu puts its own `CAMetalLayer` in the view's layer), an `NSWindow`,
and one delegate for the application, the window and the menus. They keep
no state and call into `app.rs`, which is the Windows `app.rs` in AppKit's
terms. Where it differs from Windows:

- A frame is asked for with `setNeedsDisplay` and drawn in `updateLayer`,
  and only while some of the window can be seen (`occlusionState`). wgpu
  waits without a time limit for something to draw into, and a window that
  is hidden gets nothing.
- Panels, alerts and menus run an event loop of their own, so AppKit calls
  back into the shell while it is in the middle of something. The app state
  is in a `RefCell` that is never held across a call into AppKit (`with_app`).
- Shortcuts are items of the menu bar (Ferrite / File / Edit / Torrent /
  Window), not key handling: Cmd+O, Cmd+V, Cmd+A, Cmd+F and Cmd+, arrive as
  actions.
- Text for a field comes through `NSTextInputClient`: `keyDown:` hands the
  key to the view's input context first and goes on with it only if it
  comes back as a command (Return, an arrow, Escape). The view draws its
  own fields and does not say where the caret is, so a composition is not
  shown while it lasts, a held key repeats instead of offering accents
  (`ApplePressAndHoldEnabled` is registered as off), and an input method
  gets the corner of the window for its candidates.
- Torrent in the menu bar is the context menu of the list again, built from
  the same table, because that is where a Mac user looks for a command. Its
  items are disabled without a selection and while something covers the
  list, and Category is filled each time it opens (`menuNeedsUpdate:`).
- To AppKit a window hidden behind the menu-bar icon is a closed one. The
  shell therefore quits from `windowWillClose:` and not through
  `applicationShouldTerminateAfterLastWindowClosed:`.
- Single instance is a lock file and a distributed notification; the worker
  thread's answers come back through the main dispatch queue; start on login
  is a LaunchAgent in `~/Library/LaunchAgents`, which works for a bare
  binary too.
- `apps/macos/bundle.sh` makes `Ferrite.app`, with the icon drawn from
  `ferrite.svg` and an `Info.plist` that declares `.torrent` and `magnet:`
  handling. By itself it builds for the Mac it runs on and signs ad hoc.
  The release has it build for Apple silicon and Intel in one (`UNIVERSAL=1`),
  signs with a Developer ID and notarizes, as the script says.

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
