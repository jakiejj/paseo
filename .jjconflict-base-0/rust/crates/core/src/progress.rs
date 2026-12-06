//! Connection liveness measured in bytes rather than whole WebSocket
//! messages, so a large message trickling over a slow link keeps both ends
//! of the socket alive.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// When a [`Tracked`] socket last showed the peer alive.
#[derive(Clone)]
pub(crate) struct Progress(Arc<Mutex<tokio::time::Instant>>);

impl Default for Progress {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(tokio::time::Instant::now())))
    }
}

impl Progress {
    pub(crate) fn touch(&self) {
        *crate::lock(&self.0) = tokio::time::Instant::now();
    }

    /// Resolves once nothing moved for `idle`.
    pub(crate) async fn stalled(&self, idle: Duration) {
        loop {
            let at = *crate::lock(&self.0) + idle;
            if tokio::time::Instant::now() >= at {
                return;
            }
            tokio::time::sleep_until(at).await;
        }
    }
}

/// A stream (TCP, or the local Unix socket) that records [`Progress`] on every byte read, and on a write
/// that completes after the send buffer was full (the peer acked data).
/// A write straight into a buffer with room proves nothing: our own pings to
/// a dead peer land there for minutes.
pub(crate) struct Tracked<S = TcpStream> {
    inner: S,
    progress: Progress,
    write_blocked: bool,
}

impl<S> Tracked<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            progress: Progress::default(),
            write_blocked: false,
        }
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.progress
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tracked<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.progress.touch();
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tracked<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        match r {
            Poll::Pending => self.write_blocked = true,
            Poll::Ready(Ok(n)) if n > 0 && self.write_blocked => {
                self.write_blocked = false;
                self.progress.touch();
            }
            _ => {}
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes trickling in slower than whole messages keep the socket live;
    /// silence does not.
    #[tokio::test]
    async fn trickling_bytes_count_as_progress() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let peer = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await?;
            for _ in 0..10 {
                s.write_all(b"x").await?;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            anyhow::Ok(())
        });
        let mut tracked = Tracked::new(TcpStream::connect(addr).await?);
        let progress = tracked.progress().clone();
        let idle = Duration::from_millis(150);
        let mut buf = [0u8; 10];
        let read_all = async {
            let mut got = 0;
            while got < buf.len() {
                got += tracked.read(&mut buf[got..]).await?;
            }
            anyhow::Ok(())
        };
        tokio::select! {
            r = read_all => r?,
            _ = progress.stalled(idle) => anyhow::bail!("stalled while bytes arrived"),
        }
        let quiet = tokio::time::Instant::now();
        progress.stalled(idle).await;
        assert!(quiet.elapsed() >= Duration::from_millis(100));

        // Writes the kernel buffers at once (pings to a dead peer) do not
        // count.
        let quiet = tokio::time::Instant::now();
        let pings = async {
            loop {
                tracked.write_all(b"p").await?;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        };
        tokio::select! {
            r = pings => r?,
            _ = progress.stalled(idle) => {}
        }
        assert!(quiet.elapsed() < Duration::from_secs(2));
        peer.abort();
        Ok(())
    }
}
