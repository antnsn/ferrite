//! Control a Ferrite on another machine, through its web interface.
//!
//! The control port only listens on loopback. From elsewhere the way in is
//! the web interface: sign in with its password, then post the same
//! `{"method", "params"}` objects to `/api/rpc`. [`Remote`] does that for
//! `ferrite-cli --url`, and asks to be treated as an agent, so the same
//! guardrails apply as on the control port.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

/// A signed-in connection to another Ferrite's web interface.
pub struct Remote {
    rt: tokio::runtime::Runtime,
    http: reqwest::Client,
    base: String,
    password: String,
    /// `name=value` of the session cookie, once signed in.
    cookie: Mutex<Option<String>>,
}

/// `host:port` and `http://host:port/` both mean the same place.
fn base_url(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return Err("the address of the other Ferrite is empty".into());
    }
    Ok(if url.contains("://") { url.to_string() } else { format!("http://{url}") })
}

impl Remote {
    pub fn new(url: &str, password: impl Into<String>) -> Result<Remote, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Remote { rt, http, base: base_url(url)?, password: password.into(), cookie: Mutex::new(None) })
    }

    /// Call one method; signs in first, and again if the session ran out.
    pub fn request(&self, method: &str, params: &Value) -> Result<Value, String> {
        let params = with_local_files(method, params)?;
        let body = json!({ "method": method, "params": params, "as": "agent" });
        self.rt.block_on(async {
            for attempt in 0..2 {
                // Its own statement: the lock must be let go before signing in.
                let known = self.cookie.lock().unwrap().clone();
                let cookie = match known {
                    Some(cookie) => cookie,
                    None => self.sign_in().await?,
                };
                let reply = self
                    .http
                    .post(format!("{}/api/rpc", self.base))
                    .header("Cookie", &cookie)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| self.unreachable(&e))?;
                if reply.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                    *self.cookie.lock().unwrap() = None;
                    continue;
                }
                let reply: Value = reply.json().await.map_err(|_| self.not_ferrite())?;
                return if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
                } else {
                    Err(reply.get("error").and_then(Value::as_str).unwrap_or("unknown error").to_string())
                };
            }
            Err("the other Ferrite did not accept the session".into())
        })
    }

    async fn sign_in(&self) -> Result<String, String> {
        let reply = self
            .http
            .post(format!("{}/api/login", self.base))
            .json(&json!({ "password": self.password }))
            .send()
            .await
            .map_err(|e| self.unreachable(&e))?;
        if reply.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(format!("{} refused the password", self.base));
        }
        let cookie = reply
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::to_string)
            .filter(|c| reply.status().is_success() && c.contains('='))
            .ok_or_else(|| self.not_ferrite())?;
        *self.cookie.lock().unwrap() = Some(cookie.clone());
        Ok(cookie)
    }

    fn unreachable(&self, e: &reqwest::Error) -> String {
        let why = if e.is_timeout() { "it did not answer in time" } else { "nothing answers there" };
        format!("cannot reach Ferrite at {}: {why}. Is its web interface on, and listening on more than 127.0.0.1 (web.bind)?", self.base)
    }

    fn not_ferrite(&self) -> String {
        format!("{} did not answer like Ferrite's web interface", self.base)
    }
}

/// A `.torrent` path names a file on this machine, which the other one
/// cannot open: send the file itself instead.
fn with_local_files(method: &str, params: &Value) -> Result<Value, String> {
    let mut params = params.clone();
    if !matches!(method, "torrents.add" | "torrents.cross_seed") || params.get("data_base64").is_some() {
        return Ok(params);
    }
    let Some(source) = params.get("source").and_then(Value::as_str).map(str::to_string) else { return Ok(params) };
    let path = std::path::Path::new(&source);
    if source.starts_with("magnet:") || !path.is_file() {
        return Ok(params);
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {source}: {e}"))?;
    let object = params.as_object_mut().ok_or("params must be an object")?;
    object.remove("source");
    object.insert("data_base64".into(), base64_encode(&bytes).into());
    Ok(params)
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Controller;
    use ferrite_config::Config;
    use ferrite_engine::Session;
    use std::sync::Arc;
    use tokio::runtime::Handle;

    #[test]
    fn addresses_and_base64() {
        assert_eq!(base_url("nas:13005").unwrap(), "http://nas:13005");
        assert_eq!(base_url(" https://ferrite.example/ ").unwrap(), "https://ferrite.example");
        assert!(base_url(" ").is_err());
        for (plain, coded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64_encode(plain.as_bytes()), coded);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_machine_is_controlled_through_the_web_interface() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.downloads.save_path = dir.path().to_path_buf();
        config.connection.listen_port = 0;
        config.connection.upnp = false;
        config.bittorrent.dht = false;
        config.set("web.password", "open sesame").unwrap();
        let rt = Handle::current();
        let session = Session::new(config.session_config(dir.path()), rt.clone()).unwrap();
        let ctrl = Arc::new(Controller::new(session, config, dir.path().join("config.toml")));
        let (addr, _) = crate::web::start(ctrl, &rt, "127.0.0.1".parse().unwrap(), 0).unwrap();

        // A .torrent that only exists on the calling side.
        let data = dir.path().join("data.bin");
        std::fs::write(&data, vec![7u8; 40_000]).unwrap();
        let torrent = dir.path().join("data.torrent");
        std::fs::write(&torrent, ferrite_engine::create_torrent(&data, 16 * 1024, &[]).unwrap()).unwrap();

        let url = addr.to_string();
        let source = torrent.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || {
            let wrong = Remote::new(&url, "nope").unwrap();
            assert!(wrong.request("status", &Value::Null).unwrap_err().contains("refused the password"));

            let remote = Remote::new(&url, "open sesame").unwrap();
            assert!(remote.request("status", &Value::Null).unwrap().is_object());
            let added = remote.request("torrents.add", &json!({ "source": source, "paused": true })).unwrap();
            let hash = added["hash"].as_str().unwrap().to_string();
            assert_eq!(remote.request("torrents.list", &Value::Null).unwrap().as_array().unwrap().len(), 1);

            // Treated as an agent: downloaded files stay unless the user allowed it.
            let refused = remote.request("torrents.remove", &json!({ "hash": hash, "delete_files": true })).unwrap_err();
            assert!(refused.contains("allow_delete_files"), "{refused}");

            // A session the server has forgotten is opened again.
            *remote.cookie.lock().unwrap() = Some("ferrite_session=made-up".into());
            assert!(remote.request("status", &Value::Null).unwrap().is_object());

            let nobody = Remote::new("127.0.0.1:9", "x").unwrap();
            assert!(nobody.request("status", &Value::Null).unwrap_err().contains("cannot reach"));
        })
        .await
        .unwrap();
    }
}
