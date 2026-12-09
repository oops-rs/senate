//! `senate terminal`: terminal use from a shell. An agent opens a scratch
//! terminal here, in its own shell, because the program must run with that
//! shell's rights and no others ([`crate::host::scratch`]); everything
//! after that it can also do through its `terminal` tool. A person lists
//! every scratch terminal, looks at one, or takes it over.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use clap::{Args, Subcommand};
use senate_core::EventId;

use super::{BridgeConfig, Classified, ProgramExit, Status, print_json, require_terminal, runtime};
use crate::Paths;
use crate::ipc::{
    self, Request, SessionSelector, TerminalAction, TerminalReply, TerminalScreen, TerminalTarget,
};

#[derive(Args)]
pub(super) struct Terminal {
    /// The coding session to act as. By default the one this shell runs
    /// in; outside a coding session, you.
    #[arg(long, global = true, value_name = "SESSION-ID")]
    session: Option<String>,
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Run a program in a new scratch terminal and print the terminal's id.
    ///
    /// The program runs with this command's own environment, directory and
    /// sandbox: Senate's daemon starts nothing. It keeps running after this
    /// command returns, until `senate terminal close` or until the coding
    /// session that opened it ends. A program that exits leaves its last
    /// screen to read.
    #[command(after_help = "Examples:
  senate terminal open -- python3 -i
  senate terminal open --rows 40 --cols 120 --cwd ../app -- npm run dev")]
    Open {
        /// The terminal's height.
        #[arg(long, default_value_t = 24)]
        rows: u16,
        /// The terminal's width.
        #[arg(long, default_value_t = 80)]
        cols: u16,
        /// The program's directory. Defaults to this one.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// The program and its arguments, after `--`.
        #[arg(required = true, last = true)]
        command: Vec<OsString>,
    },
    /// The scratch terminals you opened; every one, from your own terminal.
    List,
    /// Print a terminal's screen as text.
    #[command(after_help = "Examples:
  senate terminal screen 01J…            The screen, its size and cursor
  senate terminal screen 01J… --scrollback 100
  senate terminal screen --of reviewer   A hosted session's (its chair, or you)")]
    Screen {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        #[arg(required_unless_present = "of")]
        id: Option<String>,
        /// A hosted session instead, by alias: read only.
        #[arg(long, value_name = "ALIAS", conflicts_with = "id")]
        of: Option<String>,
        /// Rows above the screen to print as well.
        #[arg(long, default_value_t = 0, value_name = "ROWS")]
        scrollback: u16,
    },
    /// Type text into a scratch terminal, then print its screen.
    ///
    /// The text is typed as it is; a line end in it is Enter. Use `key` for
    /// Enter on its own and for every other key.
    Type {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        id: String,
        /// The text; `-` reads it from stdin.
        #[arg(required = true)]
        text: Vec<String>,
    },
    /// Press keys in a scratch terminal, then print its screen.
    #[command(after_help = "Examples:
  senate terminal key 01J… enter
  senate terminal key 01J… down down enter
  senate terminal key 01J… ctrl-c")]
    Key {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        id: String,
        /// enter, tab, esc, space, backspace, delete, up, down, left, right,
        /// home, end, pageup, pagedown, f1 to f12, or one character; with
        /// ctrl-, alt- or shift- in front.
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Wait for a scratch terminal's screen, then print it.
    ///
    /// Without --text, --still or --exit, waits until the screen is other
    /// than you were last shown. Returns at once when the program exits.
    /// Exits with a failure when the time runs out. With --exit or
    /// --exit-status, a program that has exited makes this command exit
    /// with the program's status: its code, or 128 + the signal that
    /// ended it.
    #[command(after_help = "Examples:
  senate terminal wait 01J… --text 'ready>'
  senate terminal wait 5FAV --exit    Exit with the program's status
  senate terminal wait 5FAV --json    The screen; exit_code once it ended")]
    Wait {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        id: String,
        /// Until the screen contains this.
        #[arg(long, conflicts_with = "still")]
        text: Option<String>,
        /// Until nothing was written for this many milliseconds.
        #[arg(long, value_name = "MS")]
        still: Option<u64>,
        /// Until the program exits; then exit with its status.
        #[arg(long, conflicts_with_all = ["text", "still"])]
        exit: bool,
        /// If the program has exited when the wait ends, exit with its
        /// status.
        #[arg(long)]
        exit_status: bool,
        /// The longest to wait.
        #[arg(long, default_value_t = 30, value_name = "SECONDS")]
        timeout: u64,
    },
    /// Set a scratch terminal's size, then print its screen.
    Resize {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        id: String,
        /// The new height.
        rows: u16,
        /// The new width.
        cols: u16,
    },
    /// End a scratch terminal's program and forget the terminal.
    Close {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        id: String,
    },
    /// Open a scratch terminal in this one: yours to type in until Ctrl-].
    ///
    /// For a person, from their own terminal. While you are attached, the
    /// session that opened the terminal can read it but not type into it.
    /// With --read-only nothing you type reaches it.
    Attach {
        /// The scratch terminal: its id, or the last 4 or more characters
        /// of it.
        id: String,
        /// Look without typing.
        #[arg(long)]
        read_only: bool,
    },
}

async fn call(
    paths: &Paths,
    session: &SessionSelector,
    action: TerminalAction,
    timeout: Duration,
) -> anyhow::Result<TerminalReply> {
    let request = Request::Terminal {
        session: session.clone(),
        action,
    };
    let reply = ipc::request(&paths.socket(), &request, Duration::from_secs(1), timeout).await;
    match reply {
        // Without a session the request is the person's, and an agent's
        // shell is not a person: say what the agent should have said.
        Err(ipc::ClientError::Remote(error))
            if error.code == ipc::codes::NOT_A_PERSON && *session == SessionSelector::default() =>
        {
            anyhow::bail!(
                "{}\n  From inside a coding session, say which: senate terminal --session <session-id> …",
                error.message
            )
        }
        reply => Ok(reply?),
    }
}

fn screen_of(reply: TerminalReply) -> anyhow::Result<TerminalScreen> {
    match reply {
        TerminalReply::Screen(screen) => Ok(screen),
        other => anyhow::bail!("the daemon answered something else: {other:?}"),
    }
}

/// The fewest last characters of an id that name a terminal.
const SUFFIX_MIN: usize = 4;

/// The terminal `wanted` names: a whole id as it is, else the one listed
/// id that ends in it. Several or none is an error, and nothing is done.
async fn resolve(
    paths: &Paths,
    session: &SessionSelector,
    wanted: &str,
    timeout: Duration,
) -> anyhow::Result<EventId> {
    if let Ok(id) = wanted.parse::<EventId>() {
        return Ok(id);
    }
    if wanted.chars().count() < SUFFIX_MIN || !wanted.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(Classified::error(
            Status::Usage,
            format!(
                "`{wanted}` is not a terminal id, nor its last {SUFFIX_MIN} or more characters"
            ),
        ));
    }
    let reply = call(paths, session, TerminalAction::List, timeout).await?;
    let TerminalReply::List { terminals } = reply else {
        anyhow::bail!("the daemon answered something else: {reply:?}");
    };
    pick(wanted, terminals.into_iter().map(|row| row.id))
}

