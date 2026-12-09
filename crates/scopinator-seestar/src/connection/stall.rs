//! Limits on how long a connection may make no progress.
//!
//! A telescope that hangs with its sockets open (or drops off the network
//! without closing them) gives neither a read error nor an end of stream, so
//! without these a connection to it stays "connected" for as long as the
//! operating system keeps it, which can be for ever. Each limit turns such a
//! stall into an I/O error of kind [`TimedOut`](std::io::ErrorKind::TimedOut),
//! which the connection loops treat like any other: they close the socket and
//! reconnect.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::time::{Instant, Sleep};

/// Write all of `bytes`, or fail with `TimedOut` if that takes longer than
/// `limit`. A write only waits when the telescope has stopped taking data
/// and everything in between is full.
pub(crate) async fn write_within<W>(writer: &mut W, bytes: &[u8], limit: Duration) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    match tokio::time::timeout(limit, writer.write_all(bytes)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("the telescope took no data for {limit:?}"),
        )),
    }
}

/// A reader that fails with `TimedOut` once the telescope, having sent
/// something, sends nothing more for `limit`.
///
/// The limit counts from the last bytes received, however few, so a large
/// image arriving slowly is not a stall. It starts with the first bytes: a
/// connection on which the telescope has never said anything is left alone,
/// since nothing shows that it answers the heartbeat at all.
pub(crate) struct QuietLimit<R> {
    inner: R,
    limit: Duration,
    /// Runs out `limit` after the last bytes; `None` until the first.
    deadline: Option<Pin<Box<Sleep>>>,
}

impl<R> QuietLimit<R> {
    pub(crate) fn new(inner: R, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            deadline: None,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for QuietLimit<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    let until = Instant::now() + this.limit;
                    match &mut this.deadline {
                        Some(deadline) => deadline.as_mut().reset(until),
                        None => this.deadline = Some(Box::pin(tokio::time::sleep_until(until))),
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => {
                let run_out = match &mut this.deadline {
                    Some(deadline) => deadline.as_mut().poll(cx).is_ready(),
                    None => false,
                };
                if run_out {
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("nothing from the telescope for {:?}", this.limit),
                    )))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    const LIMIT: Duration = Duration::from_secs(30);

    #[tokio::test(start_paused = true)]
    async fn a_write_nobody_takes_times_out() {
        // A pipe that holds 16 bytes, with nobody reading the other end.
        let (mut near, _far) = tokio::io::duplex(16);
        let started = Instant::now();
        let error = write_within(&mut near, &[0u8; 64], Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_fits_is_not_delayed() {
        let (mut near, mut far) = tokio::io::duplex(64);
        let started = Instant::now();
        write_within(&mut near, b"hello", Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO);
        let mut got = [0u8; 5];
        far.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
    }

    #[tokio::test(start_paused = true)]
    async fn silence_after_data_times_out_counted_from_the_last_bytes() {
        let (near, mut far) = tokio::io::duplex(64);
        let mut reader = QuietLimit::new(near, LIMIT);
        let mut byte = [0u8; 1];

        far.write_all(b"a").await.unwrap();
        reader.read_exact(&mut byte).await.unwrap();

        // More data 20 s later moves the limit: 25 s after that is 45 s
        // after the first byte, and still not a stall.
        tokio::time::sleep(Duration::from_secs(20)).await;
        far.write_all(b"b").await.unwrap();
        reader.read_exact(&mut byte).await.unwrap();
        let waited =
            tokio::time::timeout(Duration::from_secs(25), reader.read_exact(&mut byte)).await;
        assert!(waited.is_err(), "timed out before the limit: {waited:?}");

        // 5 s more makes it 30 s since "b".
        let started = Instant::now();
        let error = reader.read_exact(&mut byte).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_never_spoke_is_not_timed_out() {
        let (near, _far) = tokio::io::duplex(64);
        let mut reader = QuietLimit::new(near, LIMIT);
        let mut byte = [0u8; 1];
        let waited = tokio::time::timeout(LIMIT * 100, reader.read_exact(&mut byte)).await;
        assert!(waited.is_err(), "{waited:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_stream_is_passed_on() {
        let (near, far) = tokio::io::duplex(64);
        let mut reader = QuietLimit::new(near, LIMIT);
        drop(far);
        let mut rest = Vec::new();
        assert_eq!(reader.read_to_end(&mut rest).await.unwrap(), 0);
    }
}
