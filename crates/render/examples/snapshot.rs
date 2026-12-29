//! Render the main view with sample data to PNG files, without a window:
//! `cargo run -p ferrite-render --example snapshot -- <out dir> [scale]`

use std::path::PathBuf;
use std::time::Duration;

use ferrite_engine::{TorrentState, TorrentStatus};
use ferrite_render::Canvas;
use ferrite_ui::panels::Tag;
use ferrite_ui::view::{Key, Labels, Modifiers, MouseButton, Theme, View};
use serde_json::json;

/// Categories and tags for the sample torrents.
fn label(view: &mut View) {
    let rows = [(0u8, "linux", vec!["iso", "lts"]), (1, "linux", vec!["iso"]), (2, "linux", vec![]), (5, "movies", vec!["4k"]), (7, "", vec!["arm"])];
    let labels = rows
        .into_iter()
        .map(|(i, category, tags)| ([i; 20], Labels { category: category.into(), tags: tags.into_iter().map(String::from).collect() }))
        .collect();
    view.set_labels(labels, vec!["linux".into(), "movies".into()], vec!["4k".into(), "arm".into(), "iso".into(), "lts".into()]);
}

fn sample() -> Vec<TorrentStatus> {
    let gib = 1u64 << 30;
    let rows: [(&str, u64, f32, TorrentState, u64, u64, usize, usize); 9] = [
        ("ubuntu-26.10-live-server-amd64.iso", 3 * gib, 0.437, TorrentState::Downloading, 82 << 20, 310 << 10, 38, 35),
        ("debian-13.8.0-amd64-netinst.iso", 758 << 20, 1.0, TorrentState::Seeding, 0, 2 << 20, 12, 0),
        ("archlinux-2026.12.01-x86_64.iso", 5 * gib / 4, 0.082, TorrentState::Downloading, 4 << 20, 0, 7, 6),
        ("Fedora-Workstation-Live-43-1.6.x86_64.iso with a very long file name that must be ellipsized", 2 * gib, 0.66, TorrentState::Paused, 0, 0, 0, 0),
        ("blender-4.5-splash-artwork-pack", 412 << 20, 0.31, TorrentState::Checking, 0, 0, 0, 0),
        ("Big Buck Bunny (2008) 4K 60fps", 6 * gib, 0.0, TorrentState::Metadata, 0, 0, 3, 0),
        ("linuxmint-22.3-cinnamon-64bit.iso", 29 * gib / 10, 0.93, TorrentState::Downloading, 0, 0, 2, 1),
        ("raspios-bookworm-arm64-lite.img.xz", 438 << 20, 1.0, TorrentState::Paused, 0, 0, 0, 0),
        ("openSUSE-Tumbleweed-DVD-x86_64-Current.iso", 44 * gib / 10, 0.12, TorrentState::Error, 0, 0, 0, 0),
    ];
    rows.iter()
        .enumerate()
        .map(|(i, &(name, size, progress, state, down, up, peers, seeds))| TorrentStatus {
            info_hash: [i as u8; 20],
            name: name.into(),
            save_dir: PathBuf::new(),
            state,
            error: (state == TorrentState::Error).then(|| "disk full".into()),
            total_size: if state == TorrentState::Metadata { 0 } else { size },
            completed: (size as f64 * progress as f64) as u64,
            progress,
            down_rate: down,
            up_rate: up,
            downloaded: 0,
            uploaded: if state == TorrentState::Seeding { size * 23 / 10 } else { (size as f64 * progress as f64 * 0.4) as u64 },
            peers,
            seeds,
            eta: (down > 0).then(|| Duration::from_secs(((size as f64 * (1.0 - progress as f64)) / down as f64) as u64)),
            down_limit: 0,
            up_limit: 0,
            limit_reached: false,
            added_on: 1_798_000_000 - i as u64 * 191_000,
            completed_on: if progress >= 1.0 { 1_798_030_000 - i as u64 * 150_000 } else { 0 },
            last_activity: 0,
            seed_secs: if state == TorrentState::Seeding { 86_400 * (i as u64 + 1) + 4_000 } else { 0 },
            tracker: ["https://torrent.ubuntu.com/announce", "udp://tracker.opentrackr.org:1337/announce", "https://tracker.debian.net/announce"][i % 3].into(),
        })
        .collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let scale: f32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let (w, h) = (1440.0f32, 760.0f32);
    let mut canvas = Canvas::offscreen((w * scale) as u32, (h * scale) as u32).expect("no GPU adapter");

    for (name, theme, data) in [
        ("dark", Theme::dark(), sample()),
        ("light", Theme::light(), sample()),
        ("empty", Theme::dark(), Vec::new()),
    ] {
        let mut view = View::new(theme);
        view.resize(w, h);
        let populated = !data.is_empty();
        view.set_data(data, Some(312), 13003);
        if populated {
            label(&mut view);
            // Select the first row and hover the third.
            view.mouse_down(400.0, 100.0, MouseButton::Left, Modifiers::default(), false);
            view.mouse_up(400.0, 100.0);
            view.mouse_move(400.0, 176.0);
        }
        let started = std::time::Instant::now();
        let path = out.join(format!("ferrite-{name}.png"));
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{} ({:?})", path.display(), started.elapsed());
    }

    // The add dialog over the main view.
    {
        use ferrite_ui::dialog::{AddDialog, DialogFile, DialogKind};
        let mut view = View::new(Theme::dark());
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        let files = (1..=24)
            .map(|i| DialogFile { path: format!("Big Buck Bunny/extras/scene-{i:02}.mkv"), length: (i as u64) << 24, wanted: i % 5 != 0 })
            .collect();
        view.open_dialog(AddDialog::new(DialogKind::Add, "Big Buck Bunny (2008) 4K 60fps".into(), r"D:\Downloads".into(), files, true));
        view.mouse_move(500.0, 300.0);
        let path = out.join("ferrite-add-dialog.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }

    // The panels over the list.
    for (name, theme) in [("details", Theme::dark()), ("labels", Theme::light()), ("feeds", Theme::dark()), ("found", Theme::dark())] {
        let mut view = View::new(theme);
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        label(&mut view);
        match name {
            "details" | "found" => {
                view.key(Key::Down, Modifiers::default());
                view.key(Key::Down, Modifiers::default());
                view.open_details();
                view.response(Tag::Torrent, Ok(json!({
                    "hash": "0101010101010101010101010101010101010101", "name": "debian-13.8.0-amd64-netinst.iso", "state": "seeding",
                    "size_bytes": 758u64 << 20, "completed_bytes": 758u64 << 20, "uploaded_bytes": 1743u64 << 20, "peers": 12, "seeds": 0,
                    "save_path": r"D:\Downloads\linux", "category": "linux", "tags": ["iso"], "download_limit": 0, "upload_limit": 512,
                    "ratio_limit": 3.0, "seed_minutes": null, "cross_seed_of": null, "download_path": null, "download_rate": 0, "error": null,
                })));
                view.response(Tag::Files, Ok(json!([
                    { "index": 0, "path": "debian-13.8.0/debian-13.8.0-amd64-netinst.iso", "size_bytes": 757u64 << 20, "download": true },
                    { "index": 1, "path": "debian-13.8.0/SHA256SUMS", "size_bytes": 1432, "download": true },
                    { "index": 2, "path": "debian-13.8.0/SHA256SUMS.sign", "size_bytes": 833, "download": false },
                ])));
                if name == "found" {
                    view.response(Tag::Found, Ok(json!({ "name": "debian-13.8.0-amd64-netinst.iso", "added": 1, "results": [
                        { "title": "debian-13.8.0-amd64-netinst", "indexer": "Example Tracker", "added": true },
                        { "title": "Debian 13.8 netinst amd64", "indexer": "Another Indexer", "skipped": "the files differ in size" },
                        { "title": "", "indexer": "Slow Indexer", "error": "the server did not answer in time" },
                    ] })));
                    view.toast("Added 1 cross-seed", true);
                }
            }
            "labels" => {
                view.open_labels();
                view.response(Tag::Categories, Ok(json!([
                    { "name": "linux", "save_path": r"D:\Downloads\linux", "ratio_limit": 3.0, "seed_minutes": null },
                    { "name": "movies", "save_path": "", "ratio_limit": null, "seed_minutes": -1 },
                ])));
                view.response(Tag::Tags, Ok(json!(["4k", "arm", "iso", "lts"])));
            }
            _ => {
                view.open_feeds();
                view.response(Tag::Rss, Ok(json!({
                    "feeds": [
                        { "url": "https://example.org/open-movies.xml", "name": "Open movies", "fetched": 1, "error": null, "items": [
                            { "id": "1", "title": "Big.Buck.Bunny.2008.1080p.WEB.x264-DEMO", "added": "x", "error": null },
                            { "id": "2", "title": "Sintel.2010.2160p.WEB.x265-DEMO", "added": null, "error": null },
                            { "id": "3", "title": "Tears.of.Steel.2012.1080p.WEB.x264-DEMO", "added": null, "error": "HTTP 404" },
                        ] },
                        { "url": "https://example.org/broken.xml", "name": "Broken feed", "fetched": 1, "error": "could not connect to the server", "items": [] },
                    ],
                    "rules": [{ "name": "Movies in 1080p", "enabled": true, "must_contain": "1080p", "must_not_contain": "cam | x265", "category": "movies", "tags": ["rss"] }],
                })));
            }
        }
        view.take_requests();
        view.mouse_move(700.0, 400.0);
        let path = out.join(format!("ferrite-{name}.png"));
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }

    // The details pane under the list, tab by tab.
    const CLIENTS: [&str; 4] = ["qBittorrent 5.1.2", "Transmission 4.0.6", "libtorrent 2.0.11", "Ferrite 0.2.1"];
    for (name, tab_x, theme) in [("trackers", 328.0, Theme::dark()), ("peers", 403.0, Theme::dark()), ("files", 466.0, Theme::light())] {
        let mut view = View::new(theme);
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        label(&mut view);
        view.mouse_down(400.0, 100.0, MouseButton::Left, Modifiers::default(), false);
        view.mouse_up(400.0, 100.0);
        view.take_requests();
        view.mouse_down(tab_x, 507.0, MouseButton::Left, Modifiers::default(), false);
        view.mouse_up(tab_x, 507.0);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        for request in view.take_requests() {
            let answer = match request.method {
                "torrents.get" => json!({ "trackers": [
                    { "url": "https://tracker.example.org/…", "state": "working", "last_announce": now - 400, "next_announce": now + 1400, "error": null, "peers": 50, "seeders": 212, "leechers": 9 },
                    { "url": "udp://open.example.net:6969/…", "state": "error", "last_announce": now - 90, "next_announce": now + 210, "error": "the tracker did not answer", "peers": 0, "seeders": null, "leechers": null },
                    { "url": "https://backup.example.com/…", "state": "waiting", "last_announce": null, "next_announce": null, "error": null, "peers": 0, "seeders": null, "leechers": null },
                ] }),
                "torrents.peers" => json!((0..14u64).map(|i| json!({
                    "address": format!("203.0.113.{}:{}", 7 + i * 13, 51413 + i), "client": CLIENTS[i as usize % 4],
                    "progress": if i % 3 == 0 { 1.0 } else { 0.08 * i as f64 }, "download_rate": if i % 3 == 0 { (900 - i * 40) << 10 } else { 0 }, "upload_rate": if i % 4 == 1 { 120u64 << 10 } else { 0 },
                    "downloaded_bytes": if i % 3 == 0 { (300 - i * 9) << 20 } else { 0 }, "uploaded_bytes": if i % 4 == 1 { 45u64 << 20 } else { 0 }, "outgoing": i % 2 == 0, "encrypted": i % 3 != 1,
                })).collect::<Vec<_>>()),
                _ => json!([
                    { "index": 0, "path": "ubuntu-24.04/ubuntu-24.04.3-desktop-amd64.iso", "size_bytes": 5900u64 << 20, "completed_bytes": 3700u64 << 20, "download": true },
                    { "index": 1, "path": "ubuntu-24.04/SHA256SUMS", "size_bytes": 1432, "completed_bytes": 1432, "download": true },
                    { "index": 2, "path": "ubuntu-24.04/SHA256SUMS.gpg", "size_bytes": 833, "completed_bytes": 0, "download": false },
                ]),
            };
            view.response(request.tag, Ok(answer));
        }
        view.mouse_move(700.0, 600.0);
        let path = out.join(format!("ferrite-pane-{name}.png"));
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }

    // The window at its smallest, with a search under way.
    {
        let mut view = View::new(Theme::dark());
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        label(&mut view);
        view.resize(760.0, 440.0);
        view.focus_search();
        view.text_input("iso");
        let mut small = Canvas::offscreen((760.0 * scale) as u32, (440.0 * scale) as u32).expect("no GPU adapter");
        let path = out.join("ferrite-small.png");
        small.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }

    // A text field in use: a selection made with the keys, then the caret
    // put with the pointer, which takes a frame to find the character.
    {
        let shift = Modifiers { ctrl: false, shift: true };
        let mut view = View::new(Theme::dark());
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        label(&mut view);
        view.focus_search();
        view.text_input("linux mint");
        for _ in 0..4 {
            view.key(Key::Left, shift);
        }
        let path = out.join("ferrite-edit-selection.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
        println!("selected: {:?}", view.selected_text());

        // Put the pointer in the middle of "linux" and type there.
        view.key(Key::End, Modifiers::default());
        view.mouse_down(978.0, 26.0, MouseButton::Left, Modifiers::default(), false);
        view.mouse_up(978.0, 26.0);
        canvas.render(&view.scene(), scale);
        println!("edited: {:?} -> moved {}", canvas.edited(), view.edited(canvas.edited()));
        view.text_input("|");
        let path = out.join("ferrite-edit-pointer.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}  caret at {:?}", path.display(), view.caret());

        // A text longer than its field scrolls to keep the caret in view.
        view.key(Key::SelectAll, Modifiers::default());
        view.text_input("a search that is a good deal longer than the field it is typed into, to the very end");
        let path = out.join("ferrite-edit-long.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        view.key(Key::Home, Modifiers::default());
        let path = out.join("ferrite-edit-long-home.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
    }

    // More columns, and the menu on the header that chooses them.
    {
        let mut view = View::new(Theme::dark());
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        label(&mut view);
        let mut config = ferrite_config::Config::default();
        config.interface.columns = "name,size,progress,status,down,up,ratio,added,completed,tracker,seeding".into();
        view.set_config(config);
        view.mouse_down(900.0, 62.0, MouseButton::Right, Modifiers::default(), false);
        view.mouse_move(940.0, 62.0 + 6.0 + 13.0 * 28.0 + 10.0);
        let path = out.join("ferrite-columns.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }

    // The settings page: one shot per section, alternating themes.
    // A search in the settings.
    {
        let mut view = View::new(Theme::dark());
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        view.open_settings();
        view.focus_search();
        view.text_input("limit");
        let path = out.join("ferrite-settings-search.png");
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }

    for section in 0..10 {
        let theme = if section == 5 { Theme::light() } else { Theme::dark() };
        let mut view = View::new(theme);
        view.resize(w, h);
        view.set_data(sample(), Some(312), 13003);
        view.agent_command = r#"claude mcp add ferrite -- "C:\Program Files\Ferrite\ferrite-cli.exe" mcp"#.into();
        view.config_path = r"C:\Users\you\AppData\Roaming\ferrite\config.toml".into();
        view.open_settings();
        let nav = (100.0, 52.0 + 40.0 + section as f32 * 34.0 + 16.0);
        view.mouse_down(nav.0, nav.1, MouseButton::Left, Modifiers::default(), false);
        view.mouse_up(nav.0, nav.1);
        if section == 3 {
            // Start editing the first field: its box ends at the right edge of the content.
            let field = 200.0 + 28.0 + 780.0 - 52.0 - 55.0;
            view.mouse_down(field, 52.0 + 64.0 + 33.0, MouseButton::Left, Modifiers::default(), false);
            view.mouse_up(field, 52.0 + 64.0 + 33.0);
            view.text_input("2048");
        }
        let path = out.join(format!("ferrite-settings-{section}.png"));
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }
}
