use anyhow::{Context, ensure};
use clap::Subcommand;
use clap_complete::engine::CompletionCandidate;
use std::io::{self, IsTerminal};
use std::net::SocketAddr;

use crate::BridgeConfig;
use crate::host::{self, view::Session};
use crate::ipc::Request;
use crate::paths::Paths;
use crate::remote::{self, Client, Row};
use senate_core::{Locale, Name, SenatorName};

#[derive(Subcommand)]
pub(super) enum Command {
    /// Show remote status / 查看远程状态
    Status,
    /// Enable remote access / 启用远程访问
    Enable {
        /// Local IP:port / 本机 IP 和端口
        #[arg(long)]
        listen: Option<SocketAddr>,
    },
    /// Replace the Senate password / 更换 Senate 密码
    Password {
        /// Generate a replacement / 生成新密码
        #[arg(long, required = true)]
        new: bool,
    },
    /// Disable access and remove all devices / 停用并移除全部设备
    Disable,
    #[command(hide = true)]
    Pair {
        /// Obsolete options / 已停用的选项
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        legacy: Vec<String>,
    },
    /// Join as a CLI client / 作为命令行客户端加入
    Connect {
        /// Local profile name / 本地配置名
        machine: Name,
        /// Host or host:port / 主机或主机加端口
        #[arg(long)]
        at: String,
    },
    /// List devices / 列出设备
    #[command(visible_alias = "list")]
    Devices,
    /// Remove by name or ID / 按名称或 ID 移除
    Revoke {
        /// Device name or ID / 设备名称或 ID
        device: String,
    },
    /// Choose where this machine keeps its remote TLS private keys, for new
    /// keys and the existing ones, which move with the same keys: no new
    /// pin, no re-pairing. Without a store, show where they are.
    KeyStore {
        /// `file`: unencrypted private files under the Senate home's
        /// `remote` directory, readable by your user. `keychain`: the
        /// macOS login Keychain (the default on macOS).
        store: Option<KeyStoreArg>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum KeyStoreArg {
    File,
    Keychain,
}

impl From<KeyStoreArg> for remote::KeyStore {
    fn from(store: KeyStoreArg) -> Self {
        match store {
            KeyStoreArg::File => Self::File,
            KeyStoreArg::Keychain => Self::Keychain,
        }
    }
}

pub(super) fn complete_machines() -> Vec<CompletionCandidate> {
    Paths::from_env().map_or_else(
        |_| Vec::new(),
        |paths| {
            remote::names(&paths)
                .into_iter()
                .map(|name| CompletionCandidate::new(name.to_string()))
                .collect()
        },
    )
}

fn needs_host_operator(command: &Command) -> bool {
    matches!(
        command,
        Command::Enable { .. } | Command::Password { .. } | Command::KeyStore { store: Some(_) }
    )
}

fn configured_presence(path: &std::path::Path) -> bool {
    #[derive(serde::Deserialize)]
    struct Config {
        #[serde(default)]
        security: crate::config::SecurityConfig,
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok())
        .is_none_or(|c| c.security.user_presence_auth_enabled())
}

async fn presence_auth(paths: &Paths) -> anyhow::Result<bool> {
    use crate::ipc::{ClientError, request};
    use std::time::Duration;
    let result = request::<bool>(
        &paths.socket(),
        &Request::RemoteControl {
            command: remote::Control::PresenceAuth,
        },
        Duration::from_secs(1),
        Duration::from_secs(5),
    )
    .await;
    match result {
        Err(ClientError::Connect { source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(configured_presence(&paths.config()))
        }
        other => Ok(other?),
    }
}

fn publicly_routable(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (a == 100 && (64..128).contains(&b)))
        }
        std::net::IpAddr::V6(ip) => {
            !(ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local())
        }
    }
}

