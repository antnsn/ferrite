//! End-to-end: one session seeds, another downloads over real TCP on localhost.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use ferrite_engine::{Session, SessionConfig, TorrentState, create_torrent};

fn config(dir: &Path, state: Option<&Path>) -> SessionConfig {
    let mut cfg = SessionConfig::new(dir);
    cfg.listen_port = 0;
    cfg.dht = false;
    cfg.state_dir = state.map(Path::to_path_buf);
    cfg
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut rng = fastrand::Rng::with_seed(n as u64);
    (0..n).map(|_| rng.u8(..)).collect()
}

async fn wait_for(session: &Session, hash: &[u8; 20], want: TorrentState) {
    for _ in 0..600 {
        if session.status(hash).unwrap().state == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {want:?}: {:?}", session.status(hash).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn single_file_transfer_and_resume() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    // Not a multiple of the piece or block size, to exercise the short tail.
    let data = random_bytes(1_300_007);
    std::fs::write(seed_dir.path().join("data.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("data.bin"), 65536, &[]).unwrap();

    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    assert!(seeder.add_torrent_bytes(&torrent, None).is_err(), "duplicate must be rejected");

    let leecher = Session::new(config(leech_dir.path(), Some(state_dir.path())), rt.clone()).unwrap();
    leecher.add_torrent_bytes(&torrent, None).unwrap();
    assert_eq!(leecher.status(&hash).unwrap().completed, 0);
    let addr: SocketAddr = ([127, 0, 0, 1], seeder.listen_port()).into();
    leecher.add_peer(&hash, addr).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;

    assert_eq!(std::fs::read(leech_dir.path().join("data.bin")).unwrap(), data);
    let st = leecher.status(&hash).unwrap();
    assert_eq!(st.completed, data.len() as u64);
    assert!(seeder.status(&hash).unwrap().uploaded >= data.len() as u64);

    // When it was added and when it finished are known, the latter within a
    // second of the last piece; complete data found on adding counts too.
    let mut times = (0, 0, 0);
    for _ in 0..40 {
        let (l, s) = (leecher.status(&hash).unwrap(), seeder.status(&hash).unwrap());
        times = (l.added_on, l.completed_on, s.completed_on);
        if times.1 > 0 && times.2 > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(times.0 > 0 && times.1 >= times.0 && times.2 > 0, "{times:?}");
    assert!(leecher.status(&hash).unwrap().last_activity >= times.0);

    // A new session over the same state dir restores the torrent as complete.
    leecher.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let restored = Session::new(config(leech_dir.path(), Some(state_dir.path())), rt).unwrap();
    wait_for(&restored, &hash, TorrentState::Seeding).await;
    assert_eq!(restored.torrents().len(), 1);
    let again = restored.status(&hash).unwrap();
    assert_eq!((again.added_on, again.completed_on), (times.0, times.1), "both dates survive a restart");

    restored.remove(&hash, true).unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(!leech_dir.path().join("data.bin").exists());
    let left: Vec<_> = std::fs::read_dir(state_dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "left in the state directory: {left:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_file_transfer_with_partial_data() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let root = seed_dir.path().join("album");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let a = random_bytes(200_000);
    let b = random_bytes(70_001);
    std::fs::write(root.join("a.bin"), &a).unwrap();
    std::fs::write(root.join("sub").join("b.bin"), &b).unwrap();
    std::fs::write(root.join("empty.txt"), b"").unwrap();
    let torrent = create_torrent(&root, 32768, &[]).unwrap();

    // The leecher already has the first file; only the rest should transfer.
    std::fs::create_dir_all(leech_dir.path().join("album")).unwrap();
    std::fs::write(leech_dir.path().join("album").join("a.bin"), &a).unwrap();

    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;

    let leecher = Session::new(config(leech_dir.path(), None), rt).unwrap();
    leecher.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&leecher, &hash, TorrentState::Downloading).await;
    assert!(leecher.status(&hash).unwrap().completed >= 196_608, "existing data should verify");

    // This time the seeder dials out to the leecher.
    let addr: SocketAddr = ([127, 0, 0, 1], leecher.listen_port()).into();
    seeder.add_peer(&hash, addr).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;

    let out = leech_dir.path().join("album");
    assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(out.join("sub").join("b.bin")).unwrap(), b);
    assert!(out.join("empty.txt").exists());
    assert!(leecher.status(&hash).unwrap().downloaded < 120_000, "verified data was re-downloaded");
}

/// Trackerless: the leecher only has a magnet link. It must find the seeder
/// through the DHT, fetch the metadata from it, then download the data.
#[tokio::test(flavor = "multi_thread")]
async fn magnet_via_dht() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let router_dir = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(400_123);
    std::fs::write(seed_dir.path().join("magnet.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("magnet.bin"), 32768, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();

    // A node with no torrents that the other two bootstrap from.
    let mut cfg = config(router_dir.path(), None);
    cfg.dht = true;
    cfg.dht_bootstrap = Vec::new();
    let router = Session::new(cfg, rt.clone()).unwrap();
    let bootstrap = vec![format!("127.0.0.1:{}", router.dht_port().unwrap())];

    let mut cfg = config(seed_dir.path(), None);
    cfg.dht = true;
    cfg.dht_bootstrap = bootstrap.clone();
    let seeder = Session::new(cfg, rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;

    let mut cfg = config(leech_dir.path(), Some(state_dir.path()));
    cfg.dht = true;
    cfg.dht_bootstrap = bootstrap;
    let leecher = Session::new(cfg, rt).unwrap();
    let uri = format!("magnet:?xt=urn:btih:{}&dn=pending+name", ferrite_engine::hex(&hash));
    assert_eq!(leecher.add_magnet(&uri, None).unwrap(), hash);
    let st = leecher.status(&hash).unwrap();
    assert_eq!((st.state, st.name.as_str()), (TorrentState::Metadata, "pending name"));
    assert!(leecher.add_magnet(&uri, None).is_err(), "duplicate must be rejected");

    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    assert_eq!(std::fs::read(leech_dir.path().join("magnet.bin")).unwrap(), data);
    assert_eq!(leecher.status(&hash).unwrap().name, "magnet.bin");
    assert!(leecher.dht_nodes().unwrap() >= 1);
    // The fetched metadata was persisted as a regular .torrent.
    let saved = state_dir.path().join(format!("{}.torrent", ferrite_engine::hex(&hash)));
    assert_eq!(ferrite_engine::Metainfo::from_bytes(&std::fs::read(saved).unwrap()).unwrap().info_hash, hash);
    assert!(!saved_magnet(state_dir.path()));
}

/// The same over IPv6 alone: the DHT nodes, the metadata and the data all
/// travel over the IPv6 loopback address.
#[tokio::test(flavor = "multi_thread")]
async fn magnet_via_ipv6_dht() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let router_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(300_077);
    std::fs::write(seed_dir.path().join("six.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("six.bin"), 32768, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();

    let mut cfg = config(router_dir.path(), None);
    cfg.dht = true;
    cfg.dht_bootstrap = Vec::new();
    let router = Session::new(cfg, rt.clone()).unwrap();
    // Only an IPv6 node to start from, so the IPv4 side stays empty.
    let bootstrap = vec![format!("[::1]:{}", router.dht_port().unwrap())];

    let mut cfg = config(seed_dir.path(), None);
    cfg.dht = true;
    cfg.dht_bootstrap = bootstrap.clone();
    let seeder = Session::new(cfg, rt.clone()).unwrap();
    let mut cfg = config(leech_dir.path(), None);
    cfg.dht = true;
    cfg.dht_bootstrap = bootstrap;
    let leecher = Session::new(cfg, rt).unwrap();
    if router.dht_nodes_v6().is_none() || seeder.dht_nodes_v6().is_none() || leecher.dht_nodes_v6().is_none() || !seeder.listens_v6() {
        eprintln!("skipped: no IPv6 here, or the port was taken on IPv6");
        return;
    }

    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    let uri = format!("magnet:?xt=urn:btih:{}", ferrite_engine::hex(&hash));
    leecher.add_magnet(&uri, None).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    assert_eq!(std::fs::read(leech_dir.path().join("six.bin")).unwrap(), data);
    assert!(leecher.dht_nodes_v6().unwrap() >= 1);
    assert_eq!(leecher.dht_nodes(), leecher.dht_nodes_v6(), "no IPv4 nodes were involved");
}

fn saved_magnet(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().any(|e| e.unwrap().path().extension().is_some_and(|x| x == "magnet"))
}

/// Live settings: add paused, a download limit that paces the transfer, and
/// a share ratio that stops the seeder.
#[tokio::test(flavor = "multi_thread")]
async fn settings_take_effect() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(600_000);
    std::fs::write(seed_dir.path().join("limited.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("limited.bin"), 32768, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();

    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;

    let mut cfg = config(leech_dir.path(), None);
    cfg.settings.start_paused = true;
    let leecher = Session::new(cfg, rt).unwrap();
    leecher.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&leecher, &hash, TorrentState::Paused).await;

    // 600 kB at 200 kB/s cannot finish in under ~2 s (minus the initial burst).
    let mut settings = leecher.settings();
    settings.download_limit = 200_000;
    // A program to run on completion; it leaves a marker file.
    settings.on_finished = Some(if cfg!(windows) {
        r#"cmd /C copy NUL "%D\finished-%C.txt""#.to_string()
    } else {
        r#"touch "%D/finished-%C.txt""#.to_string()
    });
    leecher.apply_settings(settings.clone());
    assert_eq!(leecher.settings(), settings);
    let started = std::time::Instant::now();
    leecher.resume(&hash).unwrap();
    leecher.add_peer(&hash, ([127, 0, 0, 1], seeder.listen_port()).into()).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    let secs = started.elapsed().as_secs_f64();
    assert!((1.8..15.0).contains(&secs), "limited transfer took {secs:.2}s");
    assert_eq!(std::fs::read(leech_dir.path().join("limited.bin")).unwrap(), data);
    let marker = leech_dir.path().join("finished-1.txt");
    for _ in 0..100 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(marker.exists(), "the on-finished program did not run");

    // The seeder has uploaded the whole torrent once, so a ratio limit of
    // 1.0 switched on now stops it.
    let mut settings = seeder.settings();
    settings.ratio_limit = Some(1.0);
    seeder.apply_settings(settings);
    wait_for(&seeder, &hash, TorrentState::Paused).await;
}

/// Only selected files are downloaded; selecting the rest later resumes
/// the download, and the choice survives a restart.
#[tokio::test(flavor = "multi_thread")]
async fn file_selection() {
    use ferrite_engine::AddOptions;
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let root = seed_dir.path().join("pack");
    std::fs::create_dir_all(&root).unwrap();
    let (first, second, third) = (random_bytes(300_000), random_bytes(400_000), random_bytes(150_000));
    std::fs::write(root.join("1-first.bin"), &first).unwrap();
    std::fs::write(root.join("2-second.bin"), &second).unwrap();
    std::fs::write(root.join("3-third.bin"), &third).unwrap();
    let torrent = create_torrent(&root, 32768, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();

    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    let seed_addr: SocketAddr = ([127, 0, 0, 1], seeder.listen_port()).into();

    // Skip the big middle file.
    let leecher = Session::new(config(leech_dir.path(), Some(state_dir.path())), rt.clone()).unwrap();
    let options = AddOptions { skip: vec![false, true, false], ..AddOptions::default() };
    leecher.add_torrent_with(&torrent, options).unwrap();
    let files = leecher.files(&hash).unwrap();
    assert_eq!(files.iter().map(|f| (f.length, f.skipped)).collect::<Vec<_>>(), [(300_000, false), (400_000, true), (150_000, false)]);
    leecher.add_peer(&hash, seed_addr).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;

    let out = leech_dir.path().join("pack");
    assert_eq!(std::fs::read(out.join("1-first.bin")).unwrap(), first);
    assert_eq!(std::fs::read(out.join("3-third.bin")).unwrap(), third);
    let st = leecher.status(&hash).unwrap();
    assert_eq!(st.completed, st.total_size);
    // Whole pieces only: the two wanted files plus at most the pieces they share with the skipped one.
    assert!((450_000..=450_000 + 2 * 32768).contains(&st.total_size), "selected size {}", st.total_size);
    assert!(st.downloaded < 600_000, "skipped file was downloaded: {}", st.downloaded);

    // The selection is part of the resume data.
    leecher.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let leecher = Session::new(config(leech_dir.path(), Some(state_dir.path())), rt).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    assert!(leecher.files(&hash).unwrap()[1].skipped);

    // Select everything: the torrent goes back to downloading and completes.
    leecher.set_skipped(&hash, &[false, false, false]).unwrap();
    assert_eq!(leecher.status(&hash).unwrap().state, TorrentState::Downloading);
    leecher.add_peer(&hash, seed_addr).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    assert_eq!(std::fs::read(out.join("2-second.bin")).unwrap(), second);
    assert_eq!(leecher.status(&hash).unwrap().total_size, 850_000);
}

/// A paused magnet link is still paused after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn paused_magnet_stays_paused() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Handle::current();
    let uri = "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=later";

    let session = Session::new(config(dir.path(), Some(state_dir.path())), rt.clone()).unwrap();
    let hash = session.add_magnet(uri, None).unwrap();
    session.pause(&hash).unwrap();
    session.shutdown();
    drop(session);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let session = Session::new(config(dir.path(), Some(state_dir.path())), rt).unwrap();
    let st = session.status(&hash).unwrap();
    assert_eq!((st.state, st.name.as_str()), (TorrentState::Paused, "later"));
    session.resume(&hash).unwrap();
    assert_eq!(session.status(&hash).unwrap().state, TorrentState::Metadata);
}

/// A paused torrent is still paused after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn paused_torrent_stays_paused() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("data.bin"), random_bytes(200_003)).unwrap();
    let torrent = create_torrent(&dir.path().join("data.bin"), 65536, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();

    let session = Session::new(config(dir.path(), Some(state_dir.path())), rt.clone()).unwrap();
    let hash = session.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&session, &hash, TorrentState::Seeding).await;
    session.pause(&hash).unwrap();
    wait_for(&session, &hash, TorrentState::Paused).await;
    session.shutdown();
    drop(session);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let session = Session::new(config(dir.path(), Some(state_dir.path())), rt).unwrap();
    assert_eq!(session.status(&hash).unwrap().state, TorrentState::Paused);
}

/// Queueing: only `max_active_downloads` torrents run, in queue order;
/// pausing or reordering hands the slot on, and the order survives a restart.
#[tokio::test(flavor = "multi_thread")]
async fn queue_limits_active_downloads() {
    use ferrite_engine::QueueMove;
    let src = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Handle::current();
    let torrents: Vec<Vec<u8>> = (0..3)
        .map(|i| {
            let path = src.path().join(format!("q{i}.bin"));
            std::fs::write(&path, random_bytes(50_000 + i)).unwrap();
            create_torrent(&path, 32768, &[]).unwrap()
        })
        .collect();
    // One torrent whose data is already in place: a seed, not a download.
    std::fs::copy(src.path().join("q2.bin"), dir.path().join("q2.bin")).unwrap();

    let mut cfg = config(dir.path(), Some(state_dir.path()));
    cfg.settings.queueing = true;
    cfg.settings.max_active_downloads = 1;
    let session = Session::new(cfg.clone(), rt.clone()).unwrap();
    let h: Vec<_> = torrents.iter().map(|t| session.add_torrent_bytes(t, None).unwrap()).collect();
    let states = |s: &Session| h.iter().map(|x| s.status(x).unwrap().state).collect::<Vec<_>>();

    use TorrentState::{Downloading, Paused, Queued, Seeding};
    wait_for(&session, &h[2], Seeding).await;
    assert_eq!(states(&session), [Downloading, Queued, Seeding]);

    session.pause(&h[0]).unwrap();
    assert_eq!(states(&session), [Paused, Downloading, Seeding]);
    session.resume(&h[0]).unwrap();
    assert_eq!(states(&session), [Downloading, Queued, Seeding], "the first in line takes the slot back");

    session.move_in_queue(&h[1], QueueMove::Top).unwrap();
    assert_eq!(states(&session), [Queued, Downloading, Seeding]);

    // Lifting the limit starts everything; a limit on seeds queues those.
    let mut s = session.settings();
    s.max_active_downloads = 0;
    s.max_active_torrents = 2;
    session.apply_settings(s);
    assert_eq!(states(&session), [Downloading, Downloading, Queued], "downloads come before seeds");

    session.shutdown();
    drop(session);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let session = Session::new(cfg, rt).unwrap();
    let order: Vec<_> = session.torrents().iter().map(|t| t.info_hash).collect();
    assert_eq!(order, [h[1], h[0], h[2]]);
    wait_for(&session, &h[2], Seeding).await;
    assert_eq!(states(&session), [Queued, Downloading, Seeding], "queued is not persisted as paused");
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting until {what}");
}

/// Moving a torrent's files, checking them again, and trusting data
/// without a check.
#[tokio::test(flavor = "multi_thread")]
async fn move_recheck_and_skip_check() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let taken = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let root = first.path().join("album");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let a = random_bytes(200_000);
    let b = random_bytes(70_001);
    std::fs::write(root.join("a.bin"), &a).unwrap();
    std::fs::write(root.join("sub").join("b.bin"), &b).unwrap();
    let torrent = create_torrent(&root, 32768, &[]).unwrap();

    let rt = tokio::runtime::Handle::current();
    let session = Session::new(config(first.path(), Some(state_dir.path())), rt.clone()).unwrap();
    let hash = session.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&session, &hash, TorrentState::Seeding).await;
    session.set_rate_limits(&hash, 1000, 2000).unwrap();

    // Move: the files follow, the old folder is tidied away, limits survive.
    session.set_location(&hash, second.path().to_path_buf()).unwrap();
    assert_eq!(session.status(&hash).unwrap().state, TorrentState::Moving);
    wait_until("the move is done", || {
        let st = session.status(&hash).unwrap();
        st.state == TorrentState::Seeding && st.save_dir == second.path()
    })
    .await;
    let moved = second.path().join("album");
    assert_eq!(std::fs::read(moved.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(moved.join("sub").join("b.bin")).unwrap(), b);
    assert!(!root.exists(), "the old folder should be gone");
    let st = session.status(&hash).unwrap();
    assert_eq!((st.down_limit, st.up_limit), (1000, 2000));

    // A move that would overwrite something is refused and changes nothing.
    std::fs::create_dir_all(taken.path().join("album").join("sub")).unwrap();
    std::fs::write(taken.path().join("album").join("sub").join("b.bin"), b"mine").unwrap();
    session.set_location(&hash, taken.path().to_path_buf()).unwrap();
    wait_for(&session, &hash, TorrentState::Error).await;
    assert_eq!(session.status(&hash).unwrap().save_dir, second.path());
    assert_eq!(std::fs::read(moved.join("a.bin")).unwrap(), a);
    assert!(!taken.path().join("album").join("a.bin").exists());
    assert_eq!(std::fs::read(taken.path().join("album").join("sub").join("b.bin")).unwrap(), b"mine");
    session.resume(&hash).unwrap();
    wait_for(&session, &hash, TorrentState::Seeding).await;

    // Recheck notices damage, and notices the repair.
    std::fs::write(moved.join("sub").join("b.bin"), vec![0u8; b.len()]).unwrap();
    session.recheck(&hash).unwrap();
    wait_for(&session, &hash, TorrentState::Downloading).await;
    let st = session.status(&hash).unwrap();
    assert!(st.completed < st.total_size && st.completed >= 163_840, "{st:?}");
    std::fs::write(moved.join("sub").join("b.bin"), &b).unwrap();
    session.recheck(&hash).unwrap();
    wait_for(&session, &hash, TorrentState::Seeding).await;

    // The new location is what a restart comes back to.
    session.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let restored = Session::new(config(first.path(), Some(state_dir.path())), rt.clone()).unwrap();
    wait_for(&restored, &hash, TorrentState::Seeding).await;
    assert_eq!(restored.status(&hash).unwrap().save_dir, second.path());
    restored.shutdown();

    // Skipping the check trusts the folder, whatever is in it.
    let empty = tempfile::tempdir().unwrap();
    let trusting = Session::new(config(empty.path(), None), rt).unwrap();
    let options = ferrite_engine::AddOptions { skip_check: true, ..Default::default() };
    trusting.add_torrent_with(&torrent, options).unwrap();
    let st = trusting.status(&hash).unwrap();
    assert_eq!((st.state, st.progress), (TorrentState::Seeding, 1.0));
}

/// A torrent's own speed limit holds it back.
#[tokio::test(flavor = "multi_thread")]
async fn per_torrent_speed_limit() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(600_011);
    std::fs::write(seed_dir.path().join("slow.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("slow.bin"), 32768, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;

    let leecher = Session::new(config(leech_dir.path(), None), rt).unwrap();
    let options = ferrite_engine::AddOptions { paused: Some(true), ..Default::default() };
    leecher.add_torrent_with(&torrent, options).unwrap();
    leecher.set_rate_limits(&hash, 200_000, 0).unwrap();
    let start = std::time::Instant::now();
    leecher.resume(&hash).unwrap();
    leecher.add_peer(&hash, ([127, 0, 0, 1], seeder.listen_port()).into()).unwrap();
    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    // 600 kB at 200 kB/s is three seconds; unlimited it takes a fraction of one.
    assert!(start.elapsed() > Duration::from_millis(1800), "took {:?}", start.elapsed());
    assert_eq!(std::fs::read(leech_dir.path().join("slow.bin")).unwrap(), data);
}

/// A blocked address is refused in both directions, and a peer that is
/// already connected is dropped when its address becomes blocked.
#[tokio::test(flavor = "multi_thread")]
async fn ip_filter_refuses_peers() {
    use ferrite_engine::IpFilter;
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    std::fs::write(seed_dir.path().join("data.bin"), random_bytes(900_001)).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("data.bin"), 65536, &[]).unwrap();

    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    let leecher = Session::new(config(leech_dir.path(), None), rt).unwrap();
    leecher.add_torrent_bytes(&torrent, None).unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], seeder.listen_port()).into();
    let (loopback, _) = IpFilter::parse("local:127.0.0.0-127.255.255.255\n");

    // Incoming: the seeder hangs up before the handshake.
    seeder.set_ip_filter(loopback.clone());
    assert_eq!(seeder.ip_filter_stats(), (1, 0));
    leecher.add_peer(&hash, addr).unwrap();
    wait_until("the seeder refuses the connection", || seeder.ip_filter_stats().1 >= 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(leecher.status(&hash).unwrap().completed, 0);
    assert_eq!(seeder.connections(), 0);
    seeder.set_ip_filter(IpFilter::new());

    // Outgoing: the leecher never dials.
    leecher.set_ip_filter(loopback.clone());
    wait_until("the leecher refuses to dial", || {
        let _ = leecher.add_peer(&hash, addr);
        leecher.ip_filter_stats().1 >= 1
    })
    .await;
    assert_eq!(seeder.connections(), 0);
    leecher.set_ip_filter(IpFilter::new());

    // An established connection ends when its address is blocked. Slow the
    // transfer down so it is still running by then.
    let mut slow = leecher.settings();
    slow.download_limit = 64 * 1024;
    leecher.apply_settings(slow.clone());
    wait_until("the peers connect", || {
        let _ = leecher.add_peer(&hash, addr);
        seeder.connections() == 1
    })
    .await;
    seeder.set_ip_filter(loopback);
    wait_until("the seeder drops the peer", || seeder.connections() == 0).await;
    assert_ne!(leecher.status(&hash).unwrap().state, TorrentState::Seeding);

    // With the filter lifted the download completes.
    seeder.set_ip_filter(IpFilter::new());
    slow.download_limit = 0;
    leecher.apply_settings(slow);
    wait_until("the download completes", || {
        let _ = leecher.add_peer(&hash, addr);
        leecher.status(&hash).unwrap().state == TorrentState::Seeding
    })
    .await;
}

/// Every pairing of encryption settings either transfers or, where one
/// side requires what the other refuses, does not connect at all.
#[tokio::test(flavor = "multi_thread")]
async fn protocol_encryption() {
    use ferrite_engine::Encryption::{Allow, Disable, Require};
    let seed_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(600_001);
    std::fs::write(seed_dir.path().join("data.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("data.bin"), 65536, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    let addr: SocketAddr = ([127, 0, 0, 1], seeder.listen_port()).into();

    for (seeding, leeching, works) in [
        (Allow, Allow, true),
        (Allow, Require, true),
        (Require, Allow, true),
        (Require, Require, true),
        (Allow, Disable, true),
        (Disable, Allow, true), // falls back to a plain connection
        (Disable, Disable, true),
        (Require, Disable, false),
        (Disable, Require, false),
    ] {
        let mut s = seeder.settings();
        s.encryption = seeding;
        seeder.apply_settings(s);
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path(), None);
        cfg.settings.encryption = leeching;
        let leecher = Session::new(cfg, rt.clone()).unwrap();
        leecher.add_torrent_bytes(&torrent, None).unwrap();
        if works {
            leecher.add_peer(&hash, addr).unwrap();
            wait_for(&leecher, &hash, TorrentState::Seeding).await;
            assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), data, "{seeding:?} -> {leeching:?}");
        } else {
            for _ in 0..8 {
                let _ = leecher.add_peer(&hash, addr);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(leecher.status(&hash).unwrap().completed, 0, "{seeding:?} -> {leeching:?}");
            assert_eq!(seeder.connections(), 0);
        }
        leecher.shutdown();
    }
}

/// Peers connect over µTP where the settings ask for it, with or without
/// encryption on top, and not at all where one side takes only TCP and the
/// other only µTP.
#[tokio::test(flavor = "multi_thread")]
async fn utp_transport() {
    use ferrite_engine::Encryption::{Allow, Require};
    use ferrite_engine::Transport::{Both, Tcp, Utp};
    let seed_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(3_000_001);
    std::fs::write(seed_dir.path().join("data.bin"), &data).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("data.bin"), 65536, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    let addr: SocketAddr = ([127, 0, 0, 1], seeder.listen_port()).into();

    for (seeding, leeching, encryption, works) in [
        (Both, Utp, Allow, true),
        (Both, Utp, Require, true),
        (Utp, Utp, Allow, true),
        // TCP is turned away, and µTP is tried next.
        (Utp, Both, Allow, true),
        (Tcp, Both, Allow, true),
        (Tcp, Utp, Allow, false),
        (Utp, Tcp, Allow, false),
    ] {
        let mut s = seeder.settings();
        (s.transport, s.encryption) = (seeding, encryption);
        seeder.apply_settings(s);
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path(), None);
        (cfg.settings.transport, cfg.settings.encryption) = (leeching, encryption);
        let leecher = Session::new(cfg, rt.clone()).unwrap();
        leecher.add_torrent_bytes(&torrent, None).unwrap();
        if works {
            // Offer the seeder until the download is done, as a tracker's
            // next announce would. A single attempt can be lost: the seeder
            // may not have switched transports yet, and an address that
            // failed is forgotten rather than tried again. A pairing that
            // cannot connect at all still times out below.
            for _ in 0..600 {
                if leecher.status(&hash).unwrap().state == TorrentState::Seeding {
                    break;
                }
                leecher.add_peer(&hash, addr).unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Shown only if the wait below gives up: which pairing it was.
            eprintln!("{seeding:?} -> {leeching:?} ({encryption:?}): seeder has {} connections, {:?}", seeder.connections(), seeder.status(&hash).unwrap());
            wait_for(&leecher, &hash, TorrentState::Seeding).await;
            assert!(std::fs::read(dir.path().join("data.bin")).unwrap() == data, "{seeding:?} -> {leeching:?}");
        } else {
            for _ in 0..8 {
                let _ = leecher.add_peer(&hash, addr);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(leecher.status(&hash).unwrap().completed, 0, "{seeding:?} -> {leeching:?}");
            assert_eq!(seeder.connections(), 0);
        }
        leecher.shutdown();
    }
}

/// A stand-in proxy speaking SOCKS5 and HTTP (CONNECT, and plain requests
/// with an absolute URL). Records the port of everything it connects to.
/// `auth` is (user, password, base64 of "user:password").
async fn fake_proxy(auth: Option<(&'static str, &'static str, &'static str)>) -> (SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<u16>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn handshake(c: &mut TcpStream, auth: Option<(&str, &str, &str)>) -> Option<(TcpStream, Vec<u8>)> {
        let first = c.read_u8().await.ok()?;
        if first == 5 {
            let mut methods = vec![0; c.read_u8().await.ok()? as usize];
            c.read_exact(&mut methods).await.ok()?;
            if let Some((user, password, _)) = auth {
                if !methods.contains(&2) {
                    c.write_all(&[5, 0xff]).await.ok()?;
                    return None;
                }
                c.write_all(&[5, 2]).await.ok()?;
                let mut head = [0u8; 2];
                c.read_exact(&mut head).await.ok()?;
                let mut got_user = vec![0; head[1] as usize];
                c.read_exact(&mut got_user).await.ok()?;
                let mut got_password = vec![0; c.read_u8().await.ok()? as usize];
                c.read_exact(&mut got_password).await.ok()?;
                let ok = got_user == user.as_bytes() && got_password == password.as_bytes();
                c.write_all(&[1, if ok { 0 } else { 1 }]).await.ok()?;
                if !ok {
                    return None;
                }
            } else {
                c.write_all(&[5, 0]).await.ok()?;
            }
            let mut head = [0u8; 4];
            c.read_exact(&mut head).await.ok()?;
            let host = match head[3] {
                1 => {
                    let mut ip = [0u8; 4];
                    c.read_exact(&mut ip).await.ok()?;
                    std::net::Ipv4Addr::from(ip).to_string()
                }
                3 => {
                    let mut name = vec![0; c.read_u8().await.ok()? as usize];
                    c.read_exact(&mut name).await.ok()?;
                    String::from_utf8(name).ok()?
                }
                _ => return None,
            };
            let port = c.read_u16().await.ok()?;
            let upstream = TcpStream::connect((host.as_str(), port)).await.ok()?;
            c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
            return Some((upstream, Vec::new()));
        }
        let mut head = vec![first];
        while !head.ends_with(b"\r\n\r\n") {
            head.push(c.read_u8().await.ok()?);
        }
        let text = String::from_utf8_lossy(&head).to_string();
        if let Some((_, _, basic)) = auth {
            if !text.contains(&format!("Basic {basic}\r\n")) {
                c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.ok()?;
                return None;
            }
        }
        let mut parts = text.lines().next()?.split_whitespace();
        let (method, target) = (parts.next()?, parts.next()?);
        if method == "CONNECT" {
            let upstream = TcpStream::connect(target).await.ok()?;
            c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.ok()?;
            Some((upstream, Vec::new()))
        } else {
            let host = target.strip_prefix("http://")?.split('/').next()?;
            Some((TcpStream::connect(host).await.ok()?, head))
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let targets = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = targets.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else { return };
            let seen = seen.clone();
            tokio::spawn(async move {
                let Some((mut upstream, pending)) = handshake(&mut client, auth).await else { return };
                seen.lock().unwrap().push(upstream.peer_addr().unwrap().port());
                if upstream.write_all(&pending).await.is_ok() {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            });
        }
    });
    (addr, targets)
}

/// A stand-in HTTP tracker that hands out one peer.
async fn fake_tracker(peer: SocketAddr) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let SocketAddr::V4(peer) = peer else { panic!("an IPv4 peer") };
    let mut body = b"d8:intervali1800e5:peers6:".to_vec();
    body.extend_from_slice(&peer.ip().octets());
    body.extend_from_slice(&peer.port().to_be_bytes());
    body.push(b'e');
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = listener.accept().await else { return };
            let body = body.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(b) = c.read_u8().await else { return };
                    head.push(b);
                }
                let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                reply.extend_from_slice(&body);
                let _ = c.write_all(&reply).await;
            });
        }
    });
    addr
}

