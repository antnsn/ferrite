//! Headless frontend: download torrents or create `.torrent` files.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use ferrite_engine::{Session, SessionConfig, TorrentState, create_torrent};

const USAGE: &str = "\
usage:
  ferrite-cli <file.torrent | magnet link>... [--dir <save dir>] [--port <n>] [--seed]
  ferrite-cli probe <file.torrent>
  ferrite-cli bench [size in MiB]            loopback throughput test
  ferrite-cli create <file or dir> -o <out.torrent> [--tracker <url>]... [--piece-kib <n>]

control the running Ferrite app (output is JSON):
  ferrite-cli ctl <method> [name=value ...]   e.g. ctl status
                                                  ctl torrents.list state=downloading
                                                  ctl torrents.add source=<magnet link or .torrent path>
                                                  ctl torrents.pause all=true
                                                  ctl settings.set key=speed.download_limit value=2048
                                             (a single JSON object works too)
  ferrite-cli mcp                            Model Context Protocol server on stdio, for AI agents
                                             (register with: claude mcp add ferrite -- ferrite-cli mcp)

control a Ferrite on another machine, through its web interface (ctl and mcp):
  ferrite-cli --url <host:port or URL> ctl status
                                             or set FERRITE_URL. The web password comes from
                                             FERRITE_PASSWORD or --password-file <file>; without
                                             either you are asked for it. A .torrent path given to
                                             torrents.add is read here and sent over.";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let target = match Target::take(&mut args) {
        Ok(target) => target,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = match args.first().map(String::as_str) {
        None | Some("-h") | Some("--help") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("create") => create(&args[1..]),
        Some("probe") => probe(&args[1..]),
        Some("bench") => bench(&args[1..]),
        Some("ctl") => ctl(&args[1..], &target),
        Some("upnp") => upnp(),
        Some("mcp") => target.caller().and_then(|call| ferrite_api::mcp::run_stdio_with(&*call).map_err(|e| e.to_string())),
        Some(_) => download(&args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Which Ferrite `ctl` and `mcp` talk to: the one on this machine, through
/// its control port, or one elsewhere, through its web interface.
struct Target {
    url: Option<String>,
    password_file: Option<PathBuf>,
}

type Caller = Box<dyn Fn(&str, &serde_json::Value) -> Result<serde_json::Value, String>>;

impl Target {
    /// Take `--url` and `--password-file` out of the arguments, wherever they are.
    fn take(args: &mut Vec<String>) -> Result<Target, String> {
        let mut take = |flag: &str| -> Result<Option<String>, String> {
            let Some(i) = args.iter().position(|a| a == flag) else { return Ok(None) };
            if i + 1 >= args.len() {
                return Err(format!("{flag} needs a value"));
            }
            args.remove(i);
            Ok(Some(args.remove(i)))
        };
        let url = take("--url")?.or_else(|| std::env::var("FERRITE_URL").ok()).filter(|u| !u.trim().is_empty());
        Ok(Target { url, password_file: take("--password-file")?.map(PathBuf::from) })
    }

    fn caller(&self) -> Result<Caller, String> {
        let Some(url) = &self.url else {
            let state_dir = ferrite_config::Paths::detect().state_dir;
            return Ok(Box::new(move |method, params| ferrite_api::server::request(&state_dir, method, params)));
        };
        let password = match (&self.password_file, std::env::var("FERRITE_PASSWORD")) {
            (Some(file), _) => std::fs::read_to_string(file)
                .map(|text| text.lines().next().unwrap_or("").to_string())
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?,
            (None, Ok(password)) => password,
            (None, Err(_)) => ask_password(url)?,
        };
        let remote = ferrite_api::remote::Remote::new(url, password)?;
        Ok(Box::new(move |method, params| remote.request(method, params)))
    }
}

/// Ask on the terminal. Not for `mcp`, whose stdin belongs to the client.
fn ask_password(url: &str) -> Result<String, String> {
    use std::io::{IsTerminal, Write};
    const HOW: &str = "set FERRITE_PASSWORD or give --password-file <file>";
    if !std::io::stdin().is_terminal() {
        return Err(format!("the web password of {url} is needed: {HOW}"));
    }
    eprint!("Web password for {url} (shown as you type; {HOW} to avoid that): ");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Call one remote-control method on the running app and print the result.
fn ctl(args: &[String], target: &Target) -> Result<(), String> {
    let method = args.first().ok_or(USAGE)?;
    // Parameters are either one JSON object or name=value pairs, which are
    // easier to type in shells that mangle quotes.
    let params = match args.get(1) {
        None => serde_json::Value::Null,
        Some(text) if text.trim_start().starts_with('{') => {
            serde_json::from_str(text).map_err(|e| format!("params are not valid JSON: {e}"))?
        }
        Some(_) => {
            let mut object = serde_json::Map::new();
            for pair in &args[1..] {
                let (name, value) = pair.split_once('=').ok_or_else(|| format!("expected name=value, got '{pair}'"))?;
                let value = match value {
                    "true" => true.into(),
                    "false" => false.into(),
                    // A list, for the methods that take one: tags='["a","b"]'.
                    v if v.starts_with('[') => serde_json::from_str(v).unwrap_or_else(|_| v.into()),
                    // Only setting values are numeric; hashes may look like numbers.
                    v if name == "value" => v.parse::<i64>().map_or_else(|_| v.into(), serde_json::Value::from),
                    v => v.into(),
                };
                object.insert(name.to_string(), value);
            }
            object.into()
        }
    };
    let result = target.caller()?(method, &params)?;
    println!("{}", serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?);
    Ok(())
}

fn value(args: &[String], i: &mut usize) -> Result<String, String> {
    *i += 1;
    args.get(*i).cloned().ok_or_else(|| format!("{} needs a value", args[*i - 1]))
}

fn create(args: &[String]) -> Result<(), String> {
    let (mut src, mut out, mut trackers, mut piece_kib) = (None, None, Vec::new(), 256u32);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => out = Some(PathBuf::from(value(args, &mut i)?)),
            "--tracker" => trackers.push(value(args, &mut i)?),
            "--piece-kib" => {
                piece_kib = value(args, &mut i)?.parse().map_err(|_| "bad --piece-kib")?;
                if piece_kib == 0 || piece_kib > 65536 {
                    return Err("--piece-kib must be between 1 and 65536".into());
                }
            }
            other => src = Some(PathBuf::from(other)),
        }
        i += 1;
    }
    let (src, out) = src.zip(out).ok_or(USAGE)?;
    let bytes = create_torrent(&src, piece_kib * 1024, &trackers).map_err(|e| e.to_string())?;
    std::fs::write(&out, bytes).map_err(|e| e.to_string())?;
    println!("wrote {}", out.display());
    Ok(())
}

/// Announce once to every tracker of a torrent and print the answers.
fn probe(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or(USAGE)?;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let meta = ferrite_engine::Metainfo::from_bytes(&bytes).map_err(|e| e.to_string())?;
    println!("{}  info-hash {}", meta.name, ferrite_engine::hex(&meta.info_hash));
    let rt = ferrite_engine::runtime().map_err(|e| e.to_string())?;
    for url in &meta.trackers {
        match rt.block_on(ferrite_engine::tracker::probe(url, meta.info_hash, meta.total_length)) {
            Ok(r) => println!(
                "{url}\n  ok: {} peers, interval {}s, seeders {:?}, leechers {:?}",
                r.peers.len(),
                r.interval,
                r.seeders,
                r.leechers
            ),
            Err(e) => println!("{url}\n  FAILED: {e}"),
        }
    }
    Ok(())
}

fn download(args: &[String]) -> Result<(), String> {
    let mut files = Vec::new();
    let mut cfg = SessionConfig::new(std::env::current_dir().map_err(|e| e.to_string())?);
    let mut seed = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => cfg.settings.download_dir = PathBuf::from(value(args, &mut i)?),
            "--port" => cfg.listen_port = value(args, &mut i)?.parse().map_err(|_| "bad --port")?,
            "--seed" => seed = true,
            other => files.push(PathBuf::from(other)),
        }
        i += 1;
    }

    let rt = ferrite_engine::runtime().map_err(|e| e.to_string())?;
    let session = Session::new(cfg, rt.handle().clone()).map_err(|e| e.to_string())?;
    for f in &files {
        let arg = f.to_string_lossy();
        let added = if arg.starts_with("magnet:") || (arg.len() == 40 && !f.exists()) {
            session.add_magnet(&arg, None)
        } else {
            session.add_torrent_file(f, None)
        };
        added.map_err(|e| format!("{arg}: {e}"))?;
    }
    println!("listening on port {}", session.listen_port());

    loop {
        std::thread::sleep(Duration::from_secs(1));
        let all = session.torrents();
        if let Some(n) = session.dht_nodes() {
            println!("DHT nodes: {n}");
        }
        for t in &all {
            println!(
                "{:<11} {:5.1}%  down {:>8.1} KiB/s  up {:>8.1} KiB/s  peers {:>3} (seeds {:>3})  {}{}",
                format!("{:?}", t.state),
                t.progress * 100.0,
                t.down_rate as f64 / 1024.0,
                t.up_rate as f64 / 1024.0,
                t.peers,
                t.seeds,
                t.name,
                t.error.as_ref().map(|e| format!("  [{e}]")).unwrap_or_default(),
            );
        }
        if let Some(e) = all.iter().find_map(|t| t.error.clone()) {
            session.shutdown();
            rt.shutdown_timeout(Duration::from_secs(3));
            return Err(e);
        }
        if !seed && all.iter().all(|t| t.state == TorrentState::Seeding) {
            break;
        }
    }
    session.shutdown();
    rt.shutdown_timeout(Duration::from_secs(3));
    println!("done");
    Ok(())
}

