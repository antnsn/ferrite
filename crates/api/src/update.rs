//! Updates: find a newer release, prove it is ours, and hand it to the shell.
//!
//! A release carries `update.json` (its version and the SHA-256 of every
//! download) and `update.json.sig`, an Ed25519 signature over that file made
//! with a key that never leaves the release workflow. The public half is
//! compiled in. Nothing is fetched, and nothing is run, unless the signature
//! holds, the version is newer than the one running, and the download has the
//! digest the signed file names.
//!
//! What "installing" means differs by platform, so the shell supplies it as
//! [`Target::apply`]; a build that cannot replace itself (a portable copy)
//! leaves it out and is only told that a newer version exists.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::Value;

/// Where releases live.
pub const RELEASES: &str = "https://github.com/antnsn/ferrite/releases";

/// The public key updates are checked against, as PEM. Empty: this build
/// accepts no updates at all.
const PUBLIC_KEY_PEM: &str = include_str!("update.pub");

const FIRST_CHECK: Duration = Duration::from_secs(20);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// A manifest is a few hundred bytes; a download is a few megabytes.
const MANIFEST_LIMIT: usize = 64 * 1024;
const DOWNLOAD_LIMIT: usize = 256 * 1024 * 1024;

/// The raw 32-byte key inside a PEM `PUBLIC KEY` block.
fn key_from_pem(pem: &str) -> Option<[u8; 32]> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).flat_map(|l| l.trim().chars()).collect();
    let der = base64(&body)?;
    // SubjectPublicKeyInfo for Ed25519 is a fixed 12-byte header and the key.
    (der.len() == 44).then(|| der[12..].try_into().ok()).flatten()
}

fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u8);
    for c in text.bytes().filter(|&c| c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The key this build trusts, if it has one.
pub fn public_key() -> Option<[u8; 32]> {
    key_from_pem(PUBLIC_KEY_PEM)
}

/// What a signed `update.json` says.
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub version: String,
    /// File name to lowercase hex SHA-256.
    pub files: HashMap<String, String>,
}

/// Parse `manifest` only if `signature` over exactly those bytes verifies.
pub fn verified(manifest: &[u8], signature: &[u8], key: &[u8; 32]) -> Result<Manifest, String> {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(manifest, signature)
        .map_err(|_| "the update's signature does not match".to_string())?;
    let v: Value = serde_json::from_slice(manifest).map_err(|e| format!("the update manifest is not valid: {e}"))?;
    let version = v["version"].as_str().filter(|s| parse_version(s).is_some()).ok_or("the update manifest names no version")?;
    let files = v["files"]
        .as_object()
        .ok_or("the update manifest lists no files")?
        .iter()
        .filter_map(|(name, sum)| Some((name.clone(), sum.as_str()?.to_ascii_lowercase())))
        .collect();
    Ok(Manifest { version: version.to_string(), files })
}