/// Trackers and peers are reached through a proxy, SOCKS5 and HTTP alike,
/// and with "only through the proxy" nobody gets in around it.
#[tokio::test(flavor = "multi_thread")]
async fn through_a_proxy() {
    use ferrite_engine::{Proxy, ProxyKind};
    let seed_dir = tempfile::tempdir().unwrap();
    let data = random_bytes(700_001);
    std::fs::write(seed_dir.path().join("data.bin"), &data).unwrap();

    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let seeder_addr: SocketAddr = ([127, 0, 0, 1], seeder.listen_port()).into();
    let tracker = fake_tracker(seeder_addr).await;
    let torrent = create_torrent(&seed_dir.path().join("data.bin"), 65536, &[format!("http://{tracker}/announce")]).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;

    let mut sessions = Vec::new();
    for kind in [ProxyKind::Socks5, ProxyKind::Http] {
        for auth in [None, Some(("me", "p w:1", "bWU6cCB3OjE="))] {
            let (proxy, targets) = fake_proxy(auth).await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config(dir.path(), None);
            cfg.settings.proxy = Some(Proxy {
                kind,
                host: "127.0.0.1".into(),
                port: proxy.port(),
                auth: auth.map(|(user, password, _)| (user.to_string(), password.to_string())),
            });
            cfg.settings.proxy_only = true;
            let leecher = Session::new(cfg, rt.clone()).unwrap();
            // No peer is given: the tracker, asked through the proxy, names the seeder.
            leecher.add_torrent_bytes(&torrent, None).unwrap();
            wait_for(&leecher, &hash, TorrentState::Seeding).await;
            assert_eq!(std::fs::read(dir.path().join("data.bin")).unwrap(), data);
            let targets = targets.lock().unwrap().clone();
            assert!(targets.contains(&tracker.port()), "{kind:?} {auth:?}: the tracker was asked through the proxy: {targets:?}");
            assert!(targets.contains(&seeder_addr.port()), "{kind:?} {auth:?}: the peer was reached through the proxy: {targets:?}");
            sessions.push((leecher, dir));
        }
    }

    // Nobody connects to a session that only uses its proxy...
    let (hidden, _dir) = &sessions[0];
    let hidden_addr: SocketAddr = ([127, 0, 0, 1], hidden.listen_port()).into();
    let other_dir = tempfile::tempdir().unwrap();
    // This one has a dead proxy for its tracker, so it never learns of the
    // seeder, and reaches peers directly.
    let mut cfg = config(other_dir.path(), None);
    cfg.settings.proxy = Some(Proxy { kind: ProxyKind::Socks5, host: "127.0.0.1".into(), port: 9, auth: None });
    cfg.settings.proxy_peers = false;
    let other = Session::new(cfg, rt).unwrap();
    other.add_torrent_bytes(&torrent, None).unwrap();
    for _ in 0..10 {
        let _ = other.add_peer(&hash, hidden_addr);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(other.status(&hash).unwrap().completed, 0);
    assert_eq!(hidden.connections(), 0);

    // ...until it is allowed to take direct connections again.
    let mut open = hidden.settings();
    open.proxy_only = false;
    hidden.apply_settings(open);
    wait_until("the download completes directly", || {
        let _ = other.add_peer(&hash, hidden_addr);
        other.status(&hash).unwrap().state == TorrentState::Seeding
    })
    .await;
}

/// A stand-in HTTP tracker that gives every announce the same answer.
async fn tracker_answering(status: &'static str, body: &'static [u8]) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(b) = c.read_u8().await else { return };
                    head.push(b);
                }
                let mut reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                reply.extend_from_slice(body);
                let _ = c.write_all(&reply).await;
            });
        }
    });
    addr
}

