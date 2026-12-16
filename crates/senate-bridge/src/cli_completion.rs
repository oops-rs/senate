//! Shell registration and per-invocation candidates from the same Clap tree.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use clap::{CommandFactory as _, ValueEnum as _};
use clap_complete::{
    CompleteEnv,
    engine::CompletionCandidate,
    env::{Bash, EnvCompleter, Fish, Zsh},
};
use senate_core::alias::KnownAliases;
use senate_core::{CommitteeId, Locale};

use super::Cli;
use crate::Paths;
use crate::config::LaunchProfile;
use crate::doctor::Check;
use crate::ipc::{self, HostedRuntime, Request, SessionsReply};

const ENV: &str = "SENATE_COMPLETE";
const BUDGET: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, clap::ValueEnum)]
pub(super) enum Shell {
    Zsh,
    Bash,
    Fish,
}

impl Shell {
    fn current() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("SHELL")?);
        Self::from_str(path.file_name()?.to_str()?, false).ok()
    }

    fn adapter(self) -> &'static dyn EnvCompleter {
        match self {
            Self::Zsh => &Zsh,
            Self::Bash => &Bash,
            Self::Fish => &Fish,
        }
    }

    fn enable(self) -> &'static str {
        match self {
            Self::Zsh => {
                "autoload -Uz compinit && compinit && source <(senate setup completions zsh)"
            }
            Self::Bash => r#"eval "$(senate setup completions bash)""#,
            Self::Fish => "senate setup completions fish | source",
        }
    }

    fn startup_files(self) -> Vec<PathBuf> {
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        match self {
            Self::Zsh => vec![
                std::env::var_os("ZDOTDIR")
                    .map_or(home, PathBuf::from)
                    .join(".zshrc"),
            ],
            Self::Bash => [".bashrc", ".bash_profile", ".bash_login", ".profile"]
                .into_iter()
                .map(|f| home.join(f))
                .collect(),
            Self::Fish => {
                let fish = std::env::var_os("XDG_CONFIG_HOME")
                    .filter(|value| !value.is_empty())
                    .map_or_else(|| home.join(".config"), PathBuf::from)
                    .join("fish");
                vec![
                    fish.join("config.fish"),
                    fish.join("completions/senate.fish"),
                ]
            }
        }
    }
}

pub(super) fn complete() {
    let Some(name) = std::env::var_os(ENV) else {
        return;
    };
    let Some(shell) = name.to_str().and_then(|s| Shell::from_str(s, false).ok()) else {
        // Preserve clap_complete's other shells and its disabled values.
        CompleteEnv::with_factory(Cli::command)
            .var(ENV)
            .bin("senate")
            .completer("senate")
            .complete();
        return;
    };
    let words: Vec<_> = std::env::args_os()
        .skip_while(|w| w != "--")
        .skip(1)
        .collect();
    if words.is_empty() {
        let _ = register(shell);
    } else {
        let index = match shell {
            Shell::Fish => words.len() - 1,
            _ => std::env::var("_CLAP_COMPLETE_INDEX")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
        };
        if index > 0 && index <= words.len() {
            // Rewrite only committed words. An unfinished command or text
            // after the cursor must never select a different command tree.
            let prefix = &words[..index];
            let mut args = super::cli_legacy::completion_prefix(prefix);
            let index = args.len();
            let _ = PREFIX.set(args.clone());
            let current = words.get(prefix.len()).cloned().unwrap_or_default();
            args.push(current.clone());
            let here = std::env::current_dir().ok();
            if let Ok(mut rows) =
                clap_complete::engine::complete(&mut Cli::command(), args, index, here.as_deref())
            {
                // clap_complete groups a command and its visible aliases by
                // this ID. When an alias sorts first (archive before close),
                // keep the canonical spelling discoverable as well.
                let canonical: Vec<_> = rows
                    .iter()
                    .filter_map(|row| {
                        let name = row.get_id()?.strip_prefix("command::")?;
                        (row.get_value() != name && name.starts_with(current.to_str()?))
                            .then(|| CompletionCandidate::new(name).help(row.get_help().cloned()))
                    })
                    .collect();
                rows.extend(canonical);
                let rows = prioritize_committee_scopes(rows, &current.to_string_lossy());
                let _ = write_candidates(shell, rows, &mut std::io::stdout().lock());
            }
        }
    }
    std::process::exit(0);
}

