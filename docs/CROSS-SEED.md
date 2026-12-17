# Cross-seeding

The same release is often on several trackers. Cross-seeding seeds the data
you already have for those other torrents too, without downloading or
copying anything.

Ferrite does this itself; no separate tool is needed.

## How it works

1. You have a torrent that is **complete**.
2. Ferrite gets another `.torrent` of the same release: you hand it one, or
   it finds one by searching your indexers.
3. Every file of the new torrent is paired with an existing file of the
   same size (the same name first, then the same extension, then in order).
   If a file has no counterpart, the torrent is refused and nothing is
   added.
4. If the names and folders are identical, the new torrent uses the same
   folder. If they differ, Ferrite makes a folder of **hard links** under
   `cross_seed.link_dir` that gives the files the names the new torrent
   expects. A hard link is a second name for the same data: it takes no
   extra space.
5. The new torrent is added **paused and checked**: every piece is hashed
   against your data. If all of it verifies, it starts seeding, tagged
   `cross-seed` and in the same category as the original. If not, it is
   removed again, along with its links.

Ferrite never downloads into files that belong to another torrent, so a
cross-seed cannot damage the original. Removing a cross-seed "with its
files" removes only its links; the data stays as long as the original
torrent's files are there.

## By hand

In the web interface, open a complete torrent's details and choose **Add
its .torrent…**. From a script or an agent:

```sh
ferrite-cli ctl torrents.cross_seed hash=<complete torrent> source=/path/to/other.torrent
```

## From your indexers

Ferrite searches Torznab feeds, which is what Prowlarr and Jackett provide.
Put the feed URLs, with their API key, in `config.toml`:

```toml
[cross_seed]
# In Prowlarr: Indexers → the indexer → copy the Torznab feed, add the API key.
indexers = "http://prowlarr:9696/1/api?apikey=YOUR_KEY, http://prowlarr:9696/4/api?apikey=YOUR_KEY"
link_dir = "/downloads/cross-seed"
on_complete = true
```

- **Search one torrent**: details → **Search the indexers**, or
  `ferrite-cli ctl torrents.find_cross_seeds hash=<hash>`. The result lists
  every release that was looked at and why it was added or skipped.
- **Search automatically**: with `on_complete = true`, every download that
  completes is searched for once, in the background, at most one search
  every 30 seconds. `ferrite-cli ctl cross_seed.history` shows what the
  last searches found. Torrents that were already complete when Ferrite
  started are not searched.

A search asks each indexer for the torrent's name, looks at up to eight
results whose size is within 2% of yours, downloads their `.torrent` files
and tries each as described above. Results that only offer a magnet link
are skipped.

The indexer URLs contain API keys. They can only be set in `config.toml`
(or the desktop settings page), and the API never returns the keys.

## Requirements and limits

- **Hard links need one volume.** `cross_seed.link_dir` must be on the same
  filesystem as the data. With Docker, that means inside the same mount as
  your downloads (for example `/downloads/cross-seed`), not a second volume.
  If linking fails, the torrent is refused with a message saying so.
- Every file must match. Torrents that add or leave out files (an extra
  `.nfo`, a missing sample) are refused rather than partly downloaded.
- Season packs are not assembled from single episodes.
- Check your trackers' rules before cross-seeding on them.
