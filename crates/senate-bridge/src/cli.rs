//! `senate`: the command for people and their coding agents on a developer
//! machine. It installs Senate into Claude Code and Codex, is the MCP server
//! and the hooks they run, shows what the daemon is doing and what waits for
//! the person, and writes the local profile (`senate setup init --local`). The
//! daemon itself is `senated` (`senated --machine` on a developer machine).

// These two stay beside this file under their own names.
#[path = "cli_a2a.rs"]
mod cli_a2a;
#[path = "cli_chat.rs"]
mod cli_chat;
#[path = "cli_cleanup.rs"]
mod cli_cleanup;
#[path = "cli_conference.rs"]
mod cli_conference;
#[path = "cli_desk.rs"]
mod cli_desk;
#[path = "cli_help.rs"]
mod cli_help;
#[path = "cli_history.rs"]
mod cli_history;
#[path = "cli_joint.rs"]
mod cli_joint;
#[path = "cli_legacy.rs"]
mod cli_legacy;
#[path = "cli_observe.rs"]
mod cli_observe;
#[path = "cli_open.rs"]
mod cli_open;
// Scene bundles are checked with openat and O_NOFOLLOW: Unix only.
#[cfg(unix)]
#[path = "cli_scene.rs"]
mod cli_scene;
#[path = "cli_schedule.rs"]
mod cli_schedule;
#[path = "cli_secretary.rs"]
mod cli_secretary;
#[path = "cli_terminal.rs"]
mod cli_terminal;
#[path = "cli_update.rs"]
mod cli_update;
#[path = "cli_remote.rs"]
mod remote_cli;
#[path = "cli_session_role.rs"]
mod session_role;

use std::io::{Read, Write};
#[path = "cli_completion.rs"]
mod completion;
use clap_complete::engine::ArgValueCandidates;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::binding::{self, Settings};
use crate::delivery::{codex, inbox};
use crate::hook::{self, HookEnv, HookKind, HookTimeouts};
use crate::ipc::SayKind;
use crate::ipc::{
    self, DocketReply, HostedRuntime, InboxReply, Posted, Request, SessionSelector, SpawnReply,
    StopReply,
};
use crate::session::Runtime;
use crate::terminal::Terminal;
use crate::{BridgeConfig, Paths, init, install, mcp, person, service, speak, status};
use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use senate_core::alias::{AliasMatch, AliasName, KnownAliases, QualifiedAlias};
#[path = "cli_onboarding.rs"]
mod onboarding;

use senate_core::{CommitteeId, CommitteeSeatAction, EventId, Locale, Name, SenatorName, Seq};

#[derive(Parser)]
#[command(
    name = "senate",
    version,
    about = "Reach your coding agents through Senate, and see what waits for you."
)]
struct Cli {
    /// Print every detail and full IDs (also: SENATE_VERBOSE=1).
    #[arg(
        short,
        long,
        global = true,
        env = "SENATE_VERBOSE",
        hide_env = true,
        action = clap::ArgAction::SetTrue,
        // Any value but an empty one, `0`, `false`, `no` or `off` turns it
        // on, so no setting of the variable can make a hook fail to parse.
        value_parser = clap::builder::FalseyValueParser::new()
    )]
    verbose: bool,
    /// Without one, `senate` runs `senate status`.
    #[command(subcommand)]
    command: Option<Cmd>,
}

/// How much a command prints: the everyday view, or with `--verbose`
/// everything there is.
#[derive(Clone, Copy)]
struct Output {
    terminal: Option<Terminal>,
    verbose: bool,
}

impl Output {
    /// What a person reads: senators written short unless `--verbose`, and
    /// no blank lines trailing.
    fn text(self, text: &str) -> String {
        let text = text.trim_end_matches('\n');
        if self.verbose {
            text.to_owned()
        } else {
            crate::terminal::brief_names(text)
        }
    }

    fn print(self, text: &str) {
        println!("{}", self.text(text));
    }
}

// The first paragraph of each doc comment is the one-line summary that
// `senate --help` and `-h` print; the rest is shown by `senate help <command>`.
// A new command also needs a place in `cli_help::GROUPS`.
/// `senate committee archive|unarchive`.
#[derive(Subcommand)]
enum CommitteeCmd {
    #[command(about = cli_help::locale().pick("管理联席委员会授权。","Manage joint committee mandates."))]
    Joint {
        #[command(subcommand)]
        action: cli_joint::JointCmd,
    },
    #[command(about = cli_help::locale().pick("列出委员会。", "List committees."))]
    List {
        #[arg(long, help = cli_help::locale().pick("列出已归档的委员会。", "List archived committees."))]
        archived: bool,
    },
    /// Remove this worktree's committee binding on the current branch.
    ///
    /// With --alias, only the alias suggestion goes and the committee
    /// binding stays. A live session's alias is removed with `senate
    /// senator unalias`.
    Leave {
        /// Remove only the alias suggestion (`.senate/agent`).
        #[arg(long)]
        alias: bool,
    },
    /// Show the committee and agent names this directory resolves to.
    ///
    /// Prints the committee and where it comes from, the agent a session
    /// here would speak as, the branch `.senate/` belongs to, and whether
    /// other branches have saved copies. With --all, every saved `.senate/`
    /// copy instead, by repository: its branch, committee, when it was
    /// saved, and whether it has expired.
    #[command(after_help = "Examples:
  senate committee where
  senate committee where --all --json")]
    Where {
        /// List every saved worktree binding on this machine.
        #[arg(long)]
        all: bool,
        /// With --all, print JSON.
        #[arg(long, requires = "all")]
        json: bool,
    },
    /// Search what the committee knows; correct or delete a point.
    ///
    /// The Speaker distils the committee's discussion into short points,
    /// each with the seqs it came from; a newer point replaces an older one.
    /// Without words, the newest points; with them, the best matches. A
    /// correction or deletion is written in your own name.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Examples:
  senate committee memory
  senate committee memory release day
  senate committee memory --all --committee refund-v2
  senate committee memory correct 140 Releases go out on Tuesdays
  senate committee memory forget 140 152"
    )]
    Memory {
        #[command(subcommand)]
        action: Option<MemoryCmd>,
        #[command(flatten)]
        search: MemorySearchArgs,
    },
    /// Show your recorded local Senate activity by day.
    Stats {
        /// Number of local calendar days ending today (1d to 366d).
        #[arg(long, default_value = "30d")]
        since: String,
        /// Include daily breakdowns and indexing progress as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Archive committees: hidden from listings, the app and completion,
    /// taking no new threads, seats or sessions; their log, memory and
    /// search stay readable, and their open threads may still be answered.
    ///
    /// Only the Speaker in person, from their own terminal. Refused while a
    /// hosted session on one runs (stop it first). On a terminal it lists
    /// what will be hidden and asks once for them all.
    Archive {
        /// The committees.
        #[arg(required = true, add = ArgValueCandidates::new(completion::committees))]
        committees: Vec<CommitteeId>,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Unarchive committees: listed and open for new threads again.
    Unarchive {
        /// The committees.
        #[arg(required = true, add = ArgValueCandidates::new(completion::archived))]
        committees: Vec<CommitteeId>,
    },
}

/// Close or archive a thread from the inbox.
#[derive(Subcommand)]
enum InboxCmd {
    /// Archive/close a settled thread in your name.
    #[command(visible_alias = "archive")]
    Close {
        /// The thread's root seq.
        #[arg(add = ArgValueCandidates::new(completion::threads))]
        thread: u64,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Optional reason recorded when archiving the thread.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Args)]
struct MemorySearchArgs {
    #[arg(help = cli_help::locale().pick("搜索词（默认为最新记忆）。", "Words to look for (default: the newest points)."))]
    words: Vec<String>,
    #[arg(long, help = cli_help::locale().pick("包含已替换或删除的记忆。", "Include points that were replaced or deleted."))]
    all: bool,
    #[arg(long, help = cli_help::locale().pick("限定委员会（默认为当前委员会）。", "Limit the search to one committee (default: the current committee)."), add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
    json: bool,
    #[arg(long, conflicts_with = "committee", help = cli_help::locale().pick("搜索所有未归档委员会。", "Search every open committee in this Senate."))]
    all_committees: bool,
}

#[derive(Subcommand)]
enum MemoryCmd {
    #[command(about = cli_help::locale().pick("搜索委员会记忆。", "Search committee memory."))]
    Search(MemorySearchArgs),
    /// Delete points (by seq) from what the committee knows.
    Forget {
        /// The points' seqs, as `senate committee memory` shows them.
        #[arg(required = true, add = ArgValueCandidates::new(completion::memory_points))]
        seqs: Vec<u64>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Correct a point to read <text>.
    Correct {
        /// The point's seq, as `senate committee memory` shows it.
        #[arg(add = ArgValueCandidates::new(completion::memory_points))]
        seq: u64,
        /// What it should say instead.
        #[arg(required = true)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
}

#[derive(Subcommand)]
enum AppCmd {
    /// Show a committee, thread, session or list in the Senate app.
    ///
    /// Takes a `senate://open/v1/…` link, or its route: the part after
    /// `/v1/`, with values written plainly. The link is checked and written
    /// canonically, then handed to the system (macOS `open`), never to a
    /// shell. Opening only navigates: it never sends, approves, attaches,
    /// stops, closes or edits anything.
    #[command(after_help = "Examples:
  senate app open committee/senate          A committee's page
  senate app open thread/senate/42          A thread
  senate app open session/senate::claude    A session's page (never attaches)
  senate app open conference/conf-01abc     A conference room
  senate app open inbox                     Unified inbox (approvals, threads)
  senate app open 'senate://open/v1/desk'   A full link, as Observe gives it
  senate app open --print thread/senate/42  Print the canonical link")]
    Open(cli_open::Open),
    /// Check or package a scene bundle for the Senate app.
    ///
    /// Applies exactly the rules the app applies when a person adds a
    /// scene: the manifest, the files, the archive.
    #[command(after_help = "Examples:
  senate app scene inspect dist/              Check a build folder
  senate app scene inspect town.senatescene   Check an archive
  senate app scene pack dist/ -o town.senatescene")]
    #[cfg(unix)]
    Scene(cli_scene::Scene),
}

#[derive(clap::Args)]
struct ShowThread {
    /// A seq in the thread.
    #[arg(add = ArgValueCandidates::new(completion::threads))]
    seq: u64,
    /// The committee (default: the one `senate committee where` shows for this directory).
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    /// Print the daemon's result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct SpawnArgs {
    #[arg(long, help = cli_help::locale().pick("为会话创建隔离的 Git 工作树。", "Create an isolated Git worktree for the session."))]
    worktree: Option<String>,
    #[arg(long, requires = "worktree", add = ArgValueCandidates::new(completion::base_refs), help = cli_help::locale().pick("新分支的起点（默认 HEAD）。", "Starting ref for the new branch (default HEAD)."))]
    base: Option<String>,
    #[arg(long, requires = "worktree", help = cli_help::locale().pick("工作树使用的分支（默认 feat/<name>）。", "Worktree branch (default feat/<name>)."))]
    branch: Option<String>,
    /// Reuse a spawn attempt UUIDv7 with the same arguments, within seven days.
    #[arg(long)]
    attempt_id: Option<String>,
    /// The coding agent to start. Must agree with --profile if both are given.
    #[arg(value_enum)]
    runtime: Option<HostedRuntime>,
    /// Use a named launch profile from this machine. See `senate session profiles`.
    #[arg(long, add = ArgValueCandidates::new(completion::profiles))]
    profile: Option<String>,
    /// The committee to seat it on (default: the one bound at --dir,
    /// else the one `senate committee where` shows for this directory).
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    /// A role name such as reviewer. Defaults to the profile name or a runtime name and counter.
    #[arg(long)]
    alias: Option<SenatorName>,
    /// One-line duty for the new senator on the committee (shown in the brief and used by the Speaker to route questions).
    #[arg(long)]
    duty: Option<String>,
    /// Appoint the new senator as the committee chair.
    #[arg(long, conflicts_with = "secretary")]
    chair: bool,
    /// Appoint the new senator as a secretary of the Speaker’s desk.
    #[arg(long)]
    secretary: bool,
    /// The directory where the coding session will run.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// A first instruction for the new senator, sent once it is seated
    /// as an ordinary Senate request from you. It is never typed into
    /// the terminal.
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,
    /// Like --prompt, read from a file.
    #[arg(long, value_name = "PATH")]
    prompt_file: Option<PathBuf>,
    /// Attach to the new terminal after it is ready. Requires a TTY.
    #[arg(short = 'a', long)]
    attach: bool,
    #[command(flatten)]
    model: ModelArgs,
    #[command(flatten)]
    acp: AcpArgs,
}

#[derive(Subcommand)]
enum ThreadCmd {
    /// Print a thread: each event with who wrote it, when, and what.
    #[command(after_help = "Examples:
  senate thread 12
  senate thread 12 --committee refund-v2 --json")]
    Show(ShowThread),
    /// Take a thread over: nothing more of it goes to agents.
    Take {
        /// The thread's root seq.
        #[arg(add = ArgValueCandidates::new(completion::threads))]
        thread: u64,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Convene and run cross-committee multi-party conferences.
    Conference(cli_conference::Conference),
    /// Simulate chat in a bound group and read the replies
    #[command(after_help = "Examples:
  senate thread chat send --committee refund-v2 \"ask bob about refunds\"
  senate thread chat thread sim:01j… --wait")]
    Chat(cli_chat::Chat),
    #[command(flatten)]
    Inbox(InboxCmd),
}

#[derive(clap::Args)]
struct WatchArgs {
    #[arg(long, help = cli_help::locale().pick("显示已停止的会话。", "Include stopped sessions."))]
    all: bool,
    #[arg(long, add = ArgValueCandidates::new(completion::committees),
          help = cli_help::locale().pick("仅查看这些委员会（可重复）。", "Limit committees (repeatable)."))]
    committee: Vec<CommitteeId>,
    #[arg(long, add = ArgValueCandidates::new(remote_cli::complete_machines),
          help = cli_help::locale().pick("查看已配对机器上的会话。", "Watch sessions on a paired machine."))]
    machine: Option<Name>,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(about = cli_help::locale().pick("查找委员会、成员和职责。", "Find committees, senators and their duties."))]
    Directory {
        #[arg(help = cli_help::locale().pick("名称、别名、职责或名片内容。", "Name, alias, duty or card text."), add = ArgValueCandidates::new(completion::directory))]
        query: Option<String>,
        #[arg(long, help = cli_help::locale().pick("限定委员会。", "Limit results to this committee."), add = ArgValueCandidates::new(completion::directory_committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("查看或运行配置的计划和 webhook。", "Inspect or run configured schedules and webhooks."))]
    Schedule(cli_schedule::ScheduleArgs),
    #[command(about = cli_help::locale().pick("按委员会查看托管终端。", "Watch hosted terminals by committee."))]
    Watch(WatchArgs),

    /// Check for a newer Senate release and install it.
    ///
    /// Reads the latest release (or the one --version names) from GitHub,
    /// as install.sh does, and replaces `senate` and `senated` beside the
    /// running `senate` once the download matches the release's
    /// SHA256SUMS.txt. Each is written beside the old one and renamed over
    /// it, never rewritten in place; a running daemon keeps its version
    /// until it is restarted, which this never does. A Homebrew install is
    /// left to `brew upgrade senate`. SENATE_REPO and
    /// SENATE_DOWNLOAD_BASE_URL choose where releases come from.
    #[command(after_help = "Examples:
  senate update --check          Is there a newer release?
  senate update                  Install it (asks first on a terminal)
  senate update --yes            Install it without asking
  senate update --version 0.18.0 Install that release, older ones too
  senate update --dry-run        Show URLs and install dir, download nothing")]
    Update(cli_update::Update),
    /// Bind this worktree to a committee, and suggest a session alias.
    ///
    /// Writes `.senate/committee` (untracked, kept per branch: switching
    /// branches swaps in that branch's own copy). Live sessions here pick
    /// it up at their next prompt. No daemon needed.
    ///
    /// Without a name, the committee is derived from where this is run, and
    /// printed with how: the repository's name (the last segment of the
    /// `origin` URL without `.git`; else the main worktree's folder; outside
    /// git, the directory's name), plus `-<branch>` unless on the default
    /// branch (what `origin/HEAD` points at, else main, master or trunk) or
    /// detached; lowercased, other characters becoming `-`, at most 63
    /// characters (a longer one ends in `-` and a short hash). Read-only.
    ///
    /// With --alias, `.senate/agent` is written too: a session started here
    /// is offered that alias. Run inside a coding session, that session
    /// takes the alias on the committee as well.
    #[command(after_help = "Examples:
  senate join                    Derive the committee from repository and branch
  senate join refund-v2          Bind this worktree to refund-v2
  senate join --alias reviewer   Also name sessions here (and this one) reviewer
  senate senator alias reviewer --session <id>
                                 Name a session from another terminal")]
    Join {
        /// The committee (default: derived from repository and branch).
        #[arg(add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// The alias sessions in this worktree are offered, e.g. reviewer;
        /// also given to the calling coding session.
        #[arg(long)]
        alias: Option<String>,
        /// Moved to `senate senator duty`; kept for one release.
        #[arg(long, hide = true)]
        duty: Option<String>,
    },
    /// List, watch, stop or restore this machine's hosted sessions.
    Session {
        #[command(subcommand)]
        command: SessionCmd,
    },
    /// List senators and their aliases, seat them, set their duty.
    Senator {
        #[command(subcommand)]
        command: SenatorCmd,
    },
    /// Operate a program in a scratch terminal: screen, keys, wait.
    ///
    /// Terminal use, for an agent that has to drive something interactive
    /// (a REPL, a debugger, an installer, a TUI under test) and for scripts.
    /// `open` runs the program with this shell's own rights and prints the
    /// terminal's id; the other commands, and an agent's `terminal` tool,
    /// take that id. A scratch terminal belongs to the coding session that
    /// opened it: nobody else's session can read or type into it, and it
    /// is closed when that session ends. From your own terminal you see
    /// them all (`list`), and can look at one or take it over (`attach`).
    #[command(after_help = "Examples:
  id=$(senate terminal open -- python3 -i)
  senate terminal wait $id --text '>>>'
  senate terminal type $id 'print(6 * 7)'
  senate terminal key $id enter
  senate terminal close $id")]
    #[command(hide = true)]
    Terminal(cli_terminal::Terminal),
    /// List and decide what awaits the Speaker.
    ///
    /// Read an item, and answer, close, forward or refuse it: the Speaker
    /// in person (or the owner of the agent serving as Speaker), from your
    /// own terminal.
    Desk(cli_desk::Desk),
    /// Set up and verify this machine.
    #[command(after_help = cli_help::locale().pick("示例：\n  senate setup                  预览并在终端中确认\n  senate setup --dry-run        仅预览\n  senate setup --local --person alice --yes", "Examples:\n  senate setup                  Preview setup and confirm on a terminal\n  senate setup --dry-run        Preview without prompting\n  senate setup --local --person alice --yes"))]
    #[command(args_conflicts_with_subcommands = true)]
    Setup {
        #[command(flatten)]
        onboarding: onboarding::Options,
        #[command(subcommand)]
        command: Option<SetupCmd>,
    },
    /// Show what waits for you; with --follow, as it arrives.
    ///
    /// Default view presents the unified Inbox: Approvals & Prompts (hosted
    /// terminal prompts, Codex approvals, Speaker desk/docket), Waiting
    /// Threads, and My Commissions (deduplicated against Waiting Threads).
    ///
    /// With --follow it stays in the foreground and prints answers, notes,
    /// questions and escalations (with their reason) as they arrive, on the
    /// committees this machine's sessions are on, or the one named. Following
    /// marks nothing as read.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Examples:
  senate inbox                  Unified inbox (approvals, desk, threads)
  senate inbox --approvals      Approvals, terminal prompts, and Speaker desk
  senate inbox --threads        Only threads waiting on you
  senate inbox --commissions    All sponsored commissions
  senate inbox --all            Also settled threads and idle seats
  senate inbox --mark-read      List, then mark what was new as read
  senate inbox close 12         Archive/close a settled thread
  senate inbox --follow         Print what is addressed to you live"
    )]
    Inbox {
        #[command(subcommand)]
        action: Option<InboxCmd>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Show only approvals, hosted terminal prompts, and Speaker desk items.
        #[arg(long, conflicts_with_all = ["follow", "threads", "commissions"])]
        approvals: bool,
        /// Show only threads waiting on you.
        #[arg(long, conflicts_with_all = ["follow", "approvals", "commissions"])]
        threads: bool,
        /// Show all sponsored commissions.
        #[arg(long, conflicts_with_all = ["follow", "approvals", "threads"])]
        commissions: bool,
        /// Also list threads whose last word is an answer (they wait on no
        /// one) and seated senators with nothing going on.
        #[arg(long, conflicts_with = "follow")]
        all: bool,
        /// Mark every thread listed as new for you as read, after listing
        /// it. An escalation to you keeps waiting until you act on it.
        #[arg(long, conflicts_with = "follow")]
        mark_read: bool,
        /// Stay and print what is addressed to you as it arrives.
        #[arg(long)]
        follow: bool,
        /// With --follow, every committee on this machine.
        #[arg(long, requires = "follow", conflicts_with = "committee")]
        global: bool,
        /// With --follow, one JSON object per line.
        #[arg(long, requires = "follow")]
        json: bool,
    },
    /// Ask a question, assign work or leave a note.
    ///
    /// You speak as yourself. `<TO>` is a senator's name (an agent such as `claude`, or a person
    /// such as `bob`), whichever agent (`*`), `speaker`, a `senator::…`
    /// address, or a qualified name on another committee (`ledger::codex`).
    /// Text `-` is read from stdin; put `--` before text that starts with
    /// `-`. Goes to the primary Senate of this machine.
    #[command(after_help = "Examples:
  senate ask claude \"Where is the retry limit set?\"
  senate ask --work codex \"Review the change\" --wait
  senate ask --note claude \"The release is ready\"
  senate ask '*' \"Which header carries the key?\" --wait
  senate ask ledger::codex \"Is the schema frozen?\"
  git diff | senate ask reviewer -