// One shell invocation completes one word in a fresh process.
static PREFIX: OnceLock<Vec<OsString>> = OnceLock::new();
static DEADLINE: OnceLock<Instant> = OnceLock::new();

fn write_candidates(
    shell: Shell,
    rows: Vec<CompletionCandidate>,
    out: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let sep = std::env::var("_CLAP_IFS").unwrap_or_else(|_| "\n".into());
    let mut seen = std::collections::HashSet::new();
    let unique = rows.iter().filter(|row| {
        let value = row.get_value();
        !value.to_string_lossy().chars().any(char::is_control) && seen.insert(value)
    });
    for (i, row) in unique.enumerate() {
        let value = row.get_value().to_string_lossy();
        if i > 0 && !matches!(shell, Shell::Fish) {
            write!(out, "{sep}")?;
        }
        let help = row.get_help().map(|h| h.to_string());
        let help = help
            .as_deref()
            .and_then(|s| s.lines().next())
            .map(crate::terminal::printable);
        match shell {
            Shell::Bash => write!(out, "{value}")?,
            Shell::Fish => {
                write!(out, "{value}")?;
                if let Some(help) = help {
                    write!(out, "\t{help}")?;
                }
                writeln!(out)?;
            }
            Shell::Zsh => {
                write!(out, "{}", value.replace('\\', "\\\\").replace(':', "\\:"))?;
                if let Some(help) = help {
                    write!(out, ":{}", help.replace('\\', "\\\\"))?;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn register(shell: Shell) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    if matches!(shell, Shell::Bash) {
        stdout.write_all(include_bytes!("cli_completion.bash"))?;
    } else if matches!(shell, Shell::Zsh) {
        stdout.write_all(include_bytes!("cli_completion.zsh"))?;
    } else if matches!(shell, Shell::Fish) {
        // Fish appends a rule each time `complete` is called. Guard only
        // our registration so sourcing it preserves user-defined rules.
        writeln!(stdout, "if not set -q __senate_completion_registered")?;
        shell
            .adapter()
            .write_registration(ENV, "senate", "senate", "senate", &mut stdout)?;
        writeln!(stdout, "set -g __senate_completion_registered 1\nend")?;
    } else {
        shell
            .adapter()
            .write_registration(ENV, "senate", "senate", "senate", &mut stdout)?;
    }
    stdout.flush()?;
    Ok(())
}

pub(super) fn install_hint(locale: Locale) -> String {
    match Shell::current() {
        Some(shell) => locale.pick(
            format!("Shell 补全：{}", shell.enable()),
            format!("Shell completion — {}", shell.enable()),
        ),
        None => locale.pick(
            "Shell 补全请运行 senate setup completions <zsh|bash|fish>。".into(),
            "Shell completion — senate setup completions <zsh|bash|fish>".into(),
        ),
    }
}

pub(super) fn doctor(locale: Locale) -> Option<Check> {
    let shell = Shell::current()?;
    let name = shell.adapter().name();
    let script = format!("senate setup completions {name}");
    let direct = format!("{ENV}={name} senate");
    for path in shell.startup_files() {
        if !path.is_file() {
            continue;
        }
        if let Ok(contents) = std::fs::read_to_string(&path)
            && contents.lines().any(|line| {
                let line = line.trim();
                !line.starts_with('#')
                    && (line.contains(&script)
                        || line.contains(&direct)
                        || line.contains(&format!("{ENV}=\"{name}\"")))
            })
        {
            return Some(Check::ok(
                "setup.completions",
                locale.pick(
                    format!("{name} 补全配置位于 {}", path.display()),
                    format!("{name} completion registration found in {}", path.display()),
                ),
            ));
        }
    }
    Some(Check::warn(
        "setup.completions",
        locale.pick(
            format!("未找到 {name} 的 Senate 补全配置"),
            format!("no Senate completion registration found for {name}"),
        ),
        Some(shell.enable()),
    ))
}

pub(super) fn request<T: serde::de::DeserializeOwned>(request: &Request) -> Option<T> {
    let deadline = *DEADLINE.get_or_init(|| Instant::now() + BUDGET);
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let paths = Paths::from_env().ok()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let reply = rt.block_on(async {
        tokio::time::timeout_at(
            deadline.into(),
            ipc::request(&paths.socket(), request, remaining, remaining),
        )
        .await
        .ok()?
        .ok()
    });
    // A timed-out IPC proof may still be running on a blocking worker.
    // The one-shot completion process must not wait for it at shutdown.
    rt.shutdown_background();
    reply
}

fn prioritize_committee_scopes(
    rows: Vec<CompletionCandidate>,
    current: &str,
) -> Vec<CompletionCandidate> {
    if let Some((scope, _)) = current.split_once("::") {
        let prefix = format!("{scope}::");
        return rows
            .into_iter()
            .filter(|row| {
                let value = row.get_value().to_string_lossy();
                value
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.is_empty())
            })
            .collect();
    }

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for row in &rows {
        let value = row.get_value().to_string_lossy();
        if let Some((committee, member)) = value.split_once("::")
            && !committee.is_empty()
            && !member.is_empty()
            && committee != "senator"
            && committee.starts_with(current)
        {
            *counts.entry(committee.to_owned()).or_insert(0) += 1;
        }
    }
    if counts.is_empty() {
        return rows;
    }

    let mut out = Vec::with_capacity(counts.len() + rows.len());
    for (committee, count) in counts {
        out.push(
            CompletionCandidate::new(format!("{committee}::"))
                .help(Some(format!("committee ({count})").into())),
        );
    }
    out.extend(rows);
    out
}

fn candidates(values: impl IntoIterator<Item = String>) -> Vec<CompletionCandidate> {
    values.into_iter().map(CompletionCandidate::new).collect()
}

pub(super) fn sessions() -> Vec<CompletionCandidate> {
    let roles = request::<Vec<String>>(&Request::SessionRoleNames).unwrap_or_default();
    hosted_candidates(roles)
}

pub(super) fn hosted_names() -> Vec<CompletionCandidate> {
    hosted_candidates(Vec::new())
}

fn hosted_candidates(roles: Vec<String>) -> Vec<CompletionCandidate> {
    let has_secretary = roles.iter().any(|role| role == "secretary");
    let reply = request::<SessionsReply>(&Request::Sessions).unwrap_or_default();
    let mut values = BTreeMap::new();
    for row in reply.rows {
        let help = format!("{} · {}", row.runtime.as_str(), row.state.as_str());
        for name in std::iter::once(&row.primary).chain(&row.alias) {
            values.insert(name.to_string(), help.clone());
            if let Some(committee) = &row.committee {
                values.insert(format!("{committee}::{name}"), help.clone());
            }
        }
        if has_secretary && let Some(committee) = row.committee {
            values.insert(format!("{committee}::secretary"), "Senate secretary".into());
        }
    }
    values.extend(roles.into_iter().map(|role| (role, "hosted role".into())));
    described(values)
}

fn described(values: impl IntoIterator<Item = (String, String)>) -> Vec<CompletionCandidate> {
    values
        .into_iter()
        .map(|(value, help)| CompletionCandidate::new(value).help(Some(help.into())))
        .collect()
}

pub(super) fn session_ids() -> Vec<CompletionCandidate> {
    let reply = request::<SessionsReply>(&Request::Sessions).unwrap_or_default();
    described(
        reply
            .rows
            .into_iter()
            .map(|r| (r.session_id, r.primary.to_string()))
            .chain(
                reply
                    .local_rows
                    .into_iter()
                    .map(|r| (r.session_id, r.primary.to_string())),
            ),
    )
}

pub(super) fn aliases() -> Vec<CompletionCandidate> {
    match request(&Request::Aliases) {
        Some(KnownAliases::Scoped(table)) => described(table.iter().flat_map(|a| {
            let help = a.primary.to_string();
            [(a.to_string(), help.clone()), (a.alias.to_string(), help)]
        })),
        Some(KnownAliases::Unscoped(table)) => described(
            table
                .into_iter()
                .map(|(a, p)| (a.to_string(), p.to_string())),
        ),
        None => Vec::new(),
    }
}

fn roster() -> Vec<ipc::RosterCommittee> {
    request(&Request::Roster).unwrap_or_default()
}

pub(super) fn senators() -> Vec<CompletionCandidate> {
    let mut names = BTreeMap::new();
    for row in roster() {
        for member in row.members {
            let primary = member.senator.to_string();
            names.insert(primary.clone(), row.committee.to_string());
            names.insert(format!("senator::{primary}"), row.committee.to_string());
        }
    }
    described(names)
}

pub(super) fn seat_names() -> Vec<CompletionCandidate> {
    let mut names = senators();
    names.extend(
        aliases()
            .into_iter()
            .filter(|a| !a.get_value().to_string_lossy().contains("::")),
    );
    names
}

pub(super) fn members() -> Vec<CompletionCandidate> {
    let mut names = aliases();
    for row in roster() {
        for member in row.members {
            names.push(CompletionCandidate::new(member.senator.to_string()));
            names.push(CompletionCandidate::new(format!(
                "{}::{}",
                row.committee, member.senator
            )));
        }
    }
    names
}

pub(super) fn recipients() -> Vec<CompletionCandidate> {
    let mut values = BTreeMap::from([
        ("speaker".to_string(), "Speaker".to_string()),
        ("chair".to_string(), "committee chair".to_string()),
        ("*".to_string(), "any available agent".to_string()),
    ]);
    for row in roster() {
        let committee = row.committee;
        if row.chair.is_some() {
            values.insert(format!("{committee}::chair"), "committee chair".into());
        }
        values.insert(format!("{committee}::speaker"), "Speaker".into());
        for member in row.members {
            let primary = member.senator.to_string();
            values.insert(primary.clone(), committee.to_string());
            values.insert(format!("senator::{primary}"), committee.to_string());
            values.insert(format!("{committee}::{primary}"), committee.to_string());
        }
    }
    let mut names = described(values);
    names.extend(aliases());
    names
}

pub(super) fn archived() -> Vec<CompletionCandidate> {
    candidates(
        request::<Vec<CommitteeId>>(&Request::ArchivedCommittees)
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.to_string()),
    )
}

pub(super) fn conferences() -> Vec<CompletionCandidate> {
    conference_candidates(false)
}

pub(super) fn open_conferences() -> Vec<CompletionCandidate> {
    conference_candidates(true)
}

fn conference_candidates(open_only: bool) -> Vec<CompletionCandidate> {
    let Some(list) = request::<senate_core::ConferenceList>(&Request::Conference(
        ipc::ConferenceRequest::List {
            session: super::session_from_env().unwrap_or_default(),
        },
    )) else {
        return Vec::new();
    };
    described(
        list.conferences
            .into_iter()
            .filter(|c| !open_only || c.state != senate_core::ConferenceState::Adjourned)
            .map(|c| (c.id.to_string(), c.topic)),
    )
}

fn named_committee() -> Option<CommitteeId> {
    prefix_option::<CommitteeId>("committee").or_else(|| {
        use crate::{binding::Settings, follow, git_read, session};
        let cwd = std::env::current_dir().ok()?;
        match git_read::read(&cwd) {
            git_read::Answer::Repository(repo) => {
                let paths = Paths::from_env().ok()?;
                let convention = Settings::load(&paths.config()).convention();
                // Never rotate branch slots on Tab or offer seqs from a
                // different branch's still-visible committee file.
                let marker = repo.toplevel.join(session::SENATE_DIR).join(follow::MARKER);
                let current = match std::fs::read(marker) {
                    Ok(bytes) => follow::checkpoint_marker_matches(&bytes, repo.branch.as_deref()),
                    Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                };
                let file = current
                    .then(|| {
                        std::fs::read_to_string(repo.toplevel.join(session::COMMITTEE_FILE)).ok()
                    })
                    .flatten();
                session::infer_committee(
                    repo.branch.as_deref(),
                    file.as_deref(),
                    convention.as_ref(),
                )
                .map(|(committee, _)| committee)
            }
            git_read::Answer::NotARepository => cwd
                .ancestors()
                .find_map(|dir| std::fs::read_to_string(dir.join(session::COMMITTEE_FILE)).ok())
                .as_deref()
                .and_then(session::committee_from_file),
            git_read::Answer::Uncertain => None,
        }
    })
}

pub(super) fn forward_targets() -> Vec<CompletionCandidate> {
    let mut targets = recipients();
    targets.extend(committees().into_iter().map(|committee| {
        let mut name = committee.get_value().to_os_string();
        name.push("::chair");
        CompletionCandidate::new(name)
    }));
    targets
}

pub(super) fn threads() -> Vec<CompletionCandidate> {
    named_committee().map_or_else(Vec::new, threads_on)
}

pub(super) fn threads_on(committee: CommitteeId) -> Vec<CompletionCandidate> {
    let page = request::<ipc::CommitteeThreadPage>(&Request::CommitteeThreads {
        committee,
        include_archived: false,
        limit: Some(50),
        cursor: None,
    });
    described(
        page.into_iter()
            .flat_map(|p| p.rows)
            .map(|r| (r.root.0.to_string(), r.title)),
    )
}

pub(super) fn memory_points() -> Vec<CompletionCandidate> {
    let memory = request::<ipc::MemoryReply>(&Request::Memory {
        session: super::session_from_env().unwrap_or_default(),
        committee: named_committee(),
        query: String::new(),
        limit: Some(50),
        all: false,
    });
    described(
        memory
            .into_iter()
            .flat_map(|m| m.points)
            .map(|h| (h.point.seq.0.to_string(), h.point.text)),
    )
}

pub(super) fn models() -> Vec<CompletionCandidate> {
    let runtime = prefix_matches().as_ref().and_then(effort_runtime);
    let profiles = launch_profiles()
        .values()
        .filter_map(|p| Some((p.model.model.clone()?, p.runtime)));
    let rows = request::<SessionsReply>(&Request::Sessions).unwrap_or_default();
    let used = rows.rows.into_iter().filter_map(|r| {
        Some((
            r.model.model?,
            HostedRuntime::from_str(r.runtime.as_str(), false).ok()?,
        ))
    });
    described(
        profiles
            .chain(used)
            .filter(|(_, r)| runtime.is_none_or(|target| target == *r))
            .filter_map(|(name, r)| Some((name, r.to_possible_value()?.get_name().into()))),
    )
}

fn launch_profiles() -> &'static BTreeMap<String, LaunchProfile> {
    static PROFILES: OnceLock<BTreeMap<String, LaunchProfile>> = OnceLock::new();
    PROFILES.get_or_init(|| request(&Request::Profiles).unwrap_or_default())
}

pub(super) fn prefix_option<T: Clone + Send + Sync + 'static>(name: &str) -> Option<T> {
    let args = prefix_matches()?;
    let mut action = &args;
    while let Some((_, sub)) = action.subcommand() {
        action = sub;
    }
    action.try_get_one::<T>(name).ok().flatten().cloned()
}

