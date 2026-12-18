//! Read Commons data with the current user's identity. Never follow a redirect
//! with a device secret or a bearer credential.
//!
//! `senate committee bots`, `senate senator list --offline` and `senate
//! senator cleanup` act on the Senate this machine serves, through the local
//! daemon and its credentials: under a parent that is the machine's own
//! Senate, never the one above.
use super::*;
use anyhow::{bail, ensure};
use chrono::{DateTime, Utc};
use reqwest::{Client, Url};
use senate_core::{
    AgentPresence, PresenceState,
    api::{CommitteeSeatInfo, ExternalBotSeatsPage, PresencePage, SetCommitteeSeat},
};
use serde::Deserialize;

pub(super) const DEFAULT_SERVER: &str = "https://commons.wenext.technology";

pub(super) fn client(base: &str) -> anyhow::Result<Client> {
    let url = Url::parse(base).map_err(|_| anyhow::anyhow!("无效的服务地址"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !base.contains('\\'),
        "请使用不含凭证、参数和片段的 HTTPS 地址"
    );
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?)
}

struct Api {
    http: Client,
    base: String,
    token: String,
}

impl Api {
    fn load() -> anyhow::Result<Self> {
        let cfg = BridgeConfig::load(&Paths::from_env()?.config())
            .map_err(|_| anyhow::anyhow!("请检查 senate.toml 或运行 senate setup --commons"))?;
        let base = cfg.server_url.trim_end_matches('/').to_owned();
        ensure!(!cfg.token.is_empty(), "缺少个人凭据");
        Ok(Self {
            http: client(&base)?,
            base,
            token: cfg.token,
        })
    }
    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}/v1/{path}", self.base))
            .bearer_auth(&self.token)
    }
}

async fn read<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> anyhow::Result<T> {
    let response = request.send().await?;
    ensure!(
        response.status().is_success(),
        "服务返回 {}，请检查账号权限和服务版本",
        response.status()
    );
    Ok(response.json().await?)
}

/// `request` to the local daemon, which acts on the Senate this machine
/// serves with its own credentials. A daemon older than the request says so.
async fn daemon<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    locale: Locale,
    request: &Request,
) -> anyhow::Result<T> {
    daemon_call(paths, request).await.map_err(|error| {
        let unknown = format!("unknown variant `{}`", request.op());
        match error.downcast_ref::<ipc::ClientError>() {
            Some(ipc::ClientError::Remote(refused)) if refused.message.contains(&unknown) => {
                anyhow::anyhow!(
                    "{}",
                    locale.pick(
                        "正在运行的 senated 比这个 senate 旧，不支持这一步。请先重启它（senate setup service restart）。",
                        "The running senated is older than this senate and cannot do this. Restart it first (senate setup service restart).",
                    )
                )
            }
            _ => error,
        }
    })
}

#[derive(Args)]
pub(super) struct Bots {
    #[arg(help = cli_help::locale().pick("委员会 ID，默认使用当前工作区。", "The committee ID (default: this workspace's)."))]
    committee: Option<CommitteeId>,
    #[arg(long, help = cli_help::locale().pick("输出原始 JSON。", "Print the raw JSON."))]
    json: bool,
}
pub(super) async fn bots(args: Bots) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let c = committee_here(args.committee).await?;
    let page: ExternalBotSeatsPage = daemon(
        &paths,
        locale,
        &Request::BotSeats {
            committee: c.clone(),
        },
    )
    .await?;
    if args.json {
        return print_json(&page);
    }
    println!(
        "{c} · {} {}",
        locale.pick("Bot 席位", "bot seats"),
        page.seats.len()
    );
    for s in page.seats {
        let label = s
            .display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(s.alias.as_str());
        println!("{label}({}) · {}", s.bot_id, s.duty);
    }
    Ok(())
}

