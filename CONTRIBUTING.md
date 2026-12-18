# Contributing

Thanks for looking. Ferrite aims to be a fast, modern BitTorrent client with
a native app on every desktop OS, and there is plenty left to build; the
[Status](README.md#status) section lists what is missing.

Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) before a larger change. It
is short.

## Building and running

You need Rust 1.87 or newer. There are no other dependencies.

```sh
cargo build --release                 # everything
cargo test --workspace                # all tests, about 15 seconds
```

The whole workspace builds on Windows, Linux and macOS. The desktop apps
(`apps/windows`, `apps/macos`) are stubs on the other systems; the daemon and
CLI are real everywhere.

| To run | Command |
| --- | --- |
| Desktop app (Windows) | `cargo run --release -p ferrite-windows` |
| Desktop app (macOS) | `cargo run --release -p ferrite-macos`, or `apps/macos/bundle.sh` for `Ferrite.app` |
| Daemon + web interface | `cargo run --release -p ferrite-daemon`, then open <http://127.0.0.1:13005> |
| Download in a terminal | `cargo run --release -p ferrite-cli -- <file.torrent or magnet link> --dir <folder>` |
| Loopback throughput test | `cargo run --release -p ferrite-cli -- bench 1024` |
| UI snapshots as PNG | `cargo run --release -p ferrite-render --example snapshot -- <output folder>` |
| Docker image | `docker build -t ferrite .` |

### Use a scratch profile

Ferrite keeps its state in one directory. Point it somewhere else while
developing, so you never touch your real torrents:

```sh
export FERRITE_STATE_DIR=/tmp/ferrite-dev          # config.toml, resume data
export FERRITE_DOWNLOAD_DIR=/tmp/ferrite-dev/dl    # default save path
```

(PowerShell: `$env:FERRITE_STATE_DIR = "$env:TEMP\ferrite-dev"`.) The daemon
prints a temporary web password at startup unless `FERRITE_WEB_PASSWORD` is set.

Only one Ferrite can use the default ports at a time. For a second instance,
set `connection.listen_port`, `agents.port` and `web.port` in the scratch
profile's `config.toml`.

## Tests

- `crates/engine/tests/transfer.rs` runs real sessions against each other on
  localhost: transfers, resume, magnet links over a private DHT, file
  selection, limits, queueing. New engine behaviour gets a test here.
- `crates/ui` tests drive the `View` with synthetic input and inspect the
  `Scene`; no window or GPU needed.
- `crates/api` tests cover the control methods, the control port, MCP and
  the web server, including what must be refused.

CI runs the build and tests on Linux, Windows and macOS, and builds the
Docker image. A change is ready when `cargo test --workspace` passes and it
adds no compiler warnings.

## Common changes

**Add a setting.** Add the field to its struct in `crates/config/src/lib.rs`
(with a default) and a row to `FIELDS`. That alone puts it in `config.toml`,
the desktop Settings page, the web settings dialog and the control API. If
the engine should react to it, add it to `ferrite_engine::Settings`, map it
in `Config::settings()`, and read it where it matters (hot paths read an
atomic in `settings::Live`).

**Add a control method.** One `match` arm in `call_as`
(`crates/api/src/lib.rs`), a test, and optionally an MCP tool. See
[docs/API.md](docs/API.md).

**Change the desktop UI.** It is drawn, not assembled from widgets: state in
`crates/ui/src/view.rs` (and `settings.rs`, `dialog.rs`), output as a
`Scene`. Render the snapshots before and after to see your change, and add a
unit test for new interaction. Anything the OS must do becomes an `Action`
that every shell then implements.

**Change the web interface.** `crates/api/web/` is plain HTML, CSS and
JavaScript with no build step, embedded into the binary at compile time.
Keep it that way: no frameworks, no inline scripts or styles (the
Content-Security-Policy forbids them), and never put server data into the
page as HTML.

**Port the desktop app to another OS.** [docs/SHELLS.md](docs/SHELLS.md).

**Change anything a user sees.** Read [docs/DESIGN.md](docs/DESIGN.md)
first; the web interface and the desktop apps share one design.

## Code style

- Comments say why, not what. Public items get a doc comment.
- No new dependency without a reason; the engine in particular is written
  from scratch on purpose.
- Performance matters: nothing on a per-block or per-frame path may allocate
  or lock without need, and an idle Ferrite uses no CPU.
- Security-sensitive behaviour is tested from the outside: see how the tests
  check that agents cannot delete files, that torrent names cannot inject
  commands, and that the web interface refuses cross-site requests.

## License

By contributing you agree that your work is licensed under MIT OR Apache-2.0,
like the rest of the project.
