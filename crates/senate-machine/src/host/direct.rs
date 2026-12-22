//! One prompt on an authorized writable terminal. No resize, screen
//! subscription, takeover or committee fallback.
use super::{ATTACHED_SHARED, BUSY, IO_CHUNK, Tty, Viewer, WriterLock, observed_at};
use anyhow::{Context, ensure};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const SUBMIT: u8 = 6;
const ACCEPTED: u8 = 1;
const BLOCKED: u8 = 2;
const DRAFT: u8 = 3;
const NOT_READY: u8 = 4;
const UNSENT: u8 = 5;

fn valid(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= IO_CHUNK
        && text
            .chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\t'))
}

/// Uses the normal person-only session terminal admission, including on a paired host.
pub async fn submit(paths: &crate::paths::Paths, id: String, text: String) -> anyhow::Result<()> {
    ensure!(
        valid(&text),
        "Use 1–{IO_CHUNK} bytes of text without terminal control keys"
    );
    let client = crate::ipc::IpcClient::connect(&paths.socket(), Duration::from_secs(2)).await?;
    let stream = client.session_terminal(id, true, false).await?;
    deliver(stream, &text).await
}

pub(super) async fn paired(
    client: &crate::remote::Client,
    id: String,
    text: String,
) -> anyhow::Result<()> {
    ensure!(
        valid(&text),
        "Use 1–{IO_CHUNK} bytes of text without terminal control keys"
    );
    let stream = client.stream(id, true).await?;
    deliver(stream, &text).await
}

async fn deliver(stream: impl AsyncRead + AsyncWrite + Unpin, text: &str) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(6), exchange(stream, text))
        .await
        .context("No receipt. Check the terminal before retrying")?
}

async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    text: &str,
) -> anyhow::Result<()> {
    let hello = stream.read_u8().await?;
    ensure!(hello != BUSY, "Terminal in use");
    ensure!(
        hello == ATTACHED_SHARED,
        "Host needs an update for direct input"
    );
    stream.write_u8(SUBMIT).await?;
    stream.write_u16(u16::try_from(text.len())?).await?;
    stream.write_all(text.as_bytes()).await?;
    stream.flush().await?;
    match stream
        .read_u8()
        .await
        .context("No receipt. Check the terminal before retrying")?
    {
        ACCEPTED => Ok(()),
        BLOCKED => anyhow::bail!("Resolve the terminal prompt first"),
        DRAFT => anyhow::bail!("Terminal already has a draft"),
        NOT_READY => anyhow::bail!("Terminal not ready for paste"),
        UNSENT => anyhow::bail!("Not submitted. Check the draft in the terminal"),
        _ => anyhow::bail!("Check the terminal before retrying"),
    }
}

fn accepts_paste(tty: &Tty) -> bool {
    tty.emulation()
        .attach_preamble()
        .strip_prefix(b"\x1b[?")
        .and_then(|s| s.strip_suffix(b"h"))
        .is_some_and(|s| s.split(|&b| b == b';').any(|m| m == b"2004"))
}

pub(super) async fn receive(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    tty: &Tty,
    viewer: &Mutex<Viewer>,
    writers: &WriterLock,
    id: u64,
) -> anyhow::Result<()> {
    let len = usize::from(stream.read_u16().await?);
    ensure!(len <= IO_CHUNK, "oversized prompt");
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    let text = std::str::from_utf8(&bytes)?;
    ensure!(valid(text), "invalid direct prompt");
    let mut write = tty.write.lock().await;
    let occupied = {
        let v = Viewer::lock(viewer);
        v.draft.pending() || v.activity.draft
    };
    let status = if !writers.is_writer(id) || !accepts_paste(tty) {
        NOT_READY
    } else if occupied {
        DRAFT
    } else if super::control::prompt_on_screen(tty) {
        BLOCKED
    } else {
        // Serialize the whole paste with viewer input and idle nudges. Leave
        // the draft protected if the terminal changes before Enter.
        {
            let mut v = Viewer::lock(viewer);
            v.input(observed_at());
            v.activity.draft = true;
        }
        write
            .write_all(format!("\x1b[200~{text}\x1b[201~").as_bytes())
            .await?;
        tokio::time::sleep(super::control::WAKE_ENTER_DELAY).await;
        if !writers.is_writer(id) || !accepts_paste(tty) || super::control::prompt_on_screen(tty) {
            UNSENT
        } else {
            write.write_all(b"\r").await?;
            let mut v = Viewer::lock(viewer);
            v.draft.submitted();
            v.activity.draft = false;
            v.dirty = true;
            ACCEPTED
        }
    };
    drop(write);
    stream.write_u8(status).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_sequences_never_become_keys() {
        assert!(valid("  /help  \n\t中🌐"));
        for text in [
            "",
            " \t",
            "a\rb",
            "\x1b[201~\r",
            "\u{3}",
            &"x".repeat(IO_CHUNK + 1),
        ] {
            assert!(!valid(text));
        }
    }

    #[tokio::test]
    async fn occupied_or_old_host_gets_no_input() {
        for greeting in [
            BUSY,
            super::super::ATTACHED_NATIVE,
            super::super::ATTACHED_PLAIN,
        ] {
            let (client, mut host) = tokio::io::duplex(64);
            host.write_u8(greeting).await.unwrap();
            assert!(exchange(client, "test").await.is_err());
            let mut keys = Vec::new();
            host.read_to_end(&mut keys).await.unwrap();
            assert!(keys.is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_draft_stays_intact_and_requires_paste_support() -> anyhow::Result<()> {
        use super::super::{Scheme, ViewerActivity, input, relay};
        let (pty, _pts) = pty_process::open()?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 6, 60);
        let viewer = Mutex::new(Viewer {
            path: Default::default(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
            answered_at: 0,
        });
        for expected in ["not ready", "already has a draft"] {
            let (host, client) = crate::local::Stream::pair()?;
            let (r, send) =
                tokio::join!(relay(host, &tty, &viewer, None), exchange(client, "/help"));
            r?;
            assert!(send.unwrap_err().to_string().contains(expected));
            tty.output(b"\x1b[?2004h").await;
            Viewer::lock(&viewer).draft.observe(b"existing");
        }
        assert!(Viewer::lock(&viewer).draft.pending());
        Ok(())
    }
}