#[derive(Args)]
pub(super) struct Stats {
    /// 委员会 ID，默认使用当前工作区。
    committee: Option<CommitteeId>,
    /// 只统计提问或任务请求。
    #[arg(long,value_parser=["question","request"])]
    kind: Option<String>,
    /// 最近的事件条数（1 至 20000）。
    #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u32).range(1..=20000))]
    limit: u32,
    /// 固定截止事件序号（含）。
    #[arg(long)]
    through_seq: Option<u64>,
    /// 输出原始 JSON。
    #[arg(long)]
    json: bool,
}

#[derive(Deserialize)]
struct Metrics {
    collaborations: u64,
    answered: u64,
    sent: u64,
    unanswered: u64,
    invalid_clock: u64,
    avg_ms: Option<f64>,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    max_ms: Option<f64>,
    slowest_thread: Option<u64>,
    slowest_answer: Option<u64>,
}
#[derive(Deserialize)]
struct Pair {
    from: String,
    to: String,
    from_label: Option<String>,
    to_label: Option<String>,
    stats: Metrics,
}
#[derive(Deserialize)]
struct Report {
    after_seq: u64,
    through_seq: u64,
    head_seq: u64,
    pairs: Vec<Pair>,
    total: Metrics,
}
fn duration(ms: Option<f64>) -> String {
    match ms {
        None => "—".into(),
        Some(n) if n < 1000. => format!("{n:.1}ms"),
        Some(n) => format!("{:.2}s", n / 1000.),
    }
}
fn render(name: &str, m: &Metrics) {
    println!(
        "{name} · 协作 {} 次 · 已回复 {}/{} · 未回复 {}",
        m.collaborations, m.answered, m.sent, m.unanswered
    );
    println!(
        "  平均 {}  P50 {}  P95 {}  最慢 {}",
        duration(m.avg_ms),
        duration(m.p50_ms),
        duration(m.p95_ms),
        duration(m.max_ms)
    );
    if let (Some(root), Some(answer)) = (m.slowest_thread, m.slowest_answer) {
        println!("  最慢线程 #{root}  首次回复 #{answer}");
    }
    if m.invalid_clock > 0 {
        println!("  已排除 {} 条时间倒序的样本", m.invalid_clock);
    }
}
pub(super) async fn stats(args: Stats) -> anyhow::Result<()> {
    let c = committee_here(args.committee).await?;
    let mut req = Api::load()?.get("directory/response-stats").query(&[
        ("committee", c.as_str()),
        ("limit", &args.limit.to_string()),
    ]);
    if let Some(kind) = args.kind {
        req = req.query(&[("kind", kind)]);
    }
    if let Some(seq) = args.through_seq {
        req = req.query(&[("through_seq", seq)]);
    }
    let data: serde_json::Value = read(req).await?;
    if args.json {
        return print_json(&data);
    }
    let report: Report = serde_json::from_value(data)?;
    println!(
        "{c} · 事件区间 ({}, {}] · 最新序号 {}",
        report.after_seq, report.through_seq, report.head_seq
    );
    for p in report.pairs {
        render(
            &format!(
                "{} → {}",
                p.from_label.unwrap_or(p.from),
                p.to_label.unwrap_or(p.to)
            ),
            &p.stats,
        );
    }
    render("合计", &report.total);
    Ok(())
}

