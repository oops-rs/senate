//! The person attaches through their controlling terminal. Reads and writes
//! are cancellable so detaching never strands a blocking stdin reader.

use std::fs::File;
use std::io::{self, IsTerminal as _, Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
use crate::local::Stream as UnixStream;
#[cfg(windows)]
use anyhow::bail;
use anyhow::{Context, ensure};
#[cfg(unix)]
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
#[cfg(unix)]
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, Interest, unix::AsyncFd};
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};

use super::diagnostics::{AttemptId, Failure, Trace, category};
use super::emulation::{Colors, Scheme};
use super::keyboard;
#[cfg(unix)]
use super::paste::Pastes;
use super::{ATTACHED, ATTACHED_NATIVE, ATTACHED_PLAIN, BUSY, COLORS, IO_CHUNK, KEYS, RESIZE};
use crate::paths::Paths;
use serde_json::{Value, json};

// Ctrl-] in the legacy and Kitty keyboard encodings. Kitty can also
// include the event type when the terminal reports key presses separately.
const DETACH: &[&[u8]] = &[b"\x1d", b"\x1b[93;5u", b"\x1b[93;5:1u"];
pub(super) const RESET_DISPLAY: &[u8] =
    b"\x1b[0m\x1b[?2004l\x1b[?1004l\x1b[?2031l\x1b[?1000;1001;1002;1003;1005;1006;1015;1016l\x1b[?25h\x1b[?1049l";

// Leave the shell at the bottom of the primary screen. Exit the TUI's
// alternate screen first, then reset cursor, margins and input modes there.
// End a synchronized update even when a dropped socket cut it in half.
const RESET_NATIVE_DISPLAY: &[u8] = b"\x1b[?2026l\x1b[=0u\x1b[?1049;1047;47l\x1b[?6;1l\x1b[r\x1b>\x1b[?7h\x1b[0 q\x1b[0m\x1b[?2004;1004;2031;9;1000;1001;1002;1003;1005;1006;1015;1016l\x1b[?25h\x1b[9999;1H\r\n";

fn attach_separator(label: &str, width: u16) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z");
    let suffix = format!(" · {time} ──");
    let width = usize::from(width);
    let label_width = width.saturating_sub(3 + textwrap::core::display_width(&suffix));
    let label = super::picker::clip(label, label_width);
    let separator = super::picker::clip(&format!("── {label}{suffix}"), width);
    format!("\r\n\x1b[2m{separator}\x1b[0m\r\n")
}

pub(super) fn split_input(bytes: &[u8]) -> (usize, bool) {
    if let Some(detach) = DETACH
        .iter()
        .filter_map(|key| bytes.windows(key.len()).position(|w| w == *key))
        .min()
    {
        return (detach, true);
    }
    // Navigation keys can be CSI or SS3, with parameters for modifiers
    // and Kitty event types. Wait for the final byte before writing them.
    const MAX_KEY_PREFIX: usize = 32;
    let tail = bytes.len().saturating_sub(MAX_KEY_PREFIX);
    if let Some(start) = bytes[tail..].iter().rposition(|&byte| byte == 0x1b) {
        let start = tail + start;
        match &bytes[start + 1..] {
            [] => return (start, false),
            [b'[' | b'O', params @ ..] if params.iter().all(|b| (0x30..=0x3f).contains(b)) => {
                return (start, false);
            }
            _ => {}
        }
    }
    (bytes.len(), false)
}