/// The one of `ids` that ends in `suffix` (case aside).
fn pick(suffix: &str, ids: impl IntoIterator<Item = EventId>) -> anyhow::Result<EventId> {
    let suffix = suffix.to_ascii_uppercase();
    let mut found: Vec<EventId> = ids
        .into_iter()
        .filter(|id| id.to_string().ends_with(&suffix))
        .collect();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(Classified::error(
            Status::NotFound,
            format!(
                "no scratch terminal of yours ends in {suffix}; `senate terminal list` shows them"
            ),
        )),
        _ => Err(Classified::error(
            Status::NotFound,
            format!(
                "{suffix} is ambiguous: {} terminals end in it; give more of the id:\n  {}",
                found.len(),
                found
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n  ")
            ),
        )),
    }
}

/// What `senate` exits with for a program that ended as `exited` says
/// (`code 2`, `signal 9`): its code, or 128 + the signal, as a shell has it.
fn program_status(exited: &str) -> u8 {
    if let Some(code) = TerminalScreen::exit_code_of(exited) {
        // A shell sees only the low byte too.
        return (code & 0xff) as u8;
    }
    match TerminalScreen::exit_signal_of(exited) {
        Some(signal) => (128 + (signal & 0x7f)) as u8,
        None => Status::Failure as u8,
    }
}

