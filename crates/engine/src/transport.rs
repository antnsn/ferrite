//! What a peer connection runs over: TCP or µTP, behind one type, so that
//! everything above it (encryption, the peer protocol) is the same for both.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use crate::utp::UtpStream;

/// Which transports peer connections may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Transport {
    /// TCP, and µTP for peers that TCP does not reach; both are accepted.
    #[default]
    Both,
    Tcp,
    Utp,
}

pub(crate) enum Io {
    Tcp(TcpStream),
    Utp(UtpStream),
}

pub(crate) enum IoRead {
    Tcp(OwnedReadHalf),
    Utp(UtpStream),
}

pub(crate) enum IoWrite {
    Tcp(OwnedWriteHalf),
    Utp(UtpStream),
}

impl Io {
    /// Separate halves, for a reader and a writer task.
    pub fn split(self) -> (IoRead, IoWrite) {
        match self {
            Io::Tcp(stream) => {
                let _ = stream.set_nodelay(true);
                let (rd, wr) = stream.into_split();
                (IoRead::Tcp(rd), IoWrite::Tcp(wr))
            }
            Io::Utp(stream) => (IoRead::Utp(stream.clone()), IoWrite::Utp(stream)),
        }
    }
}

impl AsyncRead for Io {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Io::Utp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncRead for IoRead {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            IoRead::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            IoRead::Utp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Io::Utp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_flush(cx),
            Io::Utp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Io::Utp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

impl AsyncWrite for IoWrite {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            IoWrite::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            IoWrite::Utp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            IoWrite::Tcp(s) => Pin::new(s).poll_flush(cx),
            IoWrite::Utp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            IoWrite::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            IoWrite::Utp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}
