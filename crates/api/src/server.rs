//! The control port: line-delimited JSON over loopback TCP.
//!
//! Request:  `{"token": "...", "method": "torrents.list", "params": {...}}`
//! Response: `{"ok": true, "result": ...}` or `{"ok": false, "error": "..."}`
//!
//! The port and token are written to `control.json` in the state directory,
//! which is how local clients ([`request`]) find a running Ferrite. Only
//! processes that can read the user's profile can therefore connect.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::runtime::Handle;

use crate::Controller;

pub const CONTROL_FILE: &str = "control.json";
const MAX_LINE: u64 = 1 << 20;

fn new_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    Ok(ferrite_engine::hex(&bytes))
}

/// Compare without leaking how many leading characters matched.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Start listening. Returns the port actually bound.
pub fn start(ctrl: Arc<Controller>, rt: &Handle, state_dir: &Path, port: u16) -> Result<u16, String> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|e| format!("remote control port {port}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = new_token()?;

    let path = state_dir.join(CONTROL_FILE);
    let body = json!({ "port": port, "token": token, "pid": std::process::id() }).to_string();
    write_private(&path, &body).map_err(|e| format!("{}: {e}", path.display()))?;

    let token: Arc<str> = token.into();
    rt.spawn(async move {
        let Ok(listener) = TcpListener::from_std(listener) else { return };
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            tokio::spawn(connection(stream, ctrl.clone(), token.clone()));
        }
    });
    Ok(port)
}

fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(path);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        f.write_all(body.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, body)
    }
}

/// Forget the advertised port when the app exits.
pub fn stop(state_dir: &Path) {
    let _ = std::fs::remove_file(state_dir.join(CONTROL_FILE));
}

async fn connection(stream: tokio::net::TcpStream, ctrl: Arc<Controller>, token: Arc<str>) {
    let (rd, mut wr) = stream.into_split();
    let mut rd = tokio::io::BufReader::new(tokio::io::AsyncReadExt::take(rd, MAX_LINE));
    let mut line = String::new();
    loop {
        line.clear();
        match rd.read_line(&mut line).await {
            Ok(n) if n > 0 && line.ends_with('\n') => {}
            _ => return, // closed, or a line over the limit
        }
        rd.get_mut().set_limit(MAX_LINE);
        let reply = match serde_json::from_str::<Value>(&line) {
            Err(e) => json!({ "ok": false, "error": format!("invalid JSON: {e}") }),
            Ok(req) => {
                if !same(req.get("token").and_then(Value::as_str).unwrap_or(""), &token) {
                    let _ = wr.write_all(b"{\"ok\":false,\"error\":\"bad token\"}\n").await;
                    return;
                }
                let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                let params = req.get("params").cloned().unwrap_or(Value::Null);
                let ctrl = ctrl.clone();
                // Methods touch the disk (config saves, reading .torrent files).
                match tokio::task::spawn_blocking(move || crate::call(&ctrl, &method, &params)).await {
                    Ok(Ok(result)) => json!({ "ok": true, "result": result }),
                    Ok(Err(error)) => json!({ "ok": false, "error": error }),
                    Err(_) => json!({ "ok": false, "error": "internal error" }),
                }
            }
        };
        let mut out = reply.to_string();
        out.push('\n');
        if wr.write_all(out.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Call a method on the Ferrite instance that uses `state_dir`.
pub fn request(state_dir: &Path, method: &str, params: &Value) -> Result<Value, String> {
    const NOT_RUNNING: &str = "Ferrite is not running, or remote control is turned off (agents.enabled in its settings). Start the Ferrite app and try again.";
    let text = std::fs::read_to_string(state_dir.join(CONTROL_FILE)).map_err(|_| NOT_RUNNING.to_string())?;
    let info: Value = serde_json::from_str(&text).map_err(|_| NOT_RUNNING.to_string())?;
    let port = info.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).ok_or(NOT_RUNNING)?;
    let token = info.get("token").and_then(Value::as_str).ok_or(NOT_RUNNING)?;

    let addr = (Ipv4Addr::LOCALHOST, port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|_| NOT_RUNNING.to_string())?;
    let io = |e: std::io::Error| format!("lost connection to Ferrite: {e}");
    stream.set_read_timeout(Some(Duration::from_secs(30))).map_err(io)?;
    let mut line = json!({ "token": token, "method": method, "params": params }).to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(io)?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).map_err(io)?;
    let reply: Value = serde_json::from_str(&reply).map_err(|e| format!("bad reply from Ferrite: {e}"))?;
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(reply.get("error").and_then(Value::as_str).unwrap_or("unknown error").to_string())
    }
}

/// Hand a torrent file path or magnet link to the running instance.
pub fn forward_add(state_dir: &Path, source: &str) -> Result<(), String> {
    request(state_dir, "torrents.add", &json!({ "source": source })).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrite_config::Config;
    use ferrite_engine::{Session, SessionConfig};

    #[tokio::test(flavor = "multi_thread")]
    async fn round_trip_and_token_check() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        assert!(request(&state, "status", &Value::Null).unwrap_err().contains("not running"));

        let mut cfg = SessionConfig::new(&state);
        cfg.listen_port = 0;
        cfg.dht = false;
        let session = Session::new(cfg, Handle::current()).unwrap();
        let ctrl = Arc::new(Controller::new(session, Config::default(), state.join("config.toml")));
        let port = start(ctrl, &Handle::current(), &state, 0).unwrap();

        let s2 = state.clone();
        let status = tokio::task::spawn_blocking(move || request(&s2, "status", &Value::Null)).await.unwrap().unwrap();
        assert_eq!(status["torrents"], 0);
        let s2 = state.clone();
        let err = tokio::task::spawn_blocking(move || request(&s2, "bogus", &Value::Null)).await.unwrap().unwrap_err();
        assert!(err.contains("unknown method"));

        // A wrong token gets one refusal and a closed connection.
        std::fs::write(state.join(CONTROL_FILE), json!({ "port": port, "token": "0".repeat(64) }).to_string()).unwrap();
        let err = tokio::task::spawn_blocking(move || request(&state, "status", &Value::Null)).await.unwrap().unwrap_err();
        assert_eq!(err, "bad token");
    }
}