fn choose(paths: &Paths, locale: Locale) -> anyhow::Result<SocketAddr> {
    let choices = remote::listen_choices(paths)?;
    if let [(_, at)] = choices.as_slice() {
        return Ok(*at);
    }
    for (index, (name, at)) in choices.iter().enumerate() {
        eprintln!(
            "{}. {name}  senate setup remote enable --listen {at}",
            index + 1
        );
    }
    ensure!(
        !choices.is_empty() && io::stdin().is_terminal(),
        "{}",
        locale.pick(
            "请用 --listen IP:PORT 指定地址。",
            "Specify an address with --listen IP:PORT."
        )
    );
    eprintln!("{}", locale.pick("请选择序号", "Choose a number"));
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let index = answer.trim().parse::<usize>()?;
    Ok(choices
        .get(index.wrapping_sub(1))
        .context(locale.pick("无效选项", "Invalid choice"))?
        .1)
}

pub(super) fn join_error(error: anyhow::Error, locale: Locale) -> anyhow::Error {
    use remote::JoinError;
    let Some(reason) = error.downcast_ref::<JoinError>() else {
        return error;
    };
    let message = match reason {
        JoinError::InvalidPassword => locale.pick(
            "密码格式有误，未发送加入请求。",
            "Invalid password format. No join request was sent.",
        ).to_owned(),
        JoinError::Refused => locale.pick(
            "加入失败，密码可能有误或已更换。请在控制面运行 senate setup remote password --new。",
            "Join refused. The password may be wrong or replaced. Run senate setup remote password --new on the control plane.",
        ).to_owned(),
        JoinError::HostTooOld => locale.pick(
            "请先在控制面更新 Senate。",
            "Update Senate on the control plane first.",
        ).to_owned(),
        JoinError::Unreachable {address} => locale.pick(
            format!("无法连接 {address}。"),
            format!("Could not reach {address}."),
        ),
        JoinError::InvalidDeviceName => locale.pick("设备名称无效。","Invalid device name.").to_owned(),
        JoinError::Failed {message} => locale.pick("无法完成安全连接。".to_owned(),message.clone()),
    };
    anyhow::Error::msg(message)
}

pub(super) fn password(locale: Locale) -> anyhow::Result<String> {
    remote::read_password(locale)
}
fn show_password(password: String, locale: Locale) {
    println!(
        "{}",
        locale.pick(
            "仅显示一次，请保存到密码管理器。",
            "Shown once. Save it in your password app."
        )
    );
    println!("{password}");
}

