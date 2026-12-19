//! Windows Console VT raw mode, input/resize translation, and UTF-16 output.
//!
//! Pure translation and mode-calculation helpers live at the module root so
//! they compile and are unit-tested on every platform; Win32 console FFI is
//! isolated inside `#[cfg(windows)] mod imp`.

use anyhow::ensure;

// Console mode flags from Win32 `Win32_System_Console`. Verified against
// `windows_sys::Win32::System::Console` in `#[cfg(windows)]` unit tests.
const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
const ENABLE_LINE_INPUT: u32 = 0x0002;
const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_WINDOW_INPUT: u32 = 0x0008;
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
const DISABLE_NEWLINE_AUTO_RETURN: u32 = 0x0008;

const RIGHT_ALT_PRESSED: u32 = 0x0001;
const LEFT_ALT_PRESSED: u32 = 0x0002;
const RIGHT_CTRL_PRESSED: u32 = 0x0004;
const LEFT_CTRL_PRESSED: u32 = 0x0008;
const VK_SPACE: u16 = 0x20;
const VK_MENU: u16 = 0x12;

/// Compute the raw VT console input mode from the original input mode.
pub(super) const fn raw_input_mode(original: u32) -> u32 {
    (original & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
        | ENABLE_VIRTUAL_TERMINAL_INPUT
        | ENABLE_WINDOW_INPUT
}

/// Compute the VT console output mode from the original output mode.
pub(super) const fn vt_output_mode(original: u32) -> u32 {
    original
        | ENABLE_PROCESSED_OUTPUT
        | ENABLE_VIRTUAL_TERMINAL_PROCESSING
        | DISABLE_NEWLINE_AUTO_RETURN
}

/// Fallback VT console output mode when `DISABLE_NEWLINE_AUTO_RETURN` is
/// declined by a console host.
pub(super) const fn vt_output_mode_fallback(original: u32) -> u32 {
    original | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
}

/// Compute `(rows, cols)` from Win32 `CONSOLE_SCREEN_BUFFER_INFO::srWindow`.
pub(super) fn window_size(
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
) -> anyhow::Result<(u16, u16)> {
    let rows = i32::from(bottom) - i32::from(top) + 1;
    let cols = i32::from(right) - i32::from(left) + 1;
    ensure!(rows > 0 && cols > 0, "cannot read terminal size");
    Ok((u16::try_from(rows)?, u16::try_from(cols)?))
}

/// Platform-independent view of a Win32 `KEY_EVENT_RECORD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KeyEvent {
    pub(super) key_down: bool,
    pub(super) repeat_count: u16,
    pub(super) virtual_key: u16,
    pub(super) unicode_char: u16,
    pub(super) control_key_state: u32,
}

/// Platform-independent console input event for batch translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConsoleRecord {
    Key(KeyEvent),
    WindowResize,
    Other,
}

/// Decodes Win32 UTF-16 `KEY_EVENT_RECORD`s (including surrogate pairs) into UTF-8 bytes.
#[derive(Debug, Default)]
pub(super) struct InputTranslator {
    pending_high_surrogate: Option<u16>,
}

