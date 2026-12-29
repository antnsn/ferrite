//! The web interface: a small HTTP/1.1 server that serves the single-page
//! app in `web/` and exposes [`call_as`](crate::call_as) at `/api/rpc`.
//!
//! Signing in with the password (`web.password`) sets a session cookie.
//! There is no TLS here; put a reverse proxy in front for access over the
//! internet.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;

use crate::{Access, Controller};

const INDEX: &str = include_str!("../web/index.html");
const SCRIPT: &str = include_str!("../web/app.js");
const STYLE: &str = include_str!("../web/app.css");
const LOGO: &str = include_str!("../web/logo.svg");

const MAX_HEAD: usize = 16 * 1024;
/// Room for a large .torrent file as base64.
const MAX_BODY: usize = 32 << 20;
const SESSION_TTL: Duration = Duration::from_secs(14 * 24 * 3600);
const MAX_SESSIONS: usize = 64;
const COOKIE: &str = "ferrite_session";
const QBIT_COOKIE: &str = "SID";

struct Web {
    ctrl: Arc<Controller>,
    /// Used while no password is configured; printed once at startup.
    temp_password: Option<String>,
    sessions: Mutex<HashMap<String, Instant>>,
    /// Serializes sign-in attempts, so guessing is slow no matter how many
    /// connections try at once.
    login: tokio::sync::Mutex<()>,
}

/// Start serving. If no password is configured, a random one is made up for
/// this run and returned so the caller can show it to the user.
pub fn start(ctrl: Arc<Controller>, rt: &Handle, bind: IpAddr, port: u16) -> Result<(SocketAddr, Option<String>), String> {
    let listener = std::net::TcpListener::bind((bind, port)).map_err(|e| format!("web interface on {bind}:{port}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let temp_password = match ctrl.config().web.password.is_empty() {
        true => Some(random_hex(8)?),
        false => None,
    };
    let web = Arc::new(Web {
        ctrl,
        temp_password: temp_password.clone(),
        sessions: Mutex::new(HashMap::new()),
        login: tokio::sync::Mutex::new(()),
    });
    rt.spawn(async move {
        let Ok(listener) = TcpListener::from_std(listener) else { return };
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            tokio::spawn(connection(stream, web.clone()));
        }
    });
    Ok((addr, temp_password))
}

fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).map_err(|e| e.to_string())?;
    Ok(ferrite_engine::hex(&buf))
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) struct Request {
    pub method: String,
    pub path: String,
    /// Everything after the `?`, still encoded.
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        self.header("cookie")?.split(';').find_map(|c| {
            let (k, v) = c.trim().split_once('=')?;
            (k == name).then_some(v)
        })
    }
}

pub(crate) struct Response {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
    cookie: Option<String>,
    /// Static assets may be revalidated; API answers are never cached.
    cache: bool,
}

impl Response {
    pub fn text(status: &'static str, body: &str) -> Response {
        Response { status, content_type: "text/plain; charset=utf-8", body: body.as_bytes().to_vec(), cookie: None, cache: false }
    }
    pub fn json(status: &'static str, value: Value) -> Response {
        Response { status, content_type: "application/json", body: value.to_string().into_bytes(), cookie: None, cache: false }
    }
    fn error(status: &'static str, message: &str) -> Response {
        Response::json(status, json!({ "ok": false, "error": message }))
    }
    fn asset(content_type: &'static str, body: &str) -> Response {
        Response { status: "200 OK", content_type, body: body.as_bytes().to_vec(), cookie: None, cache: true }
    }
}

/// Read one request; `None` when the peer is done or sent something unusable.
async fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Request> {
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).ok()?.to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_string(), first.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_string(), query.to_string());
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let mut req = Request { method, path, query, headers, body: Vec::new() };
    if req.header("transfer-encoding").is_some() {
        return None; // chunked uploads are not needed by the app
    }
    let len: usize = match req.header("content-length") {
        Some(v) => v.parse().ok()?,
        None => 0,
    };
    if len > MAX_BODY {
        return None;
    }
    buf.drain(..head_end + 4);
    while buf.len() < len {
        let mut chunk = vec![0u8; 64 * 1024];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    req.body = buf.drain(..len).collect();
    Some(req)
}