Without --wait it returns at once: read the answer with `senate inbox`
(`--follow` to see it arrive) or `senate thread <seq>`. `'*'` is whichever
agent is free, `ledger::codex` an agent on another committee, `-` the text on
stdin.")]
    Ask {
        #[arg(long, conflicts_with = "note", help = cli_help::locale().pick("分派工作。", "Assign work."))]
        work: bool,
        #[arg(long, conflicts_with = "wait", help = cli_help::locale().pick("留下无需回复的便笺。", "Leave a note without requesting an answer."))]
        note: bool,
        /// Who to ask.
        #[arg(add = ArgValueCandidates::new(completion::recipients))]
        to: String,
        /// The question (`-`: read stdin).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Stay until an answer arrives in the thread, or it is escalated to
        /// you (default 120 seconds), and print it; without it, return at once.
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "120",
            value_name = "SECONDS"
        )]
        wait: Option<u64>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Leave a note (no answer expected).
    ///
    /// You speak as yourself. `<TO>` as for `ask`. Text `-` is read from stdin.
    #[command(after_help = "Examples:
  senate tell codex \"The retry limit is 3 now.\"
  senate tell '*' \"main is frozen until the release is cut.\"")]
    #[command(hide = true)]
    Tell {
        /// Who to tell.
        #[arg(add = ArgValueCandidates::new(completion::recipients))]
        to: String,
        /// The note (`-`: read stdin).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Ask an agent to do work.
    ///
    /// You speak as yourself. `<TO>` as for `ask`. Text `-` is read from stdin. The agent reports
    /// on the thread and answers when it is done.
    #[command(after_help = "Examples:
  senate request codex \"Add a test for the empty-queue case.\"
  senate request claude \"Review the diff on this branch.\" --wait=600")]
    #[command(hide = true)]
    Request {
        /// Who to ask.
        #[arg(add = ArgValueCandidates::new(completion::recipients))]
        to: String,
        /// What to do (`-`: read stdin).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Stay until the agent answers or escalates to you in that thread
        /// (default 120 seconds) and print it; without it, return at once.
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "120",
            value_name = "SECONDS"
        )]
        wait: Option<u64>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Say something in an existing thread.
    ///
    /// You speak as yourself: a follow-up or a correction, to whoever took part in the thread.
    #[command(after_help = "Examples:
  senate reply 12 \"No: I meant the webhook retry.\"
  senate reply 12 - < notes.txt")]
    Reply {
        /// A seq in the thread (its root's, as `inbox` lists).
        #[arg(add = ArgValueCandidates::new(completion::threads))]
        thread: u64,
        /// What to say (`-`: read stdin).
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the Senate MCP server over stdio.
    #[command(hide = true)]
    Mcp {
        /// The coding runtime that started this server.
        #[arg(long, value_enum, conflicts_with = "acp_session")]
        runtime: Option<RuntimeFlag>,
        /// Old spelling of `--runtime agy`, kept for one release.
        #[arg(long, hide = true, conflicts_with_all = ["runtime", "acp_session"])]
        agy: bool,
        /// Exact session supplied by the owning Senate ACP client.
        #[arg(long, hide = true)]
        acp_session: Option<String>,
    },
    /// Run a coding session's hook.
    ///
    /// Claude Code / Codex hook entry point; reads the hook JSON on stdin.
    /// Always exits 0.
    #[command(hide = true)]
    Hook {
        /// The hook event.
        #[arg(value_enum)]
        event: HookKind,
        /// The coding runtime running the hook. Without it, the hook
        /// input says (Claude Code unless it names a Codex rollout).
        #[arg(long, value_enum)]
        runtime: Option<RuntimeFlag>,
        /// Old spelling of `--runtime codex`, kept for one release.
        #[arg(long, hide = true, conflicts_with_all = ["runtime", "agy"])]
        codex: bool,
        /// Old spelling of `--runtime agy`, kept for one release.
        #[arg(long, hide = true, conflicts_with = "runtime")]
        agy: bool,
    },
    /// Show the daemon, the Senate, sessions and delivery.
    ///
    /// The daemon and the Senate it is connected to, the committee's chair,
    /// each agent's delivery state, and the registered sessions. Scoped to
    /// this directory's committee unless --global or --committee is given;
    /// outside a bound directory it shows every committee.
    #[command(after_help = "Examples:
  senate status
  senate status --global
  senate status --committee refund-v2
  senate status --full-ids    Complete IDs, e.g. for `senator alias --session`")]
    Status {
        #[command(flatten)]
        scope: DisplayScope,
        /// Show complete session and senator IDs.
        #[arg(long)]
        full_ids: bool,
        /// Include inactive agents and sessions.
        #[arg(long)]
        all: bool,
    },
    /// List, archive or unarchive committees, with chairs and members.
    #[command(after_help = "Examples:
  senate committee                         The open ones
  senate committee --archived              The archived ones
  senate committee archive api-test sim-relay
                                            Hide them (asks first on a terminal)
  senate committee unarchive api-test      Bring one back")]
    Committee {
        /// List the archived committees instead.
        #[arg(long)]
        archived: bool,
        #[command(subcommand)]
        action: Option<CommitteeCmd>,
    },
    /// Set or rename a senator's alias on its committee.
    #[command(hide = true)]
    Alias {
        /// Full senator ID, alias, or committee::alias.
        #[arg(value_parser = mcp::parse_alias_name, add = ArgValueCandidates::new(completion::members))]
        senator: AliasName,
        /// The new role name.
        alias: SenatorName,
        /// Committee to rename the senator on, if omitted from the senator.
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Check the Codex app-server connection.
    ///
    /// Smoke test of the Codex app-server adapter: connect, initialize, read
    /// a thread's status and, with --text, start or steer a turn with it.
    #[command(hide = true)]
    CodexSmoke {
        /// The Codex thread id (a Codex session's id).
        #[arg(long)]
        thread: String,
        /// Push this text: a new turn when the thread is idle, a steer of the
        /// running turn when it is busy. Without it nothing is sent.
        #[arg(long)]
        text: Option<String>,
        /// The app-server socket, `unix:///path` (default: `[codex] listen`
        /// in senate.toml, else `codex app-server proxy`).
        #[arg(long, value_name = "URL")]
        listen: Option<String>,
    },
    /// Start a coding agent in the background as a senator.
    ///
    /// Starts the Claude Code, Codex or Antigravity (agy) TUI, or any
    /// ACP agent under `senate session acp`, in a Senate-owned terminal,
    /// seats it on the committee and prints its senator name. Open its
    /// terminal with `--attach` or `senate attach`.
    #[command(after_help = "Examples:
  senate spawn claude                    On this directory's committee
  senate spawn codex --alias reviewer    With a name to address it by
  senate spawn --profile review          Use this machine's review settings
  senate spawn claude --dir ../refund    On the committee bound in ../refund
  senate spawn codex --prompt 'Review the open PR'
                                         Send it a first request once seated
  senate spawn claude --model opus --effort high
                                         Not the runtime's default model
  senate spawn codex --speed ultrafast   Codex's service tier for this senator
  senate spawn agy --prompt 'Triage the failing tests'
                                         An Antigravity CLI senator
  senate spawn acp -- opencode acp       Any Agent Client Protocol agent
  senate spawn acp --agent gemini --permission-mode auto_edits
  senate attach reviewer                 Open its terminal (Ctrl-] detaches)")]
    Spawn(SpawnArgs),
    /// Open a hosted terminal, starting it if needed.
    ///
    /// Stopped sessions are restored and paused ones resumed. Press Ctrl-] to detach.
    ///
    /// After /new or /clear in hosted Codex, Senate still delivers to the
    /// original thread, which the TUI no longer shows. Exit that TUI and use
    /// senate session restore to return. A Codex session that was live before restore
    /// stays live on host close because a native client may remain.
    ///
    /// Hosted Claude keeps the senator when the same process reports a new
    /// session after /clear or /resume. A refused change appears in status.
    /// The configured executable must be Claude itself or a wrapper that execs it.
    ///
    /// With --read-only the terminal is only shown: nothing typed reaches
    /// the session, its size is left as it is, and any number of people can
    /// look at once, beside whoever is attached. It never starts a session. Ctrl-] leaves.
    Attach {
        /// Connect to an already-running session on a paired machine.
        #[arg(long, add = ArgValueCandidates::new(remote_cli::complete_machines))]
        machine: Option<Name>,
        /// Primary name, alias, chair, committee::chair, secretary or speaker.
        /// Bare chair follows this directory's committee. Without a selector,
        /// choose a hosted session in the terminal.
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: Option<String>,
        /// Select an exact native session ID (used by the app).
        #[arg(long, hide = true, conflicts_with = "senator")]
        session: Option<String>,
        /// Look without typing: every key but Ctrl-] is dropped.
        #[arg(long)]
        read_only: bool,
    },
    #[command(hide = true)]
    SessionHost {
        id: EventId,
        runtime: HostedRuntime,
        cwd: PathBuf,
        session_id: String,
        #[arg(long)]
        program: PathBuf,
        #[arg(long)]
        resume: bool,
        #[arg(long)]
        codex_remote: Option<String>,
        #[arg(long)]
        codex_lease: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// The ACP launch (JSON) an acp session's `senate session acp` is given.
        #[arg(long)]
        acp: Option<String>,
        /// See `host::prompt::QUIET`.
        #[arg(long)]
        prompt_quiet_ms: Option<u64>,
    },
    #[command(hide = true)]
    SessionCodexBackend {
        id: EventId,
        program: PathBuf,
        cwd: PathBuf,
    },
    /// The host of a scratch terminal, started by `senate terminal open`.
    #[command(hide = true)]
    TerminalHost {
        id: EventId,
        #[arg(long)]
        rows: u16,
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(required = true, last = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Manual checks of the delivery plumbing.
    #[command(hide = true)]
    Debug {
        #[command(subcommand)]
        command: DebugCmd,
    },
    #[command(about = cli_help::locale().pick("查看讨论串或执行相关操作。", "Read or manage a thread. Use thread <seq> to show it."))]
    #[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
    Thread {
        #[command(subcommand)]
        command: Option<ThreadCmd>,
        #[command(flatten)]
        show: Option<ShowThread>,
    },
    #[command(about = cli_help::locale().pick("打开 Senate 应用页面并管理场景。", "Open Senate app pages and manage scenes."))]
    App {
        #[command(subcommand)]
        command: AppCmd,
    },
}

/// The runtime's own model, effort and speed for a hosted session. Omitted
/// choices leave the runtime's settings in control.
#[derive(Args)]
struct ModelArgs {
    /// A model ID or family (e.g. astra). Claude Code resolves its own aliases.
    #[arg(long, add = ArgValueCandidates::new(completion::models))]
    model: Option<String>,
    /// Reasoning effort. Codex: low, medium, high, xhigh.
    /// Claude Code and agy also accept max.
    #[arg(long, add = ArgValueCandidates::new(completion::efforts))]
    effort: Option<String>,
    /// Codex only: its service tier, e.g. fast, ultrafast, flex, or default
    /// for standard speed. Codex judges the value.
    #[arg(long, add = ArgValueCandidates::new(completion::speeds))]
    speed: Option<String>,
}

/// How to start an ACP agent (`senate session acp`, `senate spawn acp`).
#[derive(Args, Debug, Default)]
struct AcpArgs {
    /// ACP only: a known agent by name (agy, opencode, gemini, goose, pi).
    #[arg(long, value_name = "NAME", conflicts_with = "command", add = ArgValueCandidates::new(completion::acp_agents))]
    agent: Option<String>,
    /// ACP only: what the agent may do without asking: ask (default),
    /// auto_edits, allow_all or read_only.
    #[arg(long, value_name = "MODE", add = ArgValueCandidates::new(completion::permission_modes))]
    permission_mode: Option<senate_acp::PermissionMode>,
    /// ACP only: allow Senate's own MCP tools without asking.
    #[arg(long)]
    trust_senate_tools: bool,
    /// ACP only: the agent's command and arguments, after --.
    #[arg(last = true, num_args = 1.., value_name = "COMMAND")]
    command: Vec<String>,
}

impl From<AcpArgs> for crate::ipc::AcpLaunch {
    fn from(args: AcpArgs) -> Self {
        Self {
            command: args.command,
            agent: args.agent,
            permission_mode: args.permission_mode,
            trust_senate_tools: args.trust_senate_tools,
        }
    }
}

impl From<ModelArgs> for crate::ipc::HostedModel {
    fn from(args: ModelArgs) -> Self {
        Self::new(args.model, args.effort, args.speed)
    }
}

#[derive(Args)]
struct DisplayScope {
    /// Show all committees on this machine.
    #[arg(long, conflicts_with = "committee")]
    global: bool,
    /// Show this committee. Defaults to the current worktree's committee.
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
}

impl DisplayScope {
    async fn resolve(self, paths: &Paths) -> anyhow::Result<Option<CommitteeId>> {
        if self.global || self.committee.is_some() {
            return Ok(self.committee);
        }
        let settings = Settings::load(&paths.config());
        let cwd = std::env::current_dir()?;
        Ok(binding::directory_committee(paths, &cwd, &settings).await)
    }
}

#[derive(Subcommand)]
enum DeskWorkerCmd {
    /// Issue a worker credential and print its secret once.
    Issue {
        /// A distinct service label, not a person or senator identity.
        #[arg(long)]
        worker: Name,
        /// Existing committee granted to the worker. Repeat to add a committee.
        #[arg(long = "committee", required_unless_present = "desk_inbox", add = ArgValueCandidates::new(completion::committees))]
        committees: Vec<CommitteeId>,
        /// Existing inbox for committee-free questions.
        #[arg(long, value_name = "COMMITTEE", add = ArgValueCandidates::new(completion::committees))]
        desk_inbox: Option<CommitteeId>,
    },
    /// Replace a worker's secret while keeping its scopes and open threads.
    Rotate {
        /// The public credential ID returned by issue.
        id: EventId,
    },
    /// Revoke a previously issued worker credential.
    Revoke {
        /// The public credential ID returned by issue.
        id: EventId,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Write the service file and load the service. Dry run without --yes.
    ///
    /// The service runs `senated --machine` from login, restarts it if it
    /// dies and logs to `senated.log` in the Senate home.
    Install {
        /// Write the file and load the service.
        #[arg(long)]
        yes: bool,
        /// The daemon binary (default: `senated` next to this `senate`, else
        /// on PATH).
        #[arg(long, value_name = "PATH")]
        senated: Option<PathBuf>,
        /// The installed macOS app whose code may answer Speaker-level authentication requests.
        #[arg(long, value_name = "PATH")]
        app: Option<PathBuf>,
    },
    /// Stop the service and remove its file. Dry run without --yes.
    Uninstall {
        /// Stop it and remove the file.
        #[arg(long)]
        yes: bool,
    },
    /// Show whether the service is installed, loaded and running, and where it logs.
    Status,
    /// Restart the installed service.
    Restart,
    /// Record the daemon and app code pins in the Senate home, as install
    /// does, without touching any service: for a staged home
    /// (deploy/stage-check.sh).
    #[command(hide = true)]
    Pin {
        #[arg(long, value_name = "PATH")]
        senated: PathBuf,
        #[arg(long, value_name = "PATH")]
        app: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum DebugCmd {
    /// Show how one event was recorded and delivered on this machine.
    Receipt {
        /// The event's seq.
        seq: u64,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Print the daemon's result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write one user message into a Claude Code inbox socket (smoke test of the framing).
    Push {
        /// The inbox socket (a session's CLAUDE_CODE_MESSAGING_SOCKET).
        #[arg(long)]
        socket: PathBuf,
        /// Auth token (default: $CLAUDE_CODE_MESSAGING_TOKEN).
        #[arg(long)]
        token: Option<String>,
        /// The message text.
        #[arg(long)]
        text: String,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    #[command(about = cli_help::locale().pick("启动托管会话。", "Start a hosted session."))]
    Start(Box<SpawnArgs>),
    /// List this machine's named launch profiles and when to use them.
    Profiles,
    /// Start fresh: remove what ended sessions left behind, in one go.
    ///
    /// For every senator that is dead it removes the seat on each
    /// committee, frees its aliases there (so they can be given again),
    /// drops the messages queued for it, and forgets its session record.
    /// It archives the open threads nobody is left to act on: a permission
    /// notice whose session ended, a question to senators who are all
    /// gone, a thread whose asker and addressees are all gone, and with
    /// --older-than any thread in which nothing was said for that long.
    ///
    /// A senator is dead when it is a coding session's own identity that
    /// you run, none of its sessions is live or paused anywhere, no
    /// terminal of it runs, and its last activity is older than
    /// --ended-for. A person, the Speaker and a named agent never are; a
    /// dead chair or secretary is listed and removed only with
    /// --include-roles.
    ///
    /// Nothing is deleted from the log. Removing a seat, freeing an alias
    /// and archiving a thread are events and registry changes the server
    /// records, each the same one `senate senator unseat`, `senate senator
    /// unalias` and an archive make, so everything said stays readable and
    /// searchable, and the server refuses what you may not do. A forgotten
    /// session stays in `senate session history`, `session show` and
    /// search whenever it has a transcript; it is no longer listed, attached to or
    /// restored as it stands (`senate senator seat <id> --committee <c>`,
    /// then `senate session restore <id>`, brings one back). It never
    /// stops a running session, touches a running terminal or removes a
    /// committee.
    ///
    /// On a terminal it shows the plan and asks once; applying takes one
    /// authentication for the whole run. What changed between the plan
    /// and its approval is left alone, and anything that fails is listed:
    /// running it again finishes the rest. `senate setup clean` is the
    /// other half: saved branch copies and records that expired on this
    /// machine.
    #[command(after_help = "Examples:
  senate session cleanup --dry-run             What it would do, by committee
  senate session cleanup                       Show the plan, ask once, apply
  senate session cleanup --committee api-test  One committee only
  senate session cleanup --older-than 2d       Archive threads quiet for 2 days
  senate session cleanup --keep nous::main     Leave that senator as it is
  senate session cleanup --ended-for 0s --include-roles
                                       Every dead senator, chairs too")]
    Cleanup(cli_cleanup::Cleanup),
    /// Run an Agent Client Protocol agent here as a Senate session.
    ///
    /// Opens an inline terminal UI: replies stream into the terminal's own
    /// scrollback, permission requests are answered in place (or from
    /// `senate session approve` and the app), and Senate's messages arrive
    /// between turns. Without a command, runs the named --agent or the
    /// first known ACP agent on PATH. `senate spawn acp` hosts one instead.
    #[command(after_help = "Examples:
  senate session acp                     The first known ACP agent on PATH
  senate session acp --agent opencode    A known agent (see --list-agents)
  senate session acp -- agy acp          Any ACP agent's command
  senate session acp --permission-mode auto_edits -- gemini --experimental-acp")]
    Acp {
        #[command(flatten)]
        launch: AcpArgs,
        /// List the known ACP agents and whether each is on PATH.
        #[arg(long)]
        list_agents: bool,
        /// The session key a terminal host passes (internal).
        #[arg(long, hide = true)]
        session: Option<String>,
        /// Reopen the recorded session (internal, with --session).
        #[arg(long, hide = true, requires = "session")]
        resume: bool,
    },
    /// Reauthorize a privileged native seat for its current verified process.
    Authorize {
        /// The native session ID awaiting reauthorization.
        session_id: String,
    },
    /// Repair two agy conversation records for one hosted terminal.
    Rebind {
        /// The original senator by name or role, or the terminal's host ID.
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        host: String,
        /// The live senator that should own this terminal, by name or role.
        #[arg(long, add = ArgValueCandidates::new(completion::sessions))]
        to: String,
    },
    /// List past sessions or search their conversations.
    History {
        /// Restrict history to this committee.
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Search conversation text, commands and paths.
        #[arg(long)]
        search: Option<String>,
    },
    /// Read a past conversation.
    Show {
        /// Session ID, name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(add = ArgValueCandidates::new(completion::history))]
        session: String,
    },
    /// List this machine's hosted sessions.
    ///
    /// Each session's name (`committee::alias`, else its senator),
    /// committee, runtime, model, state, uptime, who is at its terminal,
    /// and directory.
    List {
        /// List hosted sessions on this paired machine.
        #[arg(long, conflicts_with = "all_machines", add = ArgValueCandidates::new(remote_cli::complete_machines))]
        machine: Option<Name>,
        /// List this machine and every paired machine.
        #[arg(long)]
        all_machines: bool,
        /// Include stopped hosted sessions.
        #[arg(long)]
        all: bool,
    },
    #[command(about = cli_help::locale().pick("按委员会查看托管终端。", "Watch hosted terminals by committee."))]
    Watch(WatchArgs),
    /// End hosted sessions' terminals (`senate session restore` reopens one).
    ///
    /// Each TUI is asked to end, then killed. A session someone typed into
    /// in the last 5 minutes is skipped unless --force.
    #[command(after_help = "Examples:
  senate session stop reviewer       Stop one, by alias or committee::alias
  senate session stop --idle         Stop each one nobody is attached to
  senate session stop --all --force  Stop all, even if typed into lately")]
    Stop {
        /// Sessions by name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(required_unless_present_any = ["idle", "all"], add = ArgValueCandidates::new(completion::sessions))]
        names: Vec<String>,
        /// Every running session nobody is attached to.
        #[arg(long, conflicts_with_all = ["names", "all"])]
        idle: bool,
        /// Every running session.
        #[arg(long, conflicts_with = "names")]
        all: bool,
        #[arg(long, help = cli_help::locale().pick("移除干净且已合并的托管工作树（--force 可丢弃修改）。", "Remove a clean, merged managed worktree (--force discards changes)."))]
        cleanup_worktree: bool,
        /// Stop even a session typed into in the last 5 minutes, or with a
        /// viewer attending it.
        #[arg(long)]
        force: bool,
    },
    /// Make the terminal a hosted session is attached in ring and flash its
    /// title, to find the panel that holds it.
    ///
    /// Only that terminal's title and bell are touched, for a few seconds;
    /// nothing reaches the agent's screen or input. A refused `senate
    /// attach` does the same.
    #[command(after_help = "Examples:
  senate session find senate::main    Which panel holds it?")]
    Find {
        /// The senator's alias (`committee::alias` for one on one
        /// committee) or primary name.
        #[arg(add = ArgValueCandidates::new(completion::hosted_names))]
        senator: AliasName,
    },
    /// Answer the permission prompt waiting in a hosted session's terminal,
    /// without attaching.
    ///
    /// Answered as you would in the terminal: Codex through its
    /// app-server, Claude Code by choosing the option of its permission
    /// dialog. A prompt Senate only saw on the screen is not answered this
    /// way: attach to it. The answer is noted in the committee log. Refused
    /// from inside a coding session (an agent cannot approve prompts).
    #[command(after_help = "Examples:
  senate session approve reviewer            Allow it once
  senate session approve reviewer --always   Allow it for the session
  senate session approve reviewer --deny     Refuse it
  senate session approve --once              The only prompt waiting")]
    Approve {
        /// Name, alias or role (chair, committee::chair, secretary, speaker).
        /// Without one, answer the only session with a prompt waiting. Give
        /// --once, --always or --deny, and the command prints the prompt first.
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: Option<String>,
        /// Allow it this once (the default).
        #[arg(long, conflicts_with_all = ["always", "deny"])]
        once: bool,
        /// Allow it, and stop asking for the same thing this session.
        #[arg(long, conflicts_with = "deny")]
        always: bool,
        /// Refuse it.
        #[arg(long)]
        deny: bool,
    },
    /// Pause hosted sessions, to resume them later where they were.
    ///
    /// Each is sent a Senate note asking it to finish its current step and
    /// write a checkpoint. The pause waits up to 90 s for the checkpoint
    /// (--timeout changes that), or until the session has been quiet for
    /// 10 s after writing it. Then its terminal is stopped as `session
    /// stop` stops one, and it is recorded paused: its presence shows
    /// paused, and what is sent to it waits. A session someone typed into
    /// in the last 5 minutes is skipped unless --force. With no name and
    /// no --all or --committee, choose one from a list (in a terminal).
    #[command(after_help = "Examples:
  senate session pause reviewer          Pause one, by alias or committee::alias
  senate session pause --committee refund-v2
  senate session pause --all --dry-run   Show what would be paused
  senate session pause --all --timeout 30")]
    Pause {
        #[command(flatten)]
        which: PauseSelection,
        /// Pause even a session typed into in the last 5 minutes, or with a
        /// viewer attending it.
        #[arg(long)]
        force: bool,
        /// List what would be paused, and pause nothing.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for each session's checkpoint (default 90).
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
    /// Checkpoint, stop, and restart the same hosted sessions.
    Restart {
        /// Running sessions by name, alias, or role.
        #[arg(required_unless_present = "all_outdated", add = ArgValueCandidates::new(completion::sessions))]
        names: Vec<String>,
        /// Select every running host that needs a protocol upgrade.
        #[arg(long, conflicts_with = "names")]
        all_outdated: bool,
        /// Restart despite recent typing or an active or unknown turn.
        #[arg(long)]
        force: bool,
        /// Show the selection and activity checks without restarting.
        #[arg(long)]
        dry_run: bool,
    },
    /// Resume paused hosted sessions in the same conversation.
    ///
    /// Each session recorded paused is restored as `session restore` does,
    /// then sent a note pointing at its last checkpoint. A session stopped
    /// on purpose is not paused, and is not resumed. With no name and no
    /// --all or --committee, choose one from a list (in a terminal).
    #[command(after_help = "Examples:
  senate session resume reviewer
  senate session resume --all")]
    Resume {
        #[command(flatten)]
        which: PauseSelection,
        /// List what would be resumed, and resume nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Resume a stopped hosted senator in the background.
    ///
    /// The recorded session reopens in a detached Senate-owned terminal. A
    /// hosted Claude session with no saved conversation opens with its
    /// original ID.
    Restore {
        /// Name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: String,
        /// Attach to the new terminal after it is ready. Requires a TTY.
        #[arg(short = 'a', long)]
        attach: bool,
        #[command(flatten)]
        model: ModelArgs,
    },
    /// Start a fresh hosted session in a senator's place and hand it the
    /// seat.
    ///
    /// The new session has the same runtime, directory and committee. Once
    /// it is seated and connected it takes the old seat's alias on the
    /// committee, its duty, its place among the desk workers, the chair if
    /// the old seat held it, and its open questions and requests (each
    /// handed over in its own thread); then the old session is stopped and
    /// unseated. Each step is reported. If one fails, the command says
    /// where; run it again to resume from there. If starting the new session
    /// fails, nothing is handed over.
    #[command(after_help = "Examples:
  senate session replace reviewer
  senate session replace reviewer --prompt 'Pick up the gateway review'
  senate session replace refund-v2::reviewer --model opus --effort high")]
    Replace {
        /// Name, alias or role (chair, committee::chair, secretary, speaker).
        #[arg(add = ArgValueCandidates::new(completion::sessions))]
        senator: String,
        /// A first instruction for the new session, sent once the seat is
        /// handed over, as an ordinary Senate request from you.
        #[arg(long, conflicts_with = "prompt_file")]
        prompt: Option<String>,
        /// Like --prompt, read from a file.
        #[arg(long, value_name = "PATH")]
        prompt_file: Option<PathBuf>,
        /// Each given replaces the old session's for the new one.
        /// Attach to the new terminal after it is ready. Requires a TTY.
        #[arg(short = 'a', long)]
        attach: bool,
        #[command(flatten)]
        model: ModelArgs,
    },
    /// Stop terminal hosts that no session owns, and clear ended hosts'
    /// leftovers.
    Prune,
}

#[derive(Subcommand)]
enum SenatorCmd {
    /// Inspect this session's verified identity and roles.
    #[command(about = cli_help::locale().pick("查看当前会话的身份和角色。", "Show this session's verified identity and roles."))]
    Me {
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    /// Seat an A2A v1.0 agent (HTTP/SSE) as a senator while this runs.
    ///
    /// Reads the agent's card, sits it on the committee under its own
    /// name with a duty from the card, and turns the questions put to it
    /// into A2A tasks and their results into answers in the thread. Needs
    /// no terminal and runs nothing locally. Secrets come from environment
    /// variables, never from arguments.
    #[command(after_help = "Examples:
  senate senator a2a --url https://agent.example
                                  That agent, on this directory's committee
  senate senator a2a --url https://agent.example --bearer-env TOKEN --alias geo
  senate senator a2a --url https://agent.example/card --header-env X-Key=KEY
  senate senator a2a --url https://agent.test --server https://senate.test \\
      --token-env SENATE_TOKEN --committee refund-v2")]
    A2a(cli_a2a::A2a),
    /// Replace or clear a profile card.
    Card(cli_observe::CardCommand),
    /// Issue or manage read-only observation grants.
    Observe(cli_observe::Observe),
    /// List senators by committee and display name.
    List {
        /// Include inactive senators.
        #[arg(long)]
        all: bool,
    },
    /// Give one coding session an alias on its committee.
    ///
    /// The alias is bound to the session's primary ID and persists. To
    /// have every session started in a worktree offered an alias, use
    /// `senate join --alias`.
    #[command(after_help = "Examples:
  senate senator alias reviewer     Inside a coding session: name it reviewer
  senate senator alias reviewer --session <id>
                                    Name a session from another terminal
                                    (`senate status --full-ids` prints the ids)")]
    Alias {
        /// The alias, e.g. reviewer.
        alias: SenatorName,
        /// The committee (default: the session's current committee).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Full session ID. Defaults to the calling coding session.
        #[arg(long, add = ArgValueCandidates::new(completion::session_ids))]
        session: Option<String>,
    },
    /// Remove an alias. A bare alias on several committees asks which;
    /// `committee::alias` names one.
    #[command(after_help = "Examples:
  senate senator unalias smoke       Remove the alias smoke
  senate senator unalias nous::main  Remove main from the committee nous")]
    Unalias {
        /// The alias, or `committee::alias`.
        #[arg(add = ArgValueCandidates::new(completion::aliases))]
        alias: AliasName,
    },
    /// Make a senator the chair of a committee, as you.
    ///
    /// The chair picks the agent for a message to whichever agent there,
    /// covers for an absent member and receives the members' escalations.
    /// The server decides who may: a person of this Senate (or the
    /// Speaker's office). The old chair stays a member; `senate senator
    /// unseat` removes it. Prints who chaired before and who chairs now.
    #[command(after_help = "Examples:
  senate senator chair main                  On this directory's committee
  senate senator chair agy-f2a97944 --committee ibot")]
    Chair {
        /// The senator's alias (`committee::alias`) or primary name.
        #[arg(add = ArgValueCandidates::new(completion::members))]
        senator: AliasName,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Seat a removed senator on the committee again, under the same id.
    Seat(SeatArgs),
    /// Remove a senator's seat and end its connection on a committee.
    Unseat(SeatArgs),
    /// Set a session's duty on its committee: one line on what it does.
    #[command(after_help = "Examples:
  senate senator duty 'reviews the server crate'
  senate senator duty ''                     Clear it
  senate senator duty 'triage' --session <id> --committee refund-v2")]
    Duty {
        /// The duty. An empty string clears it.
        duty: String,
        /// The committee (default: the session's current committee).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Full session ID. Defaults to the calling coding session.
        #[arg(long, add = ArgValueCandidates::new(completion::session_ids))]
        session: Option<String>,
    },
}

/// Which sessions `session pause` and `resume` are for.
#[derive(Args)]
struct PauseSelection {
    /// Sessions by name, alias or role (chair, committee::chair, secretary, speaker).
    #[arg(add = ArgValueCandidates::new(completion::sessions))]
    names: Vec<String>,
    /// Every one.
    #[arg(long, conflicts_with_all = ["names", "committee"])]
    all: bool,
    /// Every one on this committee.
    #[arg(long, conflicts_with = "names", add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
}

#[derive(Args)]
struct SeatArgs {
    /// A primary senator id or alias in this Senate.
    #[arg(value_parser = parse_seat_name, add = ArgValueCandidates::new(completion::seat_names))]
    senator: SenatorName,
    /// The committee the seat is on.
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: CommitteeId,
    /// The primary id acting for the Speaker's office.
    #[arg(long, value_parser = parse_seat_name, add = ArgValueCandidates::new(completion::senators))]
    acted_by: Option<SenatorName>,
    /// Reuse the same operation id when retrying.
    #[arg(long)]
    id: Option<EventId>,
    /// Print the server's current seat state as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum SetupCmd {
    #[command(about = cli_help::locale().pick("检查并安装 Senate 更新。", "Check for and install a Senate update."))]
    Update(cli_update::Update),
    /// Pair and administer direct remote machines.
    Remote {
        #[command(subcommand)]
        command: remote_cli::Command,
    },
    /// Print shell completion registration for sourcing.
    Completions {
        /// Shell to register with (zsh, bash or fish).
        #[arg(value_enum)]
        shell: completion::Shell,
    },
    /// Write the profile for using Senate alone on this machine.
    ///
    /// Writes `senate.toml` in the Senate home, with a local top Senate
    /// whose Speaker is you or one of your agents. Writes nothing else and
    /// never overwrites an existing profile. Under a team Senate, write
    /// senate.toml from config/senate.example.toml instead.
    #[command(after_help = "Examples:
  senate setup init --local --person alice
  senate setup init --local --person alice --speaker claude --locale zh")]
    Init {
        /// The local profile (the only one `setup init` writes).
        #[arg(long)]
        local: bool,
        /// Your handle (lowercase letters, digits, `-`).
        #[arg(long)]
        person: Name,
        /// The Speaker, as a senator id (`senator::claude`: an agent
        /// presides over an unattended root). Default: you.
        #[arg(long)]
        speaker: Option<String>,
        /// `en` or `zh`.
        #[arg(long, default_value = "en")]
        locale: Locale,
        /// The loopback address the local Senate serves on.
        #[arg(long, default_value = init::DEFAULT_LOCAL_LISTEN)]
        listen: String,
        /// Disable interactive user-presence authentication in `[security]`
        /// (`user_presence_auth = false`) for headless/server deployments.
        /// Coding-agent process trees remain blocked.
        #[arg(long)]
        no_user_presence_auth: bool,
    },
    /// Set up Claude Code, Codex and agy. Dry run without --yes.
    ///
    /// Registers the MCP server and the session hooks. Codex and the
    /// Antigravity CLI are each set up when they are on PATH. Without --yes it prints what it would change and
    /// writes nothing.
    #[command(after_help = "Examples:
  senate setup install          Show what would change
  senate setup install --yes    Write it")]
    Install {
        /// Set up Codex even when `codex` is not on PATH.
        #[arg(long, conflicts_with = "no_codex")]
        codex: bool,
        /// Leave Codex alone.
        #[arg(long)]
        no_codex: bool,
        /// Codex home holding config.toml (default: $CODEX_HOME, else ~/.codex).
        #[arg(long, value_name = "DIR")]
        codex_home: Option<PathBuf>,
        /// Set up the Antigravity CLI even when `agy` is not on PATH.
        #[arg(long, conflicts_with = "no_agy")]
        agy: bool,
        /// Leave the Antigravity CLI alone.
        #[arg(long)]
        no_agy: bool,
        /// agy's directory holding config/ and antigravity-cli/ (default: ~/.gemini).
        #[arg(long, value_name = "DIR")]
        gemini_dir: Option<PathBuf>,
        #[arg(long, help = cli_help::locale().pick(
            "更改 Codex 配置后，即使有会话也重启共享 app-server。",
            "Restart the shared app-server after changing Codex configuration, even with loaded sessions."
        ))]
        restart: bool,
        /// Write the changes.
        #[arg(long)]
        yes: bool,
        /// Claude config dir (default: $CLAUDE_CONFIG_DIR, else ~/.claude).
        #[arg(long, value_name = "DIR")]
        claude_dir: Option<PathBuf>,
        /// The `claude` CLI to register the MCP server with.
        #[arg(long, value_name = "PATH")]
        claude_bin: Option<PathBuf>,
    },
    /// Keep the daemon running in the background, from login.
    ///
    /// Runs `senated --machine` without a terminal: a launchd user agent on
    /// macOS, a systemd user unit on Linux, or a Task Scheduler logon task on
    /// Windows.
    #[command(after_help = "Examples:
  senate setup service install --yes
  senate setup service status
  senate setup service uninstall --yes")]
    Service {
        #[command(subcommand)]
        command: ServiceCmd,
    },
    /// Install the trusted Linux cgroup launcher as an administrator.
    Guard {
        /// Unprivileged build artifact. Defaults to senate-host-guard beside the CLI.
        #[arg(long)]
        helper: Option<PathBuf>,
        /// SHA-256 of the trusted helper artifact.
        #[arg(long)]
        sha256: String,
    },
    /// Check this machine, and say how to fix what is wrong.
    ///
    /// Each check prints ok, warn or fail, what it found and, where one
    /// command fixes it, that command: the daemon and its service file;
    /// whether the daemon finds claude, codex and agy; the MCP server and
    /// hooks of Claude Code, Codex and agy; hooks and MCP servers other
    /// bridges left behind; the Senate this machine talks to and the one
    /// above it (reachable, registered, version, log epoch, cursors); the
    /// worktree bindings; hosted sessions; and, in WSL, systemd and linger.
    /// Exits non-zero when a check fails. Read-only unless --fix is given.
    #[command(after_help = "Examples:
  senate setup doctor
  senate setup doctor --json")]
    Doctor {
        #[arg(long, help = cli_help::locale().pick(
            "修复客户端配置、钩子和托管的客户端守护进程。",
            "Repair harness configuration, hooks, and managed harness daemons."
        ))]
        fix: bool,
        /// Print JSON: {checks: [{id, status, found, fix?}], summary}.
        #[arg(long)]
        json: bool,
    },
    /// Forget expired local data. Dry run without --yes.
    ///
    /// Removes saved copies whose repository, branch or detached worktree is
    /// gone; session records of sessions that ended long ago or whose
    /// process is gone; queued items and cursors of agents with no session
    /// and no contact for `free_after_days` (senate.toml, default 30). A
    /// hosted Senate's log is only listed.
    ///
    /// This is the machine's own files. `senate session cleanup` is the other
    /// half: the seats, aliases and open threads that ended sessions left
    /// on the Senate.
    Clean {
        /// Do it.
        #[arg(long)]
        yes: bool,
        /// With --yes, also delete the data of hosted Senates that
        /// `senate.toml` no longer lists: logs, which nothing else removes.
        #[arg(long, requires = "yes")]
        delete_logs: bool,
    },
}

fn parse_seat_name(raw: &str) -> Result<SenatorName, senate_core::SenatorNameError> {
    raw.strip_prefix("senator::").unwrap_or(raw).parse()
}

fn init_logging(default: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    // A second init (never expected) is harmless to ignore.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn runtime(multi: bool) -> anyhow::Result<tokio::runtime::Runtime> {
    let mut b = if multi {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    Ok(b.enable_all().build()?)
}

/// Read stdin to the end, giving up after `timeout` (Claude closes it, but a
/// hook must never hang on a stdin that stays open).
fn read_stdin(timeout: Duration) -> Result<Option<String>, std::sync::mpsc::RecvTimeoutError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        let mut s = String::new();
        let r = std::io::stdin().read_to_string(&mut s).map(|_| s);
        // The receiver is gone if we already timed out; nothing to do then.
        let _ = tx.send(r);
    });
    rx.recv_timeout(timeout).map(Result::ok)
}

/// Hooks never fail and never print anything but their one JSON line.
/// `--runtime` on the plumbing commands (`hook`, `mcp`): the coding
/// runtimes that run Senate's hooks and MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RuntimeFlag {
    Claude,
    Codex,
    Agy,
}

impl RuntimeFlag {
    /// The runtime `--runtime`, or one of the old `--codex` / `--agy`
    /// flags, names. `None`: none was given.
    fn chosen(runtime: Option<Self>, codex: bool, agy: bool) -> Option<Runtime> {
        let flag = runtime
            .or_else(|| codex.then_some(Self::Codex))
            .or_else(|| agy.then_some(Self::Agy))?;
        Some(match flag {
            Self::Claude => Runtime::Claude,
            Self::Codex => Runtime::Codex,
            Self::Agy => Runtime::Agy,
        })
    }
}

fn run_hook(kind: HookKind, runtime_override: Option<Runtime>) {
    let stdin = match read_stdin(hook::STDIN_BUDGET) {
        Ok(Some(stdin)) => stdin,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            hook::report_stdin_timeout(kind, runtime_override);
            return;
        }
        Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
    };
    let Ok(paths) = Paths::from_env() else {
        return;
    };
    let Ok(rt) = runtime(false) else {
        return;
    };
    let env = if runtime_override == Some(Runtime::Agy) {
        HookEnv::default()
    } else {
        HookEnv::from_process()
    };
    let hosted_claude_start = kind == HookKind::SessionStart
        && match runtime_override {
            None | Some(Runtime::Claude) => {
                std::env::var_os(crate::host::HOSTED_CLAUDE_ENV).is_some()
            }
            // A new hosted agy's first hook waits for its launch to publish.
            Some(Runtime::Agy) => std::env::var_os(crate::host::HOSTED_AGY_ENV).is_some(),
            Some(_) => false,
        };
    let mut timeouts = HookTimeouts::default();
    if hosted_claude_start {
        // The installed native hook has a 10s limit. Reserve time for IPC
        // connect, gathering git facts, and writing its brief back.
        timeouts.request = Duration::from_secs(8);
    }
    let out = rt.block_on(async {
        tokio::time::timeout(
            if hosted_claude_start {
                Duration::from_millis(9_500)
            } else {
                Duration::from_secs(4)
            },
            hook::run_as(
                kind,
                &paths.socket(),
                &stdin,
                &env,
                runtime_override,
                timeouts,
            ),
        )
        .await
        .ok()
        .flatten()
    });
    if let Some(line) = out {
        let mut stdout = std::io::stdout().lock();
        // A closed stdout means Claude stopped listening; exit 0 regardless.
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

async fn codex_smoke(
    transport: &codex::Transport,
    thread: &str,
    text: Option<&str>,
) -> anyhow::Result<()> {
    const STEP: Duration = Duration::from_secs(10);
    let step = |what: &'static str| move |_| anyhow::anyhow!("{what}: no answer in {STEP:?}");
    println!("connecting: {transport}");
    let mut server = tokio::time::timeout(STEP, codex::AppServer::connect(transport))
        .await
        .map_err(step("connect"))??;
    println!("initialized");
    let state = tokio::time::timeout(STEP, server.thread_state(thread))
        .await
        .map_err(step("thread/read"))??;
    println!("thread {thread}: {state:?}");
    if matches!(state, codex::ThreadState::Active { .. }) {
        let turn = tokio::time::timeout(STEP, server.active_turn(thread))
            .await
            .map_err(step("thread/turns/list"))??;
        println!("active turn: {}", turn.as_deref().unwrap_or("none"));
    }
    let Some(text) = text else {
        println!("no --text: nothing sent");
        return Ok(());
    };
    let pushed = tokio::time::timeout(STEP, server.push(thread, text))
        .await
        .map_err(step("push"))??;
    match pushed {
        codex::Pushed::Started { turn } => {
            println!(
                "turn/start: new turn {turn} with {} chars",
                text.chars().count()
            );
        }
        codex::Pushed::Steered { turn } => {
            println!(
                "turn/steer: {} chars into turn {turn}",
                text.chars().count()
            );
        }
    }
    Ok(())
}

/// The committee named, else the one this directory resolves to
/// (`senate where`).
async fn committee_here(named: Option<CommitteeId>) -> anyhow::Result<CommitteeId> {
    let (paths, settings) = settings_here();
    match binding::committee_here(&paths, named, &settings).await {
        Ok(committee) => Ok(committee),
        // Nothing binds one here: name the committees there are to choose.
        Err(error) => {
            match daemon_call::<Vec<ipc::RosterCommittee>>(&paths, &Request::Roster).await {
                Ok(rows) if !rows.is_empty() => {
                    let list = rows
                        .iter()
                        .map(|row| row.committee.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    Err(anyhow::anyhow!(cli_locale().pick(
                        format!("{error:#}。委员会：{list}"),
                        format!("{error:#}. Committees: {list}"),
                    )))
                }
                _ => Err(error),
            }
        }
    }
}

/// The committee `senate spawn` seats on: `--committee`; else, with
/// `--dir` elsewhere, the one bound there; else this directory's. When
/// `--dir` binds none, says on stderr which committee was used instead.
async fn spawn_committee(
    named: Option<CommitteeId>,
    dir: &std::path::Path,
) -> anyhow::Result<CommitteeId> {
    if named.is_some() {
        return committee_here(named).await;
    }
    let same = |a: &std::path::Path, b: &std::path::Path| {
        a.canonicalize()
            .ok()
            .is_some_and(|a| b.canonicalize().ok() == Some(a))
    };
    let cwd = std::env::current_dir()?;
    if same(dir, &cwd) {
        return committee_here(None).await;
    }
    let (paths, settings) = settings_here();
    if let Some(committee) = binding::directory_committee(&paths, dir, &settings).await {
        return Ok(committee);
    }
    let committee = committee_here(None).await?;
    eprintln!(
        "{}",
        cli_locale().pick(
            format!(
                "{} 没有绑定委员会；按当前目录，坐到 {committee}（用 --committee 选别的）。",
                dir.display()
            ),
            format!(
                "{} is bound to no committee; seated on {committee}, this directory's \
                 (--committee chooses another).",
                dir.display()
            ),
        )
    );
    Ok(committee)
}

/// The committee a message to `to` goes to: `--committee`, else this
/// directory's; with neither, the one committee where `to` is an alias,
/// said on stderr so it is never a surprise. Otherwise the error names the
/// committees to choose from. Whether it was found that way, so the
/// commands suggested after name it.
async fn committee_for(
    paths: &Paths,
    named: Option<CommitteeId>,
    to: &str,
    locale: Locale,
) -> anyhow::Result<(CommitteeId, bool)> {
    let unbound = match committee_here(named).await {
        Ok(committee) => return Ok((committee, false)),
        Err(error) => error,
    };
    let candidates = match to.parse::<SenatorName>() {
        Ok(alias) => match daemon_call::<KnownAliases>(paths, &Request::Aliases).await {
            Ok(KnownAliases::Scoped(table)) => {
                let mut committees: Vec<CommitteeId> = table
                    .matches(&alias)
                    .into_iter()
                    .map(|q| q.committee)
                    .collect();
                committees.dedup();
                committees
            }
            _ => Vec::new(),
        },
        // `*`, `speaker`, a qualified name: not an alias to look up.
        Err(_) => Vec::new(),
    };
    match candidates.as_slice() {
        [committee] => {
            eprintln!(
                "{}",
                locale.pick(
                    format!("在委员会 {committee} 上（{to} 是那里的别名）"),
                    format!("on committee {committee} (where {to} is an alias)"),
                )
            );
            Ok((committee.clone(), true))
        }
        [] => Err(unbound),
        several => {
            let list = several
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            Err(anyhow::anyhow!(locale.pick(
                format!("{to} 是多个委员会上的别名：{list}。用 --committee 选一个。"),
                format!("{to} is an alias on more than one committee: {list}. Choose one with --committee."),
            )))
        }
    }
}

fn settings_here() -> (Paths, Settings) {
    let paths = Paths::from_env().unwrap_or_else(|_| Paths::new("."));
    let settings = Settings::load(&paths.config());
    (paths, settings)
}

/// The hosted sessions of this machine, as
/// `senate session watch` shows them: `senate session list`' rows, each named as
/// a command takes it.
async fn hosted_sessions(
    paths: &Paths,
    committees: &[CommitteeId],
    verbose: bool,
    locale: Locale,
) -> anyhow::Result<Vec<crate::host::view::Session>> {
    let (sessions, roles, approvals) = tokio::join!(
        daemon_call::<ipc::SessionsReply>(paths, &Request::Sessions),
        daemon_call::<ipc::DeskReply>(paths, &Request::Desk { set: None }),
        daemon_call::<ipc::ApprovalsReply>(paths, &Request::Approvals),
    );
    Ok(watch_tiles(
        sessions?.rows,
        &roles.map(|r| r.secretaries).unwrap_or_default(),
        approvals.ok(),
        committees,
        verbose,
        locale,
    ))
}

fn watch_tiles(
    mut rows: Vec<ipc::SessionRow>,
    desk: &[SenatorName],
    approvals: Option<ipc::ApprovalsReply>,
    committees: &[CommitteeId],
    verbose: bool,
    locale: Locale,
) -> Vec<crate::host::view::Session> {
    use crate::daemon::default_secretary::{ALIAS, COMMITTEE};
    use crate::host::view::{Approval, Session, State};
    // Pin the designated office seat, or the first locally hosted desk worker.
    let pinned = rows
        .iter()
        .find(|row| {
            desk.contains(&row.primary)
                && row
                    .committee
                    .as_ref()
                    .is_some_and(|c| c.as_str() == COMMITTEE)
                && row.alias.as_ref().is_some_and(|a| a.as_str() == ALIAS)
        })
        .or_else(|| {
            desk.iter()
                .find_map(|name| rows.iter().find(|r| &r.primary == name))
        })
        .map(|row| row.session_id.clone());
    rows.retain(|row| {
        Some(&row.session_id) == pinned.as_ref()
            || committees.is_empty()
            || row
                .committee
                .as_ref()
                .is_some_and(|c| committees.contains(c))
    });
    rows.sort_by(|a, b| {
        a.committee
            .cmp(&b.committee)
            .then_with(|| b.chair.cmp(&a.chair))
    });
    rows.into_iter()
        .map(|row| {
            let state = if row.paused {
                State::Paused
            } else if !row.is_running() {
                State::Stopped
            } else if row.working || row.delivery.activity == Some(ipc::SessionActivity::Active) {
                State::Working
            } else if row.delivery.activity == Some(ipc::SessionActivity::Idle) {
                State::Idle
            } else {
                State::Running
            };
            let approval = approvals
                .as_ref()
                .and_then(|a| a.approvals.iter().find(|a| a.session_id == row.session_id))
                .map(|a| Approval::Request {
                    id: a.id.clone(),
                    summary: crate::host_approval::tool_label(&a.summary),
                })
                .or_else(|| {
                    row.prompt
                        .clone()
                        .filter(|p| !p.screen)
                        .map(Approval::Hosted)
                });
            let label = row.label();
            let name = if !verbose && row.alias.is_some() {
                label.clone()
            } else {
                row.display_name(verbose)
            };
            let chair = if row.chair {
                locale.pick("[主席] ", "[chair] ")
            } else {
                ""
            };
            Session {
                title: format!(
                    "{chair}{name} · {} · {} · {}",
                    row.runtime.as_str(),
                    row.model.label(),
                    state.label(locale)
                ),
                attention_tier: row.attention_tier,
                attention_since: row.attention_since,
                alias: label,
                pinned: pinned.as_ref() == Some(&row.session_id),
                attached: row.is_running() && row.attached,
                secretary: desk.contains(&row.primary),
                primary: row.primary.to_string(),
                committee: row.committee.map(|c| c.to_string()).unwrap_or_default(),
                runtime: row.runtime.as_str().into(),
                state,
                chair: row.chair,
                approval,
                key: row.session_id,
                tty: row.tty,
            }
        })
        .collect()
}

#[test]
fn watch_tiles_group_each_committee_with_its_chair_first() {
    let row = |committee: &str, alias: &str, chair: bool| {
        serde_json::from_value::<crate::ipc::SessionRow>(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": format!("session-{committee}-{alias}"),
            "primary": alias,
            "alias": alias,
            "committee": committee,
            "chair": chair,
            "runtime": "claude",
            "state": "running",
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))
        .expect("hosted session row")
    };
    let tiles = watch_tiles(
        vec![
            row("west", "builder", false),
            row("east", "builder", false),
            row("west", "lead", true),
            row("east", "lead", true),
        ],
        &[],
        None,
        &[],
        false,
        Locale::En,
    );
    let labels: Vec<_> = tiles.iter().map(|tile| tile.alias.as_str()).collect();
    assert_eq!(
        labels,
        ["east::lead", "east::builder", "west::lead", "west::builder"]
    );
    assert!(tiles[0].title.starts_with("[chair] "));
    assert!(tiles[2].title.starts_with("[chair] "));
    assert!(!tiles[1].title.starts_with("[chair] "));

    let mut secretary = row("office", "secretary", false);
    secretary.state = ipc::HostState::Stopped;
    let desk = [secretary.primary.clone()];
    let committee = [CommitteeId::new("west").unwrap()];
    let rows = vec![secretary, row("west", "lead", true)];
    let tiles = watch_tiles(rows.clone(), &desk, None, &committee, false, Locale::En);
    assert!(
        tiles
            .iter()
            .any(|s| s.secretary && s.pinned && s.state == crate::host::view::State::Stopped)
    );
    let no_appointment = watch_tiles(rows, &[], None, &committee, false, Locale::En);
    assert_eq!(no_appointment.len(), 1);
    assert!(!no_appointment[0].pinned);
    // `--committee west` leaves the other committees out.
    let west = [CommitteeId::new("west").expect("committee")];
    let only: Vec<_> = watch_tiles(
        vec![
            row("west", "builder", false),
            row("east", "builder", false),
            row("west", "lead", true),
        ],
        &[],
        None,
        &west,
        false,
        Locale::En,
    )
    .into_iter()
    .map(|tile| tile.alias)
    .collect();
    assert_eq!(only, ["west::lead", "west::builder"]);
}

#[test]
fn watch_inventory_preserves_paused_and_stopped_for_live_filtering() {
    let row = |alias: &str, state: &str, paused: bool| {
        serde_json::from_value::<crate::ipc::SessionRow>(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": format!("session-{alias}"),
            "primary": alias,
            "alias": alias,
            "committee": "west",
            "runtime": "claude",
            "state": state,
            "paused": paused,
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))
        .expect("hosted session row")
    };
    let rows = || {
        vec![
            row("running", "running", false),
            row("paused", "stopped", true),
            row("stopped", "stopped", false),
        ]
    };
    let tiles = watch_tiles(rows(), &[], None, &[], false, Locale::En);
    assert_eq!(
        tiles.iter().map(|s| s.state).collect::<Vec<_>>(),
        [
            crate::host::view::State::Running,
            crate::host::view::State::Paused,
            crate::host::view::State::Stopped
        ]
    );
}

fn will_prompt_authentication_at(config: Option<&std::path::Path>, request: &Request) -> bool {
    let user_presence_auth = config.map_or(
        cfg!(target_os = "macos"),
        BridgeConfig::user_presence_auth_at,
    );
    cfg!(target_os = "macos") && user_presence_auth && crate::app_confirmation::required(request)
}

fn will_prompt_authentication(request: &Request) -> bool {
    let config = Paths::from_env().ok().map(|paths| paths.config());
    will_prompt_authentication_at(config.as_deref(), request)
}

pub(super) fn announce_authentication(request: &Request) -> bool {
    if will_prompt_authentication(request) {
        eprintln!(
            "{}",
            cli_locale().pick(
                "请在宿主 Mac 上验证此命令。",
                "Authenticate this command on the hosting Mac.",
            )
        );
        true
    } else {
        false
    }
}

async fn daemon_call<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    request: &Request,
) -> anyhow::Result<T> {
    let timeout = if announce_authentication(request) {
        crate::app_confirmation::LIFETIME + Duration::from_secs(5)
    } else {
        Duration::from_secs(20)
    };
    Ok(ipc::request(&paths.socket(), request, Duration::from_secs(1), timeout).await?)
}

/// Open the joined committee on the server when it has no event there
/// yet, so sessions can be spawned on it; the line to print. Never fails
/// the join: without the daemon or the server it says when the committee
/// opens instead.
async fn open_committee(paths: &Paths, committee: CommitteeId, locale: Locale) -> String {
    let request = Request::OpenCommittee {
        committee: committee.clone(),
    };
    let opened = tokio::time::timeout(
        Duration::from_secs(10),
        ipc::request::<ipc::OpenCommitteeReply>(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            Duration::from_secs(8),
        ),
    )
    .await;
    match opened {
        Ok(Ok(ipc::OpenCommitteeReply { opened: Some(seq) })) => locale.pick(
            format!("已在服务器上开设委员会 {committee}（seq {seq}）。"),
            format!("Opened committee {committee} on the server (seq {seq})."),
        ),
        Ok(Ok(ipc::OpenCommitteeReply { opened: None })) => locale.pick(
            format!("服务器上已有委员会 {committee}。"),
            format!("Committee {committee} is already open on the server."),
        ),
        // Refused, with the reason to show (an archived committee).
        Ok(Err(ipc::ClientError::Remote(error))) if error.code == ipc::codes::BAD_REQUEST => {
            error.message
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, %committee, "opening the joined committee on the server");
            not_open_yet(&committee, locale)
        }
        Err(_) => not_open_yet(&committee, locale),
    }
}

