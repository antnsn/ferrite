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

### From another machine

The control port never leaves the machine. To control a Ferrite somewhere
else, such as the daemon in a container, `ferrite-cli` goes through its web
interface instead:

```sh
export FERRITE_URL=http://nas:13005        # or --url on each command
export FERRITE_PASSWORD=…                  # or --password-file <file>
ferrite-cli ctl status
ferrite-cli ctl torrents.add source=./some.torrent
claude mcp add ferrite -e FERRITE_URL=… -e FERRITE_PASSWORD=… -- ferrite-cli mcp
```

It signs in with the web password and posts to `/api/rpc` with
`"as": "agent"`, so the guardrails below apply exactly as on the control
port. A `.torrent` path given to `torrents.add` or `torrents.cross_seed` is
read on the calling machine and sent over; every other path means a path on
Ferrite's machine. The web interface must listen on more than loopback
(`web.bind`), and it speaks plain HTTP: outside a network you trust, put it
behind a VPN or a reverse proxy with HTTPS and give `--url https://…`.

### qBittorrent compatibility

The web interface also answers the part of qBittorrent's Web API that
Sonarr, Radarr and the other *arr apps use, under `/api/v2/`. See
[ARR.md](ARR.md).

### Announce (cross-seed, autobrr)

`POST /api/announce` on the web interface is cross-seed's announce API, so
autobrr's cross-seed webhook works against Ferrite as it is. It is off until
`cross_seed.api_key` is set in `config.toml` (or under Settings,
Cross-seeding); the caller sends that key as the `X-Api-Key` header or as
`?apikey=`.

```json
{ "name": "Show.S01E02.1080p.WEB.h264-GRP", "link": "https://tracker/download/123.torrent", "guid": "…", "tracker": "…" }
```

The body is JSON or a form. Ferrite looks for a torrent of its own with the
same release name (case, separators and a video extension aside). Only when
a complete one is found does it fetch `link`, and the announced torrent is
then cross-seeded the usual way: it is checked against the data first, starts
only if all of it verifies, and is removed again otherwise. Nothing is ever
downloaded.

| Status | Meaning |
| --- | --- |
| 200 | a torrent here is that release; the announced one was added (or was here already) |
| 202 | the release is here but not complete yet: ask again later |
| 204 | nothing here is that release |
| 400, 401, 403 | no `name` or `link`; wrong key; no key set in Ferrite |
| 500 | the `.torrent` could not be fetched or read |

In autobrr: a filter with a Webhook action to
`http://ferrite:13005/api/announce`, header `X-Api-Key=<key>`, expected
status 200, and retry on 202.

## Guardrails

- The control port and MCP run as `Access::Agent`: `torrents.remove` with
  `delete_files` is refused unless `agents.allow_delete_files` is on.
- The web interface runs as `Access::User` and may delete files.
- An agent cannot choose `delete` for `bittorrent.limit_action`
  unless `agents.allow_delete_files` is on.
- No caller can change a setting marked `user_only` (see `settings.list`).
  Those are changed on the desktop Settings page or in `config.toml`.

## Methods

A `hash` is a 40-character hex info-hash, or any unique prefix of at least 6
characters.

