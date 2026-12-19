# Architecture

Ferrite is a Cargo workspace. The rule that shapes it: **everything that can
be shared is shared, and a platform frontend is a thin shell around it.**

```
                 ┌────────────────────────── frontends ──────────────────────────┐
                 │  apps/windows      apps/daemon        apps/cli                 │
                 │  apps/macos        (headless)         (terminal, ctl, mcp)     │
                 │  (native window)                                               │
                 └───────┬───────────────┬──────────────────┬─────────────────────┘
                         │               │                  │
        ┌────────────────┤               │                  │
        ▼                ▼               ▼                  ▼
  crates/render    crates/ui        crates/api  ◄──── control port / web / MCP
  (wgpu)           (View → Scene)   (Controller, methods)
        │                │               │
        └───────┬────────┘               ▼
                │                  crates/config   (config.toml, FIELDS)
                ▼                        │
                └──────────────►  crates/engine  (Session)
                                         │
                                  crates/bencode
```

| Crate | Role | Depends on the OS? |
| --- | --- | --- |
| `bencode` | Parse and encode bencode | no |
| `engine` | The BitTorrent engine behind one type, `Session` | only for file I/O details |
| `config` | `config.toml`, described once by the `FIELDS` table | only for default paths |
| `api` | `Controller`, the control methods, control port, MCP server, web interface | no |
| `ui` | The desktop UI as plain state: `View` in, `Scene` out | no |
| `render` | Draws a `Scene` with wgpu and glyphon | font names, GPU backend order |
| `apps/*` | Frontends | yes: this is where the OS lives |

## Engine

`ferrite_engine::Session` is the whole public surface. Its methods are
synchronous and never block, so a UI thread can call them directly; the work
happens on a tokio runtime the frontend creates with `ferrite_engine::runtime()`.

Inside, everything is tasks and shared state:

- **One task per torrent** (`torrent.rs`) ticks once a second: rates, resume
  data, seeding limits, the run-on-finished hook, and connecting to more peers.
- **One task per peer connection** (`peer.rs`) plus a writer task. Pieces are
  picked rarest-first from per-torrent state behind a mutex; hashing and disk
  I/O run on the blocking pool.
- **Discovery** runs beside each torrent: one task per tracker (`tracker.rs`,
  HTTP and UDP) and one for the DHT (`dht.rs`, a single actor that owns the
  UDP socket and routing table).
- **Magnet links** start as a `MagnetJob` (`magnet.rs`) that fetches the
  metadata from peers, then get swapped for a real torrent.
- **Live settings** (`settings.rs`): `Session::apply_settings` stores limits
  in atomics that the hot paths read, so changes take effect at once. The two
  rate limiters are token buckets shared by every peer.
- **Queueing** lives in `session.rs`: `requeue()` hands the active slots out
  in list order (downloads first, then seeds) by flipping each torrent between
  `Control::Run` and `Control::Queued`. A user pause is a third state,
  `Control::Pause`, which the queue never touches.
- **UPnP** (`upnp.rs`) is one task that keeps the listening port forwarded
  while the setting is on.

State on disk (in the state directory): `<hash>.torrent`, `<hash>.resume`
(bencode: save path, paused flag, have-bitfield, upload total, skipped files),
`<hash>.magnet` for links without metadata yet, `queue.txt` for the order,
`dht.dat`, `config.toml`, and `control.json` while running.

The end-to-end tests in `crates/engine/tests/transfer.rs` run real sessions
against each other over localhost. Start there to see how the API is used.

## Configuration

`crates/config` holds one struct (`Config`, serialized as TOML) and one table,
`FIELDS`, with a row per setting: key, label, help text, kind (bool, integer
with range and unit, path, choice …), whether it needs a restart, and whether
only the user may change it.

That table drives everything else, so **a new setting is one field in a
struct and one row in `FIELDS`**:

- the comments and layout of `config.toml` (`Config::to_toml`)
- validation and clamping (`Config::set`, `Config::normalize`)
- the desktop Settings page (`crates/ui/src/settings.rs` draws rows from it)
- the web interface's settings dialog
- `settings.list` / `settings.set` in the control API, and through it MCP

`Config::settings()` converts the file's units into the engine's `Settings`.

## Control API

`crates/api` wraps a `Session` and its `Config` in a `Controller`, which keeps
the two and the file on disk in step (`Controller::set`, and
`Controller::tick` for reloading hand edits and scanning the watch folder).

All remote control goes through one function, `call_as(ctrl, method, params,
access)`. Three transports reach it:

| Transport | Module | Who | Access |
| --- | --- | --- | --- |
| Control port (JSON lines on loopback TCP, token in `control.json`) | `server.rs` | `ferrite-cli ctl`, scripts | `Agent` |
| MCP on stdio, forwarding to the control port | `mcp.rs` | AI agents | `Agent` |
| HTTP, behind a password and session cookie | `web.rs` | the browser app in `crates/api/web/` | `User` |

`web.rs` also serves `qbit.rs`: the subset of qBittorrent's Web API that the
*arr apps use, mapped onto the same `Controller` ([ARR.md](ARR.md)).
Categories and per-torrent seeding limits live in the control layer
(`labels.json`), not in the engine.

`Access::Agent` may not delete downloaded files unless the user allowed it,
and no remote caller may change settings marked `user_only` (the program to
run on completion, the web password, and similar). See [API.md](API.md).

## Desktop UI

The desktop UI is not a widget toolkit. It is two pure pieces and a shell:

1. **`ferrite_ui::View`** holds all UI state: the torrent list, selection,
   sorting, the settings page, the add dialog. The shell feeds it input
   (`mouse_down`, `key`, `text_input`, `wheel`, `resize`) and data
   (`set_data`, `set_config`).
2. **`View::scene()`** returns a `Scene`: rounded rectangles and text runs in
   logical pixels, plus an optional overlay layer for the modal dialog.
3. **`ferrite_render::Canvas`** draws a `Scene` into a window surface.

Input methods return an `Action` when the shell has to do something the view
cannot do itself: open a file picker, show a context menu, copy to the
clipboard, apply a setting. Everything OS-specific is in the shell. Since
`View` and `Scene` are plain data, the UI is unit-tested without a window
(see the tests in `crates/ui`), and `cargo run -p ferrite-render --example
snapshot` renders it to PNG files offscreen.

Writing a shell for another OS is described in [SHELLS.md](SHELLS.md).