pub(super) fn context() -> Vec<CompletionCandidate> {
    history_choices(true)
}

pub(super) fn history() -> Vec<CompletionCandidate> {
    history_choices(false)
}

fn history_choices(context: bool) -> Vec<CompletionCandidate> {
    let mut roles = request::<Vec<String>>(&Request::SessionRoleNames).unwrap_or_default();
    if context {
        roles.retain(|role| role.ends_with("::chair"));
        roles.push("chair".to_owned());
        let sessions = request::<SessionsReply>(&Request::Sessions).unwrap_or_default();
        for (committee, alias) in sessions
            .rows
            .into_iter()
            .map(|s| (s.committee, s.alias))
            .chain(
                sessions
                    .local_rows
                    .into_iter()
                    .map(|s| (s.committee, s.alias)),
            )
        {
            if let Some(alias) = alias {
                roles.push(alias.to_string());
                if let Some(c) = committee {
                    roles.push(format!("{c}::{alias}"));
                }
            }
        }
    }
    let rows = request::<ipc::SessionHistoryReply>(&Request::SessionHistory {
        committee: None,
        before: None,
        limit: Some(100),
    })
    .map_or_else(Vec::new, |reply| reply.rows);
    candidates(
        rows.into_iter()
            .flat_map(|row| {
                let label = super::cli_history::label(&row);
                [label, row.session_id]
            })
            .chain(roles),
    )
}