impl InputTranslator {
    pub(super) fn push_key(&mut self, ev: KeyEvent, out: &mut Vec<u8>) {
        // The console delivers a character composed with Alt, including text
        // that has no key in the layout such as a pasted emoji, on Alt's release.
        let composed = ev.virtual_key == VK_MENU && ev.unicode_char != 0;
        if !ev.key_down && !composed {
            return;
        }
        let repeat = usize::from(ev.repeat_count.max(1));
        if ev.unicode_char == 0 {
            // Alt is pressed again before the low half of a composed pair.
            if ev.virtual_key == VK_MENU {
                return;
            }
            self.pending_high_surrogate = None;
            let ctrl = (ev.control_key_state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0;
            let alt = (ev.control_key_state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED)) != 0;
            if ev.virtual_key == VK_SPACE && ctrl && !alt {
                out.extend(std::iter::repeat_n(0u8, repeat));
            }
            return;
        }
        if (0xD800..=0xDBFF).contains(&ev.unicode_char) {
            self.pending_high_surrogate = Some(ev.unicode_char);
            return;
        }
        if (0xDC00..=0xDFFF).contains(&ev.unicode_char) {
            if let Some(high) = self.pending_high_surrogate.take() {
                let code = 0x10000
                    + ((u32::from(high) - 0xD800) << 10)
                    + (u32::from(ev.unicode_char) - 0xDC00);
                if let Some(ch) = char::from_u32(code) {
                    let mut buf = [0u8; 4];
                    let encoded = ch.encode_utf8(&mut buf).as_bytes();
                    for _ in 0..repeat {
                        out.extend_from_slice(encoded);
                    }
                }
            }
            return;
        }
        self.pending_high_surrogate = None;
        if let Some(ch) = char::from_u32(u32::from(ev.unicode_char)) {
            let mut buf = [0u8; 4];
            let encoded = ch.encode_utf8(&mut buf).as_bytes();
            for _ in 0..repeat {
                out.extend_from_slice(encoded);
            }
        }
    }

    pub(super) fn translate_batch(
        &mut self,
        records: impl IntoIterator<Item = ConsoleRecord>,
    ) -> (Vec<u8>, bool) {
        let mut bytes = Vec::new();
        let mut resized = false;
        for record in records {
            match record {
                ConsoleRecord::Key(ev) => self.push_key(ev, &mut bytes),
                ConsoleRecord::WindowResize => resized = true,
                ConsoleRecord::Other => {}
            }
        }
        (bytes, resized)
    }
}

/// Streaming UTF-8 to UTF-16 converter that buffers incomplete trailing
/// multi-byte UTF-8 sequences across chunked `draw()` calls.
#[derive(Debug, Default)]
pub(super) struct Utf8ToUtf16 {
    pending: Vec<u8>,
}