/// What each tracker said is there to read: a seeding torrent that nobody
/// finds is usually a tracker saying no, and it says why.
#[tokio::test(flavor = "multi_thread")]
async fn tracker_status_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("data.bin"), random_bytes(100_000)).unwrap();
    let working = tracker_answering("200 OK", b"d8:completei4e10:incompletei2e8:intervali900e5:peers6:\x7f\x00\x00\x01\x1a\xe1e").await;
    let refusing = tracker_answering("200 OK", b"d14:failure reason25:Your client is not listede").await;
    let forbidden = tracker_answering("403 Forbidden", b"<html>no</html>").await;
    let trackers = [
        format!("http://{working}/secret-passkey/announce"),
        format!("http://{refusing}/announce"),
        format!("http://{forbidden}/announce"),
        "http://127.0.0.1:9/announce".to_string(),
    ];
    let torrent = create_torrent(&dir.path().join("data.bin"), 65536, &trackers).unwrap();

    let session = Session::new(config(dir.path(), None), tokio::runtime::Handle::current()).unwrap();
    let hash = session.add_torrent_bytes(&torrent, None).unwrap();
    assert!(session.trackers(&hash).unwrap().iter().all(|t| t.state == "waiting" && t.last_announce.is_none()));
    wait_for(&session, &hash, TorrentState::Seeding).await;
    wait_until("every tracker to answer or fail", || session.trackers(&hash).unwrap().iter().all(|t| t.state != "waiting")).await;

    let status = session.trackers(&hash).unwrap();
    assert_eq!(status.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(), trackers.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(status.iter().all(|t| t.last_announce.is_some() && t.next_announce > t.last_announce));
    let [ok, refused, http, dead] = &status[..] else { panic!("four trackers") };
    assert_eq!((ok.state, &ok.error, ok.peers, ok.seeders, ok.leechers), ("working", &None, 1, Some(4), Some(2)));
    assert_eq!((refused.state, refused.error.as_deref()), ("error", Some("Your client is not listed")));
    assert_eq!((http.state, http.error.as_deref()), ("error", Some("the tracker answered HTTP 403 Forbidden")));
    let why = dead.error.as_deref().unwrap();
    assert!(dead.state == "error" && !why.contains("announce") && !why.contains("127.0.0.1:9/"), "no URL in the message: {why}");
    session.shutdown();
}