fn not_open_yet(committee: &CommitteeId, locale: Locale) -> String {
    locale.pick(
        format!(
            "暂时连不上 Senate 服务器，委员会 {committee} 还没在服务器上开设：下次有会话在那里启动，\
             或再运行一次 `senate join {committee}`，它就会开设。"
        ),
        format!(
            "Could not reach the Senate server, so committee {committee} is not open there yet: it \
             opens the next time a session starts there, or when you run `senate join {committee}` \
             again."
        ),
    )
}

fn host_call<T: serde::de::DeserializeOwned>(request: &Request) -> anyhow::Result<T> {
    let paths = Paths::from_env()?;
    Ok(runtime(false)?.block_on(ipc::request(
        &paths.socket(),
        request,
        Duration::from_secs(1),
        crate::host::REQUEST_TIMEOUT,
    ))?)
}

/// `spawn` and `restore`: stdout carries the senator's name alone, for a
/// script to capture; a person at a terminal is also told the next step.
/// What an interactive command names: a bare alias several agents have is
/// the person's to pick among its candidates, even when one is on their
/// own committee. Anything else goes to the daemon as written.
fn pick_alias(name: AliasName) -> anyhow::Result<AliasName> {
    if name.committee.is_some() || name.alias.is_session_name() {
        return Ok(name);
    }
    let paths = Paths::from_env()?;
    let known: KnownAliases = runtime(false)?
        .block_on(ipc::request(
            &paths.socket(),
            &Request::Aliases,
            Duration::from_secs(1),
            Duration::from_secs(2),
        ))
        .with_context(|| format!("look up alias {name}"))?;
    match known.resolve(&name, None) {
        AliasMatch::Ambiguous { candidates, .. } => {
            let chosen = choose_alias(&name, candidates)?;
            Ok(AliasName::bare(chosen.primary))
        }
        _ => Ok(name),
    }
}

fn resolve_session_roles(paths: &Paths, names: Vec<String>) -> anyhow::Result<Vec<String>> {
    names
        .into_iter()
        .map(|name| {
            Ok(session_role::resolve(paths, &name, None)?
                .map_or(name, |holder| holder.primary.to_string()))
        })
        .collect()
}

fn session_senator(paths: &Paths, written: &str) -> anyhow::Result<AliasName> {
    if let Some(holder) = session_role::resolve(paths, written, None)? {
        return Ok(AliasName::bare(holder.primary));
    }
    pick_alias(written.parse()?)
}

