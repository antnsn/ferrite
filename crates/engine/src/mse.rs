//! Protocol encryption (Message Stream Encryption, "MSE/PE"): a
//! Diffie-Hellman exchange keyed by the info-hash hides the BitTorrent
//! handshake, and the rest of the stream is RC4 or, by agreement, plain.
//!
//! This is obfuscation against traffic shaping, not secrecy: anyone who
//! knows the info-hash can follow along.
//!
//! ```text
//! A -> B: Ya, PadA
//! B -> A: Yb, PadB
//! A -> B: HASH('req1', S), HASH('req2', SKEY) xor HASH('req3', S),
//!         ENCRYPT(VC, crypto_provide, len(PadC), PadC, len(IA)), ENCRYPT(IA)
//! B -> A: ENCRYPT(VC, crypto_select, len(PadD), PadD), then the payload
//! ```

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::time::timeout;

use crate::metainfo::InfoHash;
use crate::settings::Encryption;
use crate::torrent::Ctx;
use crate::transport::{Io, IoRead, IoWrite, Transport};
use crate::wire::{HANDSHAKE_LEN, Handshake};

/// The 768-bit prime every client uses; the generator is 2.
const PRIME: [u8; 96] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34, 0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1,
    0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74, 0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37, 0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45,
    0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6, 0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x3A, 0x36, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x05, 0x63,
];
const KEY_LEN: usize = 96;
const MAX_PAD: usize = 512;
const PLAIN: u32 = 1;
const RC4: u32 = 2;
/// How a plain BitTorrent handshake starts.
const PLAIN_START: &[u8; 20] = b"\x13BitTorrent protocol";

pub(crate) struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    /// Keyed, with the first 1024 bytes of keystream thrown away as the
    /// protocol requires.
    fn new(key: &[u8]) -> Rc4 {
        let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        let mut rc4 = Rc4 { s, i: 0, j: 0 };
        rc4.apply(&mut [0u8; 1024]);
        rc4
    }

    /// Encrypt or decrypt in place; the two are the same operation.
    pub fn apply(&mut self, data: &mut [u8]) {
        let (mut i, mut j) = (self.i, self.j);
        for b in data {
            i = i.wrapping_add(1);
            j = j.wrapping_add(self.s[i as usize]);
            self.s.swap(i as usize, j as usize);
            *b ^= self.s[self.s[i as usize].wrapping_add(self.s[j as usize]) as usize];
        }
        (self.i, self.j) = (i, j);
    }
}

