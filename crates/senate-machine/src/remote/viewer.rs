//! The viewer's side of a remote terminal stream ([`super::Client::stream`]),
//! for an app that draws the terminal itself.
//!
//! Watch: the host greets, then sends frames: the session's size, a whole
//! screen to paint, and output (`crate::host::watch` describes them). A
//! watcher sends nothing; anything it sends ends the stream.
//!
//! Attach: the host greets with how it attaches (or that someone else
//! is), then sends the terminal's output as it comes. The viewer sends
//! resize and key frames ([`resize`], [`keys`]).

use anyhow::{Context, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::host::{self, watch};

/// What a watched terminal says next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// The session's terminal is this size now.
    Size { rows: u16, cols: u16 },
    /// Forget what was shown: these bytes paint the whole screen.
    Screen(Vec<u8>),
    /// What the session wrote next.
    Output(Vec<u8>),
}

/// The largest screen a host sends in one frame.
const MAX_SCREEN: usize = 16 * 1024 * 1024;

/// Read the watch greeting.
pub async fn watching(stream: &mut (impl AsyncRead + Unpin)) -> anyhow::Result<()> {
    let greeting = stream
        .read_u8()
        .await
        .context("the host closed the watch")?;
    ensure!(greeting == watch::WATCHING, "unexpected watch greeting");
    Ok(())
}

/// The next frame of a watch, after [`watching`]; `None` when it ended.
pub async fn next_frame(stream: &mut (impl AsyncRead + Unpin)) -> anyhow::Result<Option<Frame>> {
    let mut tag = [0];
    if stream.read(&mut tag).await? == 0 {
        return Ok(None);
    }
    Ok(Some(match tag[0] {
        watch::SIZE => Frame::Size {
            rows: stream.read_u16().await?,
            cols: stream.read_u16().await?,
        },
        watch::OUTPUT => {
            let mut bytes = vec![0; usize::from(stream.read_u16().await?)];
            stream.read_exact(&mut bytes).await?;
            Frame::Output(bytes)
        }
        watch::SCREEN => {
            let len = usize::try_from(stream.read_u32().await?)?;
            ensure!(len <= MAX_SCREEN, "oversized screen");
            let mut bytes = vec![0; len];
            stream.read_exact(&mut bytes).await?;
            Frame::Screen(bytes)
        }
        _ => bail!("unknown watch frame"),
    }))
}

/// How the host took an attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attached {
    /// Attached: send the size first; the output that follows is the
    /// session's own screen.
    Native,
    /// Attached on an alternate screen the host paints.
    Painted,
    /// Attached, by a host that takes only resize and key frames.
    Plain,
    /// Someone else is attached.
    Busy,
}

/// Read the attach greeting.
pub async fn attached(stream: &mut (impl AsyncRead + Unpin)) -> anyhow::Result<Attached> {
    Ok(
        match stream
            .read_u8()
            .await
            .context("the host closed the attach")?
        {
            // A shared host also takes FOCUS frames; a viewer that sends none
            // stays the writer, so it is a native attach.
            host::ATTACHED_SHARED | host::ATTACHED_NATIVE => Attached::Native,
            host::ATTACHED => Attached::Painted,
            host::ATTACHED_PLAIN => Attached::Plain,
            host::BUSY => Attached::Busy,
            _ => bail!("unexpected attach greeting"),
        },
    )
}

/// The frame that sets an attached terminal's size.
pub fn resize(rows: u16, cols: u16) -> Vec<u8> {
    let mut frame = vec![host::RESIZE];
    frame.extend_from_slice(&rows.to_be_bytes());
    frame.extend_from_slice(&cols.to_be_bytes());
    frame
}

/// The frames that type `bytes` into an attached terminal.
pub fn keys(bytes: &[u8]) -> Vec<u8> {
    let mut frames = Vec::with_capacity(bytes.len() + 3);
    for chunk in bytes.chunks(host::IO_CHUNK) {
        frames.push(host::KEYS);
        frames.extend_from_slice(&u16::try_from(chunk.len()).unwrap_or(u16::MAX).to_be_bytes());
        frames.extend_from_slice(chunk);
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn watch_frames_read_as_the_host_writes_them() -> anyhow::Result<()> {
        let mut wire: Vec<u8> = vec![watch::WATCHING, watch::SIZE, 0, 24, 0, 80];
        wire.extend([watch::SCREEN, 0, 0, 0, 2, b'h', b'i']);
        wire.extend([watch::OUTPUT, 0, 1, b'!']);
        let mut stream = wire.as_slice();
        watching(&mut stream).await?;
        assert_eq!(
            next_frame(&mut stream).await?,
            Some(Frame::Size { rows: 24, cols: 80 })
        );
        assert_eq!(
            next_frame(&mut stream).await?,
            Some(Frame::Screen(b"hi".to_vec()))
        );
        assert_eq!(
            next_frame(&mut stream).await?,
            Some(Frame::Output(b"!".to_vec()))
        );
        assert_eq!(next_frame(&mut stream).await?, None);
        assert!(next_frame(&mut [9u8].as_slice()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn attach_frames_match_what_the_relay_forwards() -> anyhow::Result<()> {
        assert_eq!(resize(24, 80), [host::RESIZE, 0, 24, 0, 80]);
        assert_eq!(keys(b"ab"), [host::KEYS, 0, 2, b'a', b'b']);
        assert_eq!(
            keys(&vec![b'x'; host::IO_CHUNK + 1]).len(),
            host::IO_CHUNK + 1 + 6
        );
        assert_eq!(
            attached(&mut [host::BUSY].as_slice()).await?,
            Attached::Busy
        );
        assert_eq!(
            attached(&mut [host::ATTACHED_NATIVE].as_slice()).await?,
            Attached::Native
        );
        assert_eq!(
            attached(&mut [host::ATTACHED_SHARED].as_slice()).await?,
            Attached::Native
        );
        Ok(())
    }
}