/// `senate session stop`: stops each chosen session as the daemon's `Stop`
/// does, one after another, and says what it left and why. Fails when
/// any stop failed.
async fn stop_sessions(
    paths: &Paths,
    selector: &crate::sessions::StopSelector,
    cleanup_worktree: bool,
    force: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let reply: crate::ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let crate::sessions::StopPlan { stop, kept } =
        crate::sessions::select_for_stop_or_cleanup(&reply.rows, selector, force, cleanup_worktree)
            .map_err(anyhow::Error::msg)?;
    for (row, ago) in &kept {
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "跳过 {}：{} 秒前有人在它的终端输入（加 --force 也停止）",
                    row.label(),
                    ago
                ),
                format!(
                    "skipped {}: someone typed into it {ago}s ago (--force stops it too)",
                    row.label()
                ),
            )
        );
    }
    let session = ipc::caller_selector(&paths.socket()).await?;
    let mut failed = 0;
    for row in &stop {
        let request = Request::Stop {
            session: session.clone(),
            senator: AliasName::bare(row.primary.clone()),
            cleanup_worktree,
            force,
        };
        let result: Result<StopReply, _> = ipc::request(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await;
        match result {
            Ok(reply) => {
                println!(
                    "{}",
                    locale.pick(
                        format!("已停止 {}", row.label()),
                        format!("stopped {}", row.label())
                    )
                );
                if let Some(message) = reply.worktree_result {
                    eprintln!("{message}");
                }
                if reply.audit_pending {
                    eprintln!(
                        "{}",
                        locale.pick(
                            "停止记录已排队，稍后写入委员会日志。",
                            "The stop note is queued for the committee log."
                        )
                    );
                }
            }
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", row.label());
            }
        }
    }
    if stop.is_empty() && kept.is_empty() {
        println!(
            "{}",
            locale.pick("没有要停止的会话。", "No session to stop.")
        );
    }
    // A session asked for by name and left running is a failure; `--idle`
    // and `--all` only report what they skipped.
    if matches!(selector, crate::sessions::StopSelector::Named(_)) {
        failed += kept.len();
    }
    anyhow::ensure!(failed == 0, "{failed} session(s) could not be stopped");
    Ok(())
}

/// What `session pause` (or, `paused`, `resume`) is for: the names given,
/// each resolved as `attach` resolves one (an alias several agents have is
/// the person's to pick), a committee, or all; with none, the session the
/// person picks from the eligible ones. `None` when the person cancels.
fn pause_selector(
    which: PauseSelection,
    paused: bool,
) -> anyhow::Result<Option<crate::sessions::StopSelector>> {
    use crate::sessions::StopSelector;
    if which.all {
        return Ok(Some(StopSelector::All));
    }
    if let Some(committee) = which.committee {
        return Ok(Some(StopSelector::Committee(committee)));
    }
    if which.names.is_empty() {
        let paths = Paths::from_env()?;
        let rt = runtime(false)?;
        let reply: crate::ipc::SessionsReply =
            rt.block_on(daemon_call(&paths, &Request::Sessions))?;
        let eligible: Vec<crate::ipc::SessionRow> = reply
            .rows
            .into_iter()
            .filter(|r| if paused { r.paused } else { r.is_running() })
            .collect();
        let locale = cli_locale();
        anyhow::ensure!(
            !eligible.is_empty(),
            "{}",
            if paused {
                locale.pick(
                    "没有暂停的托管会话；`senate session list` 列出它们。",
                    "no hosted session is paused; `senate session list` lists them",
                )
            } else {
                locale.pick(
                    "没有运行中的托管会话；`senate session list` 列出它们。",
                    "no hosted session is running; `senate session list` lists them",
                )
            }
        );
        let command = if paused {
            "senate session resume"
        } else {
            "senate session pause"
        };
        require_picker_terminal(command, &eligible, true)?;
        let locale = cli_locale();
        let prompt = if paused {
            locale.pick("要恢复哪个会话？", "Resume which session?")
        } else {
            locale.pick("要暂停哪个会话？", "Pause which session?")
        };
        return Ok(rt
            .block_on(crate::host::pick_in(
                &session_choices(&eligible, locale),
                prompt,
                locale,
            ))?
            .map(|primary| StopSelector::Named(vec![primary.to_string()])));
    }
    let mut names = Vec::new();
    let paths = Paths::from_env()?;
    for name in which.names {
        names.push(session_senator(&paths, &name)?.to_string());
    }
    Ok(Some(StopSelector::Named(names)))
}

/// How long one pause may take the daemon: its checkpoint wait, the stop,
/// and room for the notes.
fn pause_request_timeout(timeout: Option<u64>) -> Duration {
    Duration::from_secs(timeout.unwrap_or(crate::ipc::PAUSE_TIMEOUT_SECS) + 60)
}

/// `senate session pause`: pauses each chosen session, all at once, and
/// says what it left and why. Fails when any pause failed, or a session
/// named was skipped.
async fn pause_sessions(
    paths: &Paths,
    selector: &crate::sessions::StopSelector,
    force: bool,
    dry_run: bool,
    timeout: Option<u64>,
    locale: Locale,
) -> anyhow::Result<()> {
    let reply: crate::ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let crate::sessions::StopPlan { stop, kept } =
        crate::sessions::select_for_stop(&reply.rows, selector, force)
            .map_err(anyhow::Error::msg)?;
    for (row, ago) in &kept {
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "跳过 {}：{} 秒前有人在它的终端输入（加 --force 也暂停）",
                    row.label(),
                    ago
                ),
                format!(
                    "skipped {}: someone typed into it {ago}s ago (--force pauses it too)",
                    row.label()
                ),
            )
        );
    }
    if stop.is_empty() && kept.is_empty() {
        println!(
            "{}",
            locale.pick("没有要暂停的会话。", "No session to pause.")
        );
    }
    if dry_run {
        for row in &stop {
            println!(
                "{}",
                locale.pick(
                    format!("将暂停 {}", row.label()),
                    format!("would pause {}", row.label())
                )
            );
        }
        return Ok(());
    }
    let pauses = stop.iter().map(|row| async move {
        let request = Request::Pause {
            senator: AliasName::bare(row.primary.clone()),
            force,
            timeout_secs: timeout,
        };
        let result: Result<crate::ipc::PauseReply, _> = ipc::request(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            pause_request_timeout(timeout),
        )
        .await;
        (row, result)
    });
    let mut failed = 0;
    for (row, result) in futures::future::join_all(pauses).await {
        match result {
            Ok(reply) => println!(
                "{}",
                match (reply.checkpoint, locale) {
                    (Some(seq), Locale::Zh) =>
                        format!("已暂停 {}（检查点 seq {seq}）", row.label()),
                    (Some(seq), Locale::En) =>
                        format!("paused {} (checkpoint seq {seq})", row.label()),
                    (None, Locale::Zh) => format!(
                        "已暂停 {}（{} 秒内没有新的检查点）",
                        row.label(),
                        reply.waited_secs
                    ),
                    (None, Locale::En) => format!(
                        "paused {} (no new checkpoint in {}s)",
                        row.label(),
                        reply.waited_secs
                    ),
                }
            ),
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", row.label());
            }
        }
    }
    if matches!(selector, crate::sessions::StopSelector::Named(_)) {
        failed += kept.len();
    }
    anyhow::ensure!(failed == 0, "{failed} session(s) could not be paused");
    Ok(())
}