/// Seed a generated file to a second session over loopback and report the
/// throughput. Exercises the whole pipeline: wire protocol, piece picking,
/// hashing and disk I/O on both ends.
fn bench(args: &[String]) -> Result<(), String> {
    use std::io::Write;
    let mib: u64 = args.first().map_or(Ok(1024), |s| s.parse()).map_err(|_| "bad size")?;
    let root = std::env::temp_dir().join(format!("ferrite-bench-{}", std::process::id()));
    let (seed_dir, leech_dir) = (root.join("seed"), root.join("leech"));
    std::fs::create_dir_all(&seed_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&leech_dir).map_err(|e| e.to_string())?;
    let run = || -> Result<(), String> {
        let e = |e: std::io::Error| e.to_string();
        let path = seed_dir.join("bench.bin");
        let mut file = std::io::BufWriter::new(std::fs::File::create(&path).map_err(e)?);
        // Cheap pseudo-random data so every piece hashes differently.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut chunk = vec![0u8; 1 << 20];
        for _ in 0..mib {
            for word in chunk.chunks_exact_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                word.copy_from_slice(&state.to_le_bytes());
            }
            file.write_all(&chunk).map_err(e)?;
        }
        file.flush().map_err(e)?;
        drop(file);

        let t = std::time::Instant::now();
        let torrent = create_torrent(&path, 1 << 20, &[]).map_err(e)?;
        println!("created torrent: {:.0} MiB/s (single-threaded hashing)", mib as f64 / t.elapsed().as_secs_f64());

        let rt = ferrite_engine::runtime().map_err(e)?;
        let session = |dir: &PathBuf| {
            let mut cfg = SessionConfig::new(dir);
            cfg.listen_port = 0;
            cfg.dht = false;
            Session::new(cfg, rt.handle().clone()).map_err(|e| e.to_string())
        };
        let wait = |s: &Session, hash: &[u8; 20]| loop {
            let st = s.status(hash).map_err(|e| e.to_string())?;
            if let Some(err) = st.error {
                return Err(err);
            }
            if st.state == TorrentState::Seeding {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        };

        let seeder = session(&seed_dir)?;
        let t = std::time::Instant::now();
        let hash = seeder.add_torrent_bytes(&torrent, None).map_err(|e| e.to_string())?;
        wait(&seeder, &hash)?;
        println!("verified existing data: {:.0} MiB/s", mib as f64 / t.elapsed().as_secs_f64());

        let leecher = session(&leech_dir)?;
        leecher.add_torrent_bytes(&torrent, None).map_err(|e| e.to_string())?;
        let t = std::time::Instant::now();
        leecher
            .add_peer(&hash, ([127, 0, 0, 1], seeder.listen_port()).into())
            .map_err(|e| e.to_string())?;
        wait(&leecher, &hash)?;
        let secs = t.elapsed().as_secs_f64();
        println!("transferred {mib} MiB in {secs:.2}s: {:.0} MiB/s over one connection", mib as f64 / secs);
        seeder.shutdown();
        leecher.shutdown();
        rt.shutdown_timeout(Duration::from_secs(2));
        Ok(())
    };
    let result = run();
    let _ = std::fs::remove_dir_all(&root);
    result
}

/// Read-only check that a UPnP router is reachable.
fn upnp() -> Result<(), String> {
    let rt = ferrite_engine::runtime().map_err(|e| e.to_string())?;
    let (control, ip) = rt.block_on(ferrite_engine::upnp::probe())?;
    println!("router:      {control}");
    println!("external ip: {}", ip.map_or("not reported".to_string(), |ip| ip.to_string()));
    Ok(())
}