pub(super) fn run(command: Command) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = super::runtime(false)?;
    let can_show = matches!(command, Command::Enable { .. } | Command::Password { .. })
        && io::stdout().is_terminal()
        && rt
            .block_on(crate::daemon::approval_guard::check_host_process_tree(
                locale,
            ))
            .is_ok();
    let instruction = locale.pick(
        "请在自己的终端运行 senate setup remote password --new 获取密码。",
        "Run senate setup remote password --new in your own terminal to get a password.",
    );
    ensure!(
        can_show || !matches!(command, Command::Password { .. }),
        "{instruction}"
    );
    if needs_host_operator(&command) && rt.block_on(presence_auth(&paths))? {
        super::require_host_operator()?;
    }
    let refresh = matches!(
        command,
        Command::Disable | Command::Revoke { .. } | Command::Password { .. }
    );
    match command {
        Command::Status => {
            for line in status_lines(&paths, locale) {
                println!("{line}");
            }
        }
        Command::Enable { listen } => {
            let at = match listen {
                Some(at) => at,
                None => choose(&paths, locale)?,
            };
            if publicly_routable(at.ip()) {
                eprintln!(
                    "{}",
                    locale.pick(
                        "警告：此地址可能可从公网访问。",
                        "Warning: this address may be reachable from the internet."
                    )
                );
            }
            if let Some(value) = remote::enable(&paths, at, can_show)? {
                show_password(value, locale);
            } else if !can_show {
                println!("{instruction}");
            } else {
                println!("{}", locale.pick("密码未变。", "Password unchanged."));
            }
            // Querying the active listener also reloads the password after import.
            let listening = rt
                .block_on(super::daemon_call::<Option<SocketAddr>>(
                    &paths,
                    &Request::RemoteControl {
                        command: remote::Control::Listening,
                    },
                ))
                .ok()
                .flatten();
            if listening != Some(at) {
                println!(
                    "{}",
                    locale.pick(
                        "请运行 senate setup service restart",
                        "Run senate setup service restart"
                    )
                );
            }
            println!("{}", locale.pick(
                "请使用固定地址（DHCP 保留或组网地址）。在另一台机器运行",
                "Keep this address fixed with a DHCP reservation or mesh address. On the other machine run"
            ));
            println!("senate setup node join {at}");
        }
        Command::Password { .. } => {
            show_password(remote::authority_for(&paths)?.rotate_password()?, locale);
        }
        Command::Pair { .. } => {
            anyhow::bail!("{}", locale.pick(
                "配对码已停用。请运行 senate setup remote enable，再在另一台机器上运行 senate setup node join <host:port>。",
                "Pairing codes are no longer used. Run senate setup remote enable, then senate setup node join <host:port> on the other machine."
            ));
        }
        Command::Disable => remote::authority_for(&paths)?.disable()?,
        Command::Connect { machine, at } => {
            let device = Name::new(remote::local_machine_name(&paths))?;
            let (_, count) = rt
                .block_on(Client::join(
                    &paths,
                    &machine,
                    device,
                    &at,
                    &password(locale)?,
                    remote::DeviceKind::Cli,
                ))
                .map_err(|error| join_error(error, locale))?;
            println!(
                "{}",
                locale.pick(
                    format!("已连接，替换了 {count} 个配对。"),
                    format!("Connected. Replaced {count} pairing(s).")
                )
            );
        }
        Command::KeyStore { store: None } => {
            println!("{}", key_store_line(&paths, locale));
        }
        Command::KeyStore { store: Some(store) } => {
            let kind = store.into();
            let report = remote::set_key_store(&paths, kind)?;
            for line in key_store_report(&paths, kind, &report, locale) {
                println!("{line}");
            }
        }
        Command::Devices => {
            for line in remote::authority_for(&paths)?.devices(locale)? {
                println!("{line}");
            }
        }
        Command::Revoke { device } => {
            remote::authority_for(&paths)?.revoke_localized(&device, locale)?
        }
    }
    if refresh {
        // Wake an active listener now. The persistent store also covers an offline daemon.
        let _ = rt.block_on(super::daemon_call::<Vec<remote::Device>>(
            &paths,
            &Request::RemoteControl {
                command: remote::Control::Devices,
            },
        ));
    }
    Ok(())
}

fn status_lines(paths: &Paths, locale: Locale) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(
        remote::experimental_notice(paths)
            .unwrap_or_else(|| {
                locale.pick("尚未配置远程访问。", "Remote access is not configured.")
            })
            .to_owned(),
    );
    match remote::authority_for(paths).and_then(|store| store.read()) {
        Ok(profile) => {
            if let Some(policy) = &profile.policy {
                let prefix: String = policy.listener.host_pin.chars().take(16).collect();
                lines.push(locale.pick(
                    format!(
                        "监听策略：{}（主机 SPKI {prefix}，代次 {}，已注册 {} 台设备）",
                        policy.listener.at,
                        profile.generation,
                        profile.devices.len()
                    ),
                    format!(
                        "Listener policy: {} (host SPKI {prefix}, generation {}, {} enrolled device(s))",
                        policy.listener.at,
                        profile.generation,
                        profile.devices.len()
                    ),
                ));
            } else {
                lines.push(locale.pick(
                    format!("监听策略：已停用（代次 {}）", profile.generation),
                    format!(
                        "Listener policy: disabled (generation {})",
                        profile.generation
                    ),
                ));
            }
        }
        Err(error) if error.is::<remote::authority::UnreadableLegacy>() => {
            if let Some(remote::authority::UnreadableLegacy(path)) = error.downcast_ref() {
                let path = path.display();
                lines.clear();
                lines.push(locale.pick(
                    format!("无法读取 {path}，远程访问已关闭。"),
                    format!("Remote access is off because Senate could not read {path}."),
                ));
            }
        }
        Err(error) => {
            lines.push(locale.pick(
                format!("监听策略：无法读取（{error:#}）"),
                format!("Listener policy: unreadable ({error:#})"),
            ));
        }
    }
    if let Some(line) = remote::authority::latest_history(paths) {
        lines.push(line);
    }
    lines.push(key_store_line(paths, locale));
    let mut paired = remote::names(paths);
    paired.sort();
    if paired.is_empty() {
        lines.push(
            locale
                .pick("已配对机器：无", "Paired machines: none")
                .to_owned(),
        );
    } else {
        let names: Vec<String> = paired.into_iter().map(|n| n.to_string()).collect();
        lines.push(locale.pick(
            format!("已配对机器：{}", names.join(", ")),
            format!("Paired machines: {}", names.join(", ")),
        ));
    }
    lines
}
/// Where new remote keys go and where the existing ones are.
fn key_store_line(paths: &Paths, locale: Locale) -> String {
    let found = remote::key_store_check(paths, true)
        .map(|check| check.found)
        .unwrap_or_default();
    locale.pick(
        format!("远程密钥：{found}"),
        format!("Remote keys: {found}"),
    )
}