pub(super) fn run(args: Terminal) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let json = args.json;
    let short = Duration::from_secs(20);
    let show = |mut screen: TerminalScreen| -> anyhow::Result<()> {
        // A daemon from before `exit_code` says only `exited`.
        if screen.exit_code.is_none() {
            screen.exit_code = screen
                .exited
                .as_deref()
                .and_then(TerminalScreen::exit_code_of);
        }
        if json {
            print_json(&screen)
        } else {
            println!("{}", crate::terminal_use::render_screen(&screen, locale));
            Ok(())
        }
    };
    let rt = runtime(false)?;
    let session = match args.session {
        Some(id) => SessionSelector {
            session_id: Some(id),
            claude_pid: None,
        },
        None => rt.block_on(ipc::caller_selector(&paths.socket()))?,
    };
    match args.action {
        Action::Open {
            rows,
            cols,
            cwd,
            command,
        } => {
            let cwd = match cwd {
                Some(dir) => std::path::absolute(dir)?,
                None => std::env::current_dir()?,
            };
            anyhow::ensure!(cwd.is_dir(), "{} is not a directory", cwd.display());
            rt.block_on(async {
                let open = TerminalAction::Open {
                    command: command
                        .iter()
                        .map(|word| word.to_string_lossy().into_owned())
                        .collect(),
                    cwd: cwd.clone(),
                    rows,
                    cols,
                };
                let TerminalReply::Opened { id } = call(&paths, &session, open, short).await?
                else {
                    anyhow::bail!("the daemon did not reserve a terminal");
                };
                let program = crate::host::scratch::Program {
                    argv: &command,
                    cwd: &cwd,
                    rows,
                    cols,
                };
                if let Err(error) = crate::host::scratch::start(&paths, &id, &program).await {
                    // Give the reservation back: it counts against the limit.
                    let close = TerminalAction::Close { id };
                    let _ = call(&paths, &session, close, short).await;
                    return Err(error);
                }
                // The id alone: a script and a model both read it from here.
                if json {
                    print_json(&serde_json::json!({ "id": id }))
                } else {
                    println!("{id}");
                    Ok(())
                }
            })
        }
        Action::List => {
            let reply = rt.block_on(call(&paths, &session, TerminalAction::List, short))?;
            let TerminalReply::List { terminals } = reply else {
                anyhow::bail!("the daemon answered something else: {reply:?}");
            };
            if json {
                print_json(&terminals)
            } else {
                println!("{}", crate::terminal_use::render_list(&terminals, locale));
                Ok(())
            }
        }
        Action::Screen { id, of, scrollback } => {
            let target = match (id, of) {
                (Some(id), None) => {
                    TerminalTarget::Id(rt.block_on(resolve(&paths, &session, &id, short))?)
                }
                (None, Some(alias)) => TerminalTarget::Session(
                    crate::mcp::parse_alias_name(&alias).map_err(anyhow::Error::msg)?,
                ),
                _ => anyhow::bail!("name a scratch terminal, or a hosted session with --of"),
            };
            let action = TerminalAction::Screen { target, scrollback };
            show(screen_of(
                rt.block_on(call(&paths, &session, action, short))?,
            )?)
        }
        Action::Type { id, text } => {
            let text = if text == ["-"] {
                std::io::read_to_string(std::io::stdin()).context("read the text from stdin")?
            } else {
                text.join(" ")
            };
            let id = rt.block_on(resolve(&paths, &session, &id, short))?;
            let action = TerminalAction::Type { id, text };
            show(screen_of(
                rt.block_on(call(&paths, &session, action, short))?,
            )?)
        }
        Action::Key { id, keys } => {
            let id = rt.block_on(resolve(&paths, &session, &id, short))?;
            let action = TerminalAction::Key {
                id,
                keys: keys.join(" "),
            };
            show(screen_of(
                rt.block_on(call(&paths, &session, action, short))?,
            )?)
        }
        Action::Wait {
            id,
            text,
            still,
            exit,
            exit_status,
            timeout,
        } => {
            let id = rt.block_on(resolve(&paths, &session, &id, short))?;
            let deadline = std::time::Instant::now() + Duration::from_secs(timeout);
            let screen = loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let action = TerminalAction::Wait {
                    id: id.clone(),
                    text: text.clone(),
                    still_ms: still,
                    exit,
                    timeout_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
                };
                let patience = left + Duration::from_secs(15);
                let screen = screen_of(rt.block_on(call(&paths, &session, action, patience))?)?;
                // A daemon from before `exit` ends the wait on any change:
                // wait on until the program has exited, or the time is up.
                if !exit || screen.exited.is_some() || screen.timed_out || left.is_zero() {
                    break screen;
                }
            };
            let timed_out = screen.timed_out;
            let ended = screen.exited.clone();
            show(screen)?;
            if let Some(exited) = ended.filter(|_| exit || exit_status) {
                return Err(ProgramExit(program_status(&exited)).into());
            }
            anyhow::ensure!(
                !timed_out,
                "{}",
                locale.pick(
                    format!("等了 {timeout} 秒，等待的情况没有出现"),
                    format!("what was waited for did not happen in {timeout} s"),
                )
            );
            Ok(())
        }
        Action::Resize { id, rows, cols } => {
            let id = rt.block_on(resolve(&paths, &session, &id, short))?;
            let action = TerminalAction::Resize { id, rows, cols };
            show(screen_of(
                rt.block_on(call(&paths, &session, action, short))?,
            )?)
        }
        Action::Close { id } => {
            let id = rt.block_on(resolve(&paths, &session, &id, short))?;
            rt.block_on(call(
                &paths,
                &session,
                TerminalAction::Close { id: id.clone() },
                short,
            ))?;
            if json {
                print_json(&serde_json::json!({ "closed": id }))
            } else {
                println!(
                    "{}",
                    locale.pick(format!("已关闭 {id}。"), format!("Closed {id}."))
                );
                Ok(())
            }
        }
        Action::Attach { id, read_only } => {
            let id = rt.block_on(resolve(&paths, &session, &id, short))?;
            let tty = crate::host::socket(&paths, &id);
            anyhow::ensure!(
                tty.exists() && crate::host::scratch::is_scratch(&paths, &id),
                "{}",
                locale.pick(
                    format!("没有正在运行的终端 {id}；`senate terminal list` 会列出它们。"),
                    format!("no running scratch terminal {id}; `senate terminal list` shows them"),
                )
            );
            let label = format!("terminal {id}");
            if read_only {
                return rt.block_on(crate::host::view::watch_one(crate::host::view::Session {
                    title: label.clone(),
                    key: label.clone(),
                    alias: label,
                    attached: false,
                    tty,
                    ..Default::default()
                }));
            }
            require_terminal(
                "senate terminal attach",
                locale.pick(
                    "`senate terminal screen` 不需要终端也能显示它的屏幕。",
                    "`senate terminal screen` prints its screen without one.",
                ),
            )?;
            match rt.block_on(crate::host::attach(&tty, &paths, &label)) {
                Err(error) if error.downcast_ref::<crate::host::Busy>().is_some() => {
                    anyhow::bail!(
                        "{}",
                        locale.pick(
                            format!("{label} 已经有人接入；用 --read-only 只看不输入。"),
                            format!(
                                "someone is attached to {label} already; --read-only looks without typing"
                            ),
                        )
                    )
                }
                other => other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<EventId> {
        [
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "01BX5ZZKBKACTAV9WEVGEMMVRZ",
            "01BX5ZZKBKACTAV9WEVGEM5FAV",
        ]
        .iter()
        .map(|id| id.parse().unwrap())
        .collect()
    }

    #[test]
    fn a_unique_suffix_names_its_terminal_in_either_case() {
        assert_eq!(pick("mmvrz", ids()).unwrap(), ids()[1]);
        assert_eq!(pick("Q69G5FAV", ids()).unwrap(), ids()[0]);
    }

    #[test]
    fn an_ambiguous_or_unknown_suffix_names_none_and_exits_3() {
        let error = pick("5FAV", ids()).unwrap_err();
        assert_eq!(Status::of(&error), Status::NotFound);
        let message = error.to_string();
        assert!(message.contains("ambiguous"), "{message}");
        for id in [&ids()[0], &ids()[2]] {
            assert!(message.contains(&id.to_string()), "{message}");
        }
        assert!(!message.contains(&ids()[1].to_string()), "{message}");
        let error = pick("ZZZZ", ids()).unwrap_err();
        assert_eq!(Status::of(&error), Status::NotFound);
        assert!(error.to_string().contains("no scratch terminal"));
    }

    #[test]
    fn a_program_s_status_is_what_a_shell_would_see() {
        assert_eq!(program_status("code 0"), 0);
        assert_eq!(program_status("code 3"), 3);
        assert_eq!(program_status("code 256"), 0);
        assert_eq!(program_status("signal 9"), 137);
        assert_eq!(program_status("signal 15"), 143);
        assert_eq!(program_status("unknown"), 1);
        assert_eq!(TerminalScreen::exit_code_of("code -1"), Some(-1));
        assert_eq!(TerminalScreen::exit_code_of("signal 9"), None);
    }
}
