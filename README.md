# Ferrite

A BitTorrent client written entirely in Rust: its own engine, a GPU-drawn
desktop app, a headless daemon with a web interface, and a control API that
AI agents can use.

![The web interface, downloading](docs/images/web-main.png)

Ferrite is young. It downloads and seeds real torrents today, but it does not
yet have everything a mature client has; see [Status](#status).

## Download

Windows, macOS and Linux downloads are on the
[releases page](https://github.com/antnsn/ferrite/releases/latest), and
there is a container image, see [Docker](#docker). More at
<https://ferrite.antnsn.dev>.

On Windows, `Ferrite-Setup-x86_64.exe` installs Ferrite for the current user
(no administrator rights), adds it to the Start menu, and can make it the app
that opens torrent files and magnet links. An installed Ferrite keeps itself
up to date: it downloads a new release, checks its signature, and switches to
it at the next start. Settings, Interface, Updates changes that to "notify"
or "off". The zip is a portable copy that only tells you when a new version
is out.

**Windows shows a warning.** The Windows downloads are not code signed yet.
Windows warns about any program whose publisher it cannot identify, so the
first time you run the installer it says "Windows protected your PC". Nothing
is wrong with the file: choose **More info**, then **Run anyway**. A signing
certificate is being arranged, and the warning goes away with it. Until then
you can compare the download with `SHA256SUMS` on the release page. The
macOS app is signed and notarized by Apple.

On macOS `Ferrite.app` keeps itself up to date in the same way once it has
been moved to Applications, and the same settings apply. Settings,
Interface can also make it the app that opens torrent files and magnet
links; switching that off gives them back to the app that had them.

## What is in the box

| Program | What it is |
| --- | --- |
| `ferrite` | Desktop app for Windows and macOS: native window, content drawn with wgpu |
| `ferrite-daemon` | Headless: engine + web interface, for servers and containers |
| `ferrite-cli` | Download from a terminal, create torrents, control a running Ferrite, MCP server |

All three share the same engine, the same `config.toml` and the same control API.

## Features

- Torrent files and magnet links, DHT over IPv4 and IPv6, peer exchange,
  HTTP and UDP trackers
- Choose which files to download and where, when adding or later
- Queueing (maximum active downloads / uploads / torrents), in an order you control
- Global speed limits with an alternative set that can follow a schedule,
  limits per torrent, connection limits
- Protocol encryption (MSE/PE): allowed, required or off
- µTP alongside TCP, with LEDBAT congestion control that yields to your
  other traffic
- IP filtering: blocklists in eMule, PeerGuardian or plain format, plus
  addresses you ban yourself
- Categories with their own save path, and tags
- Seeding rules: stop at a share ratio or after a time, set globally, per
  category or per torrent; then pause the torrent or remove it
- A separate folder for incomplete downloads; move a torrent's files; check them again
- Run a program when a download finishes (started without a shell, so torrent
  names cannot inject commands)
- Watch folder
- RSS feeds with download rules
- Port forwarding with UPnP, or NAT-PMP where the router has no UPnP
- SOCKS5 and HTTP proxies for trackers and peers, with an option to let
  nothing bypass the proxy
- One commented TOML config file, reloaded while Ferrite runs
- Web interface with password sign-in
- Works with Sonarr, Radarr, Lidarr, Readarr and Prowlarr as a download client
  ([setup](docs/ARR.md))
- Cross-seeding built in: seed what you have for the same release on other
  trackers, found through Prowlarr or Jackett, verified before it starts
  ([how](docs/CROSS-SEED.md))
- Control port and [MCP](https://modelcontextprotocol.io) server for scripts and AI agents

## Screenshots

The web interface, served by the daemon (here from the Docker image):

| | |
| --- | --- |
| ![Torrent details and file selection](docs/images/web-details.png) | ![Settings](docs/images/web-settings.png) |

Categories with their own save path and seeding rules, and tags:

![Categories and tags](docs/images/web-labels.png)

<img src="docs/images/web-phone.png" alt="The web interface on a phone" width="260">

The desktop app. These are rendered offscreen with sample data by
`cargo run -p ferrite-render --example snapshot`, through the same code that
draws the real window:

| | |
| --- | --- |
| ![Main window, dark](docs/images/desktop-dark.png) | ![Main window, light](docs/images/desktop-light.png) |
| ![Torrent details](docs/images/desktop-details.png) | ![Categories and tags](docs/images/desktop-labels.png) |
| ![RSS feeds and download rules](docs/images/desktop-feeds.png) | ![Add dialog](docs/images/desktop-add-dialog.png) |
| ![Settings](docs/images/desktop-settings.png) | |

## Docker

```sh
docker build -t ferrite .
docker run -d --name ferrite \
  -p 13005:13005 -p 13003:13003 -p 13003:13003/udp \
  -v ferrite-config:/config -v /path/to/downloads:/downloads \
  -e FERRITE_WEB_PASSWORD=change-me \
  ferrite
```

Then open <http://localhost:13005>. There is a `docker-compose.yml` that does
the same. Without `FERRITE_WEB_PASSWORD`, a temporary password is printed in
the container log at each start.

The web interface speaks plain HTTP. To reach it from outside your network,
put a reverse proxy with TLS in front of it.

## Building

Rust 1.87 or newer, and nothing else: no system libraries, no C toolchain
beyond what Rust itself needs.

```sh
cargo build --release                                      # everything (the desktop app is for Windows and macOS)
apps/macos/bundle.sh                                       # macOS: Ferrite.app, in target/release
cargo build --release -p ferrite-daemon -p ferrite-cli     # headless programs, any platform
cargo test --workspace
```

## Configuration

Everything lives in one file, `config.toml`, in the state directory:

- Windows: `%APPDATA%\ferrite`
- Linux: `$XDG_STATE_HOME/ferrite` (default `~/.local/state/ferrite`)
- macOS: `~/Library/Application Support/ferrite`

The Settings page and the web interface write it; editing it by hand is fine
too, and changes are picked up while Ferrite runs. `FERRITE_STATE_DIR`,
`FERRITE_DOWNLOAD_DIR` and `FERRITE_CONFIG` move things elsewhere. The daemon
also honors `FERRITE_WEB_BIND`, `FERRITE_WEB_PORT` and `FERRITE_WEB_PASSWORD`.

Default ports: 13003 (peers, TCP and UDP), 13004 (control, loopback only),
13005 (web interface).

## Scripts and AI agents

A running Ferrite listens on a loopback control port, guarded by a token in
its state directory:

```sh
ferrite-cli ctl status
ferrite-cli ctl torrents.add source="magnet:?xt=urn:btih:..."
ferrite-cli ctl settings.set key=speed.download_limit value=2048
```

Every method is listed in [docs/API.md](docs/API.md).

`ferrite-cli mcp` is an MCP server on stdio that forwards to the same port:

```sh
claude mcp add ferrite -- ferrite-cli mcp
# or, for the container:
claude mcp add ferrite -- docker exec -i ferrite ferrite-cli mcp
```

Both also reach a Ferrite on another machine, through its web interface and
with its web password, for example the container from your own computer:

```sh
export FERRITE_URL=http://nas:13005 FERRITE_PASSWORD=...
ferrite-cli ctl status
ferrite-cli mcp
```

Agents work behind guardrails: they cannot delete downloaded files unless you
allow it (`agents.allow_delete_files`), and they cannot change the settings
that would let them run programs or widen their own access.

## Status

Wanted next: a Linux app. [docs/SHELLS.md](docs/SHELLS.md) is the guide.

The macOS app is new. The download is one app for Apple silicon and Intel,
signed and notarized; the Intel half has so far only been run under Rosetta.
`apps/macos/bundle.sh` builds the app for the Mac it is run on.

Not there yet: a desktop app for Linux, SOCKS5 for UDP (the DHT,
UDP trackers and µTP do not go through a proxy; `proxy.only` switches them
off instead), and µTP hole punching.

The desktop app and the web interface do the same things: categories and
tags, per-torrent limits and seeding rules, moving a torrent, file
selection, rechecking, cross-seeding and RSS. The desktop app has no
tooltips yet.

Protocol encryption and µTP are tested against qBittorrent 5.3 (libtorrent)
in both directions, by hand; the automated tests run Ferrite against itself.

## Documentation

- [CONTRIBUTING.md](CONTRIBUTING.md): building, testing, and how to add a setting, an API method or a UI element
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how the crates fit together
- [docs/API.md](docs/API.md): the control API (control port, MCP, web)
- [docs/ARR.md](docs/ARR.md): using Ferrite with Sonarr, Radarr and the other *arr apps
- [docs/CROSS-SEED.md](docs/CROSS-SEED.md): cross-seeding
- [docs/DESIGN.md](docs/DESIGN.md): the design system every front end follows
- [docs/SHELLS.md](docs/SHELLS.md): writing the desktop app for another OS

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