fn parse_version(v: &str) -> Option<[u64; 3]> {
    let mut parts = v.trim_start_matches('v').split('.');
    let mut out = [0; 3];
    for slot in &mut out {
        *slot = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Whether `candidate` is a later version than `current`. Anything that is
/// not `major.minor.patch` is never newer.
pub fn newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    digest(&SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Installs a verified download. Runs on a blocking thread.
pub type Apply = Box<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

/// What this build downloads and what it does with it.
pub struct Target {
    /// The release file for this platform, e.g. `Ferrite-Setup-x86_64.exe`.
    pub asset: &'static str,
    /// Where the download is kept until it is applied.
    pub dir: PathBuf,
    /// Install the verified file at this path. `None`: this copy cannot
    /// replace itself, so it only reports that a newer version exists.
    pub apply: Option<Apply>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Nothing newer is known.
    Idle,
    /// A newer version exists and waits for the user.
    Available { version: String },
    /// Being downloaded and installed.
    Working { version: String },
    /// Installed; it runs from the next start.
    Ready { version: String },
}

struct Inner {
    state: State,
    error: Option<String>,
    /// A version that did not install. It is not tried again by itself:
    /// a copy that can never take it would fetch it at every look.
    failed: Option<String>,
}

pub struct Updater {
    inner: Mutex<Inner>,
    target: Target,
    key: Option<[u8; 32]>,
    base: String,
    current: String,
    http: reqwest::Client,
    rt: tokio::runtime::Handle,
}

impl Updater {
    /// Start looking for updates in the background. `mode` is read before
    /// every look, so a changed setting takes effect without a restart.
    pub fn start(rt: &tokio::runtime::Handle, mode: impl Fn() -> String + Send + Sync + 'static, target: Target) -> Arc<Updater> {
        let base = std::env::var("FERRITE_UPDATE_URL").unwrap_or_else(|_| RELEASES.to_string());
        let updater = Arc::new(Updater::new(rt, target, public_key(), base, env!("CARGO_PKG_VERSION")));
        let this = updater.clone();
        rt.spawn(async move {
            tokio::time::sleep(FIRST_CHECK).await;
            loop {
                let mode = mode();
                if mode != "off" {
                    // A failed look is not the user's problem: try again later.
                    if let Ok(Some(manifest)) = this.check().await {
                        this.found(manifest, mode == "auto").await;
                    }
                }
                tokio::time::sleep(CHECK_EVERY).await;
            }
        });
        updater
    }

    fn new(rt: &tokio::runtime::Handle, target: Target, key: Option<[u8; 32]>, base: String, current: &str) -> Updater {
        let http = reqwest::Client::builder()
            .user_agent(concat!("ferrite/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default();
        Updater {
            inner: Mutex::new(Inner { state: State::Idle, error: None, failed: None }),
            target,
            key,
            base,
            current: current.to_string(),
            http,
            rt: rt.clone(),
        }
    }

    pub fn state(&self) -> State {
        self.inner.lock().unwrap().state.clone()
    }

    /// Why the last install did not happen, once.
    pub fn take_error(&self) -> Option<String> {
        self.inner.lock().unwrap().error.take()
    }

    /// Whether this copy can install an update itself.
    pub fn can_install(&self) -> bool {
        self.target.apply.is_some()
    }

    fn set(&self, state: State) {
        self.inner.lock().unwrap().state = state;
    }

    /// The version that will run after the next start.
    fn installed(&self) -> String {
        match self.state() {
            State::Ready { version } => version,
            _ => self.current.clone(),
        }
    }

    async fn fetch(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        let resp = self.http.get(url).send().await.map_err(|e| format!("could not reach the update server: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("the update server answered {}", resp.status()));
        }
        let body = resp.bytes().await.map_err(|e| format!("the download was cut short: {e}"))?;
        if body.len() > limit {
            return Err("the download is larger than an update can be".into());
        }
        Ok(body.to_vec())
    }

    /// The latest release's manifest, if it is signed by us and newer than
    /// what is installed.
    async fn check(&self) -> Result<Option<Manifest>, String> {
        let Some(key) = self.key else { return Ok(None) };
        let url = format!("{}/latest/download/update.json", self.base);
        let manifest = self.fetch(&url, MANIFEST_LIMIT).await?;
        let signature = self.fetch(&format!("{url}.sig"), MANIFEST_LIMIT).await?;
        let manifest = verified(&manifest, &signature, &key)?;
        Ok(newer(&manifest.version, &self.installed()).then_some(manifest))
    }

    async fn found(&self, manifest: Manifest, install: bool) {
        if matches!(self.state(), State::Working { .. }) {
            return;
        }
        let failed_before = self.inner.lock().unwrap().failed.as_deref() == Some(manifest.version.as_str());
        if install && self.can_install() && !failed_before {
            self.install_manifest(manifest).await;
        } else {
            self.set(State::Available { version: manifest.version });
        }
    }

    /// The user asked for the available update. Returns at once; follow
    /// [`Updater::state`].
    pub fn install(self: &Arc<Self>) {
        if !matches!(self.state(), State::Available { .. }) || !self.can_install() {
            return;
        }
        let this = self.clone();
        self.rt.spawn(async move {
            // Look again: what is offered may have been replaced since.
            match this.check().await {
                Ok(Some(manifest)) => this.install_manifest(manifest).await,
                Ok(None) => this.set(State::Idle),
                Err(e) => this.inner.lock().unwrap().error = Some(e),
            }
        });
    }

    async fn install_manifest(&self, manifest: Manifest) {
        let version = manifest.version.clone();
        self.set(State::Working { version: version.clone() });
        let mut inner_result = self.download_and_apply(&manifest).await;
        if let Err(e) = &mut inner_result {
            *e = format!("Ferrite {version} was not installed: {e}");
        }
        let mut inner = self.inner.lock().unwrap();
        match inner_result {
            Ok(()) => inner.state = State::Ready { version },
            Err(e) => {
                inner.failed = Some(version.clone());
                inner.state = State::Available { version };
                inner.error = Some(e);
            }
        }
    }

    async fn download_and_apply(&self, manifest: &Manifest) -> Result<(), String> {
        let asset = self.target.asset;
        let expected = manifest.files.get(asset).ok_or_else(|| format!("the release has no {asset}"))?;
        let url = format!("{}/download/v{}/{asset}", self.base, manifest.version);
        let data = self.fetch(&url, DOWNLOAD_LIMIT).await?;
        if sha256_hex(&data) != *expected {
            return Err("the download does not match its signed checksum".into());
        }
        let path = self.target.dir.join(asset);
        std::fs::create_dir_all(&self.target.dir).and_then(|_| std::fs::write(&path, &data)).map_err(|e| format!("could not save the download: {e}"))?;
        let result = tokio::task::block_in_place(|| match &self.target.apply {
            Some(apply) => apply(&path),
            None => Err("this copy cannot update itself".into()),
        });
        let _ = std::fs::remove_file(&path);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn keypair() -> (Ed25519KeyPair, [u8; 32]) {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let public = pair.public_key().as_ref().try_into().unwrap();
        (pair, public)
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("v1.0.0", "0.99.99"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("latest", "0.1.0"));
        assert!(!newer("1.0", "0.1.0"));
    }

    #[test]
    fn a_pem_public_key_is_read() {
        // RFC 8410, section 10.1.
        let pem = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAGb9ECWmEzf6FQbrBZ9w7lshQhqowtrbLDFw4rXAxZuE=\n-----END PUBLIC KEY-----\n";
        let key = key_from_pem(pem).unwrap();
        assert_eq!(key[..4], [0x19, 0xbf, 0x44, 0x09]);
        assert_eq!(key_from_pem(""), None);
        assert_eq!(key_from_pem("-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----"), None);
    }

    /// A key file that does not parse would silently turn updates off.
    #[test]
    fn the_key_this_build_carries_is_readable() {
        assert_eq!(public_key().is_some(), !PUBLIC_KEY_PEM.trim().is_empty());
    }

    #[test]
    fn only_a_manifest_we_signed_is_read() {
        let (pair, public) = keypair();
        let manifest = br#"{"version":"0.2.0","files":{"a.zip":"ABCD"}}"#;
        let sig = pair.sign(manifest);
        let m = verified(manifest, sig.as_ref(), &public).unwrap();
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.files["a.zip"], "abcd");

        let tampered = br#"{"version":"0.3.0","files":{"a.zip":"ABCD"}}"#;
        assert!(verified(tampered, sig.as_ref(), &public).is_err());
        assert!(verified(manifest, sig.as_ref(), &[1; 32]).is_err());
        assert!(verified(manifest, &[0; 64], &public).is_err());
        let no_version = br#"{"files":{}}"#;
        assert!(verified(no_version, pair.sign(no_version).as_ref(), &public).is_err());
    }

    /// A release server on loopback: answers each path with the given bytes.
    async fn serve(files: HashMap<String, Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let files = files.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = request.split_whitespace().nth(1).unwrap_or("");
                    let (status, body) = match files.get(path) {
                        Some(b) => ("200 OK", b.clone()),
                        None => ("404 Not Found", Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        base
    }

    fn release(version: &str, asset: &[u8], listed_sum: &str) -> HashMap<String, Vec<u8>> {
        let (pair, _) = keypair();
        let manifest = format!(r#"{{"version":"{version}","files":{{"app.bin":"{listed_sum}"}}}}"#).into_bytes();
        let sig = pair.sign(&manifest).as_ref().to_vec();
        HashMap::from([
            ("/latest/download/update.json".to_string(), manifest),
            ("/latest/download/update.json.sig".to_string(), sig),
            (format!("/download/v{version}/app.bin"), asset.to_vec()),
        ])
    }

    fn updater(base: String, dir: &Path, applied: Arc<AtomicUsize>, can_apply: bool) -> Arc<Updater> {
        let apply: Apply = Box::new(move |path| {
            assert_eq!(std::fs::read(path).unwrap(), b"new build");
            applied.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let target = Target { asset: "app.bin", dir: dir.to_path_buf(), apply: can_apply.then_some(apply) };
        Arc::new(Updater::new(&tokio::runtime::Handle::current(), target, Some(keypair().1), base, "0.1.0"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_newer_signed_release_is_downloaded_checked_and_applied() {
        let dir = tempfile::tempdir().unwrap();
        let applied = Arc::new(AtomicUsize::new(0));
        let base = serve(release("0.2.0", b"new build", &sha256_hex(b"new build"))).await;
        let u = updater(base, dir.path(), applied.clone(), true);

        let manifest = u.check().await.unwrap().expect("0.2.0 is newer than 0.1.0");
        u.found(manifest, true).await;
        assert_eq!(u.state(), State::Ready { version: "0.2.0".into() });
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert!(!dir.path().join("app.bin").exists(), "the download is removed once applied");
        // What is installed is no longer news.
        assert_eq!(u.check().await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn notify_mode_and_portable_copies_only_report() {
        let dir = tempfile::tempdir().unwrap();
        let applied = Arc::new(AtomicUsize::new(0));
        let base = serve(release("0.2.0", b"new build", &sha256_hex(b"new build"))).await;

        let u = updater(base.clone(), dir.path(), applied.clone(), true);
        let manifest = u.check().await.unwrap().unwrap();
        u.found(manifest, false).await;
        assert_eq!(u.state(), State::Available { version: "0.2.0".into() });
        assert_eq!(applied.load(Ordering::SeqCst), 0);

        let portable = updater(base, dir.path(), applied.clone(), false);
        let manifest = portable.check().await.unwrap().unwrap();
        portable.found(manifest, true).await;
        assert_eq!(portable.state(), State::Available { version: "0.2.0".into() });
        assert_eq!(applied.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_download_that_is_not_the_signed_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let applied = Arc::new(AtomicUsize::new(0));
        let base = serve(release("0.2.0", b"something else", &sha256_hex(b"new build"))).await;
        let u = updater(base, dir.path(), applied.clone(), true);
        let manifest = u.check().await.unwrap().unwrap();
        u.found(manifest, true).await;
        assert_eq!(u.state(), State::Available { version: "0.2.0".into() });
        assert!(u.take_error().unwrap().contains("checksum"));
        assert_eq!(applied.load(Ordering::SeqCst), 0);

        // The next look does not fetch the same version again by itself:
        // it waits for the user, or for a newer release.
        let manifest = u.check().await.unwrap().unwrap();
        u.found(manifest, true).await;
        assert_eq!(u.state(), State::Available { version: "0.2.0".into() });
        assert_eq!(u.take_error(), None, "nothing was tried, so nothing failed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn old_unsigned_and_keyless_are_all_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let applied = Arc::new(AtomicUsize::new(0));

        // The same version, or an older one, is not an update.
        let base = serve(release("0.1.0", b"new build", &sha256_hex(b"new build"))).await;
        assert_eq!(updater(base, dir.path(), applied.clone(), true).check().await.unwrap(), None);

        // A manifest changed after signing.
        let mut files = release("0.2.0", b"new build", &sha256_hex(b"new build"));
        files.get_mut("/latest/download/update.json").unwrap().push(b' ');
        let base = serve(files).await;
        assert!(updater(base.clone(), dir.path(), applied.clone(), true).check().await.is_err());

        // A build without a key trusts nothing.
        let target = Target { asset: "app.bin", dir: dir.path().to_path_buf(), apply: None };
        let keyless = Updater::new(&tokio::runtime::Handle::current(), target, None, base, "0.1.0");
        assert_eq!(keyless.check().await.unwrap(), None);
    }
}