/// `senate session resume`: resumes each chosen paused session, one after
/// another. Fails when any could not be resumed.
async fn resume_sessions(
    paths: &Paths,
    selector: &crate::sessions::StopSelector,
    dry_run: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let reply: crate::ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let chosen =
        crate::sessions::select_for_resume(&reply.rows, selector).map_err(anyhow::Error::msg)?;
    if chosen.is_empty() {
        println!(
            "{}",
            locale.pick("没有要恢复的会话。", "No session to resume.")
        );
    }
    let mut failed = 0;
    for row in chosen {
        if dry_run {
            println!(
                "{}",
                locale.pick(
                    format!("将恢复 {}", row.label()),
                    format!("would resume {}", row.label())
                )
            );
            continue;
        }
        let request = Request::Resume {
            senator: AliasName::bare(row.primary.clone()),
        };
        let result: Result<crate::ipc::ResumeReply, _> = ipc::request(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await;
        match result {
            Ok(reply) => println!(
                "{}",
                match (reply.checkpoint, locale) {
                    (Some(seq), Locale::Zh) =>
                        format!("已恢复 {}（检查点 seq {seq}）", row.label()),
                    (Some(seq), Locale::En) =>
                        format!("resumed {} (checkpoint seq {seq})", row.label()),
                    (None, Locale::Zh) => format!("已恢复 {}", row.label()),
                    (None, Locale::En) => format!("resumed {}", row.label()),
                }
            ),
            Err(error) => {
                failed += 1;
                eprintln!("{}: {error}", row.label());
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} session(s) could not be resumed");
    Ok(())
}

async fn restart_hosts(
    paths: &Paths,
    names: Vec<String>,
    all_outdated: bool,
    force: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    use crate::sessions::{StopSelector, TYPED_WINDOW_SECS, select_for_stop};
    let sessions: ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
    let rows: Vec<_> = if all_outdated {
        sessions
            .rows
            .iter()
            .filter(|row| {
                row.is_running()
                    && row
                        .host_health
                        .as_ref()
                        .is_some_and(|health| health.outdated)
            })
            .collect()
    } else {
        select_for_stop(&sessions.rows, &StopSelector::Named(names), true)
            .map_err(anyhow::Error::msg)?
            .stop
    };
    let locale = BridgeConfig::locale_at(&paths.config());
    if rows.is_empty() {
        println!(
            "{}",
            locale.pick("没有运行中的旧版宿主终端。", "No running outdated hosts.")
        );
    }
    let mut failures = 0;
    for row in rows {
        let label = row.label();
        let busy = row.working
            || row
                .typed_secs_ago
                .is_some_and(|age| age < TYPED_WINDOW_SECS);
        if busy && !force {
            eprintln!(
                "{}",
                locale.pick(
                    format!("{label}：刚刚有输入或正在工作中。使用 --force 强制重启。"),
                    format!("{label}: recently typed into or working. Use --force to restart."),
                )
            );
            failures += 1;
            continue;
        }
        if dry_run {
            println!(
                "{}",
                locale.pick(
                    format!("{label}：将请求记录检查点并重启终端"),
                    format!("{label}: would request a checkpoint and restart the terminal"),
                )
            );
            continue;
        }
        let request = Request::RestartHost {
            senator: AliasName::bare(row.primary.clone()),
            host: row.host_id.clone(),
            force,
        };
        match ipc::request::<ipc::RestartHostReply>(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await
        {
            Ok(reply) => {
                let checkpoint = reply.checkpoint.map_or_else(
                    || locale.pick("无新检查点", "no new checkpoint").to_owned(),
                    |seq| locale.pick(format!("检查点 {seq}"), format!("checkpoint {seq}")),
                );
                let conversation = if reply.started_empty {
                    locale.pick(
                        "未找到已保存的 Claude 对话记录；已使用同一 ID 空启动",
                        "no saved Claude transcript; started empty under the same ID",
                    )
                } else {
                    locale.pick(
                        "已恢复保存的运行时对话",
                        "restored saved runtime conversation",
                    )
                };
                println!(
                    "{}",
                    locale.pick(
                        format!(
                            "{label}：已重启同一席位（{checkpoint}；{conversation}）。未发送草稿、终端屏幕、待处理对话框和进行中的轮次不会保留。"
                        ),
                        format!(
                            "{label}: restarted same seat ({checkpoint}; {conversation}). Unsent drafts, terminal screen, pending dialogs and in-flight turns do not carry over."
                        ),
                    )
                );
            }
            Err(error) => {
                eprintln!("{label}: {error}");
                failures += 1;
            }
        }
    }
    anyhow::ensure!(
        failures == 0,
        "{}",
        locale.pick(
            format!("{failures} 个会话未能重启"),
            format!("{failures} session(s) could not be restarted"),
        )
    );
    Ok(())
}

/// Return the picker choice's native session, including paused and stopped rows.
fn pick_attach_session() -> anyhow::Result<Option<ipc::AttachTarget>> {
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    let reply = rt.block_on(attach_choices(&paths))?;
    anyhow::ensure!(
        !reply.rows.is_empty(),
        "{}",
        cli_locale().pick(
            "没有托管会话；用 `senate spawn` 启动一个。",
            "no hosted sessions; use senate spawn to start one",
        )
    );
    require_picker_terminal("senate attach", &reply.rows, false)?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let chosen = rt.block_on(crate::host::pick_in(
        &session_choices(&reply.rows, locale),
        locale.pick("要连接到哪个会话？", "Attach to which session?"),
        locale,
    ))?;
    Ok(chosen
        .and_then(|primary| reply.rows.into_iter().find(|row| row.primary == primary))
        .map(|row| ipc::AttachTarget::Session {
            session_id: row.session_id,
        }))
}

async fn attach_choices(paths: &Paths) -> anyhow::Result<ipc::SessionsReply> {
    Ok(ipc::request(
        &paths.socket(),
        &Request::AttachChoices,
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .await?)
}

/// `senate session approve` with no name: the one session whose
/// permission prompt Senate can answer, and the line saying which (and what
/// it asks about). Refused unless the answer was given, when no prompt or
/// several wait.
fn the_waiting_prompt(
    rows: &[ipc::SessionRow],
    answer_given: bool,
    locale: Locale,
) -> Result<(SenatorName, String), String> {
    let waiting: Vec<&ipc::SessionRow> = rows
        .iter()
        .filter(|row| row.prompt.as_ref().is_some_and(|p| !p.screen))
        .collect();
    let about = |row: &ipc::SessionRow| {
        row.prompt
            .as_ref()
            .and_then(|p| p.tool.as_deref())
            .map(crate::host_approval::tool_label)
            .unwrap_or_else(|| locale.pick("（未说明）", "(not said)").to_owned())
    };
    match waiting.as_slice() {
        [] => Err(locale
            .pick(
                "没有托管会话在等权限请求的回答；`senate session list` 列出会话。",
                "No hosted session has a permission prompt waiting; `senate session list` lists them.",
            )
            .to_owned()),
        [row] if answer_given => {
            let name = row.display_name(false);
            let about = about(row);
            Ok((
                row.primary.clone(),
                match locale {
                    Locale::Zh => format!("回答 {name} 的权限请求：{about}"),
                    Locale::En => format!("Answering {name}'s prompt: {about}"),
                },
            ))
        }
        [row] => {
            let name = row.display_name(false);
            let about = about(row);
            Err(match locale {
                Locale::Zh => format!(
                    "{name} 在等权限请求：{about}。不写名字时要写明回答：`senate session approve --once`、`--always` 或 `--deny`（或 `senate session approve {name}`）。"
                ),
                Locale::En => format!(
                    "{name} has a prompt waiting: {about}. Without a name, give the answer: \
                     `senate session approve --once`, `--always` or `--deny` (or `senate session approve {name}`)."
                ),
            })
        }
        several => {
            let list = several
                .iter()
                .map(|row| format!("\n  {}  {}", row.display_name(false), about(row)))
                .collect::<String>();
            Err(match locale {
                Locale::Zh => format!("有 {} 个会话在等权限请求；写出名字：{list}", several.len()),
                Locale::En => format!(
                    "{} sessions have a prompt waiting; name one (`senate session approve <name>`):{list}",
                    several.len()
                ),
            })
        }
    }
}

/// How to add a launch profile, for `senate profiles` with none.
fn profiles_example(config: &std::path::Path, locale: Locale) -> String {
    let example = crate::config::PROFILE_EXAMPLE;
    match locale {
        Locale::Zh => format!(
            "在 {} 里加一个，例如：\n\n{example}\n\n然后用 `senate spawn --profile review` 启动；不用重启 daemon。",
            config.display()
        ),
        Locale::En => format!(
            "Add one to {}, for example:\n\n{example}\n\nthen start it with `senate spawn \
             --profile review`; the daemon needs no restart.",
            config.display()
        ),
    }
}

/// What one committee being archived hides, for the confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchivePlan {
    committee: CommitteeId,
    members: Vec<String>,
    pending: usize,
    /// Hosted sessions here on it, `(name, running)`.
    sessions: Vec<(String, bool)>,
}

/// `senate committees archive`: what will be hidden, one block each.
fn render_archive_plan(plans: &[ArchivePlan], locale: Locale) -> String {
    let mut out = String::new();
    for plan in plans {
        let members = if plan.members.is_empty() {
            "-".to_owned()
        } else {
            plan.members.join(", ")
        };
        let stopped = plan
            .sessions
            .iter()
            .filter(|(_, running)| !running)
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        let sessions = if stopped.is_empty() {
            "-".to_owned()
        } else {
            stopped.join(", ")
        };
        out.push_str(&match locale {
            Locale::Zh => format!(
                "{}\n  成员：{members}\n  待处理的 thread：{}\n  已停止的托管会话（记录保留）：{sessions}\n",
                plan.committee, plan.pending
            ),
            Locale::En => format!(
                "{}\n  members: {members}\n  open threads: {}\n  stopped hosted sessions (their records stay): {sessions}\n",
                plan.committee, plan.pending
            ),
        });
    }
    out
}

/// The running hosted sessions that keep `plans` from being archived, with
/// how to stop each; `None` when there are none.
fn archive_blockers(plans: &[ArchivePlan], locale: Locale) -> Option<String> {
    let running: Vec<String> = plans
        .iter()
        .flat_map(|plan| plan.sessions.iter().filter(|(_, running)| *running))
        .map(|(name, _)| format!("`senate session stop {name}`"))
        .collect();
    (!running.is_empty()).then(|| {
        locale.pick(
            format!("还有托管会话在运行；先停止它们：{}。", running.join(", ")),
            format!(
                "Hosted sessions are still running on them; stop them first: {}.",
                running.join(", ")
            ),
        )
    })
}

fn render_archived(info: &senate_core::api::CommitteeArchiveInfo, locale: Locale) -> String {
    let c = &info.committee;
    match (info.archived, info.seq, locale) {
        (true, Some(seq), Locale::Zh) => format!("已归档 {c}（seq {seq}）"),
        (true, Some(seq), Locale::En) => format!("archived {c} (seq {seq})"),
        (true, None, Locale::Zh) => format!("{c} 已经是归档的"),
        (true, None, Locale::En) => format!("{c} was archived already"),
        (false, Some(seq), Locale::Zh) => format!("已取消归档 {c}（seq {seq}）"),
        (false, Some(seq), Locale::En) => format!("unarchived {c} (seq {seq})"),
        (false, None, Locale::Zh) => format!("{c} 没有归档"),
        (false, None, Locale::En) => format!("{c} was not archived"),
    }
}

/// `senate committees archive <c>...`: check each, show what is hidden,
/// ask once on a terminal (unless `--yes`), then archive each.
fn archive_committees(
    paths: &Paths,
    committees: Vec<CommitteeId>,
    yes: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let rt = runtime(false)?;
    let roster: Vec<ipc::RosterCommittee> = rt.block_on(daemon_call(paths, &Request::Roster))?;
    let archived: Vec<CommitteeId> =
        rt.block_on(daemon_call(paths, &Request::ArchivedCommittees))?;
    let sessions: ipc::SessionsReply = rt.block_on(daemon_call(paths, &Request::Sessions))?;
    let mut plans = Vec::new();
    for committee in committees {
        if archived.contains(&committee) {
            println!(
                "{}",
                locale.pick(
                    format!("{committee} 已经是归档的"),
                    format!("{committee} was archived already")
                )
            );
            continue;
        }
        let Some(row) = roster.iter().find(|row| row.committee == committee) else {
            anyhow::bail!(
                "{}",
                locale.pick(
                    format!("没有委员会 {committee}；`senate committees` 列出它们。"),
                    format!("no committee {committee}; `senate committees` lists them")
                )
            );
        };
        plans.push(ArchivePlan {
            committee: committee.clone(),
            members: row.members.iter().map(|m| m.display_name.clone()).collect(),
            pending: row.pending,
            sessions: sessions
                .rows
                .iter()
                .filter(|s| s.committee.as_ref() == Some(&committee))
                .map(|s| (s.label(), s.is_running()))
                .collect(),
        });
    }
    if plans.is_empty() {
        return Ok(());
    }
    if let Some(blockers) = archive_blockers(&plans, locale) {
        anyhow::bail!("{blockers}");
    }
    if !yes {
        anyhow::ensure!(
            on_a_terminal(),
            "{}",
            locale.pick(
                "没有终端可以确认；加上 --yes 直接归档。",
                "There is no terminal to confirm on; add --yes to archive them."
            )
        );
        print!("{}", render_archive_plan(&plans, locale));
        print!(
            "{}",
            locale.pick(
                format!("归档这 {} 个委员会？[y/N] ", plans.len()),
                format!("Archive {} committee(s)? [y/N] ", plans.len())
            )
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("{}", locale.pick("没有归档。", "Nothing archived."));
            return Ok(());
        }
    }
    for plan in plans {
        let info: senate_core::api::CommitteeArchiveInfo = rt.block_on(daemon_call(
            paths,
            &Request::ArchiveCommittee {
                committee: plan.committee,
                archived: true,
                id: None,
            },
        ))?;
        println!("{}", render_archived(&info, locale));
    }
    Ok(())
}

/// What `senate senator chair` did: who chaired `committee` before, who now.
fn render_chair_change(
    committee: &CommitteeId,
    before: Option<&str>,
    now: Option<&str>,
    locale: Locale,
) -> String {
    let now = now.unwrap_or("-");
    match (before, locale) {
        (Some(before), Locale::Zh) if before == now => {
            format!("{committee} 的主席仍是 {now}。")
        }
        (Some(before), Locale::En) if before == now => {
            format!("{now} already chairs {committee}.")
        }
        (Some(before), Locale::Zh) => {
            format!("{committee} 的主席：{before} → {now}（{before} 仍是成员）。")
        }
        (Some(before), Locale::En) => format!(
            "Chair of {committee}: {before} → {now} ({before} remains a member; \
             `senate senator unseat {before} --committee {committee}` removes it)."
        ),
        (None, Locale::Zh) => format!("{committee} 的主席：（无）→ {now}。"),
        (None, Locale::En) => format!("Chair of {committee}: (none) → {now}."),
    }
}

/// What `senate session find` did.
fn render_found(found: &ipc::FindReply, locale: Locale) -> String {
    let name = &found.name;
    let device = found
        .tty
        .as_deref()
        .map(|t| t.trim_start_matches("/dev/").to_owned());
    match (found.attached, device, locale) {
        (true, Some(d), Locale::Zh) => {
            format!("{name} 在 {d} 打开；那个终端现在会响铃，标题闪烁「Senate: this terminal」。")
        }
        (true, Some(d), Locale::En) => format!(
            "{name} is attached in {d}: that terminal now rings and shows \"Senate: this terminal\" in its title."
        ),
        (true, None, Locale::Zh) => {
            format!(
                "{name} 已在一个终端里打开；那个终端现在会响铃，标题闪烁「Senate: this terminal」。"
            )
        }
        (true, None, Locale::En) => format!(
            "{name} is attached in a terminal: it now rings and shows \"Senate: this terminal\" in its title."
        ),
        (false, _, Locale::Zh) => {
            format!("{name} 没有在任何终端里打开；`senate attach {name}` 在这里打开它。")
        }
        (false, _, Locale::En) => {
            format!("{name} is not attached in any terminal; `senate attach {name}` opens it here.")
        }
    }
}

/// `senate attach` refused: another terminal holds the session. It names
/// that terminal (its device, and when someone last typed in it), says the
/// terminal now rings and flashes its title, and what to do.
fn attached_elsewhere(
    name: &str,
    tty: Option<&str>,
    typed_secs_ago: Option<u64>,
    locale: Locale,
) -> String {
    let device = tty.map(|t| t.trim_start_matches("/dev/").to_owned());
    let typed = typed_secs_ago.map(crate::sessions::short);
    let details = match (device, typed, locale) {
        (Some(d), Some(t), Locale::Zh) => format!("（{d}，{t}前有人输入）"),
        (Some(d), Some(t), Locale::En) => format!(" ({d}, last typed {t} ago)"),
        (Some(d), None, Locale::Zh) => format!("（{d}）"),
        (Some(d), None, Locale::En) => format!(" ({d})"),
        (None, Some(t), Locale::Zh) => format!("（{t}前有人输入）"),
        (None, Some(t), Locale::En) => format!(" (last typed {t} ago)"),
        (None, None, _) => String::new(),
    };
    match locale {
        Locale::Zh => format!(
            "{name} 已经在另一个终端里打开{details}；那个终端现在会响铃，标题闪烁「Senate: this terminal」。在那里按 Ctrl-] 断开，或用 `senate attach {name} --read-only` 在这里旁观。"
        ),
        Locale::En => format!(
            "{name} is already attached in another terminal{details}; that terminal now rings and shows \
             \"Senate: this terminal\" in its title. Detach it there with Ctrl-], or watch it here with \
             `senate attach {name} --read-only`."
        ),
    }
}

/// `senate spawn` with neither a runtime nor --profile: what to add.
fn no_runtime(profiles: &[String], locale: Locale) -> String {
    let first = match locale {
        Locale::Zh => {
            "要启动哪个 agent？写出运行时：`senate spawn claude`（或 codex、agy），".to_owned()
        }
        Locale::En => {
            "Which agent? Name a runtime: `senate spawn claude` (or codex, agy), ".to_owned()
        }
    };
    match (profiles.first(), locale) {
        (None, Locale::Zh) => {
            format!("{first}或用 --profile 选一个启动配置（`senate profiles`，目前没有）。")
        }
        (None, Locale::En) => format!(
            "{first}or a launch profile with --profile (`senate profiles`; none is configured yet)."
        ),
        (Some(example), Locale::Zh) => format!(
            "{first}或 `senate spawn --profile {example}`。启动配置：{}。",
            profiles.join(", ")
        ),
        (Some(example), Locale::En) => format!(
            "{first}or `senate spawn --profile {example}`. Launch profiles: {}.",
            profiles.join(", ")
        ),
    }
}

/// The picker's lines for `rows`, each named as `senate session list` names
/// it (its alias, or the short senator name), its committee leading the
/// rest of the line.
fn session_choices(rows: &[ipc::SessionRow], locale: Locale) -> Vec<crate::host::Choice> {
    rows.iter()
        .map(|row| {
            let mut choice = crate::host::Choice::of_row_in(row, locale);
            choice.label = row.display_name(false);
            if let Some(committee) = &row.committee
                && !choice.label.contains("::")
            {
                choice.detail = format!("{committee} · {}", choice.detail);
            }
            choice
        })
        .collect()
}

fn on_a_terminal() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn cli_locale() -> Locale {
    Paths::from_env().map_or(Locale::En, |paths| BridgeConfig::locale_at(&paths.config()))
}

/// `--attach` on spawn, restore or replace: refused before anything starts
/// when there is no terminal to attach, saying how to open it later.
fn require_attach_terminal() -> anyhow::Result<()> {
    anyhow::ensure!(
        on_a_terminal(),
        "{}",
        cli_locale().pick(
            "--attach 需要 stdin 和 stdout 都是终端。去掉 --attach，之后在终端里用 `senate attach <名字>` 打开它。",
            "--attach needs a terminal on stdin and stdout. Leave it out, then open the session \
             from a terminal with `senate attach <name>`.",
        )
    );
    Ok(())
}

/// `command` (`senate attach`, `senate session watch`) needs a terminal;
/// `instead` says what works without one.
fn require_terminal(command: &str, instead: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        on_a_terminal(),
        "{}",
        cli_locale().pick(
            format!("`{command}` 需要 stdin 和 stdout 都是终端。{instead}"),
            format!("`{command}` needs a terminal on stdin and stdout. {instead}"),
        )
    );
    Ok(())
}

/// Before a list to choose from: without a terminal, say which sessions
/// `command` could take and how to name one.
fn require_picker_terminal(
    command: &str,
    rows: &[ipc::SessionRow],
    all_flag: bool,
) -> anyhow::Result<()> {
    if on_a_terminal() {
        return Ok(());
    }
    anyhow::bail!("{}", picker_refusal(command, rows, all_flag, cli_locale()))
}

fn picker_refusal(
    command: &str,
    rows: &[ipc::SessionRow],
    all_flag: bool,
    locale: Locale,
) -> String {
    let names: Vec<String> = rows.iter().map(|row| row.display_name(false)).collect();
    let example = names.first().map_or("<name>", String::as_str);
    let all = if all_flag {
        locale.pick("（或 --all）", " (or --all)")
    } else {
        ""
    };
    let list = names.join(", ");
    match locale {
        Locale::Zh => format!(
            "不给名字时，`{command}` 在终端里列出会话供选择，而这里没有终端。请写出名字：`{command} {example}`{all}。可选：{list}。"
        ),
        Locale::En => format!(
            "Without a name, `{command}` lets you choose from a list, which needs a terminal. \
             Name one instead: `{command} {example}`{all}. To choose from: {list}."
        ),
    }
}

async fn attach_launched(paths: &Paths, session_id: String, label: &str) -> anyhow::Result<()> {
    let info: ipc::AttachInfo = daemon_call(
        paths,
        &Request::AttachInfo {
            target: ipc::AttachTarget::Session { session_id },
        },
    )
    .await?;
    let tty = info
        .tty
        .context("the session launched but its terminal is no longer running")?;
    crate::host::attach(&tty, paths, label).await
}

async fn attach_target(
    paths: &Paths,
    target: ipc::AttachTarget,
    label: Option<String>,
    read_only: bool,
) -> anyhow::Result<()> {
    use crate::host::diagnostics::{AttemptId, Trace};
    use std::io::Write as _;
    let trace = Trace::new(paths, AttemptId::new(), "client");
    let selector = match &target {
        ipc::AttachTarget::Senator { senator } => senator.to_string(),
        ipc::AttachTarget::Session { session_id } => session_id.clone(),
    };
    let info: ipc::AttachInfo = ipc::request(
        &paths.socket(),
        &Request::AttachInfo { target },
        Duration::from_secs(1),
        Duration::from_secs(6),
    )
    .await
    .inspect_err(|error| {
        if !read_only {
            let category = match error {
                ipc::ClientError::Connect { .. } => "daemon_unreachable",
                ipc::ClientError::Timeout => "target_lookup_timeout",
                _ => "target_lookup_failed",
            };
            trace.event(
                "failed",
                serde_json::json!({"category": category, "stage": "target_lookup"}),
            );
        }
    })
    .with_context(|| format!("look up terminal for {selector}"))?;
    let label = label.unwrap_or_else(|| info.primary.to_string());
    if let Some(tty) = info.tty {
        if read_only {
            return crate::host::view::watch_one(crate::host::view::Session {
                title: label.clone(),
                key: label.clone(),
                alias: label,
                attached: false,
                tty,
                ..Default::default()
            })
            .await;
        }
        return match crate::host::attach_local(&tty, &label, trace).await {
            Err(error) if error.downcast_ref::<crate::host::Busy>().is_some() => {
                let rows: ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
                let row = rows.rows.iter().find(|r| r.session_id == info.session_id);
                let name = row.map_or_else(|| label.clone(), ipc::SessionRow::label);
                Err(anyhow::anyhow!(
                    "{}",
                    attached_elsewhere(
                        &name,
                        row.and_then(|r| r.viewer_tty.as_deref()),
                        row.and_then(|r| r.typed_secs_ago),
                        BridgeConfig::locale_at(&paths.config()),
                    )
                ))
            }
            other => other,
        };
    }
    anyhow::ensure!(
        !read_only,
        "{label}'s terminal is not running; use senate attach {label} to bring it back"
    );
    require_terminal(
        "senate attach",
        cli_locale().pick(
            "在终端里运行它；`senate session list` 不需要终端也能显示它的状态。",
            "Run it in a terminal; `senate session list` shows its state without one.",
        ),
    )?;
    let senator = AliasName::bare(info.primary);
    let locale = BridgeConfig::locale_at(&paths.config());
    let action = if info.paused {
        locale.pick(
            format!("正在恢复暂停的 {label}…"),
            format!("Resuming {label}…"),
        )
    } else {
        locale.pick(
            format!("正在重新打开 {label}…"),
            format!("Restoring {label}…"),
        )
    };
    eprintln!("{action}");
    let native = if info.paused {
        let reply: ipc::ResumeReply = ipc::request(
            &paths.socket(),
            &Request::Resume { senator },
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await?;
        reply
            .session_id
            .context("the daemon did not return the resumed session ID")?
    } else {
        let reply: SpawnReply = ipc::request(
            &paths.socket(),
            &Request::Restore {
                senator,
                session: SessionSelector::default(),
                model: ipc::HostedModel::default(),
            },
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await?;
        if let Some(warning) = &reply.model_warning {
            eprintln!("{warning}");
        }
        reply.session_id
    };
    std::io::stdout().flush()?;
    attach_launched(paths, native, &label).await
}

/// Let the person pick one of an alias's `candidates`: on a terminal,
/// in the picker, each line with what `senate session list` knows of that
/// senator here; elsewhere, an error listing them to name one.
fn choose_alias(
    name: &AliasName,
    candidates: Vec<QualifiedAlias>,
) -> anyhow::Result<QualifiedAlias> {
    use std::io::IsTerminal as _;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        let listed: Vec<String> = candidates
            .iter()
            .map(|q| {
                format!(
                    "  {q} -> {}",
                    senate_core::Address::senator(&q.primary).in_text()
                )
            })
            .collect();
        anyhow::bail!(
            "{name} is an alias on several committees; name one as committee::alias:\n{}",
            listed.join("\n")
        );
    }
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    // Sessions this machine hosts say more; any other senator is listed by
    // its alias alone.
    let rows = rt
        .block_on(attach_choices(&paths))
        .map(|reply| reply.rows)
        .ok();
    let choices: Vec<crate::host::Choice> = candidates
        .iter()
        .map(|q| {
            match rows
                .as_ref()
                .and_then(|rows| rows.iter().find(|row| row.primary == q.primary))
            {
                Some(row) => crate::host::Choice {
                    label: q.to_string(),
                    ..crate::host::Choice::of_row(row)
                },
                None => crate::host::Choice {
                    label: q.to_string(),
                    detail: {
                        let primary = senate_core::Address::senator(&q.primary).in_text();
                        if rows.is_some() {
                            format!("{primary} · not hosted here")
                        } else {
                            format!("details unavailable · {primary}")
                        }
                    },
                    primary: q.primary.clone(),
                    dim: false,
                },
            }
        })
        .collect();
    let locale = cli_locale();
    let prompt = locale.pick(
        format!("{name} 是多个委员会的别名：选哪一个？"),
        format!("{name} is an alias on several committees: which one?"),
    );
    match rt.block_on(crate::host::pick_in(&choices, &prompt, locale))? {
        Some(primary) => candidates
            .into_iter()
            .find(|q| q.primary == primary)
            .ok_or_else(|| anyhow::anyhow!("the choice is not one of {name}'s")),
        None => anyhow::bail!("cancelled"),
    }
}

fn launch(request: &Request, output: Output, attach: bool) -> anyhow::Result<()> {
    let reply: SpawnReply = if matches!(request, Request::Spawn { .. }) {
        let paths = Paths::from_env()?;
        let timeout = if announce_authentication(request) {
            crate::host::REQUEST_TIMEOUT + crate::app_confirmation::LIFETIME
        } else {
            crate::host::REQUEST_TIMEOUT
        };
        runtime(false)?.block_on(ipc::request_spawn(&paths.socket(), request, timeout))?
    } else {
        host_call(request)?
    };
    let name = if output.verbose {
        reply.senator.to_string()
    } else {
        reply
            .display_name
            .clone()
            .unwrap_or_else(|| reply.senator.to_string())
    };
    println!("{name}");
    if let Some(resolved) = &reply.resolved_model
        && let Request::Spawn { model, .. } | Request::Restore { model, .. } = request
        && let Some(requested) = &model.model
    {
        eprintln!("{requested} → {resolved}");
    }
    if let Some(warning) = &reply.model_warning {
        eprintln!("{warning}");
    }
    let locale = Paths::from_env()
        .map(|p| BridgeConfig::locale_at(&p.config()))
        .unwrap_or_default();
    if let (Some(path), Some(branch)) = (&reply.worktree_path, &reply.branch) {
        eprintln!(
            "{}",
            locale.pick(
                format!("工作树 {}，分支 {branch}", path.display()),
                format!("Worktree {} on {branch}", path.display())
            )
        );
    }
    if let Some(seq) = reply.request {
        eprintln!(
            "{}",
            locale.pick(
                format!("已把提示作为请求发给它（{} seq {seq}）。", reply.committee),
                format!(
                    "Sent it the prompt as a request ({} seq {seq}).",
                    reply.committee
                ),
            )
        );
    }
    if attach {
        use std::io::Write as _;
        std::io::stdout().flush()?;
        let paths = Paths::from_env()?;
        return runtime(false)?.block_on(attach_launched(&paths, reply.session_id, &name));
    }
    if output.terminal.is_some() {
        eprintln!(
            "{}",
            locale.pick(
                format!(
                    "已在后台运行。用 `senate attach {}` 打开它的终端（Ctrl-] 脱离）。",
                    name
                ),
                format!(
                    "Running in the background. Open its terminal with `senate attach {}` (Ctrl-] detaches).",
                    name
                ),
            )
        );
    }
    Ok(())
}

async fn inbox(
    paths: &Paths,
    committee: Option<CommitteeId>,
    filter: person::InboxViewFilter,
    all: bool,
    mark_read: bool,
    locale: Locale,
    verbose: bool,
) -> anyhow::Result<String> {
    if let Some(caller) = ipc::caller_session(&paths.socket()).await? {
        anyhow::ensure!(
            !mark_read
                && matches!(
                    filter,
                    person::InboxViewFilter::All | person::InboxViewFilter::Threads
                ),
            "{}",
            locale.pick(
                "会话收件箱只显示自己的 thread。",
                "The session inbox shows your own threads."
            )
        );
        let threads: InboxReply = daemon_call(
            paths,
            &Request::Inbox {
                session: caller.selector(),
                committee,
                agent: None,
                all,
            },
        )
        .await?;
        return Ok(person::render_inbox(
            &threads,
            locale,
            crate::mcp::ShowAll::Flag,
        ));
    }
    let committee = committee_here(committee).await?;
    // The daemon's language, as every command that speaks as the person.
    let locale = match daemon_call::<ipc::Pong>(paths, &Request::Ping).await {
        Ok(pong) => pong.locale,
        Err(_) => locale,
    };
    let threads: InboxReply = daemon_call(
        paths,
        &Request::Inbox {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            agent: None,
            all,
        },
    )
    .await?;
    let aliases = if verbose {
        None
    } else {
        daemon_call::<KnownAliases>(paths, &Request::Aliases)
            .await
            .ok()
    };
    let approvals_reply: ipc::ApprovalsReply = daemon_call(paths, &Request::Approvals)
        .await
        .unwrap_or(ipc::ApprovalsReply {
            approvals: Vec::new(),
        });
    let sessions_reply: ipc::SessionsReply = daemon_call(paths, &Request::Sessions)
        .await
        .unwrap_or_default();
    let mut docket: DocketReply = daemon_call(
        paths,
        &Request::Docket {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
        },
    )
    .await?;
    let awaiting: usize = docket
        .senates
        .iter()
        .flat_map(|senate| &senate.pages)
        .map(|page| page.items.len())
        .sum();
    let idle = if all || docket.senates.is_empty() {
        0
    } else {
        drop_idle_seats(&mut docket)
    };
    let mut out = person::render_unified_inbox(
        &threads,
        &approvals_reply.approvals,
        &sessions_reply.rows,
        Some(&docket),
        awaiting > 0,
        filter,
        all,
        locale,
        aliases.as_ref(),
        verbose,
    );
    if matches!(
        filter,
        person::InboxViewFilter::All | person::InboxViewFilter::Approvals
    ) && idle > 0
        && awaiting > 0
    {
        out.push('\n');
        out.push_str(&locale.pick(
            format!("另有 {idle} 个不活跃席位；--all 会列出。"),
            format!("{idle} inactive seat(s) hidden. Use --all to list them."),
        ));
    }
    if mark_read {
        let marks = person::unread_marks(&threads);
        if !marks.is_empty() {
            let _: serde_json::Value = daemon_call(
                paths,
                &Request::Seen {
                    committee: threads.committee.clone(),
                    marks: marks.clone(),
                },
            )
            .await?;
        }
        out.push('\n');
        out.push_str(&person::render_marked(marks.len(), locale));
    }
    if !verbose {
        out = crate::format::display_bylines(&out, aliases.as_ref(), Some(&committee));
    }
    Ok(out)
}

async fn inbox_close(
    paths: &Paths,
    thread: u64,
    committee: Option<CommitteeId>,
    reason: Option<String>,
    locale: Locale,
) -> anyhow::Result<String> {
    let committee = committee_here(committee).await?;
    let locale = match daemon_call::<ipc::Pong>(paths, &Request::Ping).await {
        Ok(pong) => pong.locale,
        Err(_) => locale,
    };
    let mut status = senate_core::StatusPayload::new(senate_core::StatusState::Archived);
    status.reason = reason;
    let posted: Posted = daemon_call(
        paths,
        &Request::Task {
            session: SessionSelector::default(),
            thread: Seq(thread),
            status,
            id: Some(EventId::new()),
            committee: Some(committee),
            agent: None,
            as_person: true,
        },
    )
    .await?;
    Ok(match locale {
        Locale::Zh => format!(
            "已关闭 {} 上的 thread {}（seq {}）。",
            posted.committee, thread, posted.seq
        ),
        Locale::En => format!(
            "Closed thread {} on {} (seq {}).",
            thread, posted.committee, posted.seq
        ),
    })
}

/// Hide inactive seats while retaining the docket's open tasks.
fn drop_idle_seats(docket: &mut DocketReply) -> usize {
    let mut idle = 0;
    for page in docket.senates.iter_mut().flat_map(|s| s.pages.iter_mut()) {
        let before = page.seats.len();
        page.seats.retain(|seat| {
            senate_core::continuity::roster_active(
                if seat.connected {
                    Some(senate_core::PresenceState::Online)
                } else {
                    seat.presence
                },
                false,
                seat.paused,
            )
        });
        idle += before - page.seats.len();
    }
    idle
}

/// `senate inbox --follow`: what is addressed to the person, as it arrives.
async fn watch(
    paths: &Paths,
    committee: Option<CommitteeId>,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let pong: ipc::Pong = daemon_call(paths, &Request::Ping).await?;
    let mut stream = ipc::IpcClient::connect(&paths.socket(), Duration::from_secs(1))
        .await?
        .watch(false, Duration::from_secs(5))
        .await?;
    // The daemon subscribes this connection before it answers, so from here
    // on nothing addressed to the person is missed. Said on stderr, in
    // `--json` too (stdout stays one object per line): a script that must
    // not miss anything waits for it.
    eprintln!(
        "{}",
        person::render_watching(
            committee.as_ref(),
            pong.locale,
            crate::format::Clock::for_stdout()
        )
    );
    loop {
        let Some(event) = stream.next().await? else {
            anyhow::bail!("{}", person::render_watch_closed(pong.locale));
        };
        let ipc::WatchEvent::ForPerson {
            news,
            escalated,
            text,
            ..
        } = &event
        else {
            continue;
        };
        if committee.as_ref().is_some_and(|c| c != &news.committee) {
            continue;
        }
        let line = if json {
            serde_json::to_string(&event)?
        } else {
            let markdown = crate::format::terminal_markdown();
            let text = person::render_news_with(
                news,
                *escalated,
                text,
                pong.locale,
                markdown.as_ref().map(|m| m as &dyn Fn(&str) -> String),
                crate::format::Clock::for_stdout(),
            );
            let text = if output.verbose {
                text
            } else {
                let aliases: Option<KnownAliases> =
                    daemon_call(paths, &Request::Aliases).await.ok();
                crate::format::display_bylines(&text, aliases.as_ref(), Some(&news.committee))
            };
            format!("{}\n", output.text(&text))
        };
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}")?;
        out.flush()?;
    }
}

/// The words of a message, or stdin when they are a lone `-`.
pub(super) fn message_text(words: Vec<String>) -> anyhow::Result<String> {
    let text = if words == ["-"] {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .context("reading the text from stdin")?;
        s.trim_end().to_string()
    } else {
        words.join(" ")
    };
    anyhow::ensure!(!text.trim().is_empty(), "there is no text to send");
    Ok(text)
}

fn print_json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// `ask`, `tell` and `request`: speak as the person, and with `wait` stay
/// for the answer.
fn speak_new(
    kind: SayKind,
    to: String,
    text: Vec<String>,
    committee: Option<CommitteeId>,
    wait: Option<u64>,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let text = message_text(text)?;
    runtime(false)?.block_on(async {
        let caller = ipc::caller_session(&paths.socket()).await?;
        let committee = committee.or_else(|| caller.as_ref()?.committee.clone());
        let (committee, elsewhere) = committee_for(&paths, committee, &to, cli_locale()).await?;
        let socket = paths.socket();
        let mut sent = speak::send_as(&socket, caller.as_ref(), committee, kind, &to, text).await?;
        sent.elsewhere = elsewhere;
        let aliases = if !json && !output.verbose {
            daemon_call::<KnownAliases>(&paths, &Request::Aliases)
                .await
                .ok()
        } else {
            None
        };
        let display = |line: &str| {
            if output.verbose {
                line.to_owned()
            } else {
                senate_core::alias::display_mentions(
                    line,
                    aliases.as_ref(),
                    Some(&sent.posted.committee),
                )
            }
        };
        let Some(secs) = wait else {
            if json {
                return print_json(&sent.posted);
            }
            output.print(&display(&sent.render(false)));
            return Ok(());
        };
        if !json {
            output.print(&display(&sent.render(true)));
            std::io::stdout().flush()?;
        }
        match speak::wait_answer(&socket, &sent, Duration::from_secs(secs)).await? {
            Some(answer) if json => {
                print_json(&serde_json::json!({ "posted": sent.posted, "answer": answer }))
            }
            Some(answer) => {
                let text = speak::render_arrival(&answer, sent.locale);
                if let Some((heading, body)) = text.split_once('\n') {
                    println!("{}\n{body}", display(heading));
                } else {
                    println!("{}", display(&text));
                }
                Ok(())
            }
            None => anyhow::bail!(speak::render_timeout(sent.posted.seq, secs, sent.locale)),
        }
    })
}

fn service_spec() -> anyhow::Result<(service::Spec, Locale)> {
    let platform = service::Platform::current().context(
        "`senate setup service` supports macOS (launchd), Linux (systemd), and Windows (Task Scheduler)",
    )?;
    let user_home = dirs::home_dir().context("cannot find the home directory")?;
    let paths = Paths::from_env()?;
    let senate_home = std::path::absolute(paths.home()).context("resolving the Senate home")?;
    let locale = BridgeConfig::locale_at(&paths.config());
    Ok((
        service::Spec {
            platform,
            user_home,
            senate_home,
            uid: service::current_uid(),
            windows_user: service::current_windows_user(),
            // In WSL, without the Windows directories: the daemon must find
            // the Linux `git`, `claude` and `codex`, never a Windows one.
            path: crate::wsl::setup_path(std::env::var("PATH").ok().filter(|p| !p.is_empty())),
            config: std::path::absolute(paths.config()).context("resolving the Senate config")?,
        },
        locale,
    ))
}

fn detected_install_options(
    exe: &std::path::Path,
    paths: &Paths,
    locale: Locale,
) -> anyhow::Result<install::InstallOptions> {
    let program = crate::companion::CompanionConfig::load(&paths.config())
        .map_err(anyhow::Error::msg)?
        .claude_bin;
    install::InstallOptions::resolve(
        exe.to_owned(),
        None,
        Some(program),
        install::Choice::Auto.including_configured_codex(&paths.config()),
        None,
        install::Choice::Auto,
        None,
    )
    .map(|opts| opts.with_locale(locale))
}

/// `senate setup doctor`: every check, printed; a failed one fails the
/// command.
fn run_doctor(json: bool, fix: bool) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map(|p| crate::paths::without_verbatim(&p))
        .context("locating this binary")?;
    let install = detected_install_options(&exe, &paths, locale).map_err(|e| format!("{e:#}"));
    if fix && let Ok(opts) = &install {
        let repairs = install::detected_plan(opts).and_then(|plan| {
            runtime(false)?
                .block_on(plan.setup_detected(opts, &paths.config(), |line| eprintln!("{line}")))
        });
        if let Err(e) = repairs {
            eprintln!(
                "{} {e:#}",
                locale.pick(
                    "警告：客户端修复未完成。",
                    "Warning: harness repairs were incomplete."
                )
            );
        }
    }
    let spec = service_spec().ok().map(|(spec, _)| spec);
    let senated = service::locate_senated(&exe, std::env::var_os("PATH").as_deref());
    let wsl = crate::doctor::Wsl::here();
    let mut checks = crate::doctor::local(&crate::doctor::Local {
        paths: &paths,
        locale,
        install: install.as_ref().map_err(Clone::clone),
        service: spec.as_ref(),
        senated: senated.as_deref(),
        manager: &service::SystemManager,
        wsl: wsl.as_ref(),
    });
    if paths
        .hosted(crate::paths::HOSTED_KEY)
        .join("token")
        .exists()
    {
        checks.push(crate::doctor::Check::warn(
            "server.legacy_person_token",
            locale.pick(
                "磁盘上仍残留旧版本机个人令牌文件",
                "A legacy machine person-token file remains on disk",
            ),
            Some(locale.pick(
                "升级本机守护进程并使用 Senate CLI 或应用 IPC",
                "Upgrade the machine daemon and use Senate CLI or app IPC",
            )),
        ));
    }
    checks.extend(completion::doctor(locale));
    #[cfg(target_os = "macos")]
    checks.push(crate::app_confirmation::macos::pin_doctor(
        paths.home(),
        locale,
    ));
    #[cfg(target_os = "macos")]
    checks.push(crate::app_confirmation::macos::accessibility_doctor(locale));
    #[cfg(target_os = "macos")]
    checks.extend(crate::app_confirmation::macos::app_copies_doctor(
        paths.home(),
        locale,
    ));
    checks.extend(crate::remote::authority::installation_checks(&paths));
    if let Some(line) = crate::remote::authority::latest_history(&paths) {
        checks.push(crate::doctor::Check::ok("remote.last_administration", line));
    }
    let live = runtime(false)?.block_on(crate::doctor::gather(&paths));
    checks.extend(crate::doctor::live(&live, locale));
    checks.extend(crate::doctor::worktree_checks(
        &live,
        install.as_ref().ok(),
        locale,
    ));
    let report = crate::doctor::Report::new(checks);
    if json {
        print_json(&report)?;
    } else {
        print!("{}", report.render(locale));
    }
    if report.failed() {
        std::process::exit(1);
    }
    Ok(())
}

async fn wait_for_service(paths: &Paths, limit: Duration) -> bool {
    let socket = paths.socket();
    let attempt = Duration::from_millis(500);
    tokio::time::timeout(limit, async {
        loop {
            if ipc::request::<ipc::Pong>(&socket, &Request::Ping, attempt, attempt)
                .await
                .is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .is_ok()
}

#[test]
#[allow(clippy::unwrap_used)]
fn hosted_launch_commands_parse_attach_in_both_spellings() {
    let spawn = Cli::try_parse_from([
        "senate", "spawn", "codex", "--attach", "--prompt", "fixture",
    ])
    .unwrap();
    assert!(matches!(
        spawn.command,
        Some(Cmd::Spawn(SpawnArgs { attach: true, .. }))
    ));
    for operation in ["replace", "restore"] {
        let cmd =
            Cli::try_parse_from(["senate", "session", operation, "refund-v2::reviewer", "-a"])
                .unwrap();
        assert!(matches!(
            cmd.command,
            Some(Cmd::Session {
                command: SessionCmd::Restore { attach: true, .. }
                    | SessionCmd::Replace { attach: true, .. }
            })
        ));
    }
}

#[cfg(test)]
#[tokio::test]
async fn service_readiness_requires_a_pong_before_the_deadline() {
    use crate::local::Listener as UnixListener;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let home = crate::testenv::short_tempdir().expect("test home");
    let paths = Paths::new(home.path());
    let server = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let listener = UnixListener::bind(paths.socket()).expect("bind socket");
        let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("install must ping the socket")
            .expect("client");
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.expect("read request");
        assert!(matches!(serde_json::from_str(&line), Ok(Request::Ping)));
        let pong = ipc::Reply::ok(
            &serde_json::json!({"protocol":1,"pid":1,"person":"alice","locale":"en","version":"test"}),
        );
        let response = format!("{}\n", serde_json::to_string(&pong).expect("encode reply"));
        socket
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .expect("send pong");
        listener
    };
    let (ready, listener) = tokio::join!(wait_for_service(&paths, Duration::from_secs(3)), server);
    assert!(ready);
    // A listening socket without a responding daemon still times out.
    assert!(!wait_for_service(&paths, Duration::from_millis(100)).await);
    drop(listener);
}

fn require_host_operator() -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    runtime(false)?.block_on(async {
        // A selectable socket cannot vouch for a mutation of the host OS.
        crate::daemon::approval_guard::check_host_process_tree(locale).await?;
        match ipc::request::<()>(
            &paths.socket(),
            &Request::VerifyHostOperator,
            Duration::from_secs(1),
            Duration::from_secs(5),
        )
        .await
        {
            Err(ipc::ClientError::Connect { source, .. })
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                // Bootstrapping before the daemon listens uses the local check above.
            }
            Err(ipc::ClientError::Remote(ref err))
                if err
                    .message
                    .contains("unknown variant `verify_host_operator`") =>
            {
                // Upgrading an older (<= 0.20.0) daemon falls back to the local process-tree check above.
            }
            result => result?,
        }
        Ok(())
    })
}

fn run_service(command: ServiceCmd, output: Output) -> anyhow::Result<()> {
    if !matches!(
        command,
        ServiceCmd::Status
            | ServiceCmd::Install { yes: false, .. }
            | ServiceCmd::Uninstall { yes: false }
    ) {
        require_host_operator()?;
    }
    let (spec, locale) = service_spec()?;
    match command {
        ServiceCmd::Install { yes, senated, app } => {
            let senated = match senated {
                Some(path) => std::path::absolute(path)?,
                None => {
                    let exe = std::env::current_exe().context("locating this binary")?;
                    service::locate_senated(&exe, std::env::var_os("PATH").as_deref()).context(
                        "`senated` is neither next to `senate` nor on PATH: pass it with --senated",
                    )?
                }
            };
            let plan = service::plan_install(&spec, &senated);
            if yes {
                let paths = Paths::new(&spec.senate_home);
                crate::config::check_legacy_person_token_consumers(&paths)
                    .map_err(anyhow::Error::msg)?;
                if paths
                    .hosted(crate::paths::HOSTED_KEY)
                    .join("token")
                    .exists()
                {
                    eprintln!(
                        "The legacy machine person token will be revoked. Check external integrations and use Senate CLI or app IPC for person actions."
                    );
                }
                #[cfg(target_os = "macos")]
                {
                    let paths = Paths::new(&spec.senate_home);
                    paths.ensure_home()?;
                    let default_app = std::path::Path::new("/Applications/Senate.app");
                    let app = app
                        .as_deref()
                        .or_else(|| default_app.is_dir().then_some(default_app));
                    crate::app_confirmation::macos::install_pins(paths.home(), app, &senated)?;
                }
                #[cfg(not(target_os = "macos"))]
                anyhow::ensure!(app.is_none(), "--app requires macOS");
                service::apply_install(&plan, &senated, &service::SystemManager)?;
                let paths = Paths::new(&spec.senate_home);
                if !runtime(false)?.block_on(wait_for_service(&paths, Duration::from_secs(5))) {
                    anyhow::bail!(
                        "{} {}",
                        locale.pick(
                            "服务已安装，但守护进程未在 5 秒内响应。套接字：",
                            "Service installed, but the daemon did not answer within 5 seconds on"
                        ),
                        paths.socket().display()
                    );
                }
            }
            print!(
                "{}",
                service::render_install(&plan, spec.platform, yes, locale)
            );
            let rt = runtime(false)?;
            for program in &plan.programs {
                let harness = install::runtime::HarnessRuntime::for_service(program);
                if let Some(line) = rt.block_on(harness.ensure(
                    &spec.config,
                    install::runtime::ConfigUpdate::Unchanged,
                    yes,
                    locale,
                )) {
                    println!("{line}");
                }
            }
            if let Some(distro) = crate::wsl::distro() {
                print!("{}", crate::wsl::notes(&distro, locale));
            }
            if yes {
                let paths = Paths::new(&spec.senate_home);
                match runtime(false)?.block_on(daemon_call::<ipc::SessionsReply>(
                    &paths,
                    &Request::Sessions,
                )) {
                    Ok(sessions) => {
                        let outdated = sessions
                            .rows
                            .iter()
                            .filter(|row| {
                                row.host_health
                                    .as_ref()
                                    .is_some_and(|health| health.outdated)
                            })
                            .count();
                        println!(
                            "{outdated} running host(s) need restart to be protected. Review with senate session restart --all-outdated --dry-run."
                        );
                    }
                    Err(error) => eprintln!(
                        "Could not check the host protocol after install: {error}. Run senate setup doctor."
                    ),
                }
            }
        }
        ServiceCmd::Uninstall { yes } => {
            let plan = service::plan_uninstall(&spec);
            if yes {
                service::apply_uninstall(&plan, &service::SystemManager)?;
            }
            print!("{}", service::render_uninstall(&plan, yes, locale));
        }
        ServiceCmd::Pin { senated, app } => {
            let paths = Paths::new(&spec.senate_home);
            paths.ensure_home()?;
            #[cfg(target_os = "macos")]
            {
                crate::app_confirmation::macos::install_pins(
                    paths.home(),
                    app.as_deref(),
                    &std::path::absolute(senated)?,
                )?;
                println!("pinned in {}", paths.home().display());
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (senated, app);
                anyhow::bail!("code pins are macOS only");
            }
        }
        ServiceCmd::Restart => {
            service::restart(&spec, &service::SystemManager)?;
            let paths = Paths::new(&spec.senate_home);
            if !runtime(false)?.block_on(wait_for_service(&paths, Duration::from_secs(5))) {
                anyhow::bail!(
                    "{} {}",
                    locale.pick(
                        "服务已重启，但守护进程未在 5 秒内响应。套接字：",
                        "Service restarted, but the daemon did not answer within 5 seconds on"
                    ),
                    paths.socket().display()
                );
            }
            println!("{}", locale.pick("服务已重启。", "Service restarted."));
        }
        ServiceCmd::Status => {
            let status = service::status(&spec, &service::SystemManager);
            if output.verbose {
                print!("{}", service::render_status(&status, locale));
            } else {
                print!(
                    "{}",
                    service::render_status_brief(&status, locale, output.terminal)
                );
            }
            if spec.platform == service::Platform::Linux
                && status.file_exists
                && std::fs::read_to_string(&status.file)
                    .is_ok_and(|unit| !unit.lines().any(|line| line.trim() == "KillMode=process"))
            {
                println!("{}", locale.pick(
                    "请重新运行 senate setup service install --yes，以便托管终端在 systemd 重启 Senate 守护进程时继续运行。",
                    "Run senate setup service install --yes to update the systemd unit so hosted terminals survive a daemon restart.",
                ));
            }
        }
    }
    Ok(())
}

fn close_thread(
    thread: u64,
    committee: Option<CommitteeId>,
    reason: Option<String>,
    output: Output,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let text = runtime(false)?.block_on(inbox_close(&paths, thread, committee, reason, locale))?;
    output.print(&text);
    Ok(())
}

fn run_thread(command: ThreadCmd, output: Output) -> anyhow::Result<()> {
    let verbose = output.verbose;
    match command {
        ThreadCmd::Show(ShowThread {
            seq,
            committee,
            json,
        }) => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(async {
                let caller = ipc::caller_session(&paths.socket()).await?;
                let committee =
                    committee_here(committee.or_else(|| caller.as_ref()?.committee.clone()))
                        .await?;
                let (reply, locale) =
                    speak::thread_as(&paths.socket(), caller.as_ref(), committee, Seq(seq)).await?;
                if json {
                    print_json(&reply)
                } else {
                    let mut text = match crate::format::terminal_markdown() {
                        Some(markdown) => speak::render_thread_with(
                            &reply,
                            locale,
                            &markdown,
                            crate::format::Clock::for_stdout(),
                        ),
                        None => speak::render_thread(&reply, locale),
                    };
                    if !verbose {
                        let aliases: Option<KnownAliases> =
                            daemon_call(&paths, &Request::Aliases).await.ok();
                        text = crate::format::display_bylines(
                            &text,
                            aliases.as_ref(),
                            Some(&reply.committee),
                        );
                    }
                    output.print(&text);
                    Ok(())
                }
            })
        }
        ThreadCmd::Take { thread, committee } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let posted: Posted = runtime(false)?.block_on(async {
                let committee = committee_here(committee).await?;
                daemon_call(
                    &paths,
                    &Request::Take {
                        session: SessionSelector::default(),
                        thread: Seq(thread),
                        id: Some(EventId::new()),
                        committee: Some(committee),
                    },
                )
                .await
            })?;
            output.print(&match locale {
                Locale::Zh => format!(
                    "你接管了 {} 上的 thread {thread}（seq {}）。",
                    posted.committee, posted.seq
                ),
                Locale::En => format!(
                    "You took thread {thread} on {} over (seq {}).",
                    posted.committee, posted.seq
                ),
            });
            Ok(())
        }
        ThreadCmd::Conference(args) => cli_conference::run(args),
        ThreadCmd::Chat(args) => cli_chat::run(args),
        ThreadCmd::Inbox(InboxCmd::Close {
            thread,
            committee,
            reason,
        }) => close_thread(thread, committee, reason, output),
    }
}