/// What `key-store <store>` did, the trade-off of key files, and what to
/// do next.
fn key_store_report(
    paths: &Paths,
    kind: remote::KeyStore,
    report: &remote::KeyStoreReport,
    locale: Locale,
) -> Vec<String> {
    let mut lines = Vec::new();
    let dir = paths.home().join("remote");
    lines.push(match kind {
        remote::KeyStore::File => locale.pick(
            format!("本机远程密钥（含新密钥）保存在 {} 下的私有文件中。", dir.display()),
            format!(
                "This machine's remote keys, new ones included, are kept in private files under {}.",
                dir.display()
            ),
        ),
        remote::KeyStore::Keychain => locale.pick(
            "本机远程密钥（含新密钥）保存在 macOS 登录钥匙串中。".to_owned(),
            "This machine's remote keys, new ones included, are kept in the macOS login Keychain."
                .to_owned(),
        ),
    });
    if report.moved.is_empty() {
        lines.push(
            locale
                .pick("无需移动密钥。", "No key needed to move.")
                .to_owned(),
        );
    } else {
        lines.push(locale.pick(
            format!(
                "已移动（密钥、证书和指纹不变，无需重新配对）：{}",
                report.moved.join("，")
            ),
            format!(
                "Moved, with the same key, certificate and pin (no re-pairing): {}",
                report.moved.join(", ")
            ),
        ));
    }
    if !report.cleaned.is_empty() {
        lines.push(locale.pick(
            format!("已删除上次中断留下的旧副本：{}", report.cleaned.join("，")),
            format!(
                "Removed old copies an interrupted run left: {}",
                report.cleaned.join(", ")
            ),
        ));
    }
    for (label, reason) in &report.left_behind {
        lines.push(locale.pick(
            format!("warn: {label} 的旧副本仍在（{reason}）；再次运行此命令可清除。"),
            format!(
                "warn: an old copy of {label}'s key remains ({reason}); run this command again to remove it."
            ),
        ));
    }
    if let Some(error) = &report.audit_error {
        lines.push(format!("warn: remote audit: {error}"));
    }
    if kind == remote::KeyStore::File {
        let (zh, en) = if cfg!(windows) {
            ("仅所有者可访问", "owner-only")
        } else {
            ("目录 0700、文件 0600", "directory 0700, files 0600")
        };
        lines.push(locale.pick(
            format!("注意：这些文件保存未加密的私钥（{zh}）。以你的用户身份运行的任何进程（包括你的编码代理）都能读取它们，钥匙串不再保护它们。"),
            format!("Note: these files hold unencrypted private keys ({en}). Any process running as your user, your coding agents included, can read them; the Keychain no longer guards them."),
        ));
    } else if !report.moved.is_empty() {
        lines.push(locale.pick(
            "守护进程读取钥匙串时不会弹出提示。如果重启后远程 TLS 仍然离线，请改回文件：`senate setup remote key-store file`。".to_owned(),
            "The daemon reads the Keychain without prompting. If remote TLS stays offline after the restart, move the keys back with `senate setup remote key-store file`.".to_owned(),
        ));
    }
    if !report.moved.is_empty() {
        lines.push(
            locale.pick(
                "请重启守护进程以使用移动后的密钥：`senate setup service restart`。".to_owned(),
                "Restart the daemon so it uses the moved keys: `senate setup service restart`."
                    .to_owned(),
            ),
        );
    }
    lines
}