fn bad(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn hash(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn random(len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    getrandom::getrandom(&mut out).expect("the OS random source works");
    out
}

fn random_pad() -> Vec<u8> {
    let n = u16::from_be_bytes(random(2).try_into().unwrap()) as usize % (MAX_PAD + 1);
    random(n)
}

fn to_key(n: &BigUint) -> [u8; KEY_LEN] {
    let bytes = n.to_bytes_be();
    let mut out = [0u8; KEY_LEN];
    out[KEY_LEN - bytes.len()..].copy_from_slice(&bytes);
    out
}

/// One side's half of the key exchange.
struct KeyExchange {
    secret: BigUint,
    public: [u8; KEY_LEN],
}

impl KeyExchange {
    fn new() -> KeyExchange {
        // 160 bits of exponent, as the specification recommends.
        let secret = BigUint::from_bytes_be(&random(20));
        let public = to_key(&BigUint::from(2u8).modpow(&secret, &BigUint::from_bytes_be(&PRIME)));
        KeyExchange { secret, public }
    }

    /// The shared secret, unless the other side sent a degenerate key.
    fn shared(&self, theirs: &[u8; KEY_LEN]) -> io::Result<[u8; KEY_LEN]> {
        let p = BigUint::from_bytes_be(&PRIME);
        let y = BigUint::from_bytes_be(theirs);
        if y <= BigUint::from(1u8) || y >= &p - 1u8 {
            return Err(bad("degenerate key"));
        }
        Ok(to_key(&y.modpow(&self.secret, &p)))
    }
}

/// Read until the last bytes read equal `marker`, giving up after
/// `limit` bytes.
async fn sync(stream: &mut Io, marker: &[u8], limit: usize) -> io::Result<()> {
    let mut window = vec![0u8; marker.len()];
    stream.read_exact(&mut window).await?;
    let mut read = marker.len();
    while window != marker {
        if read >= limit {
            return Err(bad("no encryption handshake"));
        }
        window.rotate_left(1);
        *window.last_mut().unwrap() = stream.read_u8().await?;
        read += 1;
    }
    Ok(())
}

/// A peer connection after the handshakes: plain or RC4 in each direction.
pub(crate) struct Secured {
    stream: Io,
    enc: Option<Rc4>,
    dec: Option<Rc4>,
    /// Already decrypted bytes that arrived with the encryption handshake.
    early: Vec<u8>,
    early_pos: usize,
}

fn poll_decrypt<R: AsyncRead + Unpin>(
    inner: &mut R,
    dec: &mut Option<Rc4>,
    early: &[u8],
    early_pos: &mut usize,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    if *early_pos < early.len() {
        let n = (early.len() - *early_pos).min(buf.remaining());
        buf.put_slice(&early[*early_pos..*early_pos + n]);
        *early_pos += n;
        return Poll::Ready(Ok(()));
    }
    let before = buf.filled().len();
    let result = Pin::new(inner).poll_read(cx, buf);
    if let (Poll::Ready(Ok(())), Some(rc4)) = (&result, dec) {
        rc4.apply(&mut buf.filled_mut()[before..]);
    }
    result
}

impl AsyncRead for Secured {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = &mut *self;
        poll_decrypt(&mut me.stream, &mut me.dec, &me.early, &mut me.early_pos, cx, buf)
    }
}

impl Secured {
    fn plain(stream: Io) -> Secured {
        Secured { stream, enc: None, dec: None, early: Vec::new(), early_pos: 0 }
    }

    /// Whether the payload is RC4-encrypted (the handshake may have been
    /// obfuscated either way).
    #[cfg(test)]
    pub fn encrypted(&self) -> bool {
        self.enc.is_some()
    }

    pub async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        match &mut self.enc {
            Some(rc4) => {
                let mut copy = data.to_vec();
                rc4.apply(&mut copy);
                self.stream.write_all(&copy).await
            }
            None => self.stream.write_all(data).await,
        }
    }

    pub fn split(self) -> (SecuredRead, SecuredWrite) {
        let (rd, wr) = self.stream.split();
        (SecuredRead { rd, dec: self.dec, early: self.early, early_pos: self.early_pos }, SecuredWrite { wr, enc: self.enc })
    }
}

pub(crate) struct SecuredRead {
    rd: IoRead,
    dec: Option<Rc4>,
    early: Vec<u8>,
    early_pos: usize,
}

impl AsyncRead for SecuredRead {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = &mut *self;
        poll_decrypt(&mut me.rd, &mut me.dec, &me.early, &mut me.early_pos, cx, buf)
    }
}

pub(crate) struct SecuredWrite {
    wr: IoWrite,
    enc: Option<Rc4>,
}

impl SecuredWrite {
    /// Send `data`, encrypting it in place first if the stream is encrypted.
    pub async fn send(&mut self, data: &mut [u8]) -> io::Result<()> {
        if let Some(rc4) = &mut self.enc {
            rc4.apply(data);
        }
        self.wr.write_all(data).await
    }
}