fn directory_rows() -> Vec<senate_core::api::DirectoryCommittee> {
    request::<senate_core::api::DirectoryReply>(&Request::Directory {
        session: Default::default(),
        query: None,
        committee: None,
    })
    .map(|r| r.committees)
    .unwrap_or_default()
}

pub(super) fn directory_committees() -> Vec<CompletionCandidate> {
    candidates(directory_rows().into_iter().map(|c| c.id.to_string()))
}

pub(super) fn directory() -> Vec<CompletionCandidate> {
    let mut names = BTreeMap::new();
    for row in directory_rows() {
        let id = row.id.to_string();
        names.insert(id.clone(), String::new());
        for member in row.members {
            names.insert(member.address.to_string(), id.clone());
            if let Some(alias) = member.alias {
                names.insert(alias.to_string(), id.clone());
            }
        }
    }
    described(names)
}

pub(super) fn joints() -> Vec<CompletionCandidate> {
    let rows =
        request::<Vec<senate_core::joint::JointInfo>>(&Request::Joint(ipc::JointRequest::List {
            session: Default::default(),
        }))
        .unwrap_or_default();
    candidates(
        rows.into_iter()
            .filter(|j| j.joint.dissolved_at.is_none())
            .map(|j| j.joint.mandate.name.to_string()),
    )
}