async fn connection(mut stream: TcpStream, web: Arc<Web>) {
    let mut buf = Vec::new();
    loop {
        let req = match tokio::time::timeout(Duration::from_secs(60), read_request(&mut stream, &mut buf)).await {
            Ok(Some(req)) => req,
            _ => return,
        };
        let resp = respond(&web, &req).await;
        let mut head = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\n\
             X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
             Content-Security-Policy: default-src 'self'; img-src 'self' data:; frame-ancestors 'none'\r\n",
            resp.status,
            resp.content_type,
            resp.body.len(),
            if resp.cache { "no-cache" } else { "no-store" },
        );
        if let Some(cookie) = &resp.cookie {
            head.push_str(&format!("Set-Cookie: {cookie}\r\n"));
        }
        head.push_str("\r\n");
        if stream.write_all(head.as_bytes()).await.is_err() || stream.write_all(&resp.body).await.is_err() {
            return;
        }
    }
}

impl Web {
    fn signed_in(&self, req: &Request) -> bool {
        // The browser app's cookie, or the one qBittorrent clients expect.
        let Some(token) = req.cookie(COOKIE).or_else(|| req.cookie(QBIT_COOKIE)) else { return false };
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, expires| *expires > now);
        sessions.keys().any(|k| same(k, token))
    }

    fn password_ok(&self, given: &str) -> bool {
        let stored = self.ctrl.config().web.password;
        match (&self.temp_password, stored.is_empty()) {
            (Some(temp), true) => same(temp, given),
            _ => ferrite_config::verify_password(&stored, given),
        }
    }
}

/// A cross-site page cannot read our answers, but it could try to send
/// requests with the user's cookie. The cookie is SameSite=Strict; this
/// check is the second lock on the same door.
fn same_origin(req: &Request) -> bool {
    let Some(origin) = req.header("origin") else { return true };
    let host = req.header("host").unwrap_or("");
    origin.split_once("://").is_some_and(|(_, o)| o.eq_ignore_ascii_case(host))
}