/// Start the encryption handshake on a fresh connection. `first` is sent
/// along as the initial payload (the BitTorrent handshake), which saves a
/// round trip. With `rc4_only` the plain alternative is not offered.
async fn initiate(mut stream: Io, info_hash: &InfoHash, first: &[u8], rc4_only: bool) -> io::Result<Secured> {
    let dh = KeyExchange::new();
    let mut hello = dh.public.to_vec();
    hello.extend_from_slice(&random_pad());
    stream.write_all(&hello).await?;

    let mut theirs = [0u8; KEY_LEN];
    stream.read_exact(&mut theirs).await?;
    let s = dh.shared(&theirs)?;
    let mut enc = Rc4::new(&hash(&[b"keyA", &s, info_hash]));
    let mut dec = Rc4::new(&hash(&[b"keyB", &s, info_hash]));

    let provide = if rc4_only { RC4 } else { RC4 | PLAIN };
    let mut msg = hash(&[b"req1", &s]).to_vec();
    let (req2, req3) = (hash(&[b"req2", info_hash]), hash(&[b"req3", &s]));
    msg.extend(req2.iter().zip(req3).map(|(a, b)| a ^ b));
    let mut secret = vec![0u8; 8]; // the verification constant
    secret.extend_from_slice(&provide.to_be_bytes());
    secret.extend_from_slice(&0u16.to_be_bytes()); // no PadC
    secret.extend_from_slice(&(first.len() as u16).to_be_bytes());
    secret.extend_from_slice(first);
    enc.apply(&mut secret);
    msg.extend_from_slice(&secret);
    stream.write_all(&msg).await?;

    // Their answer starts, after PadB, with the encrypted verification
    // constant: eight zero bytes, so simply the next eight of keystream.
    let mut marker = [0u8; 8];
    dec.apply(&mut marker);
    sync(&mut stream, &marker, MAX_PAD + marker.len()).await?;
    let mut reply = [0u8; 6];
    stream.read_exact(&mut reply).await?;
    dec.apply(&mut reply);
    let select = u32::from_be_bytes(reply[..4].try_into().unwrap());
    let pad = u16::from_be_bytes([reply[4], reply[5]]) as usize;
    if pad > MAX_PAD {
        return Err(bad("oversized padding"));
    }
    let mut padding = vec![0u8; pad];
    stream.read_exact(&mut padding).await?;
    dec.apply(&mut padding);

    match select {
        RC4 => Ok(Secured { stream, enc: Some(enc), dec: Some(dec), early: Vec::new(), early_pos: 0 }),
        PLAIN if !rc4_only => Ok(Secured::plain(stream)),
        _ => Err(bad("the peer chose a method that was not offered")),
    }
}

/// Answer an encryption handshake whose first bytes, `start`, have been
/// read already. `hashes` are the torrents the peer may be asking for; the
/// one it means is returned. Plain payload is chosen when the peer offers
/// it, unless `rc4_only`.
async fn respond(mut stream: Io, start: &[u8], hashes: &[InfoHash], rc4_only: bool) -> io::Result<(Secured, InfoHash)> {
    let mut theirs = [0u8; KEY_LEN];
    theirs[..start.len()].copy_from_slice(start);
    stream.read_exact(&mut theirs[start.len()..]).await?;
    let dh = KeyExchange::new();
    let s = dh.shared(&theirs)?;
    let mut hello = dh.public.to_vec();
    hello.extend_from_slice(&random_pad());
    stream.write_all(&hello).await?;

    sync(&mut stream, &hash(&[b"req1", &s]), MAX_PAD + 20).await?;
    let mut which = [0u8; 20];
    stream.read_exact(&mut which).await?;
    let req3 = hash(&[b"req3", &s]);
    let wanted: [u8; 20] = std::array::from_fn(|i| which[i] ^ req3[i]);
    let info_hash = *hashes.iter().find(|h| hash(&[b"req2", *h]) == wanted).ok_or_else(|| bad("unknown torrent"))?;
    let mut dec = Rc4::new(&hash(&[b"keyA", &s, &info_hash]));
    let mut enc = Rc4::new(&hash(&[b"keyB", &s, &info_hash]));

    let mut head = [0u8; 14];
    stream.read_exact(&mut head).await?;
    dec.apply(&mut head);
    if head[..8] != [0u8; 8] {
        return Err(bad("wrong verification constant"));
    }
    let provide = u32::from_be_bytes(head[8..12].try_into().unwrap());
    let pad = u16::from_be_bytes([head[12], head[13]]) as usize;
    if pad > MAX_PAD {
        return Err(bad("oversized padding"));
    }
    let mut rest = vec![0u8; pad + 2];
    stream.read_exact(&mut rest).await?;
    dec.apply(&mut rest);
    let early_len = u16::from_be_bytes([rest[pad], rest[pad + 1]]) as usize;
    // The initial payload is encrypted whatever is chosen for the rest.
    let mut early = vec![0u8; early_len];
    stream.read_exact(&mut early).await?;
    dec.apply(&mut early);

    let select = if provide & PLAIN != 0 && !rc4_only {
        PLAIN
    } else if provide & RC4 != 0 {
        RC4
    } else {
        return Err(bad("no acceptable encryption method offered"));
    };
    let mut reply = vec![0u8; 8];
    reply.extend_from_slice(&select.to_be_bytes());
    reply.extend_from_slice(&0u16.to_be_bytes()); // no PadD
    enc.apply(&mut reply);
    stream.write_all(&reply).await?;

    let (enc, dec) = if select == RC4 { (Some(enc), Some(dec)) } else { (None, None) };
    Ok((Secured { stream, enc, dec, early, early_pos: 0 }, info_hash))
}