pub(super) fn committees() -> Vec<CompletionCandidate> {
    let Some(rows) = request::<Vec<ipc::RosterCommittee>>(&Request::Roster) else {
        return Vec::new();
    };
    candidates(rows.into_iter().map(|row| row.committee.to_string()))
}

pub(super) fn base_refs() -> Vec<CompletionCandidate> {
    let prefix = PREFIX.get().map(Vec::as_slice).unwrap_or_default();
    let dir = prefix
        .windows(2)
        .find(|pair| pair[0] == "--dir")
        .map(|pair| PathBuf::from(&pair[1]))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut values = vec!["HEAD".to_owned()];
    if let Ok(output) = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ])
        .output()
        && output.status.success()
    {
        values.extend(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_owned),
        );
    }
    candidates(values)
}

fn trigger_config() -> senate_core::trigger::Config {
    Paths::from_env()
        .ok()
        .and_then(|p| std::fs::read_to_string(p.config()).ok())
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

pub(super) fn schedules() -> Vec<CompletionCandidate> {
    candidates(
        trigger_config()
            .schedules
            .into_iter()
            .map(|s| s.target.name),
    )
}

pub(super) fn webhooks() -> Vec<CompletionCandidate> {
    candidates(trigger_config().webhooks.into_iter().map(|w| w.target.name))
}

pub(super) fn profiles() -> Vec<CompletionCandidate> {
    described(
        launch_profiles()
            .iter()
            .map(|(name, profile)| (name.clone(), profile.note.clone())),
    )
}

pub(super) fn acp_agents() -> Vec<CompletionCandidate> {
    described(
        crate::acp::presets::PRESETS
            .iter()
            .map(|(name, cmd)| (name.to_string(), cmd.join(" "))),
    )
}

pub(super) fn permission_modes() -> Vec<CompletionCandidate> {
    candidates(
        agentamer::acp::PermissionMode::ALL
            .into_iter()
            .map(|mode| mode.to_string()),
    )
}

pub(super) fn efforts() -> Vec<CompletionCandidate> {
    let args = prefix_matches();
    let runtime = args.as_ref().and_then(effort_runtime);
    // The unqualified union is useful before a runtime is chosen. Once
    // chosen, use exactly the runtime's own validated choices.
    let values = runtime.map_or_else(
        || {
            let mut union = Vec::new();
            for runtime in HostedRuntime::value_variants() {
                for &effort in runtime.efforts() {
                    if !union.contains(&effort) {
                        union.push(effort);
                    }
                }
            }
            union
        },
        |runtime| runtime.efforts().to_vec(),
    );
    candidates(values.into_iter().map(str::to_owned))
}

/// The speeds Codex documents today. Codex judges the value, so any other
/// one it adds can still be typed.
pub(super) fn speeds() -> Vec<CompletionCandidate> {
    candidates(
        ["fast", "ultrafast", "flex", "default"]
            .into_iter()
            .map(str::to_owned),
    )
}

fn prefix_matches() -> Option<clap::ArgMatches> {
    Cli::command()
        .ignore_errors(true)
        .try_get_matches_from(PREFIX.get()?)
        .ok()
}

fn effort_runtime(args: &clap::ArgMatches) -> Option<HostedRuntime> {
    if let Some(spawn) = args.subcommand_matches("spawn") {
        return spawn
            .get_one::<HostedRuntime>("runtime")
            .copied()
            .or_else(|| {
                let profile = spawn.get_one::<String>("profile")?;
                launch_profiles().get(profile).map(|p| p.runtime)
            });
    }
    let (verb, action) = args.subcommand_matches("session")?.subcommand()?;
    if !matches!(verb, "restore" | "replace") {
        return None;
    }
    let name: senate_core::alias::AliasName = action.get_one::<String>("senator")?.parse().ok()?;
    let rows = request::<SessionsReply>(&Request::Sessions)?.rows;
    let mut matches = rows.iter().filter(|row| {
        (row.primary == name.alias || row.alias.as_ref() == Some(&name.alias))
            && name
                .committee
                .as_ref()
                .is_none_or(|committee| row.committee.as_ref() == Some(committee))
    });
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    HostedRuntime::from_str(first.runtime.as_str(), false).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapters_delimit_descriptions_and_deduplicate_literal_values() {
        let rows = || {
            described([
                ("webway::chair".into(), "role: chair\nsecond line".into()),
                ("webway::chair".into(), "duplicate".into()),
            ])
        };
        for (shell, expected) in [
            (Shell::Bash, "webway::chair"),
            (Shell::Zsh, r"webway\:\:chair:role: chair"),
            (Shell::Fish, "webway::chair\trole: chair\n"),
        ] {
            let mut output = Vec::new();
            write_candidates(shell, rows(), &mut output).expect("writing to a vector");
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn committee_prefixes_sort_before_full_senator_names_and_scope_filters_members() {
        let rows = || {
            described([
                ("commons-knowledge".into(), "codex · running".into()),
                (
                    "commons-remote-knowledge::commons-knowledge".into(),
                    "codex · running".into(),
                ),
                ("commons::chair".into(), "hosted role".into()),
                ("commons::dial-client".into(), "agy · stopped".into()),
                ("senator::alice".into(), "commons".into()),
            ])
        };

        // Before `::`: matching committee prefixes appear first, never `senator::`.
        let before = prioritize_committee_scopes(rows(), "com");
        let values: Vec<String> = before
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            values,
            [
                "commons::",
                "commons-remote-knowledge::",
                "commons-knowledge",
                "commons-remote-knowledge::commons-knowledge",
                "commons::chair",
                "commons::dial-client",
                "senator::alice",
            ]
        );

        // After `commons::`: only senators inside `commons::` remain.
        let scoped = prioritize_committee_scopes(rows(), "commons::");
        let scoped_values: Vec<String> = scoped
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect();
        assert_eq!(scoped_values, ["commons::chair", "commons::dial-client"]);
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;
    #[test]
    fn watch_flags_complete() {
        let head = vec!["senate", "watch"];
        let index = head.len();
        let mut words: Vec<_> = head.into_iter().map(OsString::from).collect();
        words.push("--".into());
        let opts =
            clap_complete::engine::complete(&mut Cli::command(), words, index, None).unwrap();
        for flag in ["--all", "--committee", "--machine"] {
            assert!(opts.iter().any(|o| o.get_value() == flag));
        }
    }
}
