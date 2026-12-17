# Control API

One set of methods, reachable three ways. They are implemented in
`crates/api/src/lib.rs` (`call_as`).

## Ways in

### Control port

A running Ferrite listens on `127.0.0.1` (port 13004 by default,
`agents.port`) and writes `control.json` into its state directory:

```json
{ "port": 13004, "token": "…", "pid": 1234 }
```

The protocol is one JSON object per line:

```
→ {"token": "…", "method": "torrents.list", "params": {"state": "downloading"}}
← {"ok": true, "result": [ … ]}
← {"ok": false, "error": "no torrent with hash abc123"}
```

`ferrite-cli ctl <method> [name=value …]` does this for you and prints the
result. `true` and `false` are sent as booleans, and a numeric `value` as a
number; everything else is a string. Pass a single JSON object instead when
you need arrays or full control:

```sh
ferrite-cli ctl torrents.pause all=true
ferrite-cli ctl torrents.select_files '{"hash": "d8aa58", "skip": [1, 2]}'
```

Turn the port off with `agents.enabled = false`.

### MCP

`ferrite-cli mcp` is a Model Context Protocol server on stdio. Each tool maps
to one method below (`list_torrents` → `torrents.list`, and so on; the table
is in `crates/api/src/mcp.rs`). It needs a running Ferrite with the control
port on.

### Web

The web interface posts the same `{"method", "params"}` object to
`/api/rpc` and gets the same `{"ok", …}` reply. It needs the session cookie
from `POST /api/login` with `{"password": "…"}`. `GET /api/session` tells
whether the cookie is still good; `POST /api/logout` ends the session.

### qBittorrent compatibility

The web interface also answers the part of qBittorrent's Web API that
Sonarr, Radarr and the other *arr apps use, under `/api/v2/`. See
[ARR.md](ARR.md).

## Guardrails

- The control port and MCP run as `Access::Agent`: `torrents.remove` with
  `delete_files` is refused unless `agents.allow_delete_files` is on.
- The web interface runs as `Access::User` and may delete files.
- No caller can change a setting marked `user_only` (see `settings.list`).
  Those are changed on the desktop Settings page or in `config.toml`.

## Methods

A `hash` is a 40-character hex info-hash, or any unique prefix of at least 6
characters.

| Method | Parameters | Result |
| --- | --- | --- |
| `status` | none | version, `listen_port`, `dht_nodes`, `connections`, `port_forwarding`, total rates, `config_file` |
| `torrents.list` | `state`, `category` (optional filters) | array of torrents, in queue order |
| `torrents.get` | `hash` | one torrent |
| `torrents.inspect` | `data_base64` (a `.torrent` file) | name, size, files, default save path; adds nothing |
| `torrents.add` | `source` (magnet link, info-hash, or path to a `.torrent` on Ferrite's machine) **or** `data_base64`; optional `save_path`, `paused`, `category`, and with `data_base64` also `skip` (file indices) | the new torrent |
| `torrents.files` | `hash` | array of `{index, path, size_bytes, download}` |
| `torrents.select_files` | `hash` and either `download` or `skip` (file indices) | counts |
| `torrents.pause`, `torrents.resume` | `hash`, `hashes` (array) or `all: true` | `{affected}` |
| `torrents.queue` | `hash`, `to`: `top`, `up`, `down`, `bottom` | `{position}` |
| `torrents.set_category` | `hash`, `hashes` or `all: true`; `category` ("" for none, created if new) | `{affected}` |
| `categories.list` | none | array of `{name, save_path}` |
| `categories.create` | `name`, optional `save_path` | `{name}` |
| `categories.remove` | `name` | `{removed}` |
| `torrents.add_peer` | `hash`, `peer` (`ip:port`) | `{added}` |
| `torrents.remove` | `hash`, optional `delete_files` | `{removed, deleted_files}` |
| `settings.list` | none | every setting with key, value, type, label, help, range, `needs_restart`, `user_only` |
| `settings.set` | `key`, `value` | `{key, value, needs_restart}` |

A torrent looks like this:

```json
{
  "hash": "d8aa5845b907ea72569565ee3223f1199da279db",
  "name": "Big Buck Bunny (2008) 4K",
  "state": "downloading",
  "category": "",
  "error": null,
  "progress": 0.2401,
  "size_bytes": 316669490,
  "completed_bytes": 76021760,
  "download_rate": 9615360,
  "upload_rate": 0,
  "downloaded_bytes": 76021760,
  "uploaded_bytes": 0,
  "peers": 1,
  "seeds": 1,
  "eta_seconds": 25,
  "save_path": "/downloads"
}
```

`state` is one of `fetching_metadata`, `checking`, `downloading`, `seeding`,
`queued`, `paused`, `error`. Sizes and progress count only the files selected
for download. Rates are bytes per second.

## Adding a method

Add an arm to the `match` in `call_as`, a test in the `methods` test in the
same file, and, if agents should have it, a `Tool` entry in `mcp.rs`. Check
`access` before anything destructive.