/// Connect to a peer and exchange BitTorrent handshakes, encrypted or not
/// as the settings say, over TCP or µTP. `limit` bounds each attempt.
pub(crate) async fn connect(ctx: &Ctx, addr: SocketAddr, info_hash: &InfoHash, limit: Duration) -> io::Result<(Secured, Handshake)> {
    // A proxy carries TCP only.
    let utp = ctx.utp.as_ref().filter(|_| !ctx.live.proxies_peers());
    let order: &[bool] = match (ctx.live.transport(), utp) {
        (Transport::Tcp, _) | (_, None) => &[false],
        (Transport::Utp, _) => &[true],
        // Peers that TCP does not get to, or that take µTP only, are
        // tried again that way.
        (Transport::Both, _) => &[false, true],
    };
    let mut last = io::Error::from(io::ErrorKind::NotConnected);
    for &over_utp in order {
        let reached = AtomicBool::new(false);
        let dial = Dial { ctx, utp: utp.filter(|_| over_utp), addr, reached: &reached };
        match connect_over(ctx, &dial, info_hash, limit).await {
            Ok(done) => return Ok(done),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// How to reach a peer, and whether that has worked.
struct Dial<'a> {
    ctx: &'a Ctx,
    /// Set for µTP; TCP otherwise.
    utp: Option<&'a crate::utp::Utp>,
    addr: SocketAddr,
    reached: &'a AtomicBool,
}

impl Dial<'_> {
    async fn open(&self) -> io::Result<Io> {
        let stream = match self.utp {
            Some(utp) => Io::Utp(utp.connect(self.addr).await?),
            None => Io::Tcp(self.ctx.live.dial(self.addr).await?),
        };
        self.reached.store(true, Ordering::Relaxed);
        Ok(stream)
    }
}

async fn connect_over(ctx: &Ctx, dial: &Dial<'_>, info_hash: &InfoHash, limit: Duration) -> io::Result<(Secured, Handshake)> {
    let reached = dial.reached;
    let ours = Handshake::encode(info_hash, &ctx.peer_id);
    let policy = ctx.live.encryption();
    if policy != Encryption::Disable {
        let encrypted = timeout(limit, async {
            let stream = dial.open().await?;
            let mut conn = initiate(stream, info_hash, &ours, policy == Encryption::Require).await?;
            let theirs = Handshake::read(&mut conn).await?;
            Ok::<_, io::Error>((conn, theirs))
        })
        .await;
        match encrypted {
            Ok(Ok(done)) => return Ok(done),
            // Nobody there: asking again in the clear would only take as long.
            Ok(Err(e)) if !reached.load(Ordering::Relaxed) => return Err(e),
            Err(_) if !reached.load(Ordering::Relaxed) => return Err(io::ErrorKind::TimedOut.into()),
            _ if policy == Encryption::Require => return Err(bad("the peer does not support encryption")),
            // An old client, or a middlebox in the way: try it in the clear.
            _ => {}
        }
    }
    timeout(limit, async {
        let mut conn = Secured::plain(dial.open().await?);
        conn.send(&ours).await?;
        let theirs = Handshake::read(&mut conn).await?;
        Ok((conn, theirs))
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

/// Take an incoming connection through to the peer's BitTorrent handshake,
/// which is returned along with the connection. Our own handshake has not
/// been sent yet. `hashes` lists the torrents peers may connect for.
pub(crate) async fn accept(mut stream: Io, policy: Encryption, hashes: &[InfoHash]) -> io::Result<(Secured, Handshake)> {
    let mut start = [0u8; 20];
    stream.read_exact(&mut start).await?;
    if &start == PLAIN_START {
        if policy == Encryption::Require {
            return Err(bad("unencrypted connections are not accepted"));
        }
        let mut whole = [0u8; HANDSHAKE_LEN];
        whole[..20].copy_from_slice(&start);
        stream.read_exact(&mut whole[20..]).await?;
        return Ok((Secured::plain(stream), Handshake::read(&mut &whole[..]).await?));
    }
    if policy == Encryption::Disable {
        return Err(bad("encrypted connections are not accepted"));
    }
    let (mut conn, info_hash) = respond(stream, &start, hashes, policy == Encryption::Require).await?;
    let theirs = Handshake::read(&mut conn).await?;
    if theirs.info_hash != info_hash {
        return Err(bad("handshake for another torrent than the encryption was keyed to"));
    }
    Ok((conn, theirs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc4_matches_the_published_vectors() {
        // Without the discard, the classic test vectors apply.
        let raw = |key: &[u8], text: &[u8]| {
            let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
            let mut j = 0u8;
            for i in 0..256 {
                j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
                s.swap(i, j as usize);
            }
            let mut rc4 = Rc4 { s, i: 0, j: 0 };
            let mut out = text.to_vec();
            rc4.apply(&mut out);
            crate::hex(&out)
        };
        assert_eq!(raw(b"Key", b"Plaintext"), "bbf316e8d940af0ad3");
        assert_eq!(raw(b"Wiki", b"pedia"), "1021bf0420");
        assert_eq!(raw(b"Secret", b"Attack at dawn"), "45a01f645fc35b383552544b9bf5");

        // Applying it twice with the same key gives the text back.
        let mut data = b"some payload".to_vec();
        Rc4::new(b"k").apply(&mut data);
        assert_ne!(data, b"some payload");
        Rc4::new(b"k").apply(&mut data);
        assert_eq!(data, b"some payload");
    }

    #[test]
    fn key_exchange_agrees() {
        // The constant is the prime it should be: a wrong digit would
        // almost certainly make it composite.
        let p = BigUint::from_bytes_be(&PRIME);
        assert_eq!(p.bits(), 768);
        for base in [2u8, 3, 5, 7, 11, 13] {
            assert_eq!(BigUint::from(base).modpow(&(&p - 1u8), &p), BigUint::from(1u8), "Fermat test, base {base}");
        }
        let (a, b) = (KeyExchange::new(), KeyExchange::new());
        assert_eq!(a.shared(&b.public).unwrap(), b.shared(&a.public).unwrap());
        assert_ne!(a.public, b.public);
        let mut one = [0u8; KEY_LEN];
        assert!(a.shared(&one).is_err());
        one[KEY_LEN - 1] = 1;
        assert!(a.shared(&one).is_err());
        assert!(a.shared(&to_key(&(&p - 1u8))).is_err());
    }

    async fn pair() -> (Io, Io) {
        use tokio::net::TcpStream;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (a, b) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (Io::Tcp(a.unwrap()), Io::Tcp(b.unwrap().0))
    }

    #[tokio::test]
    async fn handshakes_in_every_mode() {
        let hashes = [[1u8; 20], [2u8; 20], [3u8; 20]];
        let wanted = hashes[1];
        let ours = Handshake::encode(&wanted, &[7u8; 20]);
        // (initiator offers RC4 only, responder insists on RC4) -> encrypted payload?
        for (a_rc4_only, b_rc4_only, encrypted) in [(false, false, false), (true, false, true), (false, true, true), (true, true, true)] {
            let (a, b) = pair().await;
            let responder = tokio::spawn(async move {
                let policy = if b_rc4_only { Encryption::Require } else { Encryption::Allow };
                let (mut conn, hs) = accept(b, policy, &hashes).await.unwrap();
                assert_eq!((hs.info_hash, hs.peer_id), (wanted, [7u8; 20]));
                conn.send(b"hello from b").await.unwrap();
                let mut got = [0u8; 12];
                conn.read_exact(&mut got).await.unwrap();
                assert_eq!(&got, b"hello from a");
                // The split halves carry on where the whole left off.
                let (mut rd, mut wr) = conn.split();
                wr.send(&mut b"more from b".to_vec()).await.unwrap();
                let mut got = [0u8; 11];
                rd.read_exact(&mut got).await.unwrap();
                assert_eq!(&got, b"more from a");
                rd.dec.is_some()
            });
            let mut conn = initiate(a, &wanted, &ours, a_rc4_only).await.unwrap();
            assert_eq!(conn.encrypted(), encrypted, "{a_rc4_only} {b_rc4_only}");
            let mut got = [0u8; 12];
            conn.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"hello from b");
            conn.send(b"hello from a").await.unwrap();
            let mut got = [0u8; 11];
            conn.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"more from b");
            conn.send(b"more from a").await.unwrap();
            assert_eq!(responder.await.unwrap(), encrypted);
        }
    }

    #[tokio::test]
    async fn refusals() {
        let hashes = [[1u8; 20]];
        // A torrent we do not have.
        let (a, b) = pair().await;
        let responder = tokio::spawn(async move { accept(b, Encryption::Allow, &hashes).await.err().map(|e| e.to_string()) });
        let _ = initiate(a, &[9u8; 20], &[], false).await;
        assert_eq!(responder.await.unwrap().as_deref(), Some("unknown torrent"));

        // Plain handshakes: taken unless encryption is required.
        for (policy, ok) in [(Encryption::Allow, true), (Encryption::Disable, true), (Encryption::Require, false)] {
            let (mut a, b) = pair().await;
            a.write_all(&Handshake::encode(&hashes[0], &[7u8; 20])).await.unwrap();
            let got = accept(b, policy, &hashes).await;
            assert_eq!(got.is_ok(), ok, "{policy:?}");
            if let Ok((conn, hs)) = got {
                assert!(!conn.encrypted() && hs.info_hash == hashes[0]);
            }
        }

        // Encrypted handshakes while encryption is off.
        let (a, b) = pair().await;
        let responder = tokio::spawn(async move { accept(b, Encryption::Disable, &hashes).await.is_err() });
        let _ = initiate(a, &hashes[0], &[], false).await;
        assert!(responder.await.unwrap());

        // Noise is given up on, not read for ever.
        let (mut a, b) = pair().await;
        let responder = tokio::spawn(async move { accept(b, Encryption::Allow, &hashes).await.is_err() });
        let mut noise = random(KEY_LEN + MAX_PAD + 200);
        noise[0] = 0x80; // a valid-looking key
        let _ = a.write_all(&noise).await;
        assert!(responder.await.unwrap());
    }
}