/// The peer list says who is at the other end and how the transfer with
/// each is going, and every file knows how much of it has arrived.
#[tokio::test(flavor = "multi_thread")]
async fn peers_and_file_progress_are_reported() {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(seed_dir.path().join("set")).unwrap();
    std::fs::write(seed_dir.path().join("set/a.bin"), random_bytes(300_000)).unwrap();
    std::fs::write(seed_dir.path().join("set/b.bin"), random_bytes(500_000)).unwrap();
    let torrent = create_torrent(&seed_dir.path().join("set"), 32768, &[]).unwrap();
    let rt = tokio::runtime::Handle::current();
    let seeder = Session::new(config(seed_dir.path(), None), rt.clone()).unwrap();
    let hash = seeder.add_torrent_bytes(&torrent, None).unwrap();
    wait_for(&seeder, &hash, TorrentState::Seeding).await;
    assert!(seeder.files(&hash).unwrap().iter().all(|f| f.completed == f.length), "a seed has every file whole");

    let leecher = Session::new(config(leech_dir.path(), None), rt).unwrap();
    let options = ferrite_engine::AddOptions { paused: Some(true), ..Default::default() };
    leecher.add_torrent_with(&torrent, options).unwrap();
    assert!(leecher.peers(&hash).unwrap().is_empty());
    assert!(leecher.files(&hash).unwrap().iter().all(|f| f.completed == 0));
    leecher.set_rate_limits(&hash, 200_000, 0).unwrap();
    leecher.resume(&hash).unwrap();
    leecher.add_peer(&hash, ([127, 0, 0, 1], seeder.listen_port()).into()).unwrap();

    // Part of the way through: one peer each, seen from both ends.
    wait_until("the download to be under way", || {
        leecher.peers(&hash).unwrap().first().is_some_and(|p| p.downloaded > 100_000 && p.down_rate > 0)
            && seeder.peers(&hash).unwrap().first().is_some_and(|p| p.uploaded > 100_000 && p.progress > 0.0)
    })
    .await;
    let ours = &leecher.peers(&hash).unwrap()[0];
    assert!(ours.client.starts_with("Ferrite "), "{}", ours.client);
    assert_eq!((ours.addr.port(), ours.outgoing, ours.progress), (seeder.listen_port(), true, 1.0));
    let theirs = &seeder.peers(&hash).unwrap()[0];
    assert!(theirs.client.starts_with("Ferrite ") && !theirs.outgoing && theirs.progress < 1.0 && theirs.downloaded == 0);
    let files = leecher.files(&hash).unwrap();
    let got: u64 = files.iter().map(|f| f.completed).sum();
    assert!(got > 0 && got < 800_000 && files.iter().all(|f| f.completed <= f.length), "{files:?}");

    wait_for(&leecher, &hash, TorrentState::Seeding).await;
    assert!(leecher.files(&hash).unwrap().iter().all(|f| f.completed == f.length));
}