fn label(row: &Row, machine: &Name) -> String {
    crate::terminal::printable(&format!("{machine} · {} · {}", row.label, row.runtime))
        .chars()
        .filter(|ch| !remote::authority::unsafe_display(*ch))
        .collect()
}

fn state(row: &Row, locale: Locale) -> &'static str {
    if let Some(phase) = row.hibernation {
        phase.label(locale)
    } else if row.running && row.attached {
        locale.pick("已连接", "attached")
    } else if row.running {
        locale.pick("运行中", "running")
    } else if row.paused {
        locale.pick("已暂停", "paused")
    } else {
        locale.pick("已停止", "stopped")
    }
}

pub(super) async fn print_machine(paths: &Paths, machine: &Name, all: bool) -> anyhow::Result<()> {
    let locale = BridgeConfig::locale_at(&paths.config());
    println!("{machine}:");
    let client = Client::open(paths, machine)?;
    let rows = client
        .list()
        .await
        .with_context(|| format!("{machine} is unreachable"))?;
    for row in rows
        .iter()
        .filter(|row| all || row.running || row.paused || row.hibernation.is_some())
    {
        println!("  {}  {}", label(row, machine), state(row, locale));
    }
    Ok(())
}

pub(super) async fn print_all(paths: &Paths, all: bool) {
    let locale = BridgeConfig::locale_at(&paths.config());
    let mut names = remote::names(paths);
    names.sort();
    for machine in names {
        if let Err(error) = print_machine(paths, &machine, all).await {
            println!(
                "  {}",
                locale.pick(
                    format!("无法连接：{error:#}"),
                    format!("unreachable: {error:#}"),
                )
            );
        }
    }
}

/// This machine's client for paired machine `machine`: tried at `[node]
/// addresses` too when it is this compute node's control plane.
fn client(paths: &Paths, machine: &Name) -> anyhow::Result<Client> {
    let client = Client::open(paths, machine)?;
    Ok(
        match crate::config::NodeConfig::load(&paths.config())
            .ok()
            .flatten()
        {
            Some(node) if &node.hub == machine => client.with_fallbacks(node.addresses),
            _ => client,
        },
    )
}

/// Every paired machine's listing that answered, by machine name: its own
/// sessions and, each with its machine, its compute nodes'.
pub(super) async fn listings(paths: &Paths) -> Vec<(Name, Vec<Row>)> {
    let mut listings =
        futures::future::join_all(remote::names(paths).into_iter().map(|machine| async move {
            let rows = client(paths, &machine).ok()?.list().await.ok()?;
            Some((machine, rows))
        }))
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    listings.sort_by(|a, b| a.0.cmp(&b.0));
    listings
}

fn tile(row: Row) -> Session {
    use crate::host::view::State;
    use crate::ipc::AttentionTier;

    let chair = if row.chair { "♛ " } else { "" };
    let title = crate::terminal::printable(&format!("{chair}{} · {}", row.label, row.runtime))
        .chars()
        .filter(|ch| !remote::authority::unsafe_display(*ch))
        .collect();
    Session {
        title,
        attention_tier: row.attention_tier.unwrap_or_default(),
        attention_since: row.attention_since,
        chair: row.chair,
        key: row.session,
        committee: row.label.split_once("::").map_or("", |(c, _)| c).to_owned(),
        primary: row.primary,
        runtime: row.runtime,
        alias: row.label,
        tty: Default::default(),
        state: if let Some(phase) = row.hibernation {
            State::Sleep(phase)
        } else if row.paused {
            State::Paused
        } else if !row.running {
            State::Stopped
        } else if row.attention_tier == Some(AttentionTier::Working) {
            State::Working
        } else {
            State::Running
        },
        attached: row.attached,
        ..Default::default()
    }
}