async fn respond(web: &Arc<Web>, req: &Request) -> Response {
    match (req.method.as_str(), req.path.as_str()) {
        // The page names its script and style by version, so that a browser
        // holding on to old copies asks for the new ones after an update.
        ("GET", "/") | ("GET", "/index.html") => {
            let version = concat!("?v=", env!("CARGO_PKG_VERSION"));
            let page = INDEX.replace("\"/app.css\"", &format!("\"/app.css{version}\"")).replace("\"/app.js\"", &format!("\"/app.js{version}\""));
            Response::asset("text/html; charset=utf-8", &page)
        }
        ("GET", "/app.js") => Response::asset("text/javascript; charset=utf-8", SCRIPT),
        ("GET", "/app.css") => Response::asset("text/css; charset=utf-8", STYLE),
        ("GET", "/logo.svg") | ("GET", "/favicon.ico") => Response::asset("image/svg+xml", LOGO),
        ("GET", "/api/session") => Response::json("200 OK", json!({ "ok": true, "signed_in": web.signed_in(req) })),
        ("POST", "/api/login") => login(web, req).await,
        ("POST", "/api/logout") => {
            if let Some(token) = req.cookie(COOKIE) {
                web.sessions.lock().unwrap().retain(|k, _| !same(k, token));
            }
            let mut resp = Response::json("200 OK", json!({ "ok": true }));
            resp.cookie = Some(format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"));
            resp
        }
        ("POST", "/api/rpc") => {
            if !same_origin(req) {
                return Response::error("403 Forbidden", "cross-site request refused");
            }
            if !web.signed_in(req) {
                return Response::error("401 Unauthorized", "not signed in");
            }
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                return Response::error("400 Bad Request", "invalid JSON");
            };
            let method = body.get("method").and_then(Value::as_str).unwrap_or("").to_string();
            let params = body.get("params").cloned().unwrap_or(Value::Null);
            // `ferrite-cli --url` asks for the agent guardrails; nobody can
            // ask for more than the signed-in user has.
            let access = if body.get("as").and_then(Value::as_str) == Some("agent") { Access::Agent } else { Access::User };
            let ctrl = web.ctrl.clone();
            let result = tokio::task::spawn_blocking(move || crate::call_as(&ctrl, &method, &params, access)).await;
            Response::json(
                "200 OK",
                match result {
                    Ok(Ok(result)) => json!({ "ok": true, "result": result }),
                    Ok(Err(error)) => json!({ "ok": false, "error": error }),
                    Err(_) => json!({ "ok": false, "error": "internal error" }),
                },
            )
        }
        // cross-seed's announce API, as autobrr calls it: a release came out
        // somewhere, cross-seed it if it is already here. There is no
        // session to sign in to; the caller shows the key from the settings.
        ("POST", "/api/announce") => {
            let key = web.ctrl.config().cross_seed.api_key.trim().to_string();
            if key.is_empty() {
                return Response::error("403 Forbidden", "set cross_seed.api_key in Ferrite's settings to use the announce API");
            }
            let mut query = std::collections::HashMap::new();
            crate::qbit::parse_urlencoded(&req.query, &mut query);
            let given = req.header("x-api-key").map(str::to_string).or_else(|| query.remove("apikey")).unwrap_or_default();
            if !same(&key, given.trim()) {
                // At most one wrong guess a second, in total.
                let _turn = web.login.lock().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                return Response::error("401 Unauthorized", "wrong API key");
            }
            // JSON, or a form as cross-seed also takes.
            let mut form = std::collections::HashMap::new();
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(Value::Object(body)) => form.extend(body.into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_string())))),
                _ => crate::qbit::parse_urlencoded(&String::from_utf8_lossy(&req.body), &mut form),
            }
            let field = |name: &str| form.get(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
            let (Some(name), Some(link)) = (field("name"), field("link").or_else(|| field("guid"))) else {
                return Response::error("400 Bad Request", "an announce needs 'name' and 'link'");
            };
            let ctrl = web.ctrl.clone();
            match tokio::task::spawn_blocking(move || ctrl.cross_seed_announce(&name, &link)).await {
                Ok(Ok(crate::cross_seed::Announced::Added(torrent))) => Response::json("200 OK", json!({ "ok": true, "added": torrent })),
                Ok(Ok(crate::cross_seed::Announced::Incomplete)) => Response::json("202 Accepted", json!({ "ok": true, "incomplete": true })),
                Ok(Ok(crate::cross_seed::Announced::NoMatch)) => Response { status: "204 No Content", content_type: "application/json", body: Vec::new(), cookie: None, cache: false },
                Ok(Err(error)) => Response::error("500 Internal Server Error", &error),
                Err(_) => Response::error("500 Internal Server Error", "internal error"),
            }
        }
        // qBittorrent's API, for Sonarr, Radarr and friends: see `qbit.rs`.
        ("GET" | "POST", "/api/v2/auth/login") => {
            let form = crate::qbit::Form::parse(req);
            let password = form.fields.get("password").cloned().unwrap_or_default();
            match sign_in(web, req, password).await {
                Ok(token) => {
                    let mut resp = Response::text("200 OK", "Ok.");
                    resp.cookie = Some(format!("{QBIT_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict"));
                    resp
                }
                Err(_) => Response::text("200 OK", "Fails."),
            }
        }
        ("GET" | "POST", "/api/v2/auth/logout") => {
            if let Some(token) = req.cookie(QBIT_COOKIE) {
                web.sessions.lock().unwrap().retain(|k, _| !same(k, token));
            }
            Response::text("200 OK", "")
        }
        ("GET" | "POST", path) if path.starts_with("/api/v2/") => {
            // 403 is what tells a qBittorrent client to sign in (again).
            if !same_origin(req) || !web.signed_in(req) {
                return Response::text("403 Forbidden", "Forbidden");
            }
            let ctrl = web.ctrl.clone();
            let owned = Request { method: req.method.clone(), path: req.path.clone(), query: req.query.clone(), headers: req.headers.clone(), body: req.body.clone() };
            tokio::task::spawn_blocking(move || crate::qbit::handle(&ctrl, &owned))
                .await
                .unwrap_or_else(|_| Response::text("500 Internal Server Error", ""))
        }
        ("GET" | "POST", _) => Response::error("404 Not Found", "no such page"),
        _ => Response::error("405 Method Not Allowed", "method not allowed"),
    }
}

