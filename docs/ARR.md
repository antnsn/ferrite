# Ferrite with Sonarr, Radarr and the other *arr apps

Sonarr, Radarr, Lidarr, Readarr and Prowlarr talk to a fixed list of download
clients. Ferrite is not on that list, so it speaks the language of one that
is: the web interface answers the part of **qBittorrent's Web API** those
apps use. You add Ferrite to them as a qBittorrent client.

## Setup

1. Run Ferrite with the web interface on and a password set: the daemon
   (or Docker image) always serves it; in the desktop app turn on
   *Settings → Web interface*.
2. In the *arr app: **Settings → Download Clients → + → qBittorrent**.

   | Field | Value |
   | --- | --- |
   | Host | where Ferrite runs, e.g. `ferrite` (Docker) or `192.168.1.10` |
   | Port | `13005` (Ferrite's web port) |
   | Use SSL | off, unless a reverse proxy adds TLS |
   | Username | anything, e.g. `admin` (Ferrite only checks the password) |
   | Password | Ferrite's web password |
   | Category | e.g. `tv-sonarr`, `radarr` (created in Ferrite automatically) |

3. Press **Test**, then **Save**.

### Paths

The *arr app imports finished downloads from the path Ferrite reports, so
both must see the files at the **same path**. With Docker, mount the same
host folder at the same place in both containers:

```yaml
services:
  ferrite:
    image: ghcr.io/antnsn/ferrite
    environment:
      FERRITE_WEB_PASSWORD: change-me
    ports: ["13005:13005", "13003:13003", "13003:13003/udp"]
    volumes:
      - ferrite-config:/config
      - /data/downloads:/downloads
  sonarr:
    image: lscr.io/linuxserver/sonarr
    volumes:
      - sonarr-config:/config
      - /data/downloads:/downloads     # same path as in ferrite
      - /data/tv:/tv
volumes: { ferrite-config: {}, sonarr-config: {} }
```

If the paths differ, add a *Remote Path Mapping* in the *arr app instead.

## What works

| *arr feature | In Ferrite |
| --- | --- |
| Test connection, category check | yes; categories are created on demand |
| Grab a release (magnet link or `.torrent` upload) | yes |
| Queue, progress, ETA, completed-download import | yes (`content_path`, `save_path`) |
| Initial state: start / stop | yes |
| Initial state: force start | starts normally; there is no forced start |
| Priority: first / last in queue | yes |
| Seed ratio and seed time from the indexer | yes, per torrent; at the limit Ferrite pauses or removes the torrent (`bittorrent.limit_action`) |
| Remove (with or without data) when done | yes |
| Post-import category | yes |
| Sequential download, first/last piece first | accepted, ignored |
| Tags | yes |
| Folder for incomplete downloads | yes; a complete torrent is reported as `moving` until it is in its save path |
| Recheck, set location, per-torrent speed limits | yes |
| Inactive seeding time limit | accepted, ignored |
| `.torrent` by URL (`urls=http…`) | no; the *arr apps upload the file themselves, so they do not need it |

Ferrite identifies itself as qBittorrent 4.6 (Web API 2.9.3).

Other tools that speak to qBittorrent (qui, cross-seed, autobrr, qbit_manage)
use more of its API (`sync/maindata`, renaming files) and are not expected
to work yet. The alternative-limits switch (`transfer/speedLimitsMode`,
`transfer/toggleSpeedLimitsMode`) and `transfer/banPeers` are answered.

## How it is built

`crates/api/src/qbit.rs` maps each endpoint onto the `Controller`; the test
`serves_arr_apps_as_qbittorrent` in `crates/api/src/web.rs` replays the call
sequence Sonarr's qBittorrent client makes (probe, sign-in, preferences,
category check, add, poll, recategorize, remove). To support another
endpoint, add an arm in `qbit::handle` and a step in that test.

Categories, tags and per-torrent limits are stored in `labels.json` in the
state directory. They are also available in Ferrite's own API
(`categories.*`, `tags.*`, `torrents.set_category`, `torrents.set_tags`,
`torrents.set_limits`) and web interface.

## Categories, tags and seeding rules

A category has a save path and, optionally, seeding limits of its own: set
them under **Labels** in the web interface, or with `categories.create`. A
torrent follows its own limits first, then its category's, then the
settings. That makes rules such as "seed `tv-sonarr` to ratio 2 or for a
week, then remove it" a matter of two fields on the category and
`bittorrent.limit_action = "remove"`.