fn run_desk_worker(command: DeskWorkerCmd) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let command = match command {
        DeskWorkerCmd::Issue {
            worker,
            committees,
            desk_inbox,
        } => senate_core::worker::Admin::Issue {
            worker,
            committees: committees.into_iter().collect(),
            desk_inbox,
        },
        DeskWorkerCmd::Rotate { id } => senate_core::worker::Admin::Rotate { id },
        DeskWorkerCmd::Revoke { id } => senate_core::worker::Admin::Revoke { id },
    };
    let issued: Option<senate_core::worker::Issued> =
        runtime(false)?.block_on(daemon_call(&paths, &Request::DeskWorker { command }))?;
    match issued {
        Some(issued) => print_json(&issued),
        None => {
            println!("Desk-worker credential revoked.");
            Ok(())
        }
    }
}

fn run_app(command: AppCmd) -> anyhow::Result<()> {
    match command {
        AppCmd::Open(args) => cli_open::run(args),
        #[cfg(unix)]
        AppCmd::Scene(args) => cli_scene::run(args),
    }
}

fn run_committee(command: CommitteeCmd, output: Output) -> anyhow::Result<()> {
    let Output { terminal, verbose } = output;
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    match command {
        CommitteeCmd::Joint { action } => cli_joint::run(action, &paths, locale),
        CommitteeCmd::Leave { alias } => {
            let (paths, settings) = settings_here();
            let cwd = std::env::current_dir()?;
            let item = if alias {
                binding::Item::Agent
            } else {
                binding::Item::Committee
            };
            let change =
                runtime(false)?.block_on(binding::change(&paths, &cwd, item, None, &settings))?;
            println!(
                "{}",
                if alias {
                    binding::render_unpin(&change, settings.locale)
                } else {
                    binding::render_leave(&change, settings.locale)
                }
            );
            Ok(())
        }
        CommitteeCmd::Where { all: true, json } => {
            let (paths, settings) = settings_here();
            let rows = binding::list(&paths);
            if json {
                print_json(&rows)
            } else if verbose {
                print!("{}", binding::render_list(&rows, settings.locale));
                Ok(())
            } else {
                print!(
                    "{}",
                    binding::render_list_brief(&rows, settings.locale, terminal)
                );
                Ok(())
            }
        }
        CommitteeCmd::Where { all: false, json } => {
            let rt = runtime(false)?;
            match rt.block_on(ipc::caller_session(&paths.socket())) {
                Ok(Some(caller)) => {
                    return rt.block_on(show_identity(&paths, &caller, json, locale));
                }
                Ok(None) | Err(ipc::ClientError::Connect { .. }) => {}
                Err(error) => return Err(error.into()),
            }
            let (paths, settings) = settings_here();
            let cwd = std::env::current_dir()?;
            let rt = runtime(false)?;
            let resolved = rt.block_on(binding::resolve(&paths, &cwd, &settings));
            let would = match resolved.committee {
                Some(_) => None,
                None => Some(rt.block_on(binding::would_join(&cwd))),
            };
            print!(
                "{}",
                if verbose {
                    binding::render_where(&resolved, would.as_ref(), settings.locale)
                } else {
                    binding::render_where_brief(
                        &resolved,
                        would.as_ref(),
                        settings.locale,
                        terminal,
                    )
                }
            );
            // Bound to a committee since archived: said, with the way out.
            if let Some((committee, _)) = &resolved.committee
                && rt
                    .block_on(daemon_call::<Vec<CommitteeId>>(
                        &paths,
                        &Request::ArchivedCommittees,
                    ))
                    .is_ok_and(|archived| archived.contains(committee))
            {
                println!(
                    "{}",
                    settings.locale.pick(
                        format!(
                            "这里绑定的委员会 {committee} 已归档：用 `senate committees unarchive {committee}` 恢复，或 `senate join <另一个>`。"
                        ),
                        format!(
                            "This worktree is bound to {committee}, which is archived: \
                             `senate committees unarchive {committee}` restores it, or `senate join <another>`."
                        ),
                    )
                );
            }
            Ok(())
        }
        CommitteeCmd::Memory { action, search } => {
            let (search, edit) = match action {
                None => (search, None),
                Some(MemoryCmd::Search(args)) => (args, None),
                Some(MemoryCmd::Forget { seqs, committee }) => (
                    search,
                    Some((
                        committee,
                        seqs.into_iter().map(Seq).collect::<Vec<_>>(),
                        None,
                    )),
                ),
                Some(MemoryCmd::Correct {
                    seq,
                    text,
                    committee,
                }) => (
                    search,
                    Some((committee, vec![Seq(seq)], Some(text.join(" ")))),
                ),
            };
            let MemorySearchArgs {
                words,
                committee,
                json,
                all,
                all_committees,
            } = search;
            if let Some((at, targets, text)) = edit {
                let posted: Posted = runtime(false)?.block_on(async {
                    let committee = committee_here(at.or(committee)).await?;
                    daemon_call(
                        &paths,
                        &Request::MemoryEdit {
                            session: SessionSelector::default(),
                            committee: Some(committee),
                            targets,
                            text,
                            id: Some(EventId::new()),
                        },
                    )
                    .await
                })?;
                output.print(&match locale {
                    Locale::Zh => {
                        format!("已更新 {} 的记忆（seq {}）。", posted.committee, posted.seq)
                    }
                    Locale::En => format!(
                        "Memory updated on {} (seq {}).",
                        posted.committee, posted.seq
                    ),
                });
                return Ok(());
            }
            if all_committees {
                let reply = runtime(false)?.block_on(daemon_call(
                    &paths,
                    &Request::FederationMemory {
                        session: SessionSelector::default(),
                        query: words.join(" "),
                        limit: None,
                        all,
                        committees: None,
                    },
                ))?;
                if json {
                    return print_json(&reply);
                }
                output.print(&mcp::discovery::memory(&reply, locale));
                return Ok(());
            }
            let reply: ipc::MemoryReply = runtime(false)?.block_on(async {
                let committee = committee_here(committee).await?;
                daemon_call(
                    &paths,
                    &Request::Memory {
                        session: SessionSelector::default(),
                        query: words.join(" "),
                        limit: None,
                        all,
                        committee: Some(committee),
                    },
                )
                .await
            })?;
            if json {
                print_json(&reply)
            } else {
                output.print(&mcp::render_memory(&reply, locale));
                Ok(())
            }
        }
        CommitteeCmd::Stats { since, json } => {
            let days = since
                .strip_suffix('d')
                .and_then(|n| n.parse::<i64>().ok())
                .filter(|days| (1..=crate::stats::MAX_DAYS).contains(days))
                .context("--since must be 1d through 366d")?;
            let zone = iana_time_zone::get_timezone()
                .ok()
                .and_then(|tz| tz.parse::<chrono_tz::Tz>().ok())
                .unwrap_or(chrono_tz::UTC);
            let to = chrono::Utc::now().with_timezone(&zone).date_naive();
            let from = to - chrono::Duration::days(days - 1);
            let reply: crate::stats::StatsReply = runtime(false)?.block_on(daemon_call(
                &paths,
                &Request::Stats {
                    from,
                    to,
                    tz: zone.name().into(),
                },
            ))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                print!("{}", crate::stats::summary(&reply));
            }
            Ok(())
        }
        CommitteeCmd::Archive { committees, yes } => {
            archive_committees(&paths, committees, yes, locale)
        }
        CommitteeCmd::Unarchive { committees } => {
            let rt = runtime(false)?;
            for committee in committees {
                let info: senate_core::api::CommitteeArchiveInfo = rt.block_on(daemon_call(
                    &paths,
                    &Request::ArchiveCommittee {
                        committee: committee.clone(),
                        archived: false,
                        id: None,
                    },
                ))?;
                println!("{}", render_archived(&info, locale));
            }
            Ok(())
        }
        CommitteeCmd::List { archived: true } => {
            let list: Vec<CommitteeId> =
                runtime(false)?.block_on(daemon_call(&paths, &Request::ArchivedCommittees))?;
            if list.is_empty() {
                println!(
                    "{}",
                    locale.pick("没有已归档的委员会。", "No archived committees.")
                );
            }
            for committee in list {
                println!("{committee}");
            }
            Ok(())
        }
        CommitteeCmd::List { archived: false } => {
            let roster: Vec<ipc::RosterCommittee> =
                runtime(false)?.block_on(daemon_call(&paths, &Request::Roster))?;
            println!("{}", status::render_committees(&roster, locale, verbose));
            Ok(())
        }
    }
}

fn run(command: Cmd, output: Output) -> anyhow::Result<()> {
    let Output { terminal, verbose } = output;
    match command {
        Cmd::Directory {
            query,
            committee,
            json,
        } => {
            let (paths, settings) = settings_here();
            let reply = runtime(false)?.block_on(daemon_call(
                &paths,
                &Request::Directory {
                    session: SessionSelector::default(),
                    query,
                    committee,
                },
            ))?;
            if json {
                print_json(&reply)
            } else {
                output.print(&mcp::discovery::directory(&reply, settings.locale));
                Ok(())
            }
        }
        Cmd::App { command } => run_app(command),
        Cmd::Thread {
            command: Some(command),
            ..
        } => run_thread(command, output),
        Cmd::Thread {
            command: None,
            show,
        } => run_thread(
            ThreadCmd::Show(
                show.context(cli_locale().pick("请输入讨论串编号。", "Supply a thread number."))?,
            ),
            output,
        ),
        Cmd::Committee { archived, action } => {
            run_committee(action.unwrap_or(CommitteeCmd::List { archived }), output)
        }
        Cmd::Hook { .. } => Ok(()),
        Cmd::Watch(args) => run_session(SessionCmd::Watch(args), output),
        Cmd::Session { command } => run_session(command, output),
        Cmd::Senator { command } => run_senator(command, output),
        Cmd::Terminal(args) => cli_terminal::run(args),
        Cmd::Desk(args) => cli_desk::run(args),
        Cmd::Schedule(args) => cli_schedule::run(args),
        Cmd::Update(args) => cli_update::run(args, cli_locale()),
        Cmd::Setup {
            command: Some(command),
            ..
        } => run_setup(command, output),
        Cmd::Setup {
            command: None,
            onboarding,
        } => onboarding::run(onboarding, output),
        Cmd::Join {
            committee,
            alias,
            duty,
        } => {
            let (paths, settings) = settings_here();
            let cwd = std::env::current_dir()?;
            let alias = alias.as_deref().map(binding::parse_pin).transpose()?;
            if duty.is_some() {
                cli_legacy::point("join --duty", "senator duty");
            }
            // The session is found before anything is written, so a duty
            // that cannot be set leaves the worktree as it was. An alias
            // goes to the calling session only when there is one.
            let session = match (&duty, &alias) {
                (Some(_), _) => Some(calling_session(None, settings.locale)?),
                (None, Some(_)) => session_from_env(),
                (None, None) => None,
            };
            let rt = runtime(false)?;
            // With an alias and no name, a worktree that has a committee
            // keeps it: only the alias is new.
            let kept = match (&alias, &committee) {
                (Some(_), None) => rt
                    .block_on(binding::resolve(&paths, &cwd, &settings))
                    .committee
                    .map(|(committee, _)| committee),
                _ => None,
            };
            // A committee archived is not joined: it takes no new seats.
            if let Some(named) = committee.as_ref()
                && rt
                    .block_on(daemon_call::<Vec<CommitteeId>>(
                        &paths,
                        &Request::ArchivedCommittees,
                    ))
                    .is_ok_and(|archived| archived.iter().any(|c| c.as_str() == named.as_str()))
            {
                anyhow::bail!(
                    "{}",
                    crate::daemon::archived_refusal(
                        &CommitteeId::new(named.as_str())?,
                        settings.locale
                    )
                );
            }
            let committee = match kept {
                Some(committee) => Some(committee),
                None => {
                    let (change, choice) =
                        rt.block_on(binding::join_choosing(&paths, &cwd, committee, &settings))?;
                    if let crate::joinname::Choice::Derived(d) = &choice {
                        println!("{}", binding::render_derived(d, settings.locale));
                    }
                    println!("{}", binding::render_join(&change, settings.locale));
                    let committee = change.value.as_deref().map(CommitteeId::new).transpose()?;
                    if let Some(committee) = &committee {
                        println!(
                            "{}",
                            rt.block_on(open_committee(&paths, committee.clone(), settings.locale))
                        );
                    }
                    committee
                }
            };
            if let Some(alias) = &alias {
                let pinned = rt.block_on(binding::change(
                    &paths,
                    &cwd,
                    binding::Item::Agent,
                    Some(alias.to_string()),
                    &settings,
                ))?;
                println!("{}", binding::render_pin(&pinned, settings.locale));
                if let (Some(session), Some(committee)) = (&session, &committee) {
                    let line = rt.block_on(alias_session(
                        &paths,
                        session.clone(),
                        committee.clone(),
                        alias.clone(),
                        settings.locale,
                    ))?;
                    output.print(&line);
                }
            }
            if let (Some(duty), Some(session), Some(committee)) = (duty, session, committee) {
                let line =
                    rt.block_on(set_duty(&paths, session, committee, duty, settings.locale))?;
                println!("{line}");
            }
            Ok(())
        }
        Cmd::Inbox {
            action:
                Some(InboxCmd::Close {
                    thread,
                    committee,
                    reason,
                }),
            ..
        } => close_thread(thread, committee, reason, output),
        Cmd::Inbox {
            action: None,
            committee,
            follow: true,
            global,
            json,
            ..
        } => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(async {
                let committee = DisplayScope { global, committee }.resolve(&paths).await?;
                watch(&paths, committee, json, output).await
            })
        }
        Cmd::Inbox {
            action: None,
            committee,
            approvals,
            threads,
            commissions,
            all,
            mark_read,
            ..
        } => {
            let filter = if approvals {
                person::InboxViewFilter::Approvals
            } else if threads {
                person::InboxViewFilter::Threads
            } else if commissions {
                person::InboxViewFilter::Commissions
            } else {
                person::InboxViewFilter::All
            };
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let text = runtime(false)?.block_on(inbox(
                &paths, committee, filter, all, mark_read, locale, verbose,
            ))?;
            output.print(&text);
            Ok(())
        }
        Cmd::Ask {
            work,
            note,
            to,
            text,
            committee,
            wait,
            json,
        } => {
            let kind = if work {
                SayKind::Request
            } else if note {
                SayKind::Note
            } else {
                SayKind::Question
            };
            speak_new(kind, to, text, committee, wait, json, output)
        }
        Cmd::Tell {
            to,
            text,
            committee,
            json,
        } => speak_new(SayKind::Note, to, text, committee, None, json, output),
        Cmd::Request {
            to,
            text,
            committee,
            wait,
            json,
        } => speak_new(SayKind::Request, to, text, committee, wait, json, output),
        Cmd::Reply {
            thread,
            text,
            committee,
            json,
        } => {
            let paths = Paths::from_env()?;
            let text = message_text(text)?;
            runtime(false)?.block_on(async {
                let caller = ipc::caller_session(&paths.socket()).await?;
                let committee =
                    committee_here(committee.or_else(|| caller.as_ref()?.committee.clone()))
                        .await?;
                let (posted, locale) = speak::reply_as(
                    &paths.socket(),
                    caller.as_ref(),
                    committee,
                    Seq(thread),
                    text,
                )
                .await?;
                if json {
                    print_json(&posted)
                } else {
                    let mut text = speak::render_replied(Seq(thread), &posted, locale);
                    if !verbose {
                        let aliases: Option<KnownAliases> =
                            daemon_call(&paths, &Request::Aliases).await.ok();
                        text = senate_core::alias::display_mentions(
                            &text,
                            aliases.as_ref(),
                            Some(&posted.committee),
                        );
                    }
                    output.print(&text);
                    Ok(())
                }
            })
        }
        Cmd::Spawn(args) => run_spawn(args, output),
        Cmd::Attach {
            machine,
            senator,
            session,
            read_only,
        } => {
            let paths = Paths::from_env()?;
            if let Some(machine) = machine {
                use remote_cli::AttachSelector;
                let target = if let Some(written) = senator {
                    session_role::resolve(&paths, &written, Some(&machine))?
                        .map_or(AttachSelector::Name(written), |holder| {
                            AttachSelector::Role(holder.candidates)
                        })
                } else {
                    AttachSelector::Name(session.context("remote attach needs a session name")?)
                };
                return runtime(false)?
                    .block_on(remote_cli::attach(&paths, &machine, target, read_only));
            }
            let (target, label) = match (session, senator) {
                (Some(session_id), _) => (ipc::AttachTarget::Session { session_id }, None),
                (None, Some(name)) => {
                    let target = match session_role::resolve(&paths, &name, None)? {
                        Some(holder) => ipc::AttachTarget::Session {
                            session_id: holder
                                .session_id
                                .context("the role has no local hosted session")?,
                        },
                        None => {
                            let senator = pick_alias(name.parse()?).map_err(|error| {
                                if matches!(
                                    error.downcast_ref::<ipc::ClientError>(),
                                    Some(ipc::ClientError::Timeout)
                                ) {
                                    let hint = cli_locale().pick(
                                        "请重试，或用 `senate attach --session <会话 ID>` 直接打开已知会话。",
                                        "Retry, or use `senate attach --session <session-id>` if you know the session ID.",
                                    );
                                    anyhow::anyhow!("{}\n  {hint}", describe_error(&error))
                                } else {
                                    error
                                }
                            })?;
                            ipc::AttachTarget::Senator { senator }
                        }
                    };
                    (target, Some(name))
                }
                (None, None) => match pick_attach_session()? {
                    Some(target) => (target, None),
                    None => return Ok(()),
                },
            };
            runtime(false)?.block_on(attach_target(&paths, target, label, read_only))
        }
        Cmd::SessionHost {
            id,
            runtime: harness,
            cwd,
            session_id,
            program,
            resume,
            codex_remote,
            codex_lease,
            name,
            model,
            effort,
            acp,
            prompt_quiet_ms,
        } => {
            let paths = Paths::from_env()?;
            // Codex's speed goes to its app-server from the daemon; the
            // terminal host passes only command-line settings.
            let acp = acp
                .map(|json| serde_json::from_str(&json))
                .transpose()
                .context("--acp is not an ACP launch")?
                .unwrap_or_default();
            let model = crate::ipc::HostedModel::new(model, effort, None).with_acp(acp);
            let prompt_quiet = prompt_quiet_ms
                .map_or(crate::host::prompt::QUIET, std::time::Duration::from_millis);
            runtime(false)?.block_on(crate::host::run(
                &paths,
                &id,
                harness,
                &cwd,
                &crate::host::SessionCommand {
                    session_id: &session_id,
                    program: &program,
                    resume,
                    codex_remote: codex_remote.as_deref(),
                    codex_lease: codex_lease.as_deref(),
                    name: name.as_deref(),
                    model: &model,
                    prompt_quiet,
                    // Told to this process in its environment, by whoever
                    // started it.
                    test_owner: None,
                },
            ))
        }
        Cmd::SessionCodexBackend { id, program, cwd } => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(crate::host::codex_backend::supervise(
                &paths, &id, &program, &cwd,
            ))
        }
        Cmd::TerminalHost {
            id,
            rows,
            cols,
            cwd,
            command,
        } => {
            let paths = Paths::from_env()?;
            runtime(false)?.block_on(crate::host::scratch::run(
                &paths,
                &id,
                &crate::host::scratch::Program {
                    argv: &command,
                    cwd: &cwd,
                    rows,
                    cols,
                },
            ))
        }
        Cmd::Mcp {
            runtime: flag,
            agy,
            acp_session,
        } => {
            init_logging("senate_bridge=warn");
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let (harness, selector) = match RuntimeFlag::chosen(flag, false, agy) {
                Some(Runtime::Agy) => (Runtime::Agy, SessionSelector::default()),
                Some(Runtime::Codex) => (Runtime::Codex, SessionSelector::default()),
                _ => {
                    if let Some(session_id) = acp_session {
                        anyhow::ensure!(
                            Runtime::Acp.native_id(&session_id).is_some(),
                            "invalid ACP session key"
                        );
                        (
                            Runtime::Acp,
                            SessionSelector {
                                session_id: Some(session_id),
                                claude_pid: None,
                            },
                        )
                    } else {
                        (Runtime::Claude, mcp::selector_from_env())
                    }
                }
            };
            runtime(false)?.block_on(mcp::serve_stdio(paths.socket(), selector, locale, harness))
        }
        Cmd::CodexSmoke {
            thread,
            text,
            listen,
        } => {
            let paths = Paths::from_env()?;
            let mut config =
                codex::CodexConfig::load(&paths.config()).map_err(anyhow::Error::msg)?;
            if listen.is_some() {
                config.listen = listen;
            }
            let transport = config.transport().map_err(anyhow::Error::msg)?;
            runtime(false)?.block_on(codex_smoke(&transport, &thread, text.as_deref()))
        }
        Cmd::Alias {
            senator,
            alias,
            committee,
        } => {
            let paths = Paths::from_env()?;
            let alias: SenatorName = runtime(false)?.block_on(daemon_call(
                &paths,
                &Request::SetAlias {
                    senator,
                    alias,
                    committee,
                },
            ))?;
            println!("{alias}");
            Ok(())
        }
        Cmd::Status {
            scope,
            full_ids,
            all,
        } => {
            let paths = Paths::from_env()?;
            let (view, committee) = runtime(false)?.block_on(async {
                let scope = scope.resolve(&paths).await?;
                let mut view = status::collect_for(&paths, scope.as_ref()).await?;
                if !all {
                    view.retain_active();
                }
                Ok::<_, anyhow::Error>((view, scope))
            })?;
            let now = chrono::Utc::now();
            let full_ids = full_ids || verbose;
            let text = match (verbose, terminal) {
                (true, Some(terminal)) => {
                    status::render_terminal(&view, now, full_ids, committee.as_ref(), terminal)
                }
                (true, None) => status::render_scope(&view, now, full_ids, committee.as_ref()),
                // Piped, the everyday view is the terminal's without colour.
                (false, _) => status::render_brief(
                    &view,
                    now,
                    full_ids,
                    committee.as_ref(),
                    terminal.unwrap_or(Terminal::new(100, false)),
                ),
            };
            print!("{text}");
            if !view.hosted.is_empty() {
                println!(
                    "{}",
                    view.locale.pick(
                        "提示：运行 `senate watch` 实时查看托管会话。",
                        "Tip: run `senate watch` for a live view of hosted sessions."
                    )
                );
            }
            if let Some(notice) = view.person_guard_advisory {
                println!("{notice}");
            }
            if let Some(note) = crate::remote::experimental_notice(&paths) {
                println!("{note}");
            }
            if let Some(line) = crate::remote::authority::latest_history(&paths) {
                println!("{line}");
            }
            Ok(())
        }
        Cmd::Debug {
            command:
                DebugCmd::Receipt {
                    seq,
                    committee,
                    json,
                },
        } => {
            let paths = Paths::from_env()?;
            let reply: ipc::EventReceipt = runtime(false)?.block_on(async {
                let committee = committee_here(committee).await?;
                daemon_call(
                    &paths,
                    &Request::Receipt {
                        committee,
                        seq: Seq(seq),
                    },
                )
                .await
            })?;
            if json {
                return print_json(&reply);
            }
            output.print(&reply.render(BridgeConfig::locale_at(&paths.config())));
            Ok(())
        }
        Cmd::Debug {
            command:
                DebugCmd::Push {
                    socket,
                    token,
                    text,
                },
        } => {
            let token = token
                .or_else(|| std::env::var("CLAUDE_CODE_MESSAGING_TOKEN").ok())
                .filter(|t| !t.is_empty())
                .context("no token: pass --token or set CLAUDE_CODE_MESSAGING_TOKEN")?;
            let options = inbox::PushOptions {
                timeout: Duration::from_secs(5),
                linger: Duration::from_secs(2),
            };
            let reply =
                runtime(false)?.block_on(inbox::push(&socket, Some(&token), &text, &options))?;
            println!(
                "pushed {} chars to {}",
                text.chars().count(),
                socket.display()
            );
            match reply {
                Some(r) => println!("socket replied: {r}"),
                None => println!("socket sent nothing back"),
            }
            Ok(())
        }
    }
}

