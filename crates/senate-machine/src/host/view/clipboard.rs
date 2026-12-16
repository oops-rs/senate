//! Copy on the viewer's machine. Never send a second write after a helper starts.
use super::{Duration, Instant, Locale};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{io, process::Stdio};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

const LIMIT: usize = 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct Clipboard {
    pending: Option<(String, bool)>,
    locale: Locale,
    flash: Option<(Instant, &'static str)>,
}

impl Clipboard {
    pub(super) fn copy(&mut self, text: String, selection: bool, locale: Locale) {
        self.locale = locale;
        self.pending = None;
        self.flash = None;
        if text.trim().is_empty() {
            self.show(locale.pick("没有可复制的内容", "Nothing to copy"));
        } else if text.len() > LIMIT {
            self.show(locale.pick(
                "超过 1 MiB，请缩小选区",
                "Too large to copy · select under 1 MiB",
            ));
        } else {
            self.pending = Some((text, selection));
        }
    }

    fn show(&mut self, message: &'static str) {
        self.flash = Some((Instant::now() + Duration::from_secs(2), message));
    }

    pub(super) fn clear_notice(&mut self) -> bool {
        self.flash.take().is_some()
    }

    pub(super) fn next_tick(&self, now: Instant) -> Option<Duration> {
        self.flash?.0.checked_duration_since(now)
    }

    pub(super) fn notice(&self) -> Option<&'static str> {
        self.next_tick(Instant::now())?;
        Some(self.flash?.1)
    }

    pub(super) async fn deliver(&mut self) -> Option<String> {
        self.pending.as_ref()?;
        let ssh = ["SSH_TTY", "SSH_CONNECTION", "SSH_CLIENT"]
            .iter()
            .any(|key| std::env::var_os(key).is_some());
        let programs: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
            &[("/usr/bin/pbcopy", &[])]
        } else if cfg!(windows) {
            &[("clip.exe", &[])]
        } else {
            &[
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--input"]),
            ]
        };
        let commands = programs.iter().map(|(program, args)| {
            let mut command = Command::new(program);
            command.args(*args);
            command
        });
        self.deliver_with(ssh, commands.collect::<Vec<_>>()).await
    }

    async fn deliver_with(
        &mut self,
        ssh: bool,
        commands: impl IntoIterator<Item = Command>,
    ) -> Option<String> {
        let (text, selection) = self.pending.take()?;
        if !ssh {
            for mut command in commands {
                let mut child = match command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                {
                    Ok(child) => child,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => {
                        self.failed();
                        return None;
                    }
                };
                // One deadline covers both a full pipe and a helper stuck after EOF.
                let write = async {
                    let mut stdin = child.stdin.take().expect("piped stdin");
                    stdin.write_all(text.as_bytes()).await?;
                    drop(stdin);
                    child.wait().await
                };
                match timeout(WRITE_TIMEOUT, write).await {
                    Ok(Ok(status)) if status.success() => self.copied(selection),
                    Ok(Ok(_)) => self.failed(),
                    error => {
                        // If reaping stalls, Tokio's kill-on-drop remains armed.
                        let _ = timeout(Duration::from_millis(100), child.kill()).await;
                        if error.is_err() {
                            self.show(
                                self.locale
                                    .pick("复制超时，请重试", "Copy timed out · retry copy"),
                            );
                        } else {
                            self.failed();
                        }
                    }
                }
                return None;
            }
        }
        Some(osc(&text))
    }

    fn copied(&mut self, selection: bool) {
        self.show(if selection {
            self.locale.pick(
                "已将选中内容交给本机剪贴板工具",
                "Copied selection via local helper",
            )
        } else {
            self.locale.pick(
                "已将末条助手原文交给本机剪贴板工具",
                "Copied last reply (source) via local helper",
            )
        });
    }

    fn failed(&mut self) {
        self.show(self.locale.pick(
            "本机复制失败，请检查剪贴板工具后重试",
            "Copy failed · check local clipboard tool and retry",
        ));
    }

    pub(super) fn sent(&mut self, ok: bool) {
        self.show(if ok {
            self.locale.pick(
                "已发送到终端，未确认写入",
                "Sent to terminal · clipboard unconfirmed",
            )
        } else {
            self.locale.pick(
                "发送到终端失败，请重试",
                "Terminal copy failed · retry copy",
            )
        });
    }

    #[cfg(test)]
    pub(super) fn take_osc(&mut self) -> Option<String> {
        let (text, selection) = self.pending.take()?;
        self.copied(selection);
        Some(osc(&text))
    }
}

