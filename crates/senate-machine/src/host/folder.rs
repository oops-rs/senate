//! The attached terminal's folder (`OSC 7`): the session's while it is
//! attached, so that a new tab opens there, and the person's own again after.
//! Only this machine's directories: another's are not here to open.

use std::fmt::Write as _;
use std::path::Path;

/// Tell the terminal it is in `dir`. Empty for a path that is not absolute
/// or not text.
pub(super) fn set(dir: &Path) -> Vec<u8> {
    let host = crate::remote::host_name().unwrap_or_default();
    match (dir.is_absolute(), dir.to_str()) {
        (true, Some(dir)) => said(&host, dir),
        _ => Vec::new(),
    }
}

fn said(host: &str, dir: &str) -> Vec<u8> {
    let dir = if cfg!(windows) {
        format!("/{}", dir.replace('\\', "/"))
    } else {
        dir.to_owned()
    };
    format!("\x1b]7;file://{}{}\x1b\\", encoded(host), encoded(&dir)).into_bytes()
}

fn encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_a_file_url_that_cannot_end_the_sequence() {
        assert!(set(Path::new("relative")).is_empty());
        let url = |dir: &str| String::from_utf8(said("desk.local", dir)).unwrap();
        if cfg!(windows) {
            assert_eq!(url("C:\\work"), "\x1b]7;file://desk.local/C:/work\x1b\\");
        } else {
            assert_eq!(
                url("/work/a b/é\x07"),
                "\x1b]7;file://desk.local/work/a%20b/%C3%A9%07\x1b\\"
            );
        }
    }
}