/// `senate session …`: this machine's hosted sessions.
/// A replacement starts a session, waits for it to connect, and stops
/// another: longer than one host request.
const REPLACE_TIMEOUT: Duration = Duration::from_secs(300);

fn run_spawn(args: SpawnArgs, output: Output) -> anyhow::Result<()> {
    let SpawnArgs {
        worktree,
        base,
        branch,
        attempt_id,
        runtime: harness,
        profile,
        committee,
        alias,
        duty,
        chair,
        secretary,
        dir,
        prompt,
        prompt_file,
        model,
        acp,
        attach,
    } = args;
    if harness.is_none() && profile.is_none() {
        let profiles = Paths::from_env()
            .ok()
            .and_then(|paths| BridgeConfig::load_unchecked(&paths.config()).ok())
            .map(|config| config.profiles.into_keys().collect::<Vec<_>>())
            .unwrap_or_default();
        anyhow::bail!("{}", no_runtime(&profiles, cli_locale()));
    }
    if attach {
        require_attach_terminal()?;
    }
    let prompt = match prompt_file {
        Some(path) => Some(
            std::fs::read_to_string(&path)
                .with_context(|| format!("read the prompt file {}", path.display()))?,
        ),
        None => prompt,
    };
    if prompt.as_deref().is_some_and(|p| p.trim().is_empty()) {
        anyhow::bail!("the prompt is empty");
    }
    if duty.as_deref().is_some_and(|d| d.trim().is_empty()) {
        anyhow::bail!("the duty is empty");
    }
    let dir = std::path::absolute(dir)?;
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    let caller = match rt.block_on(ipc::caller_session(&paths.socket())) {
        Ok(caller) => caller,
        Err(ipc::ClientError::Connect { .. }) => None,
        Err(error) => return Err(error.into()),
    };
    let committee = rt.block_on(spawn_committee(
        committee.or_else(|| caller.as_ref()?.committee.clone()),
        &dir,
    ))?;
    let (runtime, profile) = match profile {
        Some(name) => (
            None,
            Some(ipc::SpawnProfile {
                name,
                runtime: harness,
            }),
        ),
        None => (harness, None),
    };
    launch(
        &Request::Spawn {
            attempt_id: Some(attempt_id.unwrap_or_else(ipc::new_spawn_attempt_id)),
            runtime,
            profile,
            committee,
            chair,
            secretary,
            alias,
            duty,
            cwd: ipc::SpawnDirectory::new(dir, worktree, base, branch, cli_locale())
                .map_err(anyhow::Error::msg)?,
            session: caller.map(|c| c.selector()).unwrap_or_default(),
            prompt,
            model: crate::ipc::HostedModel::from(model).with_acp(acp.into()),
        },
        output,
        attach,
    )
}

fn run_session(command: SessionCmd, output: Output) -> anyhow::Result<()> {
    match command {
        SessionCmd::Start(args) => run_spawn(*args, output),
        SessionCmd::Profiles => {
            let paths = Paths::from_env()?;
            let config = BridgeConfig::load_unchecked(&paths.config())?;
            if config.profiles.is_empty() {
                println!("No launch profiles configured.");
                // The how-to goes to stderr: stdout stays as scripts read it.
                eprintln!(
                    "{}",
                    profiles_example(&paths.config(), BridgeConfig::locale_at(&paths.config()))
                );
            }
            for (name, profile) in config.profiles {
                println!(
                    "{name}\t{}\t{}\t{}\t{}\t{}",
                    crate::session::Runtime::from(profile.runtime).as_str(),
                    profile.model.model.as_deref().unwrap_or("default"),
                    profile.model.effort.as_deref().unwrap_or("default"),
                    profile.model.speed.as_deref().unwrap_or("default"),
                    profile.note
                );
            }
            Ok(())
        }
        SessionCmd::Cleanup(args) => cli_cleanup::run(args, output),
        SessionCmd::Acp {
            launch,
            list_agents,
            session,
            resume,
        } => {
            if list_agents {
                for (name, command, found) in crate::acp::presets::detect() {
                    let place = found.map_or_else(
                        || "not on PATH".to_owned(),
                        |path| path.display().to_string(),
                    );
                    println!("{name:<10} {:<28} {place}", command.join(" "));
                }
                return Ok(());
            }
            let paths = Paths::from_env()?;
            runtime(true)?.block_on(crate::acp::run(
                &paths,
                &std::env::current_dir()?,
                crate::acp::Options {
                    launch: launch.into(),
                    session,
                    resume,
                },
            ))
        }
        SessionCmd::History { committee, search } => cli_history::history(committee, search),
        SessionCmd::Show { session } => cli_history::show(&session),
        SessionCmd::List {
            all,
            machine,
            all_machines,
        } => {
            let paths = Paths::from_env()?;
            if let Some(machine) = machine {
                return runtime(false)?.block_on(remote_cli::print_machine(&paths, &machine, all));
            }
            if all_machines {
                println!("local:");
            }
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let local: anyhow::Result<crate::ipc::SessionsReply> =
                rt.block_on(daemon_call(&paths, &Request::Sessions));
            match local {
                Ok(mut reply) => {
                    if !all {
                        reply.rows.retain(ipc::SessionRow::is_active);
                    }
                    println!(
                        "{}",
                        crate::sessions::render_with_ids(
                            &reply,
                            chrono::Utc::now(),
                            locale,
                            output.verbose
                        )
                    );
                }
                Err(error) if all_machines => println!("  unreachable: {error}"),
                Err(error) => return Err(error),
            }
            if all_machines {
                rt.block_on(remote_cli::print_all(&paths, all));
            }
            Ok(())
        }
        SessionCmd::Watch(WatchArgs {
            all,
            machine,
            committee,
        }) => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let bound = rt
                .block_on(binding::committee_here(
                    &paths,
                    None,
                    &Settings::load(&paths.config()),
                ))
                .ok();
            let bound = bound
                .filter(|bound| committee.is_empty() || committee.contains(bound))
                .or_else(|| committee.first().cloned());
            if let Some(machine) = machine {
                return rt.block_on(remote_cli::watch(
                    &paths,
                    machine,
                    all,
                    committee,
                    bound,
                    output.verbose,
                ));
            }
            rt.block_on(crate::host::view::watch_all(&paths, all, bound, || {
                let paths = paths.clone();
                let committee = committee.clone();
                Box::pin(async move {
                    hosted_sessions(&paths, &committee, output.verbose, locale).await
                })
            }))
        }
        SessionCmd::Stop {
            cleanup_worktree,
            names,
            idle,
            all,
            force,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let selector = if all {
                crate::sessions::StopSelector::All
            } else if idle {
                crate::sessions::StopSelector::Idle
            } else {
                let names = resolve_session_roles(&paths, names)?;
                crate::sessions::StopSelector::Named(names)
            };
            runtime(false)?.block_on(stop_sessions(
                &paths,
                &selector,
                cleanup_worktree,
                force,
                locale,
            ))
        }
        SessionCmd::Pause {
            which,
            force,
            dry_run,
            timeout,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let Some(selector) = pause_selector(which, false)? else {
                return Ok(());
            };
            runtime(false)?.block_on(pause_sessions(
                &paths, &selector, force, dry_run, timeout, locale,
            ))
        }
        SessionCmd::Restart {
            names,
            all_outdated,
            force,
            dry_run,
        } => {
            let paths = Paths::from_env()?;
            let names = resolve_session_roles(&paths, names)?;
            runtime(false)?.block_on(restart_hosts(&paths, names, all_outdated, force, dry_run))
        }
        SessionCmd::Authorize { session_id } => {
            use std::io::IsTerminal as _;

            let paths = Paths::from_env()?;
            runtime(false)?.block_on(async {
                let candidate: Option<ipc::NativeAuthorityDetails> = daemon_call(
                    &paths,
                    &Request::NativeAuthorityCandidate {
                        session_id: session_id.clone(),
                    },
                )
                .await?;
                let Some(candidate) = candidate else {
                    anyhow::bail!("No live process is waiting for authorization for this session");
                };
                anyhow::ensure!(
                    std::io::stdin().is_terminal(),
                    "Confirm this candidate from an interactive terminal on the hosting Mac"
                );
                eprintln!("Native seat {session_id:?}, PID {}", candidate.pid);
                eprintln!("  Executable  {:?}", candidate.executable);
                eprintln!(
                    "  Signing team  {}",
                    candidate.signing_team.as_deref().unwrap_or("none verified")
                );
                eprintln!("  Directory  {:?}", candidate.cwd);
                eprintln!("  Hosted  {}", candidate.hosted);
                eprintln!(
                    "  Started  {}",
                    candidate
                        .started_at
                        .map_or_else(|| "unavailable".into(), |time| time.to_rfc3339())
                );
                eprint!("Authorize this exact candidate? Type yes: ");
                std::io::stderr().flush()?;
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                anyhow::ensure!(input.trim() == "yes", "Authorization declined");
                let accepted: bool = daemon_call(
                    &paths,
                    &Request::AuthorizeNativeAuthority {
                        session_id: session_id.clone(),
                        approval: candidate.approval,
                    },
                )
                .await?;
                anyhow::ensure!(accepted, "The pending process changed before authorization");
                println!(
                    "Authorized session {session_id} for process {}",
                    candidate.pid
                );
                Ok(())
            })
        }
        SessionCmd::Rebind { host, to } => {
            let paths = Paths::from_env()?;
            let host = session_role::resolve(&paths, &host, None)?
                .map_or(host, |holder| holder.primary.to_string());
            let to = match session_role::resolve(&paths, &to, None)? {
                Some(holder) => AliasName::bare(holder.primary),
                None => to.parse()?,
            };
            let reply: ipc::RebindHostReply =
                runtime(false)?.block_on(daemon_call(&paths, &Request::RebindHost { host, to }))?;
            println!(
                "Terminal now follows {} ({})",
                reply.current, reply.session_id
            );
            println!("Undelivered for {}: {}", reply.retired, reply.undelivered);
            for thread in reply.threads {
                println!("  {} #{}", thread.committee, thread.seq);
            }
            Ok(())
        }
        SessionCmd::Resume { which, dry_run } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let Some(selector) = pause_selector(which, true)? else {
                return Ok(());
            };
            runtime(false)?.block_on(resume_sessions(&paths, &selector, dry_run, locale))
        }
        SessionCmd::Restore {
            senator,
            model,
            attach,
        } => {
            if attach {
                require_attach_terminal()?;
            }
            let paths = Paths::from_env()?;
            let senator = session_senator(&paths, &senator)?;
            launch(
                &Request::Restore {
                    senator,
                    session: runtime(false)?.block_on(ipc::caller_selector(&paths.socket()))?,
                    model: model.into(),
                },
                output,
                attach,
            )
        }
        SessionCmd::Replace {
            senator,
            prompt,
            prompt_file,
            model,
            attach,
        } => {
            if attach {
                require_attach_terminal()?;
            }
            let prompt = match prompt_file {
                Some(path) => Some(
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("read the prompt file {}", path.display()))?,
                ),
                None => prompt,
            };
            if prompt.as_deref().is_some_and(|p| p.trim().is_empty()) {
                anyhow::bail!("the prompt is empty");
            }
            let paths = Paths::from_env()?;
            let senator = session_senator(&paths, &senator)?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let reply: crate::ipc::ReplaceReply = runtime(false)?.block_on(ipc::request(
                &paths.socket(),
                &Request::Replace {
                    senator,
                    prompt,
                    model: model.into(),
                },
                Duration::from_secs(1),
                REPLACE_TIMEOUT,
            ))?;
            println!(
                "{}",
                output.text(&crate::sessions::render_replace(&reply, locale))
            );
            if attach {
                use std::io::Write as _;
                std::io::stdout().flush()?;
                return runtime(false)?.block_on(attach_launched(
                    &paths,
                    reply.session_id,
                    &reply.new.to_string(),
                ));
            }
            Ok(())
        }
        SessionCmd::Find { senator } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let senator = pick_alias(senator)?;
            let found: ipc::FindReply =
                runtime(false)?.block_on(daemon_call(&paths, &Request::FindSession { senator }))?;
            println!("{}", render_found(&found, locale));
            Ok(())
        }
        SessionCmd::Approve {
            senator,
            once,
            always,
            deny,
        } => {
            use crate::approvals::Decision;
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let senator = match senator {
                Some(senator) => session_senator(&paths, &senator)?,
                None => {
                    let rows = runtime(false)?
                        .block_on(daemon_call::<ipc::SessionsReply>(
                            &paths,
                            &Request::Sessions,
                        ))?
                        .rows;
                    let (senator, announcement) =
                        the_waiting_prompt(&rows, once || always || deny, locale)
                            .map_err(|message| anyhow::anyhow!(message))?;
                    // Said before the answer is sent, so it is never a surprise.
                    eprintln!("{announcement}");
                    AliasName::bare(senator)
                }
            };
            let decision = if deny {
                Decision::Deny
            } else if always {
                Decision::AllowForSession
            } else {
                Decision::Allow
            };
            let request = Request::ApproveSession { senator, decision };
            let timeout = if announce_authentication(&request) {
                crate::host::REQUEST_TIMEOUT + crate::app_confirmation::LIFETIME
            } else {
                crate::host::REQUEST_TIMEOUT
            };
            let reply: crate::ipc::ApproveSessionReply = runtime(false)?.block_on(ipc::request(
                &paths.socket(),
                &request,
                Duration::from_secs(1),
                timeout,
            ))?;
            let who = senate_core::Address::senator(&reply.senator).in_text();
            let verb = match (decision, locale) {
                (Decision::Allow, senate_core::Locale::En) => "allowed once",
                (Decision::AllowForSession, senate_core::Locale::En) => "always allowed",
                (_, senate_core::Locale::En) => "denied",
                (Decision::Allow, senate_core::Locale::Zh) => "已允许一次",
                (Decision::AllowForSession, senate_core::Locale::Zh) => "已始终允许",
                (_, senate_core::Locale::Zh) => "已拒绝",
            };
            let tool = reply
                .tool
                .as_deref()
                .map(|tool| format!(": {}", crate::host_approval::tool_label(tool)))
                .unwrap_or_default();
            match locale {
                senate_core::Locale::En => println!("{verb} {who}'s prompt{tool}"),
                senate_core::Locale::Zh => println!("{verb} {who} 的权限请求{tool}"),
            }
            if reply.audit_pending {
                eprintln!(
                    "{}",
                    locale.pick(
                        "记录已排队，稍后写入委员会日志。",
                        "The note is queued for the committee log."
                    )
                );
            }
            Ok(())
        }
        SessionCmd::Prune => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let reply: crate::ipc::PruneReply = rt.block_on(ipc::request(
                &paths.socket(),
                &Request::PruneHosts,
                Duration::from_secs(1),
                crate::host::REQUEST_TIMEOUT,
            ))?;
            for id in &reply.stopped {
                println!(
                    "{}",
                    locale.pick(
                        format!("已停止孤立的终端宿主 {id}"),
                        format!("stopped orphaned host {id}"),
                    )
                );
            }
            println!(
                "{}",
                locale.pick(
                    format!(
                        "停止了 {} 个孤立宿主，清理了 {} 个已结束宿主的目录。",
                        reply.stopped.len(),
                        reply.removed.len()
                    ),
                    format!(
                        "Stopped {} orphaned host(s); cleared {} ended host director(ies).",
                        reply.stopped.len(),
                        reply.removed.len()
                    ),
                )
            );
            Ok(())
        }
    }
}

/// `senate senator …`: names, seats and duties.
async fn show_identity(
    paths: &Paths,
    caller: &ipc::CallerSession,
    json: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let identity: ipc::SessionIdentity = daemon_call(
        paths,
        &Request::Whoami {
            session: caller.selector(),
        },
    )
    .await?;
    if json {
        return print_json(&identity);
    }
    println!(
        "{}",
        senate_core::Address::senator(&identity.caller.senator).in_text()
    );
    println!(
        "{}  {}",
        locale.pick("会话", "Session"),
        identity.caller.session_id
    );
    if let Some(alias) = identity.alias {
        println!("{}  {alias}", locale.pick("别名", "Alias"));
    }
    if let Some(c) = identity.caller.committee {
        println!(
            "{}  {c}",
            if identity.member {
                locale.pick("委员", "Member of")
            } else {
                locale.pick("绑定的委员会", "Bound committee")
            }
        );
    }
    if let Some(duty) = identity.duty {
        println!("{}  {duty}", locale.pick("职责", "Duty"));
    }
    for c in identity.chairs {
        println!("{}  {c}", locale.pick("担任主席", "Chair of"));
    }
    if let Some(desk) = identity.desk {
        println!(
            "{}",
            match desk {
                ipc::DeskRole::Speaker => locale.pick("议长", "Speaker"),
                ipc::DeskRole::Secretary =>
                    locale.pick("议长办公桌秘书", "Speaker’s desk secretary"),
            }
        );
    }
    Ok(())
}

fn run_senator(command: SenatorCmd, output: Output) -> anyhow::Result<()> {
    match command {
        SenatorCmd::Me { json } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            runtime(false)?.block_on(async {
                if let Some(caller) = ipc::caller_session(&paths.socket()).await? {
                    show_identity(&paths, &caller, json, locale).await
                } else if json {
                    print_json(&serde_json::Value::Null)
                } else {
                    println!(
                        "{}",
                        locale.pick(
                            "当前终端没有已验证的 Senate 会话。",
                            "This terminal has no verified Senate session."
                        )
                    );
                    Ok(())
                }
            })
        }
        SenatorCmd::A2a(args) => cli_a2a::run(args),
        SenatorCmd::Card(args) => cli_observe::run_card(args),
        SenatorCmd::Observe(args) => cli_observe::run(args),
        SenatorCmd::List { all } => {
            let paths = Paths::from_env()?;
            let roster: Vec<ipc::RosterCommittee> =
                runtime(false)?.block_on(daemon_call(&paths, &Request::Roster))?;
            for committee in roster {
                for member in committee.members.into_iter().filter(|m| all || m.active) {
                    let name = if output.verbose {
                        member.senator.to_string()
                    } else {
                        member.display_name
                    };
                    println!("{}  {name}", committee.committee);
                }
            }
            Ok(())
        }
        SenatorCmd::Chair { senator, committee } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let committee = rt.block_on(committee_here(committee))?;
            let known: KnownAliases = rt.block_on(daemon_call(&paths, &Request::Aliases))?;
            // An alias names its senator on that committee.
            let written = AliasName {
                committee: senator
                    .committee
                    .clone()
                    .or_else(|| Some(committee.clone())),
                alias: senator.alias.clone(),
            };
            let primary = match known.resolve(&written, Some(&committee)) {
                AliasMatch::One(primary) => primary,
                _ => senator.alias.clone(),
            };
            let roster: Vec<ipc::RosterCommittee> =
                rt.block_on(daemon_call(&paths, &Request::Roster))?;
            let before = roster
                .iter()
                .find(|row| row.committee == committee)
                .and_then(|row| row.chair.clone());
            let info: senate_core::api::ChairInfo = rt.block_on(daemon_call(
                &paths,
                &Request::SetChair {
                    session: SessionSelector::default(),
                    committee: Some(committee.clone()),
                    senator: primary,
                },
            ))?;
            let shown = |name: &SenatorName| {
                senate_core::alias::display_name(Some(&known), Some(&committee), name)
            };
            println!(
                "{}",
                render_chair_change(
                    &committee,
                    before.as_ref().map(shown).as_deref(),
                    info.chair.as_ref().map(shown).as_deref(),
                    locale,
                )
            );
            Ok(())
        }
        SenatorCmd::Unalias { alias } => {
            let paths = Paths::from_env()?;
            let rt = runtime(false)?;
            let known: KnownAliases = rt.block_on(daemon_call(&paths, &Request::Aliases))?;
            // What goes: (shown name, primary, committee). An older
            // server's alias is on no committee.
            let target: (String, SenatorName, Option<CommitteeId>) = match &known {
                KnownAliases::Unscoped(map) => match map.get(&alias.alias) {
                    Some(primary) => (alias.alias.to_string(), primary.clone(), None),
                    None => anyhow::bail!("no alias {alias}"),
                },
                KnownAliases::Scoped(table) => {
                    let found: Vec<QualifiedAlias> = match &alias.committee {
                        Some(committee) => table
                            .get(committee, &alias.alias)
                            .map(|primary| QualifiedAlias {
                                committee: committee.clone(),
                                alias: alias.alias.clone(),
                                primary: primary.clone(),
                            })
                            .into_iter()
                            .collect(),
                        None => table.matches(&alias.alias),
                    };
                    let one = match found.as_slice() {
                        [] => anyhow::bail!("no alias {alias}"),
                        [one] => one.clone(),
                        _ => choose_alias(&alias, found)?,
                    };
                    (one.to_string(), one.primary, Some(one.committee))
                }
            };
            let (shown, primary, committee) = target;
            let _: serde_json::Value = rt.block_on(daemon_call(
                &paths,
                &Request::RemoveAlias {
                    primary: primary.clone(),
                    alias: alias.alias.clone(),
                    committee,
                },
            ))?;
            output.print(&format!(
                "removed {shown} -> {}",
                senate_core::Address::senator(&primary).in_text()
            ));
            Ok(())
        }
        SenatorCmd::Alias {
            alias,
            committee,
            session,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            runtime(false)?.block_on(async {
                let session = own_session(&paths, session, locale).await?;
                let committee = session_committee(&paths, &session, committee, locale).await?;
                let line = alias_session(&paths, session, committee, alias, locale).await?;
                output.print(&line);
                Ok(())
            })
        }
        SenatorCmd::Seat(args) => seat(CommitteeSeatAction::Join, args, output),
        SenatorCmd::Unseat(args) => seat(CommitteeSeatAction::Unseat, args, output),
        SenatorCmd::Duty {
            duty,
            committee,
            session,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            runtime(false)?.block_on(async {
                let session = own_session(&paths, session, locale).await?;
                let committee = session_committee(&paths, &session, committee, locale).await?;
                let line = set_duty(&paths, session, committee, duty, locale).await?;
                println!("{line}");
                Ok(())
            })
        }
    }
}

