//! Render the main view with sample data to PNG files, without a window:
//! `cargo run -p ferrite-render --example snapshot -- <out dir> [scale]`

use std::path::PathBuf;
use std::time::Duration;

use ferrite_engine::{TorrentState, TorrentStatus};
use ferrite_render::Canvas;
use ferrite_ui::view::{Modifiers, MouseButton, Theme, View};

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
            uploaded: 0,
            peers,
            seeds,
            eta: (down > 0).then(|| Duration::from_secs(((size as f64 * (1.0 - progress as f64)) / down as f64) as u64)),
            down_limit: 0,
            up_limit: 0,
            limit_reached: false,
        })
        .collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let scale: f32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let (w, h) = (1180.0f32, 600.0f32);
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

    // The settings page: one shot per section, alternating themes.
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
            // Start editing the first field.
            view.mouse_down(940.0, 52.0 + 64.0 + 33.0, MouseButton::Left, Modifiers::default(), false);
            view.mouse_up(940.0, 52.0 + 64.0 + 33.0);
            view.text_input("2048");
        }
        let path = out.join(format!("ferrite-settings-{section}.png"));
        canvas.snapshot(&view.scene(), scale, &path).expect("snapshot failed");
        println!("{}", path.display());
    }
}