| Method | Parameters | Result |
| --- | --- | --- |
| `status` | none | version, `listen_port`, `dht_nodes` (and how many of them are IPv6, `dht_nodes_v6`), `ipv6` (peers can connect over IPv6), `connections`, `port_forwarding`, total rates, `alt_limits`, `ip_filter` (`enabled`, `ranges`, `refused`, `error`), `config_file` |
| `torrents.list` | `state`, `category`, `tag` (optional filters) | array of torrents, in queue order |
| `torrents.get` | `hash` | one torrent, with `trackers`: for each one `url` (without its path, which holds the passkey), `state` (`waiting`, `working`, `error`), `last_announce` and `next_announce` (Unix seconds), `error` (the tracker's own words when it refuses), and `peers`, `seeders`, `leechers` from its last answer |
| `torrents.inspect` | `data_base64` (a `.torrent` file) | name, size, files, default save path; adds nothing |
| `torrents.add` | `source` (magnet link, info-hash, or path to a `.torrent` on Ferrite's machine) **or** `data_base64`; optional `save_path`, `paused`, `category`, `tags`, `skip_check` (trust the data in `save_path` instead of hashing it; `.torrent` only), and with `data_base64` also `skip` (file indices) | the new torrent |
| `torrents.files` | `hash` | array of `{index, path, size_bytes, completed_bytes, download}` |
| `torrents.peers` | `hash` | the connected peers, fastest first: `{address, client, progress, download_rate, upload_rate, downloaded_bytes, uploaded_bytes, outgoing, encrypted}` |
| `torrents.select_files` | `hash` and either `download` or `skip` (file indices) | counts |
| `torrents.pause`, `torrents.resume` | `hash`, `hashes` (array) or `all: true` | `{affected}` |
| `torrents.queue` | `hash`, `to`: `top`, `up`, `down`, `bottom` | `{position}` |
| `torrents.set_category` | `hash`, `hashes` or `all: true`; `category` ("" for none, created if new) | `{affected}` |
| `torrents.set_tags` | `hash`, `hashes` or `all: true`; `add` and/or `remove` (lists of tags), `clear: true` to take all off first | `{affected}` |
| `torrents.set_limits` | `hash`, `hashes` or `all: true`; any of `download_limit`, `upload_limit` (KiB/s, 0 = unlimited), `ratio_limit`, `seed_minutes` (a number, `"none"`, or `"default"`) | `{affected}` |
| `torrents.cross_seed` | `hash` (a complete torrent) and the other `.torrent` as `source` (path) or `data_base64` | the new torrent: `{hash, name, mode, save_path}`; see [CROSS-SEED.md](CROSS-SEED.md) |
| `torrents.find_cross_seeds` | `hash` (a complete torrent) | `{name, indexers, added, results}`; searches the configured indexers, may take a while |
| `cross_seed.history` | none | results of the automatic searches |
| `rss.list` | none | `{feeds: [{url, name, fetched, error, items: [{id, title, link, published, added, error}]}], rules}` |
| `rss.add_feed` | `url`, optional `name` | adds the feed and reads it once; returns as `rss.list` |
| `rss.remove_feed` | `url` | returns as `rss.list` |
| `rss.refresh` | optional `url` | reads the feeds now: `{feeds, added}` |
| `rss.set_rule` | `name`, optional `enabled`, `must_contain`, `must_not_contain`, `feeds`, `category`, `save_path`, `tags`, `paused` | creates the rule or changes the given fields; returns the rule |
| `rss.remove_rule` | `name` | returns as `rss.list` |
| `rss.download` | `feed` (its url), `id` | adds one listed item by hand: `{hash}` |
| `torrents.recheck` | `hash`, `hashes` or `all: true` | `{affected}`; the data is hashed again |
| `torrents.set_location` | `hash`, `hashes` or `all: true`; `path` | `{affected, path}`; the files are moved in the background |
| `tags.list` | none | array of tags |
| `tags.create`, `tags.remove` | `tags` (list) | the tags that exist afterwards |
| `categories.list` | none | array of `{name, save_path, ratio_limit, seed_minutes}` |
| `categories.create` | `name`; optional `save_path`, `ratio_limit`, `seed_minutes`. Also edits an existing category, keeping what is not mentioned | `{name}` |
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
  "tags": [],
  "ratio_limit": null,
  "seed_minutes": null,
  "download_limit": 0,
  "upload_limit": 0,
  "share_limit_reached": false,
  "download_path": null,
  "cross_seed_of": null,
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
  "save_path": "/downloads",
  "added_on": 1798000000,
  "completed_on": null,
  "last_activity": 1798000410,
  "seeding_seconds": 0,
  "tracker": "https://torrent.ubuntu.com/announce"
}
```

`added_on`, `completed_on` and `last_activity` are Unix times in seconds,
`null` when not known: a torrent that has not finished, or one that has moved
no data since Ferrite started. `tracker` is the first of its trackers.

`state` is one of `fetching_metadata`, `checking`, `downloading`, `seeding`,
`queued`, `paused`, `moving`, `error`. Sizes and progress count only the
files selected for download. Rates are bytes per second.

Seeding limits (`ratio_limit`, `seed_minutes`) are `null` when the torrent
follows its category and the settings, `-1` when it seeds without that
limit. A torrent's own limit wins over its category's, which wins over the
settings. `download_limit` and `upload_limit` are the torrent's own speed
limits in KiB/s. What happens at a seeding limit is the setting
`bittorrent.limit_action`: `pause`, `remove`, or `delete` (which also deletes the files).

With `downloads.incomplete_path_enabled` on, a new torrent downloads in
`downloads.incomplete_path` and is moved when complete. Until then
`save_path` is where it will end up and `download_path` where it is now.

RSS feeds are read every `rss.refresh_minutes` while `rss.enabled` is on.
A rule adds a new item when its title has every word of `must_contain`
(`a b | c` is a and b, or c; `*` and `?` are wildcards; case is ignored;
empty matches everything), nothing in `must_not_contain` matches, and the
item comes from one of the rule's `feeds` (empty: any feed). The torrent
gets the rule's category, tags and save path, and starts paused if the
rule says so. Rules only see items that arrive after a feed was first
read, so adding a feed or a rule never starts a batch of old downloads;
`rss.download` adds any listed item. An item is either a magnet link or
the address of a `.torrent` (the enclosure, where the feed has one).
Feeds, rules and the ids already seen are kept in `rss.json` in the
state directory. Turn `rss.auto_download` off to list feeds without
downloading.

The IP filter and the speed schedule are plain settings (`settings.set`):

| Setting | Meaning |
| --- | --- |
| `connection.ip_filter_enabled`, `connection.ip_filter_path` | Refuse peers on a blocklist: eMule `.dat` (`from - to , level , name`; levels above 127 are allowed), PeerGuardian `.p2p` (`name:from-to`), or plain addresses, CIDR blocks and `from-to` ranges, IPv4 and IPv6. Read again when the file changes. |
| `connection.banned_ips` | The same plain entries, comma separated; refused with or without a file. |
| `speed.use_alt_limits` | The alternative limits are in force. |
| `speed.schedule_enabled`, `speed.schedule_from`, `speed.schedule_to`, `speed.schedule_days` | Switch `use_alt_limits` on at `from` and off at `to` (local time, `HH:MM`; a period may cross midnight), on `daily`, `weekdays` or `weekends`. The switch happens at the boundary only, so a change made by hand holds until the next one. |

The proxy (`proxy.kind` `none`, `socks5` or `http`; `proxy.host`,
`proxy.port`, `proxy.username`, `proxy.password`) carries HTTP tracker
requests, and peer connections while `proxy.peers` is on. The DHT and UDP
trackers cannot go through it; with `proxy.only` they are switched off,
together with incoming connections and port forwarding, so that nothing
bypasses the proxy. All `proxy.*` settings are user-only: a client that
could change them could point the traffic, and the password, somewhere
else. The password is never returned by `settings.get`.

`bittorrent.encryption` is `allow` (encrypted handshake first, plain as a
fallback, either accepted), `require` (RC4 both ways, nothing else) or
`disable`. With `allow` the handshake is obfuscated but the payload stays
plain when the peer agrees, so it costs no throughput.

`bittorrent.transport` is `both` (TCP first, then µTP for a peer that TCP
did not reach; both accepted), `tcp` or `utp`. µTP shares the UDP port
with the DHT. It cannot go through a proxy: while peers use one,
connections are TCP whatever this says, and with `proxy.only` incoming
µTP is refused too.

`connection.upnp` forwards the listening port with UPnP and, when no UPnP
router answers, NAT-PMP; `status.port_forwarding.method` says which.

A blocked address is refused both ways, and a connected peer is dropped
within a second of its address being blocked. `status` reports the number
of ranges in force, the connections refused, and `error` if the file could
not be read or had lines that were not understood. The filter does not yet
cover DHT traffic or trackers.

## Adding a method

Add an arm to the `match` in `call_as`, a test in the `methods` test in the
same file, and, if agents should have it, a `Tool` entry in `mcp.rs`. Check
`access` before anything destructive.