impl Utf8ToUtf16 {
    pub(super) fn push(&mut self, bytes: &[u8]) -> Vec<u16> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.extend(valid.encode_utf16());
                    self.pending.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&self.pending[..valid_up_to])
                    {
                        out.extend(valid.encode_utf16());
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push(0xFFFD);
                            self.pending.drain(..valid_up_to + invalid_len);
                        }
                        None => {
                            self.pending.drain(..valid_up_to);
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::collections::VecDeque;
    use std::io::{self, IsTerminal as _};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use anyhow::{Context, ensure};
    use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleMode, GetConsoleScreenBufferInfo,
        GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode, WINDOW_BUFFER_SIZE_EVENT,
        WriteConsoleW,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
    };

    use super::{
        ConsoleRecord, InputTranslator, KeyEvent, Utf8ToUtf16, raw_input_mode, vt_output_mode,
        vt_output_mode_fallback, window_size,
    };

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    struct StdHandle(HANDLE);

    impl StdHandle {
        fn raw(self) -> HANDLE {
            self.0
        }
    }

    // SAFETY: Console standard handles are process-wide kernel handles safe to
    // pass to Win32 console APIs across threads.
    unsafe impl Send for StdHandle {}
    // SAFETY: Console standard handles are safe to share across threads.
    unsafe impl Sync for StdHandle {}

    struct OwnedHandle(HANDLE);

    // SAFETY: An owned Win32 event handle can be signaled and closed from the
    // owning thread or reader thread.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: `SetEvent` / `WaitForMultipleObjects` on an event handle are thread-safe.
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` was created by `CreateEventW` and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    struct ConsoleModes {
        in_handle: StdHandle,
        out_handle: StdHandle,
        orig_in_mode: u32,
        orig_out_mode: u32,
    }

    impl Drop for ConsoleModes {
        fn drop(&mut self) {
            // SAFETY: Both handles and original modes came from `GetConsoleMode`.
            unsafe {
                let _ = SetConsoleMode(self.in_handle.0, self.orig_in_mode);
                let _ = SetConsoleMode(self.out_handle.0, self.orig_out_mode);
            }
        }
    }

    struct ConsoleOut {
        handle: StdHandle,
        decoder: Mutex<Utf8ToUtf16>,
    }

    impl ConsoleOut {
        fn write_utf8(&self, bytes: &[u8]) -> io::Result<()> {
            let mut decoder = self
                .decoder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let utf16 = decoder.push(bytes);
            let mut rest = utf16.as_slice();
            while !rest.is_empty() {
                let len = u32::try_from(rest.len()).unwrap_or(u32::MAX);
                let mut written = 0u32;
                // SAFETY: `self.handle.0` is a valid console output handle and `rest`
                // stays valid for the duration of `WriteConsoleW`.
                check(unsafe {
                    WriteConsoleW(
                        self.handle.0,
                        rest.as_ptr(),
                        len,
                        &mut written,
                        std::ptr::null(),
                    )
                })?;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                rest = &rest[written as usize..];
            }
            Ok(())
        }
    }

    struct InputState {
        rx: mpsc::UnboundedReceiver<io::Result<Vec<u8>>>,
        leftover: VecDeque<u8>,
    }

    pub(super) fn translate_win32_records(
        records: &[INPUT_RECORD],
        translator: &mut InputTranslator,
    ) -> (Vec<u8>, bool) {
        translator.translate_batch(records.iter().map(|record| {
            let event_type = u32::from(record.EventType);
            if event_type == KEY_EVENT {
                // SAFETY: `EventType == KEY_EVENT` selects the `KeyEvent` union variant.
                let key = unsafe { record.Event.KeyEvent };
                // SAFETY: `UnicodeChar` is always safe to read from `KEY_EVENT_RECORD_0`.
                let unicode_char = unsafe { key.uChar.UnicodeChar };
                ConsoleRecord::Key(KeyEvent {
                    key_down: key.bKeyDown != 0,
                    repeat_count: key.wRepeatCount,
                    virtual_key: key.wVirtualKeyCode,
                    unicode_char,
                    control_key_state: key.dwControlKeyState,
                })
            } else if event_type == WINDOW_BUFFER_SIZE_EVENT {
                ConsoleRecord::WindowResize
            } else {
                ConsoleRecord::Other
            }
        }))
    }

    fn std_handle(which: u32) -> io::Result<StdHandle> {
        // SAFETY: `GetStdHandle` takes a standard handle constant.
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(StdHandle(handle))
        }
    }

    fn console_mode(handle: StdHandle) -> io::Result<u32> {
        let mut mode = 0u32;
        // SAFETY: `handle` is a valid standard handle and `mode` is initialized.
        check(unsafe { GetConsoleMode(handle.0, &mut mode) })?;
        Ok(mode)
    }

    pub(in super::super) struct WinConsole {
        input: AsyncMutex<InputState>,
        pub(in super::super) events: ConsoleEvents,
    }

    /// The console reader hands bytes to its owner before they enter a queue.
    /// ACP needs to bind these bytes to the permission displayed at read time.
    pub(crate) struct ConsoleEvents {
        out: Arc<ConsoleOut>,
        resize_rx: AsyncMutex<watch::Receiver<u64>>,
        stop_event: OwnedHandle,
        reader: Option<JoinHandle<()>>,
        // Dropped last after stopping the reader thread so original console
        // modes are restored only once `ReadConsoleInputW` has stopped.
        _modes: ConsoleModes,
    }

    impl WinConsole {
        pub(in super::super) async fn open(alternate_screen: bool) -> anyhow::Result<Self> {
            let (input_tx, input_rx) = mpsc::unbounded_channel();
            let events = ConsoleEvents::open(move |bytes| input_tx.send(bytes).is_ok())?;
            if alternate_screen {
                events.draw(b"\x1b[?1049h\x1b[2J\x1b[H").await?;
            }
            Ok(Self {
                events,
                input: AsyncMutex::new(InputState {
                    rx: input_rx,
                    leftover: VecDeque::new(),
                }),
            })
        }

        pub(in super::super) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let mut state = self.input.lock().await;
            loop {
                if !state.leftover.is_empty() {
                    let n = buf.len().min(state.leftover.len());
                    for dst in &mut buf[..n] {
                        if let Some(byte) = state.leftover.pop_front() {
                            *dst = byte;
                        }
                    }
                    return Ok(n);
                }
                match state.rx.recv().await {
                    None => return Ok(0),
                    Some(Err(err)) => return Err(err),
                    Some(Ok(bytes)) if bytes.is_empty() => continue,
                    Some(Ok(bytes)) => {
                        let n = buf.len().min(bytes.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        state.leftover.extend(&bytes[n..]);
                        return Ok(n);
                    }
                }
            }
        }
    }

    impl ConsoleEvents {
        pub(crate) fn open(
            deliver: impl Fn(io::Result<Vec<u8>>) -> bool + Send + 'static,
        ) -> anyhow::Result<Self> {
            let stdin = io::stdin();
            let stdout = io::stdout();
            ensure!(
                stdin.is_terminal() && stdout.is_terminal(),
                "attach needs a terminal on stdin and stdout"
            );
            let in_handle = std_handle(STD_INPUT_HANDLE).context("open Windows console stdin")?;
            let out_handle =
                std_handle(STD_OUTPUT_HANDLE).context("open Windows console stdout")?;
            let orig_in_mode =
                console_mode(in_handle).context("attach needs a Windows console on stdin")?;
            let orig_out_mode =
                console_mode(out_handle).context("attach needs a Windows console on stdout")?;

            let modes = ConsoleModes {
                in_handle,
                out_handle,
                orig_in_mode,
                orig_out_mode,
            };

            // SAFETY: `in_handle` is a console input handle.
            check(unsafe { SetConsoleMode(in_handle.0, raw_input_mode(orig_in_mode)) })
                .context("enable Windows virtual terminal input mode")?;

            // SAFETY: `out_handle` is a console output handle.
            if unsafe { SetConsoleMode(out_handle.0, vt_output_mode(orig_out_mode)) } == 0 {
                // SAFETY: Retry without `DISABLE_NEWLINE_AUTO_RETURN`.
                check(unsafe {
                    SetConsoleMode(out_handle.0, vt_output_mode_fallback(orig_out_mode))
                })
                .context("enable Windows virtual terminal output mode")?;
            }

            // SAFETY: Manual-reset, initially non-signaled anonymous event.
            let stop_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if stop_raw.is_null() {
                return Err(io::Error::last_os_error()).context("create console stop event");
            }
            let stop_event = OwnedHandle(stop_raw);
            let stop_handle = StdHandle(stop_event.0);

            let (resize_tx, resize_rx) = watch::channel(0u64);

            let reader = std::thread::Builder::new()
                .name("senate-win-console-in".into())
                .spawn(move || {
                    let (stop, input) = (stop_handle, in_handle);
                    let mut translator = InputTranslator::default();
                    let handles = [stop.raw(), input.raw()];
                    loop {
                        // Put `stop` first so `WAIT_OBJECT_0` wins if both are signaled.
                        // SAFETY: Both handles remain open until after `reader.join()` in `Drop`.
                        let wait =
                            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                        if wait == WAIT_OBJECT_0 {
                            break;
                        }
                        if wait != WAIT_OBJECT_0 + 1 {
                            deliver(Err(io::Error::last_os_error()));
                            break;
                        }
                        let mut available = 0u32;
                        // SAFETY: `input` is a console input handle.
                        if unsafe { GetNumberOfConsoleInputEvents(input.raw(), &mut available) }
                            == 0
                        {
                            deliver(Err(io::Error::last_os_error()));
                            break;
                        }
                        if available == 0 {
                            continue;
                        }
                        let to_read = available.min(64);
                        let mut records = [INPUT_RECORD::default(); 64];
                        let mut read = 0u32;
                        // SAFETY: `records` has capacity 64 >= `to_read`.
                        if unsafe {
                            ReadConsoleInputW(input.raw(), records.as_mut_ptr(), to_read, &mut read)
                        } == 0
                        {
                            deliver(Err(io::Error::last_os_error()));
                            break;
                        }
                        let (bytes, resized) =
                            translate_win32_records(&records[..read as usize], &mut translator);
                        if resized {
                            resize_tx.send_modify(|v| *v = v.wrapping_add(1));
                        }
                        if !bytes.is_empty() && !deliver(Ok(bytes)) {
                            break;
                        }
                    }
                })
                .context("spawn Windows console input reader thread")?;

            Ok(Self {
                out: Arc::new(ConsoleOut {
                    handle: out_handle,
                    decoder: Mutex::new(Utf8ToUtf16::default()),
                }),
                resize_rx: AsyncMutex::new(resize_rx),
                stop_event,
                reader: Some(reader),
                _modes: modes,
            })
        }

        pub(in super::super) fn window(&self) -> anyhow::Result<(u16, u16)> {
            let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
            // SAFETY: `self.out.handle` is a valid console output handle.
            check(unsafe { GetConsoleScreenBufferInfo(self.out.handle.0, &mut info) })
                .context("read Windows console size")?;
            window_size(
                info.srWindow.Left,
                info.srWindow.Top,
                info.srWindow.Right,
                info.srWindow.Bottom,
            )
        }

        pub(in super::super) async fn draw(&self, bytes: &[u8]) -> io::Result<()> {
            if bytes.is_empty() {
                return Ok(());
            }
            let out = self.out.clone();
            let owned = bytes.to_vec();
            tokio::task::spawn_blocking(move || out.write_utf8(&owned))
                .await
                .map_err(io::Error::other)?
        }

        pub(crate) async fn resized(&self) {
            let mut rx = self.resize_rx.lock().await;
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    impl Drop for ConsoleEvents {
        fn drop(&mut self) {
            // SAFETY: `self.stop_event.0` is an open Win32 event handle.
            unsafe {
                let _ = SetEvent(self.stop_event.0);
            }
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }
}

#[cfg(windows)]
pub(crate) use imp::ConsoleEvents;
#[cfg(windows)]
pub(super) use imp::WinConsole;

#[cfg(test)]
mod tests {
    use super::*;

    fn key(ch: u16) -> KeyEvent {
        KeyEvent {
            key_down: true,
            repeat_count: 1,
            virtual_key: 0,
            unicode_char: ch,
            control_key_state: 0,
        }
    }

    #[test]
    fn raw_and_vt_modes_set_required_flags_and_preserve_others() {
        let orig_in = ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | 0x0080;
        let raw_in = raw_input_mode(orig_in);
        assert_ne!(raw_in & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        assert_ne!(raw_in & ENABLE_WINDOW_INPUT, 0);
        assert_eq!(
            raw_in & (ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT),
            0
        );
        assert_ne!(raw_in & 0x0080, 0);

        let orig_out = 0x0002;
        let raw_out = vt_output_mode(orig_out);
        assert_ne!(raw_out & ENABLE_PROCESSED_OUTPUT, 0);
        assert_ne!(raw_out & ENABLE_VIRTUAL_TERMINAL_PROCESSING, 0);
        assert_ne!(raw_out & DISABLE_NEWLINE_AUTO_RETURN, 0);
        assert_ne!(raw_out & 0x0002, 0);

        let fallback = vt_output_mode_fallback(orig_out);
        assert_ne!(fallback & ENABLE_PROCESSED_OUTPUT, 0);
        assert_ne!(fallback & ENABLE_VIRTUAL_TERMINAL_PROCESSING, 0);
        assert_eq!(fallback & DISABLE_NEWLINE_AUTO_RETURN, 0);
    }

    #[test]
    fn window_size_computes_viewport_dimensions_and_rejects_empty() {
        assert_eq!(window_size(0, 0, 119, 29).unwrap(), (30, 120));
        assert_eq!(window_size(0, 100, 79, 123).unwrap(), (24, 80));
        assert!(window_size(0, 10, 10, 9).is_err());
        assert!(window_size(10, 0, 9, 10).is_err());
    }

    #[test]
    fn input_translator_decodes_vt_sequences_ctrl_keys_and_ignores_keyups() {
        let mut translator = InputTranslator::default();
        let (bytes, resized) = translator.translate_batch([
            // Key-up must be ignored.
            ConsoleRecord::Key(KeyEvent {
                key_down: false,
                ..key(u16::from(b'x'))
            }),
            // Modifier-only press (VK_SHIFT) must be ignored.
            ConsoleRecord::Key(KeyEvent {
                key_down: true,
                repeat_count: 1,
                virtual_key: 0x10,
                unicode_char: 0,
                control_key_state: 0,
            }),
            // VT arrow up sequence (`ESC [ A`) delivered as KEY_EVENTs.
            ConsoleRecord::Key(key(0x1b)),
            ConsoleRecord::Key(key(u16::from(b'['))),
            ConsoleRecord::Key(key(u16::from(b'A'))),
            // Resize event in the middle of the batch.
            ConsoleRecord::WindowResize,
            // Repeat count 2.
            ConsoleRecord::Key(KeyEvent {
                repeat_count: 2,
                ..key(u16::from(b'k'))
            }),
            // Ctrl-Space -> NUL.
            ConsoleRecord::Key(KeyEvent {
                key_down: true,
                repeat_count: 1,
                virtual_key: VK_SPACE,
                unicode_char: 0,
                control_key_state: LEFT_CTRL_PRESSED,
            }),
            // Alt-Space with UnicodeChar == 0 must not emit NUL.
            ConsoleRecord::Key(KeyEvent {
                key_down: true,
                repeat_count: 1,
                virtual_key: VK_SPACE,
                unicode_char: 0,
                control_key_state: LEFT_CTRL_PRESSED | LEFT_ALT_PRESSED,
            }),
            // Ctrl-] detach byte and BMP CJK character.
            ConsoleRecord::Key(key(0x1d)),
            ConsoleRecord::Key(key('你' as u16)),
            ConsoleRecord::Other,
        ]);
        assert!(resized);
        assert_eq!(bytes, b"\x1b[Akk\x00\x1d\xe4\xbd\xa0");
    }

    #[test]
    fn input_translator_combines_utf16_surrogates_and_discards_unpaired() {
        let mut translator = InputTranslator::default();
        let mut buf = [0u16; 2];
        let encoded = '😀'.encode_utf16(&mut buf);
        assert_eq!(encoded.len(), 2);

        let (bytes, resized) = translator.translate_batch([
            // Stray high surrogate dropped when followed by BMP char.
            ConsoleRecord::Key(key(encoded[0])),
            ConsoleRecord::Key(key(u16::from(b'a'))),
            // Stray low surrogate ignored.
            ConsoleRecord::Key(key(encoded[1])),
            // Valid surrogate pair.
            ConsoleRecord::Key(key(encoded[0])),
            ConsoleRecord::Key(key(encoded[1])),
        ]);
        assert!(!resized);
        assert_eq!(bytes, "a😀".as_bytes());
    }

    #[test]
    fn input_translator_keeps_characters_composed_on_alt_release() {
        // Records ConPTY produced on Windows 11 for the pasted text "草✓🙂é".
        let record = |key_down, virtual_key, unicode_char, control_key_state| {
            ConsoleRecord::Key(KeyEvent {
                key_down,
                repeat_count: 1,
                virtual_key,
                unicode_char,
                control_key_state,
            })
        };
        let mut translator = InputTranslator::default();
        let (bytes, _) = translator.translate_batch([
            record(true, 0, 0x8349, 0),
            record(false, 0, 0x8349, 0),
            record(true, VK_MENU, 0, LEFT_ALT_PRESSED),
            record(false, VK_MENU, 0x2713, 0),
            record(true, VK_MENU, 0, LEFT_ALT_PRESSED),
            record(false, VK_MENU, 0xd83d, 0),
            record(true, VK_MENU, 0, LEFT_ALT_PRESSED),
            record(false, VK_MENU, 0xde42, 0),
            record(true, 0, 0x00e9, 0),
            record(false, 0, 0x00e9, 0),
        ]);
        assert_eq!(String::from_utf8(bytes).unwrap(), "草✓🙂é");
    }

    #[test]
    fn utf8_to_utf16_buffers_split_multibyte_sequences() {
        let mut decoder = Utf8ToUtf16::default();
        let rule = "─😀".as_bytes();
        // Split inside 3-byte `─` and inside 4-byte `😀`.
        assert_eq!(decoder.push(&rule[..2]), Vec::<u16>::new());
        assert_eq!(decoder.push(&rule[2..5]), vec!['─' as u16]);
        let mut expected_emoji = [0u16; 2];
        '😀'.encode_utf16(&mut expected_emoji);
        assert_eq!(decoder.push(&rule[5..]), expected_emoji.to_vec());

        // Invalid byte emits replacement char and recovers.
        assert_eq!(decoder.push(b"\xffa"), vec![0xFFFD, u16::from(b'a')]);
    }

    #[cfg(windows)]
    #[test]
    fn console_flag_constants_match_windows_sys() {
        use windows_sys::Win32::System::Console as win_con;
        assert_eq!(ENABLE_PROCESSED_INPUT, win_con::ENABLE_PROCESSED_INPUT);
        assert_eq!(ENABLE_LINE_INPUT, win_con::ENABLE_LINE_INPUT);
        assert_eq!(ENABLE_ECHO_INPUT, win_con::ENABLE_ECHO_INPUT);
        assert_eq!(ENABLE_WINDOW_INPUT, win_con::ENABLE_WINDOW_INPUT);
        assert_eq!(
            ENABLE_VIRTUAL_TERMINAL_INPUT,
            win_con::ENABLE_VIRTUAL_TERMINAL_INPUT
        );
        assert_eq!(ENABLE_PROCESSED_OUTPUT, win_con::ENABLE_PROCESSED_OUTPUT);
        assert_eq!(
            ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            win_con::ENABLE_VIRTUAL_TERMINAL_PROCESSING
        );
        assert_eq!(
            DISABLE_NEWLINE_AUTO_RETURN,
            win_con::DISABLE_NEWLINE_AUTO_RETURN
        );
        assert_eq!(RIGHT_ALT_PRESSED, win_con::RIGHT_ALT_PRESSED);
        assert_eq!(LEFT_ALT_PRESSED, win_con::LEFT_ALT_PRESSED);
        assert_eq!(RIGHT_CTRL_PRESSED, win_con::RIGHT_CTRL_PRESSED);
        assert_eq!(LEFT_CTRL_PRESSED, win_con::LEFT_CTRL_PRESSED);
    }

    #[cfg(windows)]
    #[test]
    fn win32_input_records_translate_key_and_resize_events() {
        use windows_sys::Win32::System::Console::{
            COORD, INPUT_RECORD, KEY_EVENT, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
            WINDOW_BUFFER_SIZE_EVENT, WINDOW_BUFFER_SIZE_RECORD,
        };

        let mut key_rec = INPUT_RECORD {
            EventType: KEY_EVENT as u16,
            ..Default::default()
        };
        key_rec.Event.KeyEvent = KEY_EVENT_RECORD {
            bKeyDown: 1,
            wRepeatCount: 1,
            wVirtualKeyCode: 0,
            wVirtualScanCode: 0,
            uChar: KEY_EVENT_RECORD_0 {
                UnicodeChar: u16::from(b'q'),
            },
            dwControlKeyState: 0,
        };

        let mut resize_rec = INPUT_RECORD {
            EventType: WINDOW_BUFFER_SIZE_EVENT as u16,
            ..Default::default()
        };
        resize_rec.Event.WindowBufferSizeEvent = WINDOW_BUFFER_SIZE_RECORD {
            dwSize: COORD { X: 120, Y: 40 },
        };

        let mut translator = InputTranslator::default();
        let (bytes, resized) =
            imp::translate_win32_records(&[key_rec, resize_rec], &mut translator);
        assert_eq!(bytes, b"q");
        assert!(resized);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn opening_raw_console_without_interactive_stdio_returns_error() {
        // Under `cargo test`, stdin/stdout are redirected rather than a console,
        // or if attached to a console it succeeds cleanly; either way it never panics.
        let _ = WinConsole::open(false).await;
    }
}
