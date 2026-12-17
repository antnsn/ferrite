//! Ferrite without a window: the engine, the web interface and the control
//! port, for servers, NAS boxes and containers.

use std::net::IpAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use ferrite_api::{Controller, server, web};
use ferrite_config::{Config, Paths};
use ferrite_engine::Session;

const USAGE: &str = "\
usage: ferrite-daemon [--bind <address>] [--port <n>]

Serves the web interface (default http://127.0.0.1:13005) and runs until
interrupted. Settings live in config.toml; these environment variables
override it, which is handy in containers:

  FERRITE_STATE_DIR      resume data and config.toml
  FERRITE_DOWNLOAD_DIR   default save path for a fresh config
  FERRITE_WEB_BIND       address of the web interface, e.g. 0.0.0.0
  FERRITE_WEB_PORT       port of the web interface
  FERRITE_WEB_PASSWORD   password of the web interface (saved hashed)

Without a password, a temporary one is printed at startup.";

fn log(message: impl AsRef<str>) {
    eprintln!("ferrite: {}", message.as_ref());
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(format!("error: {e}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (mut bind, mut port) = (env("FERRITE_WEB_BIND"), env("FERRITE_WEB_PORT"));
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bind" => bind = Some(args.next().ok_or("--bind needs an address")?),
            "--port" => port = Some(args.next().ok_or("--port needs a number")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument '{other}'\n\n{USAGE}")),
        }
    }

    let paths = Paths::detect();
    std::fs::create_dir_all(&paths.state_dir).map_err(|e| format!("{}: {e}", paths.state_dir.display()))?;
    let mut config = Config::load(&paths.config_file)?;
    if let Some(password) = env("FERRITE_WEB_PASSWORD") {
        // Only rewrite the file when the password actually changed.
        if !ferrite_config::verify_password(&config.web.password, &password) {
            config.set("web.password", &password)?;
        }
    }
    // Writes the file on first run, and keeps its comments current.
    config.save(&paths.config_file).map_err(|e| format!("{}: {e}", paths.config_file.display()))?;

    let bind: IpAddr = bind.unwrap_or_else(|| config.web.bind.clone()).parse().map_err(|_| "the web address must be an IP address")?;
    let port: u16 = match port {
        Some(p) => p.parse().map_err(|_| "the web port must be a number")?,
        None => config.web.port,
    };

    let rt = ferrite_engine::runtime().map_err(|e| e.to_string())?;
    let session = Session::new(config.session_config(&paths.state_dir), rt.handle().clone()).map_err(|e| e.to_string())?;
    log(format!("listening for peers on port {}", session.listen_port()));
    log(format!("config file: {}", paths.config_file.display()));
    let agents = (config.agents.enabled, config.agents.port);
    let ctrl = Arc::new(Controller::new(session, config, paths.config_file.clone()));
    ctrl.start_background();

    if agents.0 {
        match server::start(ctrl.clone(), rt.handle(), &paths.state_dir, agents.1) {
            Ok(port) => log(format!("control port for scripts and agents: 127.0.0.1:{port}")),
            Err(e) => log(format!("control port unavailable: {e}")),
        }
    }
    let (addr, temp_password) = web::start(ctrl.clone(), rt.handle(), bind, port)?;
    log(format!("web interface: http://{addr}"));
    if let Some(password) = temp_password {
        log(format!("no password is set; temporary password for this run: {password}"));
        log("set a permanent one with FERRITE_WEB_PASSWORD or web.password in the config file");
    }

    rt.block_on(async {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let stop = shutdown_signal();
        tokio::pin!(stop);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let ctrl = ctrl.clone();
                    // Reads the config file and the watch folder: off the async threads.
                    let _ = tokio::task::spawn_blocking(move || ctrl.tick()).await;
                }
                _ = &mut stop => break,
            }
        }
        log("shutting down");
        ctrl.session.shutdown();
        // Let trackers hear "stopped" and the port mapping be removed.
        tokio::time::sleep(Duration::from_millis(1500)).await;
    });
    server::stop(&paths.state_dir);
    Ok(())
}

/// Ctrl-C everywhere; SIGTERM too on Unix, which is what `docker stop` sends.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