async fn login(web: &Arc<Web>, req: &Request) -> Response {
    let given = serde_json::from_slice::<Value>(&req.body)
        .ok()
        .and_then(|v| v.get("password").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    match sign_in(web, req, given).await {
        Ok(token) => {
            let mut resp = Response::json("200 OK", json!({ "ok": true }));
            resp.cookie = Some(format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}", SESSION_TTL.as_secs()));
            resp
        }
        Err(resp) => resp,
    }
}

/// Check a password and open a session; returns its token.
async fn sign_in(web: &Arc<Web>, req: &Request, given: String) -> Result<String, Response> {
    if !same_origin(req) {
        return Err(Response::error("403 Forbidden", "cross-site request refused"));
    }
    let _turn = web.login.lock().await;
    let checker = web.clone();
    let ok = tokio::task::spawn_blocking(move || checker.password_ok(&given)).await.unwrap_or(false);
    if !ok {
        // Held under the lock: at most one wrong guess a second, in total.
        tokio::time::sleep(Duration::from_secs(1)).await;
        return Err(Response::error("401 Unauthorized", "wrong password"));
    }
    let Ok(token) = random_hex(32) else { return Err(Response::error("500 Internal Server Error", "no random source")) };
    {
        let mut sessions = web.sessions.lock().unwrap();
        if sessions.len() >= MAX_SESSIONS {
            // Drop the one closest to expiry.
            if let Some(oldest) = sessions.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(token.clone(), Instant::now() + SESSION_TTL);
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrite_config::Config;
    use ferrite_engine::Session;

    /// One request on a fresh connection; returns (status line, headers, body).
    async fn http(addr: SocketAddr, method: &str, path: &str, cookie: Option<&str>, body: &str) -> (String, String, String) {
        http_typed(addr, method, path, cookie, "", body.as_bytes()).await
    }

    async fn http_typed(
        addr: SocketAddr,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        content_type: &str,
        body: &[u8],
    ) -> (String, String, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let cookie = cookie.map(|c| format!("Cookie: {COOKIE}={c}\r\n")).unwrap_or_default();
        let kind = if content_type.is_empty() { String::new() } else { format!("Content-Type: {content_type}\r\n") };
        let head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{cookie}{kind}Content-Length: {}\r\n\r\n", body.len());
        s.write_all(head.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        let mut out = Vec::new();
        loop {
            let mut chunk = [0u8; 8192];
            let n = s.read(&mut chunk).await.unwrap();
            out.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&out).into_owned();
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.parse().ok())
                    .unwrap();
                if rest.len() >= len {
                    let (status, headers) = head.split_once("\r\n").unwrap();
                    return (status.to_string(), headers.to_string(), rest.to_string());
                }
            }
            assert!(n > 0, "connection closed early");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sign_in_then_call() {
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
        let (addr, temp) = start(ctrl, &rt, "127.0.0.1".parse().unwrap(), 0).unwrap();
        assert_eq!(temp, None, "a configured password means no temporary one");

        let (status, headers, body) = http(addr, "GET", "/", None, "").await;
        assert!(status.contains("200") && body.contains("<title>Ferrite</title>"));
        assert!(headers.contains("X-Frame-Options: DENY"));
        // The page asks for this version's script and style, which are served
        // whatever the version asked for.
        let script = concat!("\"/app.js?v=", env!("CARGO_PKG_VERSION"), "\"");
        assert!(body.contains(script) && body.contains("/app.css?v="), "{body}");
        let (status, _, body) = http(addr, "GET", "/app.js?v=0.0.1", None, "").await;
        assert!(status.contains("200") && body.contains("'use strict'"));

        // Nothing works before signing in.
        let rpc = r#"{"method":"status"}"#;
        assert!(http(addr, "POST", "/api/rpc", None, rpc).await.0.contains("401"));
        assert!(http(addr, "POST", "/api/rpc", Some("made-up"), rpc).await.0.contains("401"));
        assert!(http(addr, "POST", "/api/login", None, r#"{"password":"nope"}"#).await.0.contains("401"));

        let (status, headers, _) = http(addr, "POST", "/api/login", None, r#"{"password":"open sesame"}"#).await;
        assert!(status.contains("200"));
        let cookie = headers.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
        let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1.to_string();

        let (_, _, body) = http(addr, "POST", "/api/rpc", Some(&token), rpc).await;
        let reply: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["torrents"], 0);

        // The password never comes back, and cannot be set from the browser.
        let (_, _, body) = http(addr, "POST", "/api/rpc", Some(&token), r#"{"method":"settings.list"}"#).await;
        assert!(!body.contains("pbkdf2"));
        let set = r#"{"method":"settings.set","params":{"key":"web.password","value":"x"}}"#;
        assert!(http(addr, "POST", "/api/rpc", Some(&token), set).await.2.contains("only be changed by the user"));

        // A request another site makes the browser send is refused.
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("POST /api/rpc HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.example\r\nCookie: {COOKIE}={token}\r\nContent-Length: {}\r\n\r\n{rpc}", rpc.len());
        s.write_all(req.as_bytes()).await.unwrap();
        let mut reply = [0u8; 64];
        let n = s.read(&mut reply).await.unwrap();
        assert!(String::from_utf8_lossy(&reply[..n]).contains("403"));

        assert!(http(addr, "POST", "/api/logout", Some(&token), "").await.0.contains("200"));
        assert!(http(addr, "POST", "/api/rpc", Some(&token), rpc).await.0.contains("401"));
    }

    /// The calls Sonarr and Radarr make to a qBittorrent download client,
    /// in the order they make them.
    #[tokio::test(flavor = "multi_thread")]
    async fn serves_arr_apps_as_qbittorrent() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.downloads.save_path = dir.path().join("downloads");
        config.connection.listen_port = 0;
        config.connection.upnp = false;
        config.bittorrent.dht = false;
        config.set("web.password", "arr").unwrap();
        let rt = Handle::current();
        let session = Session::new(config.session_config(dir.path()), rt.clone()).unwrap();
        let ctrl = Arc::new(Controller::new(session, config, dir.path().join("config.toml")));
        let (addr, _) = start(ctrl.clone(), &rt, "127.0.0.1".parse().unwrap(), 0).unwrap();
        let json = |body: String| serde_json::from_str::<Value>(&body).unwrap();

        // The probe: 403 means "this is qBittorrent, and you must sign in".
        assert!(http(addr, "GET", "/api/v2/app/webapiVersion", None, "").await.0.contains("403"));
        assert_eq!(http(addr, "POST", "/api/v2/auth/login", None, "username=admin&password=wrong").await.2, "Fails.");
        let (_, headers, body) = http(addr, "POST", "/api/v2/auth/login", None, "username=admin&password=arr").await;
        assert_eq!(body, "Ok.");
        let sid = headers.lines().find_map(|l| l.strip_prefix("Set-Cookie: SID=")).unwrap().split(';').next().unwrap().to_string();
        let sid = Some(sid.as_str());
        let get = |path: &'static str| http(addr, "GET", path, sid, "");
        let post = |path: &'static str, body: &'static str| http(addr, "POST", path, sid, body);

        assert_eq!(get("/api/v2/app/webapiVersion").await.2, crate::qbit::WEBAPI_VERSION);
        let prefs = json(get("/api/v2/app/preferences").await.2);
        assert_eq!((&prefs["dht"], &prefs["queueing_enabled"], &prefs["max_ratio_act"]), (&json!(false), &json!(true), &json!(0)));

        // The category is created if it is missing.
        assert_eq!(get("/api/v2/torrents/categories").await.2, "{}");
        post("/api/v2/torrents/createCategory", "category=tv-sonarr").await;
        assert_eq!(json(get("/api/v2/torrents/categories").await.2)["tv-sonarr"]["savePath"], "");

        // A magnet link, with the seeding goals of its indexer.
        let magnet = "urls=magnet%3A%3Fxt%3Durn%3Abtih%3Ac12fe1c06bba254a9dc9f519b335aa7c1367a88a%26dn%3DSome.Show.S01E01&category=tv-sonarr&paused=true&ratioLimit=1.5&seedingTimeLimit=60";
        assert_eq!(post("/api/v2/torrents/add", magnet).await.2, "Ok.");
        assert_eq!(post("/api/v2/torrents/add", magnet).await.2, "Fails.", "a duplicate is refused");
        let hash = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
        assert!(http(addr, "GET", &format!("/api/v2/torrents/properties?hash={}", hash.to_uppercase()), sid, "").await.0.contains("200"));
        assert!(get("/api/v2/torrents/properties?hash=0000000000000000000000000000000000000000").await.0.contains("404"));
        let list = json(get("/api/v2/torrents/info?category=tv-sonarr").await.2);
        let t = &list[0];
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!((&t["hash"], &t["name"], &t["state"], &t["category"]), (&json!(hash), &json!("Some.Show.S01E01"), &json!("pausedDL"), &json!("tv-sonarr")));
        assert_eq!((&t["ratio_limit"], &t["seeding_time_limit"], &t["eta"]), (&json!(1.5), &json!(60.0), &json!(8_640_000)));
        assert_eq!(json(get("/api/v2/torrents/info?category=radarr").await.2), json!([]));

        // A .torrent file uploaded as multipart, whose data is already complete.
        let data_dir = dir.path().join("downloads").join("movies");
        std::fs::create_dir_all(data_dir.join("Some.Movie.2024")).unwrap();
        std::fs::write(data_dir.join("Some.Movie.2024").join("movie.mkv"), vec![7u8; 70_000]).unwrap();
        std::fs::write(data_dir.join("Some.Movie.2024").join("movie.nfo"), b"info").unwrap();
        let torrent = ferrite_engine::create_torrent(&data_dir.join("Some.Movie.2024"), 32768, &[]).unwrap();
        let mut body = Vec::new();
        let field = |name: &str, value: &str| format!("--XyZ\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
        body.extend_from_slice(field("category", "radarr").as_bytes());
        body.extend_from_slice(field("savepath", &data_dir.to_string_lossy()).as_bytes());
        body.extend_from_slice(b"--XyZ\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"movie.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n");
        body.extend_from_slice(&torrent);
        body.extend_from_slice(b"\r\n--XyZ--\r\n");
        assert_eq!(http_typed(addr, "POST", "/api/v2/torrents/add", sid, "multipart/form-data; boundary=XyZ", &body).await.2, "Ok.");

        let movie = loop {
            let list = json(get("/api/v2/torrents/info?category=radarr").await.2);
            if list[0]["state"] == "stalledUP" {
                break list[0].clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(movie["progress"], 1.0);
        // Where an *arr app picks the finished download up from.
        assert_eq!(movie["content_path"], json!(data_dir.join("Some.Movie.2024").to_string_lossy()));
        assert_ne!(movie["content_path"], movie["save_path"]);
        let movie_hash = movie["hash"].as_str().unwrap().to_string();
        let files = json(http(addr, "GET", &format!("/api/v2/torrents/files?hash={movie_hash}"), sid, "").await.2);
        assert_eq!(files[0]["name"], "Some.Movie.2024/movie.mkv");

        // After import: recategorize, reprioritize, change limits, remove.
        http(addr, "POST", "/api/v2/torrents/setCategory", sid, &format!("hashes={movie_hash}&category=radarr-imported")).await;
        assert!(json(get("/api/v2/torrents/categories").await.2)["radarr-imported"].is_object());
        http(addr, "POST", "/api/v2/torrents/topPrio", sid, &format!("hashes={movie_hash}")).await;
        http(addr, "POST", "/api/v2/torrents/setShareLimits", sid, &format!("hashes={movie_hash}&ratioLimit=-1&seedingTimeLimit=-2")).await;
        let all = json(get("/api/v2/torrents/info").await.2);
        assert_eq!((&all[0]["hash"], &all[0]["category"], &all[0]["ratio_limit"]), (&json!(movie_hash), &json!("radarr-imported"), &json!(-1)));
        assert_eq!(all[0]["seeding_time_limit"], -2);

        // Categories and limits survive a restart of the control layer.
        let again = Controller::new(ctrl.session.clone(), ctrl.config(), dir.path().join("config.toml"));
        assert_eq!(again.category_of(&ctrl.session.torrents()[0].info_hash), "radarr-imported");
        assert_eq!(again.share_limits(&ctrl.session.torrents()[1].info_hash).ratio, Some(Some(1.5)));

        http(addr, "POST", "/api/v2/torrents/delete", sid, &format!("hashes={movie_hash}|{hash}&deleteFiles=false")).await;
        assert_eq!(json(get("/api/v2/torrents/info").await.2), json!([]));
        assert!(data_dir.join("Some.Movie.2024").join("movie.mkv").exists(), "data is kept unless deleteFiles is true");
    }
}