pub(super) async fn watch(
    paths: &Paths,
    machine: Name,
    all: bool,
    committees: Vec<senate_core::CommitteeId>,
    preferred: Option<senate_core::CommitteeId>,
    verbose: bool,
) -> anyhow::Result<()> {
    let client = Client::open(paths, &machine)?;
    // Basic terminal pairings grant only list/watch. Richer app-read
    // pairings can use the same committee, office and approval projection.
    let rich = host::view::remote_request::<crate::ipc::Pong>(&client, &Request::Ping)
        .await
        .is_ok();
    host::view::watch_remote(
        paths,
        all,
        preferred,
        || {
            let committees = committees.clone();
            let client = client.clone();
            let machine = machine.clone();
            let config_path = paths.config();
            Box::pin(async move {
                if rich {
                    let (sessions, roles, approvals) = tokio::join!(
                        host::view::remote_request::<crate::ipc::SessionsReply>(
                            &client,
                            &Request::Sessions
                        ),
                        host::view::remote_request::<crate::ipc::DeskReply>(
                            &client,
                            &Request::Desk { set: None }
                        ),
                        host::view::remote_request::<crate::ipc::ApprovalsReply>(
                            &client,
                            &Request::Approvals
                        ),
                    );
                    let sessions = sessions?;
                    let private_committees = sessions.private_committees.clone();
                    let mut tiles = super::watch_tiles(
                        sessions.rows,
                        &roles.map(|r| r.secretaries).unwrap_or_default(),
                        approvals.ok().as_ref(),
                        &committees,
                        verbose,
                    );
                    super::cli_attach::filter_private_tiles(
                        &mut tiles,
                        &private_committees,
                        crate::config::hide_private_enabled(&config_path),
                    );
                    return Ok(tiles);
                }
                let rows = client
                    .watch_list()
                    .await
                    .with_context(|| format!("{machine} is unreachable"))?;
                Ok(rows
                    .into_iter()
                    .map(tile)
                    .filter(|s| {
                        committees.is_empty()
                            || committees.iter().any(|c| c.as_str() == s.committee)
                    })
                    .collect())
            })
        },
        client.clone(),
    )
    .await
}

pub(super) enum AttachSelector {
    Name(String),
    Role(Vec<SenatorName>),
}