// Foreground, background, light-or-dark and input modes, then DA.
// Every terminal answers the last one, so its answer ends the wait whether
// or not the terminal knew the others.
const ASK_COLORS: &[u8] =
    b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[?996n\x1b[?u\x1b[?1$p\x1b[?66$p\x1b[c";

#[derive(Default)]
struct TerminalProbe {
    colors: Colors,
    application_cursor: bool,
    application_keypad: bool,
}

/// The length of the control sequence at the start of `bytes` (an ESC) if
/// it is a terminal's report, and what it reports when that is a colour.
fn report(bytes: &[u8], terminal: &mut TerminalProbe) -> Option<usize> {
    let colors = &mut terminal.colors;
    match *bytes.get(1)? {
        b']' => {
            // A colour answer is short. Without a nearby end this is a key
            // the person pressed (Alt+]), not the start of an answer.
            let (len, end) = bytes[2..]
                .iter()
                .enumerate()
                .take(48)
                .find_map(|(i, b)| match b {
                    0x07 => Some((i, i + 1)),
                    0x1b if bytes.get(2 + i + 1) == Some(&b'\\') => Some((i, i + 2)),
                    0x1b => Some((0, 0)),
                    _ => None,
                })
                .filter(|(_, end)| *end != 0)?;
            let body = std::str::from_utf8(&bytes[2..2 + len]).ok();
            match body.and_then(|body| body.split_once(';')) {
                Some(("10", spec)) => colors.foreground = Some(spec.to_owned()),
                Some(("11", spec)) => colors.background = Some(spec.to_owned()),
                _ => {}
            }
            Some(2 + end)
        }
        b'[' if bytes.get(2) == Some(&b'?') => {
            let params = bytes[3..]
                .iter()
                .take_while(|b| b.is_ascii_digit() || **b == b';')
                .count();
            match (&bytes[3..3 + params], *bytes.get(3 + params)?) {
                (b"997;1", b'n') => {
                    colors.scheme = Some(Scheme::Dark);
                    colors.scheme_reporting = true;
                }
                (b"997;2", b'n') => {
                    colors.scheme = Some(Scheme::Light);
                    colors.scheme_reporting = true;
                }
                (flags, b'u') if !flags.is_empty() && flags.iter().all(u8::is_ascii_digit) => {
                    colors.keyboard_flags = Some(std::str::from_utf8(flags).ok()?.parse().ok()?);
                }
                (attributes, b'c') if !attributes.is_empty() => colors.device_attributes = true,
                (_, b'n') => {}
                (params, b'$') if bytes.get(4 + params.len()) == Some(&b'y') => {
                    match params {
                        b"1;1" | b"1;3" => terminal.application_cursor = true,
                        b"66;1" | b"66;3" => terminal.application_keypad = true,
                        b"1;0" | b"1;2" | b"1;4" | b"66;0" | b"66;2" | b"66;4" => {}
                        _ => return None,
                    }
                    return Some(5 + params.len());
                }
                _ => return None,
            }
            Some(3 + params + 1)
        }
        _ => None,
    }
}

/// Split what arrived after [`ASK_COLORS`] into the terminal's answers and
/// anything the person typed meanwhile. The flag says whether the device
/// attributes, the last answer, are in.
fn read_colors(bytes: &[u8]) -> (TerminalProbe, Vec<u8>, bool) {
    let mut terminal = TerminalProbe::default();
    let mut typed = Vec::new();
    let mut complete = false;
    let mut at = 0;
    while at < bytes.len() {
        let known = (bytes[at] == 0x1b)
            .then(|| report(&bytes[at..], &mut terminal))
            .flatten();
        match known {
            Some(len) => {
                complete |= bytes[at + len - 1] == b'c';
                at += len;
            }
            None => {
                typed.push(bytes[at]);
                at += 1;
            }
        }
    }
    terminal.colors = terminal.colors.checked();
    (terminal, typed, complete)
}

async fn send_keys(out: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> anyhow::Result<()> {
    for chunk in bytes.chunks(IO_CHUNK) {
        out.write_u8(KEYS).await?;
        out.write_u16(u16::try_from(chunk.len())?).await?;
        out.write_all(chunk).await?;
    }
    Ok(())
}

/// No raw console on Windows yet: opening one fails, so the viewers that
/// need it (attach, watch, the picker) say so and stop.
#[cfg(windows)]
pub(super) struct RawTerminal(());

#[cfg(windows)]
impl RawTerminal {
    pub(super) async fn open(_alternate_screen: bool) -> anyhow::Result<Self> {
        bail!("an interactive terminal view is not supported on Windows yet")
    }

    pub(super) async fn read(&self, _buf: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }

    pub(super) fn window(&self) -> anyhow::Result<(u16, u16)> {
        bail!("an interactive terminal view is not supported on Windows yet")
    }

    pub(super) async fn draw(&self, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
pub(super) struct RawTerminal {
    input: AsyncFd<NonblockingFile>,
    output: AsyncFd<NonblockingFile>,
    original: Termios,
}

#[cfg(unix)]
struct NonblockingFile {
    file: File,
    original: OFlags,
}

#[cfg(unix)]
impl NonblockingFile {
    fn new(file: File) -> io::Result<Self> {
        let original = fcntl_getfl(&file)?;
        Ok(Self { file, original })
    }

    fn register(self, interest: Interest) -> io::Result<AsyncFd<Self>> {
        fcntl_setfl(&self.file, self.original | OFlags::NONBLOCK)?;
        // File owns a stable descriptor and this module never replaces it.
        // AsyncFd's generic replacement requires an unsafe call.
        #[allow(deprecated)]
        AsyncFd::with_interest(self, interest)
    }
}

#[cfg(unix)]
impl AsRawFd for NonblockingFile {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

#[cfg(unix)]
impl Drop for NonblockingFile {
    fn drop(&mut self) {
        let _ = fcntl_setfl(&self.file, self.original);
    }
}

#[cfg(unix)]
impl RawTerminal {
    pub(super) async fn open(alternate_screen: bool) -> anyhow::Result<Self> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        ensure!(
            stdin.is_terminal() && stdout.is_terminal(),
            "attach needs a terminal on stdin and stdout"
        );
        // Read both sets of flags before changing either: stdin and stdout
        // can refer to the same open file description.
        let input = NonblockingFile::new(File::from(rustix::io::dup(stdin)?))?;
        let output = NonblockingFile::new(File::from(rustix::io::dup(stdout)?))?;
        let input = input.register(Interest::READABLE)?;
        let output = output.register(Interest::WRITABLE)?;
        let original = tcgetattr(&input.get_ref().file)?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(&input.get_ref().file, OptionalActions::Now, &raw)?;

        let terminal = Self {
            input,
            output,
            original,
        };
        if alternate_screen {
            terminal.draw(b"\x1b[?1049h\x1b[2J\x1b[H").await?;
        }
        Ok(terminal)
    }

    /// What this terminal says its colours are, and what the person typed
    /// while it was being asked.
    async fn colors(&self) -> (TerminalProbe, Vec<u8>, bool) {
        let mut answers = Vec::new();
        if self.draw(ASK_COLORS).await.is_ok() {
            let mut chunk = [0u8; 256];
            let read = async {
                while let Ok(n @ 1..) = self
                    .input
                    .async_io(Interest::READABLE, |fd| (&fd.file).read(&mut chunk))
                    .await
                {
                    answers.extend_from_slice(&chunk[..n]);
                    if read_colors(&answers).2 {
                        break;
                    }
                }
            };
            // A terminal that answers nothing at all must not hold us up.
            let _ = tokio::time::timeout(Duration::from_millis(300), read).await;
        }
        read_colors(&answers)
    }

    /// Read what was typed into `buf`; 0 when the terminal is gone.
    pub(super) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.input
            .async_io(Interest::READABLE, |fd| (&fd.file).read(buf))
            .await
    }

    /// The terminal's size, rows then columns.
    pub(super) fn window(&self) -> anyhow::Result<(u16, u16)> {
        let size = tcgetwinsize(&self.input.get_ref().file)?;
        ensure!(
            size.ws_row > 0 && size.ws_col > 0,
            "cannot read terminal size"
        );
        Ok((size.ws_row, size.ws_col))
    }

    pub(super) async fn draw(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let written = self
                .output
                .async_io(Interest::WRITABLE, |fd| (&fd.file).write(bytes))
                .await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[written..];
        }
        Ok(())
    }

    async fn size(&self, out: &mut (impl AsyncWrite + Unpin)) -> anyhow::Result<()> {
        let size = tcgetwinsize(&self.input.get_ref().file)?;
        ensure!(
            size.ws_row > 0 && size.ws_col > 0,
            "cannot read terminal size"
        );
        out.write_u8(RESIZE).await?;
        out.write_u16(size.ws_row).await?;
        out.write_u16(size.ws_col).await?;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = tcsetattr(
            &self.input.get_ref().file,
            OptionalActions::Now,
            &self.original,
        );
    }
}

/// The host refused the attachment: another terminal holds it.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the senator already has an attached terminal")
    }
}

impl std::error::Error for Busy {}

/// The path of the terminal on stdin (`/dev/ttys012`), when it is one.
#[cfg(unix)]
fn own_tty() -> Option<String> {
    rustix::termios::ttyname(std::io::stdin(), Vec::new())
        .ok()
        .and_then(|name| name.into_string().ok())
}

/// Attach until Ctrl-], the person closes the terminal, or the host exits.
pub async fn attach(path: &Path, paths: &Paths, label: &str) -> anyhow::Result<()> {
    let trace = Trace::new(paths, AttemptId::new(), "client");
    attach_local(path, label, trace).await
}

pub(crate) async fn attach_local(path: &Path, label: &str, trace: Trace<'_>) -> anyhow::Result<()> {
    trace.event("dispatch", json!({"transport": "local"}));
    let result = attach_socket(path, label, trace).await;
    report_result(trace, &result);
    result
}

#[cfg(windows)]
async fn attach_socket(_path: &Path, _label: &str, _trace: Trace<'_>) -> anyhow::Result<()> {
    bail!(super::HOSTED_UNSUPPORTED)
}

#[cfg(unix)]
const IMMEDIATE_REATTACH_WINDOW: Duration = Duration::from_secs(2);
#[cfg(unix)]
const HOST_EXIT_SETTLE: Duration = Duration::from_millis(50);

#[cfg(unix)]
struct Detach {
    reason: &'static str,
    elapsed: Duration,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostCloseAction {
    CleanExit,
    Reattach,
    Fail,
}

#[cfg(unix)]
fn host_close_action(elapsed: Duration, retried: bool, host_alive: bool) -> HostCloseAction {
    if !host_alive {
        HostCloseAction::CleanExit
    } else if !retried && elapsed < IMMEDIATE_REATTACH_WINDOW {
        HostCloseAction::Reattach
    } else {
        HostCloseAction::Fail
    }
}

#[cfg(unix)]
async fn attach_socket(path: &Path, label: &str, trace: Trace<'_>) -> anyhow::Result<()> {
    ensure!(
        crate::testenv::confined(path),
        "terminal socket is outside the test directory"
    );
    let drops = super::paste::drop_directory(trace.paths(), path).ok();
    for attempt in 0..=1u8 {
        let stream = super::open_viewer(path, true, Some(trace))
            .await
            .with_context(|| format!("connect to {label}'s terminal host"))?;
        let detach = drive(
            stream,
            label,
            drops.clone(),
            attempt == 0,
            UnixStream::into_split,
            trace,
        )
        .await?;
        if detach.reason != "host_closed" {
            return Ok(());
        }
        // Let a genuinely exiting host finish tearing down before deciding
        // whether EOF was an unexpected drop while still running.
        tokio::time::sleep(HOST_EXIT_SETTLE).await;
        let host_alive = super::viewer_address(path)
            .ok()
            .and_then(|(paths, id)| super::running(&paths, &id).ok())
            .unwrap_or(false);
        match host_close_action(detach.elapsed, attempt > 0, host_alive) {
            HostCloseAction::CleanExit => return Ok(()),
            HostCloseAction::Reattach => {
                trace.event(
                    "reattach",
                    json!({"reason": "host_closed", "attempt": attempt + 1}),
                );
            }
            HostCloseAction::Fail => {
                return Err(anyhow::anyhow!(
                    "{label}'s terminal host closed the connection unexpectedly"
                )
                .context(Failure("host_closed")));
            }
        }
    }
    Ok(())
}

pub(crate) async fn attach_remote(
    client: &crate::remote::Client,
    session: String,
    label: &str,
    trace: Trace<'_>,
) -> anyhow::Result<()> {
    trace.event("dispatch", json!({"transport": "remote"}));
    let result = match client.stream(session, true).await {
        Ok(stream) => {
            trace.event("socket_connected", Value::Null);
            #[cfg(unix)]
            {
                drive(stream, label, None, true, tokio::io::split, trace)
                    .await
                    .map(|_| ())
            }
            #[cfg(windows)]
            {
                let _ = (stream, label);
                Err(anyhow::anyhow!(super::HOSTED_UNSUPPORTED))
            }
        }
        Err(error) => Err(error).context(Failure("remote_stream_failed")),
    };
    report_result(trace, &result);
    result
}

fn report_result(trace: Trace<'_>, result: &anyhow::Result<()>) {
    if let Err(error) = result {
        trace.event("failed", json!({"category": category(error)}));
    }
}

#[cfg(unix)]
const ATTACH_STARTUP_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(unix)]
async fn drive<S, R, W>(
    mut stream: S,
    label: &str,
    drops: Option<std::path::PathBuf>,
    show_separator: bool,
    split: impl FnOnce(S) -> (R, W),
    trace: Trace<'_>,
) -> anyhow::Result<Detach>
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let started = std::time::Instant::now();
    let reply = tokio::time::timeout(ATTACH_STARTUP_TIMEOUT, stream.read_u8())
        .await
        .with_context(|| format!("{label}'s terminal host did not answer in time"))
        .context(Failure("startup_reply_timeout"))?
        .map_err(|error| {
            let reason = if error.kind() == io::ErrorKind::UnexpectedEof {
                "early_eof"
            } else {
                "startup_reply_read_failed"
            };
            anyhow::Error::new(error).context(Failure(reason))
        })?;
    let name = match reply {
        ATTACHED_NATIVE => "ATTACHED_NATIVE",
        ATTACHED => "ATTACHED",
        ATTACHED_PLAIN => "ATTACHED_PLAIN",
        BUSY => "BUSY",
        _ => "unexpected",
    };
    trace.event(
        "reply",
        json!({"reply": name, "elapsed_ms": started.elapsed().as_millis()}),
    );
    let (takes_colors, native) = match reply {
        ATTACHED_NATIVE => (true, true),
        ATTACHED => (true, false),
        ATTACHED_PLAIN => (false, false),
        BUSY => return Err(Busy.into()),
        _ => return Err(Failure("unexpected_startup_reply").into()),
    };

    let mut winch = signal(SignalKind::window_change())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let terminal = RawTerminal::open(!native)
        .await
        .context(Failure("tty_open_failed"))?;
    trace.event("tty_open", Value::Null);
    if native && show_separator {
        let (_, cols) = terminal.window().context(Failure("tty_size_failed"))?;
        terminal
            .draw(attach_separator(label, cols).as_bytes())
            .await?;
    }
    let probe_started = std::time::Instant::now();
    trace.event("terminal_probe_started", Value::Null);
    let (mut probe, typed, complete) = terminal.colors().await;
    trace.event(
        "terminal_probe",
        json!({
            "complete": complete, "keyboard_reply": probe.colors.keyboard_flags.is_some(),
            "foreground_reply": probe.colors.foreground.is_some(),
            "background_reply": probe.colors.background.is_some(),
            "elapsed_ms": probe_started.elapsed().as_millis(),
        }),
    );
    probe.colors.tty = own_tty();
    // The terminal's title names the session while it is attached.
    let _ = terminal.draw(&super::title::set(label)).await;
    let (mut screen, mut keys) = split(stream);

    let to_host = async {
        if native {
            terminal
                .size(&mut keys)
                .await
                .context(Failure("initial_resize_send_failed"))?;
            trace.event("initial_resize_sent", Value::Null);
        }
        if takes_colors {
            let send = async {
                let colors = serde_json::to_vec(&probe.colors)?;
                keys.write_u8(COLORS).await?;
                keys.write_u16(u16::try_from(colors.len())?).await?;
                keys.write_all(&colors).await?;
                Ok::<_, anyhow::Error>(())
            };
            send.await.context(Failure("colors_send_failed"))?;
            trace.event("colors_sent", Value::Null);
        }
        if !native {
            terminal
                .size(&mut keys)
                .await
                .context(Failure("initial_resize_send_failed"))?;
            trace.event("initial_resize_sent", Value::Null);
        }
        let mut input = [0u8; IO_CHUNK];
        let mut pastes = Pastes::default();
        let (bytes, detaching) = pastes.feed(&typed, drops.as_deref()).await;
        send_keys(&mut keys, &bytes).await?;
        if detaching {
            return Ok("detach_key");
        }
        loop {
            let n = tokio::select! {
                n = terminal.read(&mut input) => n?,
                _ = tokio::time::sleep(Duration::from_millis(35)), if pastes.waiting_for_key() => {
                    send_keys(&mut keys, &pastes.flush_key()).await?;
                    continue;
                }
                _ = winch.recv() => {
                    terminal.size(&mut keys).await?;
                    continue;
                }
            };
            if n == 0 {
                return Ok("tty_closed");
            }
            let (bytes, detaching) = pastes.feed(&input[..n], drops.as_deref()).await;
            send_keys(&mut keys, &bytes).await?;
            if detaching {
                return Ok("detach_key");
            }
        }
    };
    let to_screen = async {
        let mut bytes = [0; IO_CHUNK];
        // A native host always sends a replay after the initial resize.
        // Legacy relays may have no screen to send until the TUI paints.
        let waiting = std::time::Instant::now();
        trace.event(
            "initial_screen_wait",
            json!({
                "timeout_ms": native.then_some(ATTACH_STARTUP_TIMEOUT.as_millis()),
            }),
        );
        let first = screen.read(&mut bytes);
        let n = if native {
            tokio::time::timeout(ATTACH_STARTUP_TIMEOUT, first)
                .await
                .with_context(|| {
                    format!("{label}'s terminal host did not send its initial screen in time")
                })
                .context(Failure("initial_screen_timeout"))?
        } else {
            first.await
        }
        .map_err(|error| {
            let reason = match error.kind() {
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => "early_eof",
                _ => "initial_screen_read_failed",
            };
            anyhow::Error::new(error).context(Failure(reason))
        })?;
        ensure!(n != 0, Failure("early_eof"));
        terminal
            .draw(&bytes[..n])
            .await
            .context(Failure("initial_screen_draw_failed"))?;
        trace.event(
            "initial_screen",
            json!({"elapsed_ms": waiting.elapsed().as_millis()}),
        );
        loop {
            let n = screen.read(&mut bytes).await?;
            if n == 0 {
                return Ok("host_closed");
            }
            terminal.draw(&bytes[..n]).await?;
        }
    };
    let result = tokio::select! {
        result = to_host => result,
        result = to_screen => result,
        _ = hup.recv() => Ok("tty_hangup"),
        _ = term.recv() => Ok("terminated"),
        _ = interrupt.recv() => Ok("interrupted"),
    };
    // draw handles partial writes and waits for writable readiness. Bound
    // cleanup in case the attached terminal has disappeared.
    let mut reset = reset_display(native, &probe);
    reset.extend_from_slice(super::title::RESTORE);
    let _ = tokio::time::timeout(Duration::from_millis(250), terminal.draw(&reset)).await;
    let elapsed = started.elapsed();
    if let Ok(reason) = result {
        trace.event(
            "detach",
            json!({"reason": reason, "elapsed_ms": elapsed.as_millis()}),
        );
    }
    result.map(|reason| Detach { reason, elapsed })
}

fn reset_display(native: bool, probe: &TerminalProbe) -> Vec<u8> {
    let mut reset = if native {
        RESET_NATIVE_DISPLAY
    } else {
        RESET_DISPLAY
    }
    .to_vec();
    // Native attach probes the person's screen before the TUI paints.
    // The display reset returns to that screen before restoring its flags.
    if native {
        if let Some(flags) = probe.colors.keyboard_flags {
            keyboard::set_flags(&mut reset, flags);
        }
        if probe.application_cursor {
            reset.extend_from_slice(b"\x1b[?1h");
        }
        if probe.application_keypad {
            reset.extend_from_slice(b"\x1b=");
        }
    }
    reset.extend_from_slice(keyboard::RESET_MODIFY_OTHER_KEYS);
    reset
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_probe_is_not_input_and_detach_restores_inherited_flags() {
        let (probe, typed, done) =
            read_colors(b"\x1b[?9u\x1b[?1;1$y\x1b[13;2u\x1b[?66;1$y\x1b[?62;22c");
        assert!(done);
        assert_eq!(probe.colors.keyboard_flags, Some(9));
        assert_eq!(typed, b"\x1b[13;2u");
        let reset = reset_display(true, &probe);
        assert!(reset.starts_with(b"\x1b[?2026l\x1b[=0u\x1b[?1049;1047;47l"));
        assert!(reset.ends_with(b"\x1b[=9u\x1b[?1h\x1b=\x1b[>4;0m"));
        assert!(reset_display(false, &probe).ends_with(b"\x1b[?1049l\x1b[>4;0m"));
    }

    #[test]
    fn a_terminals_answers_are_told_apart_from_what_was_typed() {
        // Ghostty, light theme, with a key pressed while it was being asked.
        let (probe, typed, complete) = read_colors(
            b"\x1b]10;rgb:4c4c/4f4f/6969\x1b\\q\x1b]11;rgb:efef/f1f1/f5f5\x07\x1b[?997;2n\x1b[A\x1b[?62;22c",
        );
        let colors = probe.colors;
        assert_eq!(colors.foreground.as_deref(), Some("rgb:4c4c/4f4f/6969"));
        assert_eq!(colors.background.as_deref(), Some("rgb:efef/f1f1/f5f5"));
        assert_eq!(colors.scheme, Some(Scheme::Light));
        assert_eq!(typed, b"q\x1b[A");
        assert!(complete && colors.device_attributes && colors.scheme_reporting);

        // A terminal that knows none of the colour questions still ends the wait.
        let (probe, typed, complete) = read_colors(b"\x1b[?1;2c");
        assert_eq!(
            probe.colors,
            Colors {
                device_attributes: true,
                ..Colors::default()
            }
        );
        assert!(typed.is_empty() && complete);

        // Alt+] is a key, even with an answer right behind it.
        let (probe, typed, _) = read_colors(b"\x1b]\x1b]10;rgb:4c4c/4f4f/6969\x1b\\\x1b[?62c");
        assert_eq!(
            probe.colors.foreground.as_deref(),
            Some("rgb:4c4c/4f4f/6969")
        );
        assert_eq!(typed, b"\x1b]");

        // Cut short: nothing is claimed and the wait goes on.
        let (probe, _, complete) = read_colors(b"\x1b]11;rgb:1e1e/1e1e/2e2e");
        assert_eq!(probe.colors, Colors::default());
        assert!(!complete);
    }

    #[test]
    fn detach_recognizes_legacy_and_kitty_keys_without_consuming_escape() {
        assert_eq!(split_input(b"hello\x1d"), (5, true));
        assert_eq!(split_input(b"hello\x1b[93;5u"), (5, true));
        assert_eq!(split_input(b"\x1b[93;5:1u"), (0, true));
        assert_eq!(split_input(b"hello\x1b[93;"), (5, false));
        assert_eq!(split_input(b"\x1b[D"), (3, false));
    }

    #[test]
    fn host_close_action_retries_once_on_immediate_drop_and_fails_when_still_alive() {
        assert_eq!(
            host_close_action(Duration::from_millis(180), false, false),
            HostCloseAction::CleanExit
        );
        assert_eq!(
            host_close_action(Duration::from_millis(180), false, true),
            HostCloseAction::Reattach
        );
        assert_eq!(
            host_close_action(Duration::from_millis(180), true, true),
            HostCloseAction::Fail
        );
        assert_eq!(
            host_close_action(Duration::from_secs(5), false, true),
            HostCloseAction::Fail
        );
    }
}