fn age(raw: &str) -> Result<u64, String> {
    let locale = cli_help::locale();
    let invalid = || locale.pick("无效时长", "invalid duration").to_owned();
    let (n, unit) = raw
        .split_at_checked(raw.len().saturating_sub(1))
        .ok_or_else(invalid)?;
    let multiplier = match unit {
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => {
            return Err(locale
                .pick(
                    "请输入 30m、24h 或 7d 等时长",
                    "Give a duration such as 30m, 24h or 7d",
                )
                .into());
        }
    };
    n.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or_else(invalid)
}
#[derive(Args)]
pub(super) struct Filter {
    #[arg(long, conflicts_with = "all", help = cli_help::locale().pick("仅列出失联或缺席且未暂停的席位。", "List only seats disconnected or absent and not paused."))]
    pub(super) offline: bool,
    #[arg(long, requires = "offline", help = cli_help::locale().pick("指定委员会 ID。", "The committee ID."))]
    committee: Option<CommitteeId>,
    #[arg(long, requires = "offline", value_parser = age, value_name = "24h", help = cli_help::locale().pick("最短离线时间，例如 30m、24h 或 7d。", "The shortest time offline, e.g. 30m, 24h or 7d."))]
    older_than: Option<u64>,
}
#[derive(Args)]
pub(super) struct Cleanup {
    #[arg(long, required = true, help = cli_help::locale().pick("只处理离线编码会话。", "Only offline coding sessions."))]
    offline: bool,
    #[arg(long, help = cli_help::locale().pick("指定委员会 ID。", "The committee ID."))]
    committee: Option<CommitteeId>,
    #[arg(long, value_parser = age, value_name = "24h", help = cli_help::locale().pick("最短离线时间，例如 30m、24h 或 7d。", "The shortest time offline, e.g. 30m, 24h or 7d."))]
    older_than: Option<u64>,
    #[arg(long, help = cli_help::locale().pick("核对名单并在交互终端确认，默认只预览。", "Check the list again and confirm on a terminal; without it, only preview."))]
    apply: bool,
}

fn eligible(p: &AgentPresence, now: DateTime<Utc>, minimum: u64) -> bool {
    !p.paused
        && matches!(p.state, PresenceState::Absent | PresenceState::Disconnected)
        && (now - p.since)
            .to_std()
            .is_ok_and(|d| d.as_secs() >= minimum)
}
fn unchanged(p: &AgentPresence, old: &AgentPresence) -> bool {
    p.agent == old.agent
        && p.since == old.since
        && p.state == old.state
        && p.since_seq == old.since_seq
        && p.dir == old.dir
        && p.branch == old.branch
        && p.last_seen == old.last_seen
}

/// The aliases `primary` goes by on `committee`.
fn aliases_of(
    known: &KnownAliases,
    committee: &CommitteeId,
    primary: &SenatorName,
) -> Vec<SenatorName> {
    match known {
        KnownAliases::Scoped(table) => table
            .iter()
            .filter(|q| q.committee == *committee && q.primary == *primary)
            .map(|q| q.alias)
            .collect(),
        KnownAliases::Unscoped(map) => map
            .iter()
            .filter(|(_, target)| *target == primary)
            .map(|(alias, _)| alias.clone())
            .collect(),
    }
}

/// One committee's offline seats, read and removed through the local daemon.
struct Offline {
    paths: Paths,
    locale: Locale,
    committee: CommitteeId,
    minimum: u64,
}

impl Offline {
    async fn here(named: Option<CommitteeId>, age: Option<u64>) -> anyhow::Result<Self> {
        let paths = Paths::from_env()?;
        let locale = BridgeConfig::locale_at(&paths.config());
        Ok(Self {
            committee: committee_here(named).await?,
            paths,
            locale,
            minimum: age.unwrap_or_default(),
        })
    }

    async fn presence(&self) -> anyhow::Result<Vec<AgentPresence>> {
        let request = Request::Presence {
            committee: self.committee.clone(),
        };
        let page: PresencePage = daemon(&self.paths, self.locale, &request).await?;
        Ok(page.agents)
    }

    /// Unseat `p` as the person, through the daemon's own seat path.
    async fn unseat(&self, p: &AgentPresence) -> anyhow::Result<()> {
        let request = Request::SetCommitteeSeat {
            committee: self.committee.clone(),
            request: SetCommitteeSeat {
                senator: p.agent.clone(),
                action: CommitteeSeatAction::Unseat,
                id: EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            },
        };
        let result: CommitteeSeatInfo = daemon(&self.paths, self.locale, &request).await?;
        ensure!(
            result.committee == self.committee
                && result.senator == p.agent
                && result.action == CommitteeSeatAction::Unseat,
            "{}",
            self.locale.pick(
                "除席结果与请求不一致",
                "The unseat result does not match the request"
            )
        );
        Ok(())
    }
}

