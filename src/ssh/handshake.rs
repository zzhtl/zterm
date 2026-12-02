use super::HostKey;
use anyhow::{Result, bail};
use parking_lot::Mutex;
use russh::client;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, sleep_until};

pub(super) async fn connect<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    config: Arc<client::Config>,
    stream: S,
    check: HostKey,
    dialog: watch::Receiver<bool>,
    idle_timeout: Duration,
) -> Result<client::Handle<HostKey>> {
    let (completed, completion) = oneshot::channel();
    let idle_since = Arc::new(Mutex::new(Instant::now()));
    let stream = HandshakeStream {
        inner: Some(stream),
        pending: Some((completion, idle_since.clone())),
    };
    let handle = wait_for_handshake(
        client::connect_stream(config, stream, check),
        dialog,
        &idle_since,
        idle_timeout,
    )
    .await?;
    let _ = completed.send(());
    Ok(handle)
}

/// Expire after an idle interval, excluding time spent confirming the first host key.
async fn wait_for_handshake<T>(
    handshake: impl Future<Output = Result<T>>,
    mut confirming: watch::Receiver<bool>,
    idle_since: &Mutex<Instant>,
    idle_timeout: Duration,
) -> Result<T> {
    tokio::pin!(handshake);
    let mut observing = true;
    loop {
        let in_dialog = observing && *confirming.borrow_and_update();
        let deadline = *idle_since.lock() + idle_timeout;
        tokio::select! {
            biased;
            result = &mut handshake => return result,
            changed = confirming.changed(), if observing => {
                observing = changed.is_ok();
                if observing && !*confirming.borrow() {
                    *idle_since.lock() = Instant::now();
                }
            }
            _ = sleep_until(deadline), if !in_dialog => {
                // Reads advance the deadline without waking this task on every packet.
                if idle_since.lock().elapsed() >= idle_timeout {
                    bail!("SSH 握手超时，连续 {} 秒未收到服务器的握手数据", idle_timeout.as_secs());
                }
            }
        }
    }
}

// russh runs the key exchange in a separate task after reading the peer ID.
// Dropping the caller must also wake that task and release the socket or channel.
struct HandshakeStream<S> {
    inner: Option<S>,
    pending: Option<(oneshot::Receiver<()>, Arc<Mutex<Instant>>)>,
}

impl<S: Unpin> HandshakeStream<S> {
    fn stream(&mut self, cx: &mut Context<'_>) -> io::Result<Pin<&mut S>> {
        if let Some((completion, _)) = &mut self.pending
            && let Poll::Ready(outcome) = Pin::new(completion).poll(cx)
        {
            self.pending = None;
            if outcome.is_err() {
                self.inner = None;
            }
        }
        self.inner
            .as_mut()
            .map(Pin::new)
            .ok_or_else(|| io::ErrorKind::ConnectionAborted.into())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for HandshakeStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = self.stream(cx)?.poll_read(cx, buf);
        if let Some((_, idle_since)) = &self.pending
            && buf.filled().len() > before
        {
            *idle_since.lock() = Instant::now();
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HandshakeStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.stream(cx)?.poll_write(cx, buf)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.stream(cx)?.poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream(cx)?.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream(cx)?.poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use anyhow::{Context as _, ensure};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, duplex};
    use tokio::time::{sleep, timeout};

    #[tokio::test]
    async fn user_confirmation_pauses_but_does_not_remove_the_network_deadline() {
        let (dialog, waiting) = watch::channel(false);
        let (decided, decision) = oneshot::channel();
        let limit = Duration::from_millis(50);
        let handshake = async move {
            dialog.send(true)?;
            sleep(limit * 3).await;
            dialog.send(false)?;
            let _ = decided.send(());
            std::future::pending::<Result<()>>().await
        };
        let result = timeout(
            Duration::from_secs(3),
            wait_for_handshake(handshake, waiting, &Mutex::new(Instant::now()), limit),
        )
        .await
        .expect("network timer never resumed");
        assert!(
            decision.await.is_ok(),
            "timed out during host key confirmation"
        );
        assert!(result.unwrap_err().to_string().contains("SSH 握手超时"));
    }

    #[tokio::test]
    async fn incoming_data_renews_the_timeout_until_key_exchange_stalls() -> Result<()> {
        let limit = Duration::from_millis(400);
        let (stream, peer) = duplex(65536);
        let peer = tokio::spawn(async move {
            let mut peer = BufReader::new(peer);
            let mut id = String::new();
            peer.read_line(&mut id).await?;
            ensure!(id.starts_with("SSH-2.0-"), "missing client identification");
            // The identification takes longer than one idle interval to arrive.
            for chunk in [b"SSH-".as_slice(), b"2.0-", b"zterm-", b"test"] {
                peer.get_mut().write_all(chunk).await?;
                sleep(limit / 3).await;
            }
            let last_reply = Instant::now();
            peer.get_mut().write_all(b"\r\n").await?;
            let mut exchange = Vec::new();
            peer.read_to_end(&mut exchange).await?;
            ensure!(!exchange.is_empty(), "key exchange never started");
            ensure!(
                last_reply.elapsed() >= limit,
                "timed out before a full idle interval"
            );
            anyhow::Ok(())
        });
        let (confirming, dialog) = watch::channel(false);
        let check = HostKey {
            host: "localhost".into(),
            port: 22,
            store: "unused".into(),
            session: Session::new(&Default::default()).0,
            confirming: Some(confirming),
        };
        let result = connect(Default::default(), stream, check, dialog, limit).await;
        let error = result.err().context("stalled key exchange succeeded")?;
        ensure!(error.to_string().contains("SSH 握手超时"), "{error:#}");
        timeout(Duration::from_secs(2), peer)
            .await
            .context("SSH transport stayed open after timeout")??
    }
}
