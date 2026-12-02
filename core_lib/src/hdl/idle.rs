//! Inactivity limit for a session: a phone that vanishes without closing the link (Bluetooth out
//! of range, Quick Share killed) must not leave the session waiting forever, with its partial
//! files on disk and the UI stuck on "receiving".

use std::time::Duration;

use anyhow::anyhow;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How long a session may go without moving a byte before it is considered dead.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a cancelled session waits to tell the peer before it closes anyway.
pub(crate) const DISCONNECT_GRACE: Duration = Duration::from_secs(2);

fn stalled(what: &str) -> anyhow::Error {
    anyhow!("{what}: no progress for {}s", IDLE_TIMEOUT.as_secs())
}

/// `read_exact` that fails once the peer sends nothing for `IDLE_TIMEOUT`. The limit applies to
/// each read, not to the whole buffer: a 512 KB frame can take longer than that over Bluetooth.
pub(crate) async fn read_exact_or_stall<R: AsyncRead + Unpin>(
    r: &mut R,
    buf: &mut [u8],
) -> Result<(), anyhow::Error> {
    let mut have = 0;
    while have < buf.len() {
        let n = tokio::time::timeout(IDLE_TIMEOUT, r.read(&mut buf[have..]))
            .await
            .map_err(|_| stalled("read"))??;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        have += n;
    }
    Ok(())
}

/// `write_all` + `flush` that fails once the peer takes no bytes for `IDLE_TIMEOUT` (same
/// per-write limit as `read_exact_or_stall`).
pub(crate) async fn write_all_or_stall<W: AsyncWrite + Unpin>(
    w: &mut W,
    buf: &[u8],
) -> Result<(), anyhow::Error> {
    let mut off = 0;
    while off < buf.len() {
        let n = tokio::time::timeout(IDLE_TIMEOUT, w.write(&buf[off..]))
            .await
            .map_err(|_| stalled("write"))??;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
        }
        off += n;
    }
    tokio::time::timeout(IDLE_TIMEOUT, w.flush())
        .await
        .map_err(|_| stalled("flush"))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn read_fails_when_the_peer_goes_silent() {
        let (mut a, mut b) = tokio::io::duplex(64);
        b.write_all(b"ab").await.unwrap();
        let mut buf = [0u8; 4];
        let start = tokio::time::Instant::now();
        assert!(read_exact_or_stall(&mut a, &mut buf).await.is_err());
        assert_eq!(start.elapsed(), IDLE_TIMEOUT);
        drop(b);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_but_steady_read_is_not_a_stall() {
        let (mut a, mut b) = tokio::io::duplex(64);
        tokio::spawn(async move {
            for byte in b"abcd" {
                tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(1)).await;
                b.write_all(&[*byte]).await.unwrap();
            }
        });
        let mut buf = [0u8; 4];
        read_exact_or_stall(&mut a, &mut buf).await.unwrap();
        assert_eq!(&buf, b"abcd");
    }

    #[tokio::test(start_paused = true)]
    async fn write_fails_when_the_peer_stops_reading() {
        let (mut a, _b) = tokio::io::duplex(4);
        assert!(write_all_or_stall(&mut a, b"too long").await.is_err());
    }
}