/// The person's answer to `prompt`, typed on a terminal.
fn typed(prompt: &str, locale: Locale) -> anyhow::Result<String> {
    ensure!(
        on_a_terminal(),
        "{}",
        locale.pick(
            "请在交互终端核对名单",
            "Check the list on an interactive terminal"
        )
    );
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer)
}

pub(super) async fn list(args: Filter, json: bool) -> anyhow::Result<()> {
    let offline = Offline::here(args.committee, args.older_than).await?;
    // Without --apply nothing is asked.
    show(&offline, json, false, false, |_| Ok(String::new())).await
}
pub(super) async fn cleanup(args: Cleanup) -> anyhow::Result<()> {
    ensure!(args.offline, "请指定 --offline");
    let offline = Offline::here(args.committee, args.older_than).await?;
    let locale = offline.locale;
    show(&offline, false, true, args.apply, |prompt| {
        typed(prompt, locale)
    })
    .await
}

async fn show(
    offline: &Offline,
    json: bool,
    cleanup: bool,
    apply: bool,
    confirm: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    let (c, locale, minimum) = (&offline.committee, offline.locale, offline.minimum);
    let mut rows = offline.presence().await?;
    let now = Utc::now();
    rows.retain(|p| eligible(p, now, minimum) && (!cleanup || p.agent.is_session_name()));
    rows.sort_by_key(|p| (p.since, p.agent.clone()));
    let aliases: KnownAliases = if rows.is_empty() {
        KnownAliases::Scoped(Default::default())
    } else {
        daemon(&offline.paths, locale, &Request::Aliases).await?
    };
    if json {
        let mut agents = vec![];
        for p in &rows {
            let mut row = serde_json::to_value(p)?;
            row["aliases"] = serde_json::to_value(aliases_of(&aliases, c, &p.agent))?;
            agents.push(row);
        }
        return print_json(&serde_json::json!({"committee":c,"agents":agents}));
    }
    if cleanup && rows.len() > 30 {
        println!(
            "{}",
            locale.pick(
                "本批仅处理最早离线的 30 个编码会话。",
                "This batch takes only the 30 coding sessions offline longest."
            )
        );
        rows.truncate(30);
    }
    println!(
        "{c} · {} {}",
        locale.pick("离线席位", "offline seats"),
        rows.len()
    );
    for p in &rows {
        let alias = aliases
            .alias_of(c, &p.agent)
            .map_or("", SenatorName::as_str);
        println!(
            "{}  {alias}  {}  {} {}",
            p.agent,
            p.state.as_str(),
            locale.pick("自", "since"),
            p.since
        );
    }
    if !apply || rows.is_empty() {
        if cleanup && !rows.is_empty() {
            println!(
                "{}",
                locale.pick(
                    "仅预览。使用 --apply 重新核对并确认。",
                    "Preview only. Use --apply to check again and confirm."
                )
            );
        }
        return Ok(());
    }
    let start = std::time::Instant::now();
    let prompt = locale.pick(
        format!("输入委员会 ID {c} 确认移除以上席位，回车取消："),
        format!("Type the committee ID {c} to remove the seats above, or press Enter to cancel: "),
    );
    if confirm(&prompt)?.trim() != c.as_str() {
        println!("{}", locale.pick("已取消", "Cancelled"));
        return Ok(());
    }
    let mut failures = 0;
    for old in rows {
        ensure!(
            start.elapsed() < Duration::from_secs(300),
            "{}",
            locale.pick(
                "已超过 5 分钟，请重新预览",
                "More than 5 minutes have passed: preview again"
            )
        );
        // Each seat as it stands now, not as it was shown.
        if !offline
            .presence()
            .await?
            .iter()
            .any(|p| unchanged(p, &old) && eligible(p, Utc::now(), minimum))
        {
            println!(
                "{}",
                locale.pick(
                    format!("跳过 {}，状态已变化", old.agent),
                    format!("Skipped {}: its state changed", old.agent)
                )
            );
            continue;
        }
        match offline.unseat(&old).await {
            Ok(()) => println!(
                "{}",
                locale.pick(
                    format!("已移除 {}", old.agent),
                    format!("Removed {}", old.agent)
                )
            ),
            Err(e) => {
                failures += 1;
                eprintln!(
                    "{}",
                    locale.pick(
                        format!("移除 {} 失败：{e:#}", old.agent),
                        format!("Could not remove {}: {e:#}", old.agent)
                    )
                );
            }
        }
    }
    if failures > 0 {
        bail!(
            "{}",
            locale.pick(
                format!("{failures} 个席位移除失败，请重新查询"),
                format!("{failures} seat(s) could not be removed: check again")
            )
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_defaults_and_constraints() -> anyhow::Result<()> {
        for request in [
            "senate setup --team QA --config-only --preview",
            "senate join dev --refresh-duty --preview",
            "senate committee response-stats dev --limit 1000 --through-seq 1329 --json",
            "senate committee bots dev",
            "senate senator list --offline --committee dev",
            "senate senator cleanup --offline --older-than 24h",
        ] {
            Cli::try_parse_from(request.split_whitespace())?;
        }
        for invalid in [
            "senate senator cleanup --apply",
            "senate senator list --offline --all",
            "senate committee response-stats --limit 0",
            "senate join dev --no-duty --duty test",
            "senate setup --local --team QA",
            "senate senator cleanup --offline --older-than 0h",
        ] {
            assert!(
                Cli::try_parse_from(invalid.split_whitespace()).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn cleanup_skips_pause_and_state_changes() -> anyhow::Result<()> {
        let old: AgentPresence = serde_json::from_value(serde_json::json!({
            "agent":"codex-abc","state":"absent","since":"2026-01-02T00:00:00Z","since_seq":1
        }))?;
        let now = old.since + chrono::Duration::hours(24);
        assert!(eligible(&old, now, age("24h").map_err(anyhow::Error::msg)?));
        assert!(!eligible(&old, now, 86401));
        let mut current = old.clone();
        current.paused = true;
        assert!(!eligible(&current, now, 0));
        current.paused = false;
        current.state = PresenceState::Online;
        assert!(!eligible(&current, now, 0));
        current.state = PresenceState::Absent;
        current.since = now;
        assert!(!unchanged(&current, &old));
        Ok(())
    }

    // The daemon below is a script (a mock): what the real daemon and
    // server do is in senate-e2e's `offline_seats`.

    /// A daemon at `paths` that answers each request in turn with
    /// `replies` (its `op` checked first), then stops listening, so a
    /// request not expected fails. Resolves to the requests it read.
    fn scripted(
        paths: &Paths,
        replies: Vec<(&'static str, serde_json::Value)>,
    ) -> impl Future<Output = Vec<serde_json::Value>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let socket = crate::local::Listener::bind(paths.socket()).unwrap();
        async move {
            let mut asked = vec![];
            for (op, reply) in replies {
                let (stream, _) = socket.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["op"], op, "{line}");
                asked.push(request);
                let reply = if reply.get("refused").is_some() {
                    ipc::Reply::err(ipc::IpcError::bad_request(
                        reply["refused"].as_str().unwrap(),
                    ))
                } else {
                    ipc::Reply::ok(&reply)
                };
                let line = format!("{}\n", serde_json::to_string(&reply).unwrap());
                stream.get_mut().write_all(line.as_bytes()).await.unwrap();
            }
            asked
        }
    }

    fn at(home: &tempfile::TempDir) -> Offline {
        Offline {
            paths: Paths::new(home.path()),
            locale: Locale::En,
            committee: "dev".parse().unwrap(),
            minimum: 0,
        }
    }

    fn seat(agent: &str, state: &str, since: &str) -> serde_json::Value {
        serde_json::json!({"agent": agent, "state": state, "since": since, "since_seq": 1})
    }

    fn page(agents: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({"agents": agents, "head": 9})
    }

    fn no_aliases() -> serde_json::Value {
        serde_json::to_value(KnownAliases::Scoped(Default::default())).unwrap()
    }

    #[tokio::test]
    async fn a_mistyped_committee_cancels_and_unseats_nothing() {
        let home = crate::testenv::short_tempdir().unwrap();
        let offline = at(&home);
        let stale = page(vec![seat("codex-old", "absent", "2026-01-01T00:00:00Z")]);
        let daemon = scripted(
            &offline.paths,
            vec![("presence", stale), ("aliases", no_aliases())],
        );
        let mut prompts = vec![];
        let (shown, asked) = tokio::join!(
            show(&offline, false, true, true, |prompt| {
                prompts.push(prompt.to_owned());
                Ok("de\n".into())
            }),
            daemon
        );
        // The script ends after the two reads: an unseat would have failed.
        shown.unwrap();
        assert_eq!(asked[0]["committee"], "dev");
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("Type the committee ID dev"),
            "{prompts:?}"
        );
    }

    #[tokio::test]
    async fn each_seat_is_checked_again_and_one_that_changed_is_skipped() {
        let home = crate::testenv::short_tempdir().unwrap();
        let offline = at(&home);
        let old = seat("codex-old", "absent", "2026-01-01T00:00:00Z");
        let older = seat("claude-older", "disconnected", "2025-12-01T00:00:00Z");
        let mut shown = vec![
            old.clone(),
            older.clone(),
            // Neither is offered: paused, and a person rather than a session.
            serde_json::json!({"agent": "codex-paused", "state": "absent",
                "since": "2025-01-01T00:00:00Z", "since_seq": 1, "paused": true}),
            seat("bob", "absent", "2025-01-01T00:00:00Z"),
        ];
        let first = page(shown.clone());
        // Between the preview and the confirmation, claude-older came back.
        shown[1] = seat("claude-older", "online", "2026-02-01T00:00:00Z");
        let now = page(shown);
        let unseated = serde_json::json!({"committee": "dev", "senator": "codex-old",
            "action": "unseat", "seq": 10, "duplicate": false});
        let daemon = scripted(
            &offline.paths,
            vec![
                ("presence", first),
                ("aliases", no_aliases()),
                ("presence", now.clone()),
                ("presence", now),
                ("set_committee_seat", unseated),
            ],
        );
        let (done, asked) = tokio::join!(
            show(&offline, false, true, true, |_| Ok("dev\n".into())),
            daemon
        );
        done.unwrap();
        let unseat = &asked[4];
        assert_eq!(unseat["committee"], "dev");
        assert_eq!(unseat["senator"], "codex-old");
        assert_eq!(unseat["action"], "unseat");
        assert_ne!(unseat["keep_alias"], true, "the alias goes with the seat");
    }

    #[tokio::test]
    async fn an_older_daemon_is_named_rather_than_its_parse_error() {
        let home = crate::testenv::short_tempdir().unwrap();
        let offline = at(&home);
        let refused = serde_json::json!({"refused":
            "unreadable request: unknown variant `presence`, expected one of `ping`"});
        let daemon = scripted(&offline.paths, vec![("presence", refused)]);
        let (shown, _) = tokio::join!(
            show(&offline, true, false, false, |_| unreachable!()),
            daemon
        );
        let error = format!("{:#}", shown.unwrap_err());
        assert!(
            error.contains("The running senated is older than this senate"),
            "{error}"
        );
    }
}