fn osc(text: &str) -> String {
    format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_copy_never_delivers_a_stale_request() {
        let mut clipboard = Clipboard::default();
        clipboard.copy("previous".into(), true, Locale::En);
        clipboard.copy(" \n".into(), true, Locale::En);
        assert_eq!(clipboard.notice(), Some("Nothing to copy"));
        assert!(clipboard.take_osc().is_none());
        clipboard.copy("a".repeat(LIMIT + 1), true, Locale::En);
        assert!(clipboard.notice().unwrap().contains("Too large"));
        assert!(clipboard.take_osc().is_none());
        assert!(clipboard.clear_notice());
        assert!(clipboard.deliver().await.is_none());
    }

    #[tokio::test]
    async fn ssh_and_missing_helpers_use_terminal_once() {
        let mut clipboard = Clipboard::default();
        let home = tempfile::tempdir().unwrap();
        for ssh in [false, true] {
            clipboard.copy("abc".into(), true, Locale::En);
            let commands = std::iter::once_with(|| {
                assert!(!ssh, "SSH must skip native tools");
                Command::new(home.path().join("missing"))
            });
            assert_eq!(
                clipboard.deliver_with(ssh, commands).await.as_deref(),
                Some("\x1b]52;c;YWJj\x1b\\")
            );
            assert!(clipboard.notice().is_none());
            assert!(clipboard.take_osc().is_none());
            clipboard.sent(ssh);
            assert!(clipboard.notice().unwrap().contains(if ssh {
                "unconfirmed"
            } else {
                "failed"
            }));
        }
    }

    #[cfg(unix)]
    fn helper(home: &tempfile::TempDir, script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear()
            .env("HOME", home.path())
            .current_dir(home.path())
            .args(["-c", script]);
        cmd
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_writes_are_exact_and_serial() {
        let home = tempfile::tempdir().unwrap();
        let mut clipboard = Clipboard::default();
        for (text, selection) in [("中文\n  ", true), ("**raw**", false)] {
            clipboard.copy(text.into(), selection, Locale::En);
            assert!(clipboard.notice().is_none());
            let cmd = helper(&home, "exec /bin/cat >> output");
            assert!(clipboard.deliver_with(false, [cmd]).await.is_none());
            assert!(clipboard.notice().unwrap().contains(if selection {
                "Copied selection"
            } else {
                "Copied last reply"
            }));
            assert!(clipboard.take_osc().is_none());
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("output")).unwrap(),
            "中文\n  **raw**"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_after_spawn_never_retries_or_falls_back() {
        let home = tempfile::tempdir().unwrap();
        let mut clipboard = Clipboard::default();
        for (script, size) in [("read -r line; exit 1", 8), ("exit 0", LIMIT)] {
            clipboard.copy("a".repeat(size), true, Locale::En);
            let commands = [
                helper(&home, script),
                helper(&home, "echo second > unexpected"),
            ];
            assert!(clipboard.deliver_with(false, commands).await.is_none());
            assert!(clipboard.notice().unwrap().contains("failed"));
            assert!(!home.path().join("unexpected").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deadline_covers_blocked_stdin_and_wait() {
        let home = tempfile::tempdir().unwrap();
        let mut clipboard = Clipboard::default();
        for (script, size) in [("kill -STOP $$", LIMIT), ("read -r line; kill -STOP $$", 8)] {
            clipboard.copy("a".repeat(size), true, Locale::En);
            let delivery = clipboard.deliver_with(false, [helper(&home, script)]);
            assert!(
                timeout(Duration::from_secs(3), delivery)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(clipboard.notice().unwrap().contains("timed out"));
        }
    }
}