pub(super) async fn attach(
    paths: &Paths,
    machine: &Name,
    selector: AttachSelector,
    read_only: bool,
) -> anyhow::Result<()> {
    let client = client(paths, machine)?;
    let rows = client
        .list()
        .await
        .with_context(|| format!("{machine} is unreachable"))?;
    let row = match selector {
        AttachSelector::Name(selector) => {
            let mut matches = rows.into_iter().filter(|row| {
                row.session == selector
                    || row.label == selector
                    || row.primary == selector
                    || row.alias.as_deref() == Some(selector.as_str())
            });
            let row = matches
                .next()
                .context("unknown hosted session on paired machine")?;
            ensure!(
                matches.next().is_none(),
                "ambiguous remote session, use its committee-qualified name"
            );
            row
        }
        AttachSelector::Role(candidates) => candidates
            .iter()
            .flat_map(|senator| {
                rows.iter()
                    .filter(move |row| row.primary == senator.as_str())
            })
            .min_by_key(|row| !row.running)
            .cloned()
            .with_context(|| format!("no session for that role on {machine}"))?,
    };
    ensure!(
        row.running,
        "remote session is not running; restore it on its host"
    );
    if read_only {
        return host::view::watch_remote_one(tile(row), client).await;
    }
    super::require_attach_terminal()?;
    eprintln!("Requesting writable remote attach (confirm on the target host if prompted).");
    use host::diagnostics::{AttemptId, Trace};
    let trace = Trace::new(paths, AttemptId::new(), "client");
    // A compute node's session, relayed by `machine`, is named by its own.
    let host = row
        .machine
        .as_deref()
        .and_then(|name| Name::new(name).ok())
        .unwrap_or_else(|| machine.clone());
    let title = label(&row, &host);
    host::attach_remote(&client, row.session, &title, trace).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_presence_fails_closed() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("config.toml");
        assert!(configured_presence(&path));
        std::fs::write(&path, "[security")?;
        assert!(configured_presence(&path));
        for value in [false, true] {
            std::fs::write(&path, format!("[security]\nuser_presence_auth = {value}\n"))?;
            assert_eq!(configured_presence(&path), value);
        }
        Ok(())
    }

    #[test]
    fn only_granting_access_and_changing_key_storage_consult_presence() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: Command,
        }
        let parse = |args: &[&str]| Wrapper::try_parse_from(args).unwrap().cmd;
        assert!(needs_host_operator(&parse(&["remote", "enable"])));
        assert!(needs_host_operator(&parse(&[
            "remote", "password", "--new"
        ])));
        for args in [
            &["remote", "status"][..],
            &["remote", "devices"],
            &["remote", "disable"],
            &["remote", "revoke", "fixture"],
            &["remote", "connect", "fixture", "--at", "fixture"],
        ] {
            assert!(!needs_host_operator(&parse(args)));
        }
        let file = parse(&["remote", "key-store", "file"]);
        assert!(matches!(
            file,
            Command::KeyStore {
                store: Some(KeyStoreArg::File)
            }
        ));
        assert!(needs_host_operator(&file));
        assert!(needs_host_operator(&parse(&[
            "remote",
            "key-store",
            "keychain"
        ])));
        let show = parse(&["remote", "key-store"]);
        assert!(matches!(show, Command::KeyStore { store: None }));
        assert!(!needs_host_operator(&show));
        assert!(Wrapper::try_parse_from(["remote", "key-store", "plain"]).is_err());
    }

    #[test]
    fn remote_status_says_where_keys_go_and_warns_about_key_files() -> anyhow::Result<()> {
        // No remote identity here: nothing reaches a Keychain.
        let dir = tempfile::tempdir()?;
        let paths = Paths::new(dir.path().join("home"));
        let lines = status_lines(&paths, Locale::En).join("\n");
        assert!(lines.contains("Remote keys: new keys: "), "{lines}");

        let file = remote::KeyStore::File;
        let moved = remote::KeyStoreReport {
            moved: vec!["host key".into()],
            ..Default::default()
        };
        let said = key_store_report(&paths, file, &moved, Locale::En).join("\n");
        assert!(said.contains("unencrypted private keys"), "{said}");
        assert_eq!(said.contains("0600"), cfg!(unix), "{said}");
        assert!(said.contains("senate setup service restart"), "{said}");
        Ok(())
    }

    #[test]
    fn join_errors_are_localized_without_peer_text() {
        for locale in [Locale::En, Locale::Zh] {
            let refused = join_error(remote::JoinError::Refused.into(), locale).to_string();
            assert!(refused.contains("senate setup remote password --new"));
            assert!(!refused.contains(" / "));
            let unreachable = join_error(
                remote::JoinError::Unreachable {
                    address: "fixture".into(),
                }
                .into(),
                locale,
            )
            .to_string();
            assert!(unreachable.contains("fixture"));
        }
    }

    #[test]
    fn join_has_no_password_argument() {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(subcommand)]
            cmd: Command,
        }
        use clap::Parser as _;
        assert!(Wrapper::try_parse_from(["remote", "password", "--new"]).is_ok());
        assert!(Wrapper::try_parse_from(["remote", "password"]).is_err());
        assert!(
            Wrapper::try_parse_from([
                "remote",
                "connect",
                "fixture",
                "--at",
                "fixture",
                "--password",
                "invalid"
            ])
            .is_err()
        );
    }
}
