//! Peer wire protocol framing (BEP 3).

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::metainfo::InfoHash;

const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";
pub const HANDSHAKE_LEN: usize = 68;
/// Largest frame we accept: a bitfield for ~16M pieces, far above any block.
const MAX_FRAME: usize = 2 * 1024 * 1024;

pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: InfoHash,
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub fn encode(info_hash: &InfoHash, peer_id: &[u8; 20]) -> [u8; HANDSHAKE_LEN] {
        let mut out = [0u8; HANDSHAKE_LEN];
        out[0] = 19;
        out[1..20].copy_from_slice(PROTOCOL);
        out[25] = 0x10; // extension protocol (BEP 10)
        out[27] = 0x01; // DHT (BEP 5)
        out[28..48].copy_from_slice(info_hash);
        out[48..68].copy_from_slice(peer_id);
        out
    }

    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Handshake> {
        let mut buf = [0u8; HANDSHAKE_LEN];
        r.read_exact(&mut buf).await?;
        if buf[0] != 19 || &buf[1..20] != PROTOCOL {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a BitTorrent handshake"));
        }
        Ok(Handshake {
            reserved: buf[20..28].try_into().unwrap(),
            info_hash: buf[28..48].try_into().unwrap(),
            peer_id: buf[48..68].try_into().unwrap(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(Vec<u8>),
    Request { index: u32, begin: u32, length: u32 },
    Piece { index: u32, begin: u32, data: Vec<u8> },
    Cancel { index: u32, begin: u32, length: u32 },
    /// The peer's DHT UDP port (BEP 5).
    Port(u16),
    /// Extension protocol message (BEP 10); id 0 is the extension handshake.
    Extended { id: u8, payload: Vec<u8> },
    /// Any message id we do not implement.
    Unknown(u8),
}

fn bad(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}

impl Message {
    pub fn encode(&self, out: &mut Vec<u8>) {
        fn head(out: &mut Vec<u8>, len: u32, id: u8) {
            out.extend_from_slice(&len.to_be_bytes());
            out.push(id);
        }
        match self {
            Message::KeepAlive => out.extend_from_slice(&0u32.to_be_bytes()),
            Message::Choke => head(out, 1, 0),
            Message::Unchoke => head(out, 1, 1),
            Message::Interested => head(out, 1, 2),
            Message::NotInterested => head(out, 1, 3),
            Message::Have(i) => {
                head(out, 5, 4);
                out.extend_from_slice(&i.to_be_bytes());
            }
            Message::Bitfield(b) => {
                head(out, 1 + b.len() as u32, 5);
                out.extend_from_slice(b);
            }
            Message::Request { index, begin, length } | Message::Cancel { index, begin, length } => {
                head(out, 13, if matches!(self, Message::Request { .. }) { 6 } else { 8 });
                out.extend_from_slice(&index.to_be_bytes());
                out.extend_from_slice(&begin.to_be_bytes());
                out.extend_from_slice(&length.to_be_bytes());
            }
            Message::Piece { index, begin, data } => {
                head(out, 9 + data.len() as u32, 7);
                out.extend_from_slice(&index.to_be_bytes());
                out.extend_from_slice(&begin.to_be_bytes());
                out.extend_from_slice(data);
            }
            Message::Port(p) => {
                head(out, 3, 9);
                out.extend_from_slice(&p.to_be_bytes());
            }
            Message::Extended { id, payload } => {
                head(out, 2 + payload.len() as u32, 20);
                out.push(*id);
                out.extend_from_slice(payload);
            }
            Message::Unknown(_) => {}
        }
    }

    /// Read one frame. Not cancel-safe: run it in a dedicated reader task.
    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Message> {
        let len = r.read_u32().await? as usize;
        if len == 0 {
            return Ok(Message::KeepAlive);
        }
        if len > MAX_FRAME {
            return Err(bad("frame too large"));
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await?;
        let id = body[0];
        let p = &body[1..];
        let fixed = |n: usize| if p.len() == n { Ok(()) } else { Err(bad("bad message length")) };
        Ok(match id {
            0 => fixed(0).map(|_| Message::Choke)?,
            1 => fixed(0).map(|_| Message::Unchoke)?,
            2 => fixed(0).map(|_| Message::Interested)?,
            3 => fixed(0).map(|_| Message::NotInterested)?,
            4 => fixed(4).map(|_| Message::Have(u32_at(p, 0)))?,
            5 => Message::Bitfield(p.to_vec()),
            6 | 8 => {
                fixed(12)?;
                let (index, begin, length) = (u32_at(p, 0), u32_at(p, 4), u32_at(p, 8));
                if id == 6 {
                    Message::Request { index, begin, length }
                } else {
                    Message::Cancel { index, begin, length }
                }
            }
            7 => {
                if p.len() < 8 {
                    return Err(bad("bad piece message"));
                }
                let (index, begin) = (u32_at(p, 0), u32_at(p, 4));
                body.drain(..9);
                Message::Piece { index, begin, data: body }
            }
            9 => fixed(2).map(|_| Message::Port(u16::from_be_bytes([p[0], p[1]])))?,
            20 => {
                if p.is_empty() {
                    return Err(bad("bad extended message"));
                }
                let id = p[0];
                body.drain(..2);
                Message::Extended { id, payload: body }
            }
            other => Message::Unknown(other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrip() {
        let msgs = vec![
            Message::KeepAlive,
            Message::Choke,
            Message::Unchoke,
            Message::Interested,
            Message::NotInterested,
            Message::Have(7),
            Message::Bitfield(vec![0xF0, 0x01]),
            Message::Request { index: 1, begin: 2, length: 3 },
            Message::Piece { index: 4, begin: 5, data: vec![9; 100] },
            Message::Cancel { index: 1, begin: 2, length: 3 },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            m.encode(&mut buf);
        }
        let mut r = &buf[..];
        for m in &msgs {
            assert_eq!(&Message::read(&mut r).await.unwrap(), m);
        }
        assert!(r.is_empty());
    }
}

impl Handshake {
    pub fn supports_extensions(&self) -> bool {
        self.reserved[5] & 0x10 != 0
    }
    pub fn supports_dht(&self) -> bool {
        self.reserved[7] & 0x01 != 0
    }
}