/// `senate senator seat|unseat`.
fn seat(action: CommitteeSeatAction, args: SeatArgs, output: Output) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let request = senate_core::api::SetCommitteeSeat {
        senator: args.senator,
        action,
        id: args.id.unwrap_or_default(),
        acted_by: args.acted_by,
    };
    let reply: senate_core::api::CommitteeSeatInfo = runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::SetCommitteeSeat {
            committee: args.committee,
            request,
        },
    ))?;
    if args.json {
        return print_json(&reply);
    }
    let locale = BridgeConfig::locale_at(&paths.config());
    let seat = senate_core::Address::senator(&reply.senator).in_text();
    match reply.action {
        CommitteeSeatAction::Unseat => output.print(&locale.pick(
            format!("{seat} 已从 {} 除席（seq {}）", reply.committee, reply.seq),
            format!(
                "{seat} unseated from {} (seq {})",
                reply.committee, reply.seq
            ),
        )),
        CommitteeSeatAction::Join => output.print(&locale.pick(
            format!("{seat} 已加入 {}（seq {}）", reply.committee, reply.seq),
            format!("{seat} joined {} (seq {})", reply.committee, reply.seq),
        )),
    }
    Ok(())
}

/// `senate setup …`: this machine's profile, agents and daemon service.
fn run_setup(command: SetupCmd, output: Output) -> anyhow::Result<()> {
    let Output { terminal, verbose } = output;
    if matches!(
        command,
        SetupCmd::Init { .. }
            | SetupCmd::Install { yes: true, .. }
            | SetupCmd::Guard { .. }
            | SetupCmd::Doctor { fix: true, .. }
            | SetupCmd::Clean { yes: true, .. }
    ) {
        require_host_operator()?;
    }
    match command {
        SetupCmd::Update(args) => cli_update::run(args, cli_locale()),
        SetupCmd::Completions { shell } => completion::register(shell),
        SetupCmd::Remote { command } => remote_cli::run(command),
        SetupCmd::Init {
            local,
            person,
            speaker,
            locale,
            listen,
            no_user_presence_auth,
        } => {
            if !local {
                anyhow::bail!(
                    "`senate setup init` writes the local profile only: run `senate setup init --local`. \
                     Under a team Senate, write senate.toml from config/senate.example.toml."
                );
            }
            let paths = Paths::from_env()?;
            let profile = init::LocalProfile {
                person,
                speaker: speaker
                    .map(|s| {
                        let s = if s.contains("::") {
                            s
                        } else {
                            format!("senator::{s}")
                        };
                        s.parse::<senate_core::SenatorId>()
                    })
                    .transpose()
                    .map_err(anyhow::Error::msg)?,
                locale,
                listen,
                user_presence_auth: no_user_presence_auth.then_some(false),
            };
            let path = init::init_local(&paths, &profile)?;
            println!("{}", path.display());
            if let Some(distro) = crate::wsl::distro() {
                let locale = BridgeConfig::locale_at(&paths.config());
                print!("{}", crate::wsl::notes(&distro, locale));
            }
            Ok(())
        }
        SetupCmd::Install {
            codex,
            no_codex,
            codex_home,
            agy,
            no_agy,
            gemini_dir,
            restart,
            yes,
            claude_dir,
            claude_bin,
        } => {
            let exe = std::env::current_exe()
                .and_then(|p| p.canonicalize())
                // The plain path is what hooks and agents' configs name.
                .map(|p| crate::paths::without_verbatim(&p))
                .context("locating this binary")?;
            let choice = |no: bool, yes: bool| {
                if no {
                    install::Choice::No
                } else if yes {
                    install::Choice::Yes
                } else {
                    install::Choice::Auto
                }
            };
            // The report is in the bridge's language; before senate.toml
            // exists, the default.
            let config = Paths::from_env()?.config();
            let locale = BridgeConfig::locale_at(&config);
            let opts = install::InstallOptions::resolve(
                exe,
                claude_dir,
                claude_bin,
                choice(no_codex, codex).including_configured_codex(&config),
                codex_home,
                choice(no_agy, agy),
                gemini_dir,
            )?
            .with_locale(locale);
            let plan = install::plan(&opts)?;
            let apply = yes && !plan.is_noop();
            let mut notes = Vec::new();
            let result =
                runtime(false)?
                    .block_on(plan.setup(&opts, &config, yes, restart, |line| notes.push(line)));
            if result.is_ok() {
                if apply || verbose {
                    print!("{}", install::render(&plan, &opts, yes));
                } else {
                    print!("{}", install::render_brief(&plan, &opts, terminal));
                }
            }
            for line in notes {
                println!("{line}");
            }
            result?;
            println!("{}", completion::install_hint(locale));
            // An upgrade does not reach a service that runs its own copy.
            if let Ok((spec, _)) = service_spec()
                && let Some(senated) = std::env::current_exe().ok().and_then(|exe| {
                    service::locate_senated(&exe, std::env::var_os("PATH").as_deref())
                })
                && let Some(note) = service::upgrade_note(&spec, &senated, locale)
            {
                println!("{note}");
            }
            Ok(())
        }
        SetupCmd::Service { command } => run_service(command, output),
        SetupCmd::Guard { helper, sha256 } => {
            #[cfg(target_os = "linux")]
            return crate::linux_scope::install(helper.as_deref(), &sha256);
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (helper, sha256);
                anyhow::bail!("The cgroup launcher is only used on Linux and WSL");
            }
        }
        SetupCmd::Doctor { json, fix } => run_doctor(json, fix),
        SetupCmd::Clean { yes, delete_logs } => {
            let (paths, settings) = settings_here();
            let report = binding::free(&paths, &settings, yes, delete_logs)?;
            print!(
                "{}",
                if verbose {
                    binding::render_free(&report, settings.locale)
                } else {
                    binding::render_free_brief(&report, settings.locale, terminal)
                }
            );
            Ok(())
        }
    }
}

/// What went wrong and, when the daemon cannot be reached, what to do next.
fn describe_error(error: &anyhow::Error) -> String {
    let client = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ipc::ClientError>());
    let locale = || {
        Paths::from_env()
            .map(|p| BridgeConfig::locale_at(&p.config()))
            .unwrap_or_default()
    };
    match client {
        Some(ipc::ClientError::Connect { path, source })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            let socket = path.display();
            locale().pick(
                format!(
                    "Senate daemon 没有运行（{socket} 上没有监听）。\n  \
                     启动：senated --machine\n  \
                     保持运行：senate setup service install --yes\n  \
                     查看：senate status、senate setup service status"
                ),
                format!(
                    "the Senate daemon is not running (nothing listens on {socket}).\n  \
                     Start it:        senated --machine\n  \
                     Keep it running: senate setup service install --yes\n  \
                     Check:           senate status, senate setup service status"
                ),
            )
        }
        Some(ipc::ClientError::Connect { path, source }) => {
            let socket = path.display();
            locale().pick(
                format!("无法连接 {socket} 上的 Senate daemon：{source}"),
                format!("cannot reach the Senate daemon on {socket}: {source}"),
            )
        }
        Some(ipc::ClientError::Timeout) => locale().pick(
            format!(
                "{error:#}\n  `senate status` 显示 daemon 的状态；`senate setup service status` 给出日志位置。"
            ),
            format!(
                "{error:#}\n  `senate status` shows the daemon's state; `senate setup service status` says where its log is."
            ),
        ),
        _ => format!("{error:#}"),
    }
}

/// Run the `senate` command with the process's arguments. This is all of
/// the command: the `senate-bridge` and `senate` packages both install a
/// binary that only calls it.
pub fn main() -> ExitCode {
    completion::complete();
    crate::update::remove_aside_beside_self();
    let terminal = Terminal::stdout();
    let cli = cli_help::parse(terminal);
    let command = cli.command.unwrap_or(Cmd::Status {
        scope: DisplayScope {
            global: false,
            committee: None,
        },
        full_ids: false,
        all: false,
    });
    if let Cmd::Hook {
        event,
        runtime,
        codex,
        agy,
    } = command
    {
        run_hook(event, RuntimeFlag::chosen(runtime, codex, agy));
        return ExitCode::SUCCESS;
    }
    let output = Output {
        terminal,
        verbose: cli.verbose,
    };
    match run(command, output) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("senate: {}", describe_error(&e));
            ExitCode::FAILURE
        }
    }
}

async fn own_session(
    paths: &Paths,
    explicit: Option<String>,
    locale: Locale,
) -> anyhow::Result<SessionSelector> {
    if let Some(caller) = ipc::caller_session(&paths.socket()).await? {
        anyhow::ensure!(
            explicit.as_ref().is_none_or(|id| id == &caller.session_id),
            "{}",
            locale.pick("只能使用自己的会话。", "Use your own session.")
        );
        return Ok(caller.selector());
    }
    let id = explicit.context(locale.pick(
        "请用 --session 指定完整的会话 ID。",
        "Specify the full session ID with --session.",
    ))?;
    Ok(SessionSelector {
        session_id: Some(id),
        claude_pid: None,
    })
}

/// The coding session `senate` runs in: `explicit`, or the one its
/// environment names (`CODEX_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`).
fn calling_session(explicit: Option<String>, locale: Locale) -> anyhow::Result<SessionSelector> {
    match explicit {
        Some(id) => Ok(SessionSelector {
            session_id: Some(id),
            claude_pid: None,
        }),
        None => session_from_env().ok_or_else(|| {
            anyhow::anyhow!(
                "{}",
                locale.pick(
                    "请用 --session 指定完整的会话 ID。",
                    "Specify the full session ID with --session."
                )
            )
        }),
    }
}

/// The coding session this process runs inside, when its environment
/// names exactly one (`CODEX_THREAD_ID` or `CLAUDE_CODE_SESSION_ID`).
fn session_from_env() -> Option<SessionSelector> {
    let env_id = |key| std::env::var(key).ok().filter(|id: &String| !id.is_empty());
    let id = match (env_id("CODEX_THREAD_ID"), env_id("CLAUDE_CODE_SESSION_ID")) {
        (Some(id), None) | (None, Some(id)) => id,
        _ => return None,
    };
    Some(SessionSelector {
        session_id: Some(id),
        claude_pid: None,
    })
}

/// `committee`, else the one `session` is on now.
async fn session_committee(
    paths: &Paths,
    session: &SessionSelector,
    committee: Option<CommitteeId>,
    locale: Locale,
) -> anyhow::Result<CommitteeId> {
    if let Some(committee) = committee {
        return Ok(committee);
    }
    daemon_call::<ipc::BoundReply>(
        paths,
        &Request::Bound {
            session: session.clone(),
        },
    )
    .await?
    .committee
    .ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                "请用 --committee 指定这个会话所在的委员会。",
                "Specify the session's committee with --committee."
            )
        )
    })
}

/// Gives `session` the alias `alias` on `committee` through the daemon,
/// and says so.
async fn alias_session(
    paths: &Paths,
    session: SessionSelector,
    committee: CommitteeId,
    alias: SenatorName,
    locale: Locale,
) -> anyhow::Result<String> {
    let reply: ipc::JoinReply = daemon_call(
        paths,
        &Request::JoinAs {
            session,
            committee,
            senator: alias.clone(),
        },
    )
    .await?;
    anyhow::ensure!(
        reply.alias.as_ref() == Some(&alias),
        "{}",
        locale.pick(
            "daemon 未确认此别名。",
            "The daemon did not confirm the alias."
        )
    );
    Ok(format!(
        "{} -> {} ({})",
        senate_core::Address::senator(&alias).in_text(),
        senate_core::Address::senator(&reply.agent).in_text(),
        reply.committee
    ))
}

/// Sets `session`'s duty on `committee` through the daemon, and says so.
async fn set_duty(
    paths: &Paths,
    session: SessionSelector,
    committee: CommitteeId,
    duty: String,
    locale: Locale,
) -> anyhow::Result<String> {
    let cleared = senate_core::duty::normalize(&duty).is_empty();
    let posted: ipc::Posted = daemon_call(
        paths,
        &Request::Duty {
            session,
            duty,
            senator: None,
            committee: Some(committee),
            as_person: false,
            id: Some(senate_core::EventId::new()),
        },
    )
    .await?;
    let (c, seq) = (&posted.committee, posted.seq);
    Ok(match (locale, cleared) {
        (Locale::Zh, false) => format!("已在 {c} 上设置职责（seq {seq}）。"),
        (Locale::Zh, true) => format!("已在 {c} 上清除职责（seq {seq}）。"),
        (Locale::En, false) => format!("Set the duty on {c} (seq {seq})."),
        (Locale::En, true) => format!("Cleared the duty on {c} (seq {seq})."),
    })
}

#[cfg(test)]
#[test]
fn a_list_without_a_terminal_names_the_command_and_the_sessions() {
    use crate::ipc::HostState;
    use crate::sessions::tests::row;
    let rows = [
        row("claude-1", Some("reviewer"), HostState::Running),
        row("codex-2", Some("builder"), HostState::Running),
    ];
    let en = picker_refusal("senate session resume", &rows, true, Locale::En);
    assert!(
        en.contains("`senate session resume reviewer` (or --all)")
            && en.contains("To choose from: reviewer, builder.")
            && !en.contains("attach"),
        "{en}"
    );
    let attach = picker_refusal("senate attach", &rows, false, Locale::En);
    assert!(
        attach.contains("`senate attach reviewer`.") && !attach.contains("--all"),
        "{attach}"
    );
    let zh = picker_refusal("senate session pause", &rows, true, Locale::Zh);
    assert!(
        zh.contains("`senate session pause reviewer`（或 --all）"),
        "{zh}"
    );
}

#[cfg(test)]
#[test]
fn a_spawn_without_a_runtime_names_the_runtimes_and_profiles() {
    let none = no_runtime(&[], Locale::En);
    assert!(
        none.contains("`senate spawn claude` (or codex, agy)")
            && none.contains("none is configured yet"),
        "{none}"
    );
    let some = no_runtime(&["review".to_owned(), "fast".to_owned()], Locale::En);
    assert!(
        some.ends_with("or `senate spawn --profile review`. Launch profiles: review, fast."),
        "{some}"
    );
    let zh = no_runtime(&["review".to_owned()], Locale::Zh);
    assert!(zh.contains("`senate spawn --profile review`"), "{zh}");
}

#[cfg(test)]
#[test]
fn no_profiles_shows_one_to_copy_and_where() {
    let text = profiles_example(
        std::path::Path::new("/home/a/.senate/senate.toml"),
        Locale::En,
    );
    assert!(
        text.starts_with("Add one to /home/a/.senate/senate.toml"),
        "{text}"
    );
    assert!(
        text.contains("[profiles.review]\nruntime = \"codex\""),
        "{text}"
    );
    assert!(text.contains("`senate spawn --profile review`"), "{text}");
    // The daemon reads the file at each use.
    assert!(text.ends_with("the daemon needs no restart."), "{text}");
    // What it shows parses as a profile.
    let toml = text.split("\n\n").nth(1).unwrap();
    let parsed: toml::Table = toml.parse().unwrap();
    assert_eq!(
        parsed["profiles"]["review"]["runtime"].as_str(),
        Some("codex")
    );
}

#[cfg(test)]
#[test]
fn approve_without_a_name_takes_only_the_one_waiting_prompt_and_says_so() {
    use crate::ipc::{HostState, HostedPrompt};
    use crate::sessions::tests::row;
    let asking = |name: &str, alias: &str, screen: bool| {
        let mut row = row(name, Some(alias), HostState::Running);
        row.prompt = Some(HostedPrompt {
            notice_id: None,
            tool: Some("Bash".into()),
            since: chrono::Utc::now(),
            screen,
        });
        row
    };
    let quiet = row("codex-9", Some("quiet"), HostState::Running);
    let one = [asking("claude-1", "reviewer", false), quiet.clone()];
    let (senator, said) = the_waiting_prompt(&one, true, Locale::En).unwrap();
    assert_eq!(senator.as_str(), "claude-1");
    assert!(said.starts_with("Answering reviewer's prompt: "), "{said}");
    // The answer is never assumed when the session is.
    let refused = the_waiting_prompt(&one, false, Locale::En).unwrap_err();
    assert!(
        refused.contains("give the answer: `senate session approve --once`"),
        "{refused}"
    );
    // A choice only seen on the screen is not one approve can answer.
    let screen = [asking("claude-1", "reviewer", true), quiet.clone()];
    assert!(
        the_waiting_prompt(&screen, true, Locale::En)
            .unwrap_err()
            .starts_with("No hosted session")
    );
    let two = [
        asking("claude-1", "reviewer", false),
        asking("claude-2", "builder", false),
    ];
    let listed = the_waiting_prompt(&two, true, Locale::En).unwrap_err();
    assert!(
        listed.starts_with("2 sessions have a prompt waiting") && listed.contains("\n  builder  "),
        "{listed}"
    );
}

#[cfg(test)]
#[test]
fn the_picker_names_sessions_as_the_list_does() {
    use crate::ipc::HostState;
    use crate::sessions::tests::row;
    let named = row("claude-1", Some("reviewer"), HostState::Running);
    let unnamed = row(
        "claude-5bde5f64-db8f-4881-bd49-7c2dd8107ed3",
        None,
        HostState::Stopped,
    );
    let choices = session_choices(&[named.clone(), unnamed.clone()], Locale::En);
    assert_eq!(choices[0].label, named.display_name(false));
    assert_eq!(choices[0].label, "reviewer");
    assert!(
        choices[0].detail.starts_with("refund-v2 · codex · running"),
        "{:?}",
        choices[0]
    );
    assert_eq!(choices[1].label, "claude-5bde5f64");
    assert!(choices[1].dim);
    assert_eq!(choices[1].primary, unnamed.primary);
}

#[cfg(test)]
#[test]
fn a_chair_change_says_who_chaired_before_and_who_now() {
    let ibot = CommitteeId::new("ibot").unwrap();
    assert_eq!(
        render_chair_change(&ibot, Some("codex1"), Some("main"), Locale::En),
        "Chair of ibot: codex1 → main (codex1 remains a member; \
         `senate senator unseat codex1 --committee ibot` removes it)."
    );
    assert_eq!(
        render_chair_change(&ibot, None, Some("main"), Locale::En),
        "Chair of ibot: (none) → main."
    );
    assert_eq!(
        render_chair_change(&ibot, Some("main"), Some("main"), Locale::En),
        "main already chairs ibot."
    );
    assert!(render_chair_change(&ibot, Some("a"), Some("b"), Locale::Zh).contains("a → b"));
}

#[cfg(test)]
#[test]
fn archiving_lists_what_it_hides_and_names_what_must_stop_first() {
    let plan = |committee: &str, sessions: Vec<(&str, bool)>| ArchivePlan {
        committee: CommitteeId::new(committee).unwrap(),
        members: vec!["claude1".into()],
        pending: 2,
        sessions: sessions
            .into_iter()
            .map(|(n, r)| (n.to_owned(), r))
            .collect(),
    };
    let quiet = [
        plan("api-test", vec![("api-test::claude1", false)]),
        plan("sim-relay", vec![]),
    ];
    let text = render_archive_plan(&quiet, Locale::En);
    assert!(
        text.starts_with("api-test\n  members: claude1\n  open threads: 2\n"),
        "{text}"
    );
    assert!(
        text.contains("stopped hosted sessions (their records stay): api-test::claude1"),
        "{text}"
    );
    assert!(text.contains("sim-relay\n"), "{text}");
    assert_eq!(archive_blockers(&quiet, Locale::En), None);
    let busy = [plan("api-test", vec![("api-test::claude1", true)])];
    assert_eq!(
        archive_blockers(&busy, Locale::En).unwrap(),
        "Hosted sessions are still running on them; stop them first: `senate session stop api-test::claude1`."
    );
    let info = |archived, seq| senate_core::api::CommitteeArchiveInfo {
        committee: CommitteeId::new("api-test").unwrap(),
        archived,
        seq,
    };
    assert_eq!(
        render_archived(&info(true, Some(Seq(9))), Locale::En),
        "archived api-test (seq 9)"
    );
    assert_eq!(
        render_archived(&info(false, None), Locale::En),
        "api-test was not archived"
    );
}

#[cfg(test)]
#[test]
fn an_attach_held_elsewhere_says_where_and_what_to_do() {
    assert_eq!(
        attached_elsewhere("alpha::main", Some("/dev/ttys012"), Some(18), Locale::En),
        "alpha::main is already attached in another terminal (ttys012, last typed 18s ago); \
         that terminal now rings and shows \"Senate: this terminal\" in its title. Detach it there \
         with Ctrl-], or watch it here with `senate attach alpha::main --read-only`."
    );
    assert!(
        attached_elsewhere("alpha::main", None, None, Locale::En)
            .starts_with("alpha::main is already attached in another terminal; ")
    );
    assert!(
        attached_elsewhere("alpha::main", Some("/dev/ttys3"), None, Locale::Zh)
            .contains("alpha::main 已经在另一个终端里打开（ttys3）")
    );
}

#[cfg(test)]
#[test]
fn find_says_which_terminal_rings_or_that_none_holds_it() {
    let found = |attached, tty: Option<&str>| ipc::FindReply {
        name: "senate::main".into(),
        attached,
        tty: tty.map(str::to_owned),
    };
    assert_eq!(
        render_found(&found(true, Some("/dev/ttys012")), Locale::En),
        "senate::main is attached in ttys012: that terminal now rings and shows \"Senate: this terminal\" in its title."
    );
    assert_eq!(
        render_found(&found(false, None), Locale::En),
        "senate::main is not attached in any terminal; `senate attach senate::main` opens it here."
    );
}

#[cfg(test)]
#[test]
fn cli_only_announces_authentication_for_speaker_level_commands() {
    let committee = CommitteeId::new("senate").unwrap();
    let senator: SenatorName = "codex-1".parse().unwrap();
    let bare = AliasName::bare(senator.clone());
    let prompt_free = [
        Request::Attach {
            senator: bare.clone(),
        },
        Request::OpenViewer {
            host: EventId::new(),
            writable: true,
            attempt_id: None,
        },
        Request::Stop {
            session: SessionSelector::default(),
            senator: bare.clone(),
            cleanup_worktree: false,
            force: false,
        },
        Request::Restore {
            session: SessionSelector::default(),
            senator: bare.clone(),
            model: ipc::HostedModel::default(),
        },
        Request::Replace {
            senator: bare.clone(),
            prompt: None,
            model: ipc::HostedModel::default(),
        },
        Request::Pause {
            senator: bare.clone(),
            force: false,
            timeout_secs: None,
        },
        Request::Resume {
            senator: bare.clone(),
        },
        Request::RestartHost {
            senator: bare.clone(),
            host: EventId::new(),
            force: false,
        },
        Request::PruneHosts,
        Request::SessionForget {
            session_id: "s-1".into(),
        },
        Request::RebindHost {
            host: EventId::new().to_string(),
            to: bare.clone(),
        },
        Request::SetAlias {
            senator: bare.clone(),
            alias: "main".parse().unwrap(),
            committee: Some(committee.clone()),
        },
        Request::RemoveAlias {
            primary: senator.clone(),
            alias: "main".parse().unwrap(),
            committee: Some(committee.clone()),
        },
        Request::SetCommitteeSeat {
            committee: committee.clone(),
            request: senate_core::api::SetCommitteeSeat {
                senator: senator.clone(),
                action: senate_core::CommitteeSeatAction::Unseat,
                id: Default::default(),
                acted_by: None,
            },
        },
        Request::SetCard {
            session: SessionSelector::default(),
            target: ipc::CardTarget::Own,
            document: "{}".into(),
        },
        Request::DeskWorker {
            command: senate_core::worker::Admin::Revoke { id: EventId::new() },
        },
        Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Revoke {
                id: "grant-1".into(),
            },
        },
        Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Withdraw {
                committee: committee.clone(),
                seq: Seq(1),
            },
        },
        Request::Secretaries {
            session: SessionSelector::default(),
            action: ipc::SecretaryOp::Remove,
            for_: None,
            secretary: Some(senator.clone()),
            expires_at: None,
        },
    ];
    for request in &prompt_free {
        assert!(
            !will_prompt_authentication(request),
            "CLI must not print authentication notice for {request:?}"
        );
    }

    let speaker_level = [
        Request::EnsureSecretary,
        Request::SetChair {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            senator: senator.clone(),
        },
        Request::Spawn {
            attempt_id: None,
            session: SessionSelector::default(),
            runtime: Some(ipc::HostedRuntime::Claude),
            profile: None,
            committee: committee.clone(),
            chair: true,
            secretary: false,
            alias: None,
            duty: None,
            cwd: PathBuf::from("/tmp").into(),
            prompt: None,
            model: ipc::HostedModel::default(),
        },
        Request::ArchiveCommittee {
            committee,
            archived: true,
            id: None,
        },
        Request::ApproveSession {
            senator: bare,
            decision: crate::approvals::Decision::Allow,
        },
    ];
    for request in &speaker_level {
        assert_eq!(
            will_prompt_authentication(request),
            cfg!(target_os = "macos"),
            "CLI authentication notice mismatch for {request:?}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("senate.toml");
    std::fs::write(&cfg, "[security]\nuser_presence_auth = false\n").unwrap();
    for request in &speaker_level {
        assert!(
            !will_prompt_authentication_at(Some(&cfg), request),
            "CLI must not print Touch ID prompt when user_presence_auth = false for {request:?}"
        );
    }
}

#[test]
fn setup_init_parses_no_user_presence_auth_flag() {
    use clap::Parser as _;
    let cli = Cli::try_parse_from([
        "senate",
        "setup",
        "init",
        "--local",
        "--person",
        "alice",
        "--no-user-presence-auth",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Cmd::Setup {
            command: Some(SetupCmd::Init {
                local: true,
                no_user_presence_auth: true,
                ..
            }),
            ..
        })
    ));
}

#[cfg(test)]
#[test]
fn inbox_supports_unified_filters_and_close_subcommand() {
    let parsed = Cli::try_parse_from(["senate", "inbox"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(Cmd::Inbox {
            action: None,
            approvals: false,
            threads: false,
            commissions: false,
            all: false,
            ..
        })
    ));

    let approvals = Cli::try_parse_from(["senate", "inbox", "--approvals"]).unwrap();
    assert!(matches!(
        approvals.command,
        Some(Cmd::Inbox {
            approvals: true,
            threads: false,
            commissions: false,
            ..
        })
    ));

    let threads = Cli::try_parse_from(["senate", "inbox", "--threads"]).unwrap();
    assert!(matches!(
        threads.command,
        Some(Cmd::Inbox {
            approvals: false,
            threads: true,
            commissions: false,
            ..
        })
    ));

    let commissions = Cli::try_parse_from(["senate", "inbox", "--commissions"]).unwrap();
    assert!(matches!(
        commissions.command,
        Some(Cmd::Inbox {
            approvals: false,
            threads: false,
            commissions: true,
            ..
        })
    ));

    // Filter flags are mutually exclusive and conflict with --follow.
    assert!(Cli::try_parse_from(["senate", "inbox", "--approvals", "--threads"]).is_err());
    assert!(Cli::try_parse_from(["senate", "inbox", "--commissions", "--follow"]).is_err());

    let close =
        Cli::try_parse_from(["senate", "inbox", "close", "42", "--committee", "payments"]).unwrap();
    assert!(matches!(
        close.command,
        Some(Cmd::Inbox {
            action: Some(InboxCmd::Close {
                thread: 42,
                committee: Some(_),
                ..
            }),
            ..
        })
    ));

    let archive_alias = Cli::try_parse_from(["senate", "inbox", "archive", "99"]).unwrap();
    assert!(matches!(
        archive_alias.command,
        Some(Cmd::Inbox {
            action: Some(InboxCmd::Close { thread: 99, .. }),
            ..
        })
    ));
}
