//! Reaching peers through a SOCKS5 or HTTP proxy.

use std::io;
use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyKind {
    Socks5,
    /// An HTTP proxy that allows `CONNECT` to any port.
    Http,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    /// User name and password, if the proxy wants them.
    pub auth: Option<(String, String)>,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password: this ends up in logs and panics.
        write!(f, "{:?} proxy {}:{}{}", self.kind, self.host, self.port, if self.auth.is_some() { " (with sign-in)" } else { "" })
    }
}

fn refused(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionRefused, why.into())
}

impl Proxy {
    /// The proxy as a URL for the HTTP client. Host names of trackers are
    /// resolved by the proxy, not here.
    pub(crate) fn url(&self) -> String {
        let scheme = match self.kind {
            ProxyKind::Socks5 => "socks5h",
            ProxyKind::Http => "http",
        };
        let host = if self.host.contains(':') && !self.host.starts_with('[') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{scheme}://{host}:{}", self.port)
    }

    /// Open a connection to `target` through the proxy.
    pub async fn connect(&self, target: SocketAddr) -> io::Result<TcpStream> {
        let mut stream = TcpStream::connect((self.host.trim_matches(['[', ']']), self.port)).await?;
        match self.kind {
            ProxyKind::Socks5 => self.socks5(&mut stream, target).await?,
            ProxyKind::Http => self.http_connect(&mut stream, target).await?,
        }
        Ok(stream)
    }

    async fn socks5(&self, s: &mut TcpStream, target: SocketAddr) -> io::Result<()> {
        // Offer "no sign-in", and "user name and password" if we have them.
        let offer: &[u8] = if self.auth.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
        s.write_all(offer).await?;
        let mut choice = [0u8; 2];
        s.read_exact(&mut choice).await?;
        match choice {
            [5, 0] => {}
            [5, 2] => {
                let Some((user, password)) = &self.auth else { return Err(refused("the proxy wants a user name and password")) };
                if user.len() > 255 || password.len() > 255 {
                    return Err(refused("user name or password too long for SOCKS5"));
                }
                let mut msg = vec![1, user.len() as u8];
                msg.extend_from_slice(user.as_bytes());
                msg.push(password.len() as u8);
                msg.extend_from_slice(password.as_bytes());
                s.write_all(&msg).await?;
                let mut reply = [0u8; 2];
                s.read_exact(&mut reply).await?;
                if reply[1] != 0 {
                    return Err(refused("the proxy rejected the user name or password"));
                }
            }
            [5, _] => return Err(refused("the proxy accepts none of our sign-in methods")),
            _ => return Err(refused("not a SOCKS5 proxy")),
        }

        let mut request = vec![5, 1, 0];
        match target {
            SocketAddr::V4(a) => {
                request.push(1);
                request.extend_from_slice(&a.ip().octets());
            }
            SocketAddr::V6(a) => {
                request.push(4);
                request.extend_from_slice(&a.ip().octets());
            }
        }
        request.extend_from_slice(&target.port().to_be_bytes());
        s.write_all(&request).await?;

        let mut head = [0u8; 4];
        s.read_exact(&mut head).await?;
        if head[0] != 5 {
            return Err(refused("not a SOCKS5 proxy"));
        }
        if head[1] != 0 {
            let why = match head[1] {
                1 => "general failure",
                2 => "not allowed by its rules",
                3 => "network unreachable",
                4 => "host unreachable",
                5 => "connection refused",
                6 => "timed out",
                7 => "command not supported",
                8 => "address type not supported",
                _ => "unknown error",
            };
            return Err(refused(format!("the proxy could not connect: {why}")));
        }
        // The address the proxy bound: read it off the stream and ignore it.
        let rest = match head[3] {
            1 => 4,
            4 => 16,
            3 => {
                let mut len = [0u8; 1];
                s.read_exact(&mut len).await?;
                len[0] as usize
            }
            _ => return Err(refused("malformed SOCKS5 reply")),
        };
        let mut bound = [0u8; 257];
        s.read_exact(&mut bound[..rest + 2]).await?;
        Ok(())
    }

    async fn http_connect(&self, s: &mut TcpStream, target: SocketAddr) -> io::Result<()> {
        let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some((user, password)) = &self.auth {
            request.push_str(&format!("Proxy-Authorization: Basic {}\r\n", base64(format!("{user}:{password}").as_bytes())));
        }
        request.push_str("\r\n");
        s.write_all(request.as_bytes()).await?;

        // One byte at a time, so nothing of the peer's data is swallowed.
        let mut head = Vec::with_capacity(128);
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() >= 8192 {
                return Err(refused("the proxy's answer is too long"));
            }
            head.push(s.read_u8().await?);
        }
        let text = String::from_utf8_lossy(&head);
        let status = text.lines().next().unwrap_or("");
        let code = status.split_whitespace().nth(1).unwrap_or("");
        if !status.starts_with("HTTP/1.") || !code.starts_with('2') {
            return Err(refused(format!("the proxy answered: {status}")));
        }
        Ok(())
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64() {
        for (plain, encoded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("user:pa ss", "dXNlcjpwYSBzcw==")] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn urls_and_debug() {
        let mut p = Proxy { kind: ProxyKind::Socks5, host: "proxy.example".into(), port: 1080, auth: Some(("me".into(), "secret".into())) };
        assert_eq!(p.url(), "socks5h://proxy.example:1080");
        assert!(!format!("{p:?}").contains("secret"));
        p.kind = ProxyKind::Http;
        p.host = "::1".into();
        assert_eq!(p.url(), "http://[::1]:1080");
    }
}
