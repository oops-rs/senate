//! Local-only repository inspection for seat registration. Never use arbitrary
//! README text, source snippets or paths as instructions for another agent.
use super::*;
use crate::config::AgentDefaults;
use anyhow::ensure;
use senate_core::SeatNamingContext;
use senate_core::api::CommitteeSeatPolicyInfo;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[derive(Args)]
pub(super) struct Options {
    #[arg(long, help = cli_help::locale().pick("查询目标委员会策略，预览别名和职责，不绑定、不发布。","Check the target committee policy and preview the alias and duty without joining."))]
    preview: bool,
    /// 跳过默认职责，重新分析仓库。
    #[arg(long, conflicts_with_all=["duty","no_duty"])]
    refresh_duty: bool,
    /// 不主动发布职责。
    #[arg(long, conflicts_with = "duty")]
    no_duty: bool,
    /// 在普通终端指定已注册的原始会话 ID。
    #[arg(long)]
    session: Option<String>,
    /// 核对席位所有者，不切换账号。
    #[arg(long)]
    owner: Option<Name>,
}

// Binding a directory does not require a complete daemon profile.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct WorkspaceConfig {
    person: Option<Name>,
    server_url: String,
    agent: AgentDefaults,
    locale: Locale,
}

impl WorkspaceConfig {
    fn load(path: &Path) -> anyhow::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|_| anyhow::anyhow!("Invalid workspace settings in senate.toml")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Whether `senate join` to a named committee infers a seat duty from the
/// directory and posts it.
pub(super) fn analyzes(server_url: &str, agent: &AgentDefaults) -> bool {
    agent.workspace_analysis.unwrap_or_else(|| {
        // Deprecated: the built-in host alone turns analysis on.
        server_url.trim_end_matches('/') == commons::DEFAULT_SERVER
            || agent.team.is_some()
            || !agent.workspace_duties.is_empty()
    })
}

fn valid(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 300 && !s.chars().any(char::is_control)
}

pub(super) fn join(
    opts: Options,
    committee: Option<CommitteeId>,
    alias: Option<String>,
    mut duty: Option<String>,
    private: bool,
    output: Output,
) -> anyhow::Result<()> {
    if let Some(id) = &opts.session {
        ensure!(
            valid(id) && !id.starts_with(['-', ':']) && !id.starts_with("senator::"),
            "需要原始会话 ID"
        );
        for key in ["CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID"] {
            if let Ok(current) = std::env::var(key) {
                ensure!(
                    current.is_empty() || &current == id,
                    "指定的会话与当前编码会话不一致"
                );
            }
        }
    }
    let paths = Paths::from_env()?;
    let cfg = WorkspaceConfig::load(&paths.config())?;
    let locale = cfg.locale;
    let defaults = &cfg.agent;
    let analyze = opts.refresh_duty || (committee.is_some() && analyzes(&cfg.server_url, defaults));
    if analyze && !opts.refresh_duty && !analyzes("", defaults) {
        eprintln!(
            "{}",
            locale.pick(
                "senate：仓库分析仅因 server_url 为内置默认地址而开启，此隐式默认已弃用。保留请在 senate.toml 设置 [agent] workspace_analysis = true，关闭请设为 false。",
                "senate: repository analysis is on only because server_url is the built-in host. This implicit default is deprecated: set [agent] workspace_analysis = true in senate.toml to keep it, or false to turn it off."
            )
        );
    }
    if let Some(owner) = &opts.owner {
        ensure!(
            cfg.person.as_ref() == Some(owner) || opts.preview,
            locale.pick("请使用已登录账号", "Use the signed-in account")
        );
    }
    if analyze || opts.preview {
        let root = std::env::current_dir()?;
        let dir = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let inferred = analyze && duty.is_none() && !opts.no_duty;
        if inferred {
            duty = describe(&root, dir, defaults, opts.refresh_duty);
        }
        if let Some(text) = &duty {
            ensure!(
                valid(text),
                locale.pick(
                    "职责必须为 1 至 300 个字符的单行文本",
                    "Use a single line of 1 to 300 characters for the duty"
                )
            );
        }
        let here = opts
            .session
            .clone()
            .map(|id| SessionSelector {
                session_id: Some(id),
                claude_pid: None,
            })
            .or_else(session_from_env);
        if opts.preview {
            runtime(false)?.block_on(opts.preview_alias(
                &paths,
                &cfg,
                committee.as_ref(),
                alias.as_deref(),
                &root,
                here.as_ref(),
            ))?;
            if let Some(team) = &defaults.team {
                println!("{} {team}", locale.pick("所属团队：", "Team:"));
            }
            println!(
                "{} {}",
                locale.pick("席位职责：", "Duty:"),
                duty.as_deref()
                    .unwrap_or(locale.pick("保留原职责", "unchanged"))
            );
            if inferred && duty.is_some() && here.is_none() {
                println!("{}", locale.pick("没有指定会话，只绑定工作区，不发布推断的职责。","No session selected. Only the workspace would be bound, without posting the inferred duty."));
            }
            return Ok(());
        }
        if inferred && duty.is_some() && here.is_none() {
            eprintln!("{}",locale.pick("未检测到唯一编码会话，仅绑定工作区。请在目标会话中运行 senate join 或指定 --session。","No unique coding session. Binding only. Run inside the session or specify --session."));
            duty = None;
        }
    }
    run_join(committee, opts.session, alias, duty, private, output)
}

// Query the same daemon that will perform the join. In a child Senate
// the configured server_url is its parent, not the owner of the local seat.
async fn read_preview<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    request: &Request,
) -> Result<T, ipc::ClientError> {
    ipc::request(
        &paths.socket(),
        request,
        Duration::from_secs(1),
        Duration::from_secs(3),
    )
    .await
}

impl Options {
    async fn preview_alias(
        &self,
        paths: &Paths,
        cfg: &WorkspaceConfig,
        named: Option<&CommitteeId>,
        explicit: Option<&str>,
        root: &Path,
        session: Option<&SessionSelector>,
    ) -> anyhow::Result<()> {
        let l = cfg.locale;
        let say = |zh: &str, en: &str| println!("{}", l.pick(zh, en));
        let git_root = crate::checkpoint::toplevel(root).await;
        let base = git_root.as_deref().unwrap_or(root);
        // Unlike binding::resolve, preview must never sync or repair branch files.
        let branch = crate::checkpoint::branch(root).await;
        let kept = if explicit.is_some() && named.is_none() {
            let file = fs::read_to_string(base.join(".senate/committee")).ok();
            let settings = Settings::load(&paths.config());
            crate::session::infer_committee(
                branch.as_deref(),
                file.as_deref(),
                settings.convention().as_ref(),
            )
            .map(|(c, _)| c)
        } else {
            None
        };
        let target = match named.cloned().or(kept) {
            Some(c) => c,
            None => {
                binding::would_join(root)
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", binding::cannot_join_text(&e, l)))?
                    .id
            }
        };
        println!("{} {target}", l.pick("委员会：", "Committee:"));
        if let Some(name) = explicit {
            println!(
                "{} {}",
                l.pick(
                    "显式请求的别名（未预留）：",
                    "Requested alias (not reserved):"
                ),
                binding::parse_pin(name)?
            );
            return Ok(());
        }

        let mut runtime = None;
        if let Some(session) = session {
            let request = Request::Whoami {
                session: session.clone(),
            };
            match read_preview::<ipc::WhoamiReply>(paths, &request).await {
                Ok(reply) => {
                    let current = reply.identity;
                    if current.caller.committee.as_ref() == Some(&target)
                        && let Some(alias) = current.alias
                    {
                        println!(
                            "{} {alias}",
                            l.pick(
                                "该会话在此委员会已有别名：",
                                "Existing session alias on this committee:"
                            )
                        );
                        return Ok(());
                    }
                    runtime = current
                        .caller
                        .senator
                        .as_str()
                        .split_once('-')
                        .and_then(|(r, _)| Runtime::parse(r));
                }
                Err(_) => say(
                    "未能核实已有会话别名。",
                    "Could not verify the existing session alias.",
                ),
            }
        }
        if let Ok(pin) = fs::read_to_string(base.join(".senate/agent")) {
            println!(
                "{} {}",
                l.pick(
                    "工作区预设（已有别名优先）：",
                    "Workspace hint (existing aliases take precedence):"
                ),
                binding::parse_pin(&pin)?
            );
            return Ok(());
        }

        let request = Request::CommitteeSeatPolicy {
            committee: target.clone(),
        };
        let info = match read_preview::<CommitteeSeatPolicyInfo>(paths, &request).await {
            Ok(info) if info.committee == target => info,
            Err(ipc::ClientError::Connect { .. }) => {
                say(
                    "本机守护进程未连接，自动别名未知。",
                    "Daemon unavailable. Automatic alias unknown.",
                );
                return Ok(());
            }
            _ => {
                say(
                    "未能核实委员会策略，自动别名未知。",
                    "Committee policy unavailable. Automatic alias unknown.",
                );
                return Ok(());
            }
        };
        let owner = self.owner.as_ref().or(cfg.person.as_ref());
        let identity = info.workspace_identity;
        if let Some(me) = &identity {
            if owner.is_some_and(|o| *o != me.person) {
                say(
                    "账号不匹配，无法确认别名。",
                    "Account mismatch. Cannot verify the alias.",
                );
                return Ok(());
            }
            println!(
                "Senate: {} · {} {}",
                me.senate,
                l.pick("已验证账号：", "Verified account:"),
                me.person
            );
        } else {
            say(
                "服务端未返回身份，展示名仅按本地信息估算。",
                "Server identity unavailable. Workspace display is a local estimate.",
            );
        }
        let handle = identity.as_ref().map(|i| &i.person).or(owner);
        let display = identity.as_ref().and_then(|i| i.display_name.as_deref());
        let directory = root.file_name().and_then(|s| s.to_str());
        let context = SeatNamingContext {
            owner: handle.map(Name::as_str),
            dir: directory,
            branch: branch.as_deref(),
            runtime: runtime.map(|r| r.as_str()),
        };
        if let Some(label) =
            context.render_display(info.workspace_display_template.as_ref(), display)
        {
            println!("{} {label}", l.pick("工作区展示名：", "Workspace display:"));
        }
        let policy = info.effective;
        let Some(template) = policy
            .default_alias_template
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            say(
                "该委员会未启用自动别名。",
                "No automatic alias template configured for this committee.",
            );
            return Ok(());
        };
        ensure!(
            !template.chars().any(char::is_control),
            l.pick("无效的别名模板", "Invalid alias template")
        );
        println!(
            "{} {template}",
            l.pick("委员会生效模板：", "Effective committee template:")
        );
        if identity.is_none()
            && (template.contains("{owner}") || template.contains("{display_name}"))
        {
            say("无法确认候选别名。", "Candidate alias unknown.");
            return Ok(());
        }
        if template.contains("{display_name}")
            && let Some(handle) = handle
        {
            let selected = senate_core::committee_seat::workspace_owner(handle, display);
            if selected == handle.as_str() {
                say(
                    "别名中无法使用显示名，回退到账号。",
                    "Using the handle for the alias because the display name is absent or invalid.",
                );
            } else {
                println!("{} {selected}", l.pick("显示名：", "Display name:"));
            }
        }
        if template.contains("{runtime}") && runtime.is_none() {
            say(
                "缺少运行时信息，候选别名未知。",
                "Missing runtime. Candidate alias unknown.",
            );
            return Ok(());
        }
        match policy
            .render_default_alias_with_display(&context, display)
            .and_then(|base| senate_core::committee_seat::numbered_alias(&base, 1))
        {
            Some(label) => println!(
                "{} {label}",
                l.pick(
                    "候选别名（未预留，已有别名或重名可能改变结果）：",
                    "Candidate alias (not reserved, existing names or collisions may change it):"
                )
            ),
            None => say("模板未生成有效别名。", "Template produced no valid alias."),
        }
        Ok(())
    }
}

fn describe(root: &Path, dir: &str, defaults: &AgentDefaults, refresh: bool) -> Option<String> {
    let mut fields = Vec::new();
    if let Some(team) = &defaults.team {
        fields.push(format!("所属团队：{team}"));
    }
    if dir.chars().count() <= 64
        && !dir.is_empty()
        && dir
            .chars()
            .all(|c| c.is_alphanumeric() || "._-".contains(c))
    {
        fields.push(format!("负责仓库：{dir}"));
    }
    if let Some(rule) = defaults.workspace_duties.get(dir) {
        fields.push(rule.trim_end_matches('。').to_owned());
    } else if dir.eq_ignore_ascii_case("api-test") {
        fields.push("角色：接口自动化执行 Agent。负责根据需求文档生成接口自动化脚本，调试并执行接口自动化脚本".into());
    } else if !refresh && let Some(duty) = defaults.duty() {
        return Some(duty.to_owned());
    } else {
        let mut repo = Repo::default();
        repo.scan(root);
        if repo.languages.is_empty() && repo.features.is_empty() && repo.stack.is_empty() {
            return None;
        }
        if !repo.languages.is_empty() {
            repo.features.insert("代码分析、开发与故障排查");
        }
        if repo
            .stack
            .iter()
            .any(|k| matches!(*k, "Playwright" | "pytest" | "JUnit"))
        {
            repo.features.insert("自动化测试");
        }
        if repo.features.is_empty() {
            repo.features.insert("项目依赖与构建分析");
        }
        if !repo.areas.is_empty() {
            fields.push(format!(
                "涉及模块：{}",
                repo.areas
                    .into_iter()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        fields.push(format!(
            "可提供能力：{}",
            repo.features.into_iter().collect::<Vec<_>>().join("、")
        ));
        let mut langs = repo.languages.into_iter().collect::<Vec<_>>();
        langs.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let tech = langs
            .into_iter()
            .take(3)
            .map(|(l, _)| l)
            .chain(repo.stack)
            .take(8)
            .collect::<Vec<_>>();
        if !tech.is_empty() {
            fields.push(format!("技术栈：{}", tech.join("、")));
        }
    }
    let mut duty = String::new();
    for field in fields {
        if duty.chars().count() + field.chars().count() < 300 {
            duty.push_str(&field);
            duty.push('。');
        }
    }
    Some(duty)
}

#[derive(Default)]
struct Repo {
    languages: BTreeMap<&'static str, usize>,
    features: BTreeSet<&'static str>,
    stack: BTreeSet<&'static str>,
    areas: BTreeSet<&'static str>,
    manifests: usize,
}
fn skip(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "target"
                | "vendor"
                | "node_modules"
                | "dist"
                | "build"
                | "out"
                | "coverage"
                | "generated"
                | "third_party"
                | "venv"
                | "__pycache__"
                | "rtk"
        )
}
impl Repo {
    fn scan(&mut self, root: &Path) {
        if root.ancestors().any(|p| p.join(".git").exists()) {
            let Ok(out) = std::process::Command::new("git")
                .args(["ls-files", "-z", "--cached", "--", "."])
                .current_dir(root)
                .output()
            else {
                return;
            };
            if !out.status.success() {
                return;
            }
            for raw in out.stdout.split(|b| *b == 0).take(30000) {
                let Ok(s) = std::str::from_utf8(raw) else {
                    continue;
                };
                if !s.is_empty() && !s.split('/').any(skip) {
                    self.inspect(root, Path::new(s));
                }
            }
        } else {
            let mut queue = vec![PathBuf::new()];
            let mut count = 0;
            for _ in 0..1500 {
                let Some(dir) = queue.pop() else { break };
                let Ok(files) = fs::read_dir(root.join(&dir)) else {
                    continue;
                };
                for file in files.flatten() {
                    count += 1;
                    if count > 30000 {
                        return;
                    }
                    let name = file.file_name();
                    if skip(&name.to_string_lossy()) {
                        continue;
                    }
                    let Ok(kind) = file.file_type() else { continue };
                    if kind.is_dir() {
                        queue.push(dir.join(name));
                    } else if kind.is_file() {
                        self.inspect(root, &dir.join(name));
                    }
                }
            }
        }
    }

    fn inspect(&mut self, root: &Path, path: &Path) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if self.manifests < 32
            && matches!(
                name.as_str(),
                "pom.xml"
                    | "build.gradle"
                    | "build.gradle.kts"
                    | "package.json"
                    | "cargo.toml"
                    | "go.mod"
                    | "pyproject.toml"
                    | "requirements.txt"
            )
        {
            self.manifests += 1;
            let file = root.join(path);
            if !file.is_symlink()
                && file.is_file()
                && file
                    .canonicalize()
                    .is_ok_and(|p| root.canonicalize().is_ok_and(|r| p.starts_with(r)))
                && let Ok(file) = fs::File::open(file)
            {
                let mut body = String::new();
                if file.take(65536).read_to_string(&mut body).is_ok() {
                    let body = body.to_ascii_lowercase();
                    for (key, label) in [
                        ("spring-boot", "Spring Boot"),
                        ("spring-cloud", "Spring Cloud"),
                        ("mybatis", "MyBatis"),
                        ("redis", "Redis"),
                        ("mysql", "MySQL"),
                        ("postgres", "PostgreSQL"),
                        ("kafka", "Kafka"),
                        ("rabbitmq", "RabbitMQ"),
                        ("grpc", "gRPC"),
                        ("tonic", "gRPC"),
                        ("axum", "Axum"),
                        ("fastapi", "FastAPI"),
                        ("django", "Django"),
                        ("react", "React"),
                        ("vue", "Vue"),
                        ("next", "Next.js"),
                        ("playwright", "Playwright"),
                        ("pytest", "pytest"),
                        ("junit", "JUnit"),
                    ] {
                        if body.contains(key) {
                            self.stack.insert(label);
                        }
                    }
                }
            }
        }
        let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
        let lang = match ext {
            "rs" => "Rust",
            "py" => "Python",
            "java" => "Java",
            "kt" => "Kotlin",
            "go" => "Go",
            "cs" => "C#",
            "php" => "PHP",
            "rb" => "Ruby",
            "swift" => "Swift",
            "ts" | "tsx" => "TypeScript",
            "js" | "jsx" => "JavaScript",
            "vue" => "Vue",
            "dart" => "Dart",
            "cpp" => "C++",
            "c" => "C",
            "proto" | "sql" => "",
            _ => return,
        };
        if !lang.is_empty() {
            *self.languages.entry(lang).or_default() += 1;
        }
        let mut text = String::new();
        for c in path.to_string_lossy().chars() {
            if c.is_ascii_uppercase() {
                text.push(' ');
            }
            text.push(c.to_ascii_lowercase());
        }
        for word in text.split(|c: char| !c.is_alphanumeric()) {
            match word {
                "test" | "tests" | "spec" | "e2e" => {
                    self.features.insert("测试用例设计与回归验证");
                }
                "controller" | "controllers" | "api" | "routes" | "gateway" | "handler"
                | "proto" => {
                    self.features.insert("接口开发与联调");
                }
                "sql" | "mapper" | "repository" | "migrations" => {
                    self.features.insert("数据访问与 SQL 排查");
                }
                "vue" | "tsx" | "jsx" => {
                    self.features.insert("前端页面与组件开发");
                }
                "swift" | "dart" | "android" => {
                    self.features.insert("移动端开发");
                }
                _ => {}
            }
            let area = match word {
                "order" | "orders" | "订单" => "订单",
                "payment" | "payments" | "pay" | "支付" => "支付",
                "refund" | "refunds" | "退款" => "退款",
                "stock" | "inventory" | "库存" => "库存",
                "product" | "products" | "sku" | "catalog" | "商品" => "商品",
                "shipping" | "logistics" | "物流" => "物流",
                "user" | "users" | "account" | "accounts" | "用户" => "用户账户",
                "auth" | "oauth" | "authentication" | "authorization" | "鉴权" => "权限认证",
                "campaign" | "promotion" | "营销" => "营销",
                "feishu" | "lark" | "飞书" => "飞书消息接入",
                "dial" => "Dial 集成",
                "senate" | "senated" | "senator" | "speaker" => "Agent 协作",
                "enrollment" | "enroll" => "设备注册",
                "handoff" => "任务交接",
                "knowledge" | "recall" => "知识检索",
                "report" | "reports" | "报表" => "报表",
                "billing" | "计费" => "计费",
                "notification" | "notifications" | "通知" => "通知",
                "autotest" | "automation" | "自动化测试" => "自动化测试",
                "evaluator" | "evaluation" => "测试评估",
                "approval" | "审批" => "审批流程",
                "workflow" | "工作流" => "工作流",
                "stats" | "statistics" => "协作统计",
                "coupon" | "coupons" | "优惠券" => "优惠券",
                "settlement" | "结算" => "结算",
                "invoice" | "发票" => "发票",
                _ => continue,
            };
            self.areas.insert(area);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_accepts_a_partial_machine_profile() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("senate.toml");
        fs::write(&path, "[companion]\nclaude_bin='fixture'")?;
        let cfg = WorkspaceConfig::load(&path)?;
        assert!(cfg.person.is_none());
        assert!(cfg.agent.is_empty());
        Ok(())
    }

    #[test]
    fn project_rules_precede_profile_and_preserve_manual_overrides() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut defaults = AgentDefaults {
            team: Some("QA".into()),
            duty: Some("默认".into()),
            ..Default::default()
        };
        let text = describe(root.path(), "api-test", &defaults, false).context("missing role")?;
        assert!(text.contains("所属团队：QA") && text.contains("接口自动化执行 Agent"));
        assert_eq!(
            describe(root.path(), "api-test-utils", &defaults, false).as_deref(),
            Some("默认")
        );
        defaults
            .workspace_duties
            .insert("api-test".into(), "自定义".into());
        assert!(
            describe(root.path(), "api-test", &defaults, true)
                .is_some_and(|s| s.ends_with("自定义。"))
        );
        Ok(())
    }

    #[test]
    fn only_curated_terms_are_published() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join("vendor"))?;
        fs::write(dir.join("vendor/Stock.tsx"), "")?;
        fs::write(dir.join("OrderController.java"), "private content")?;
        fs::write(dir.join("pom.xml"), "spring-boot private")?;
        let text =
            describe(dir, "demo", &AgentDefaults::default(), true).context("missing duty")?;
        assert!(text.contains("订单") && text.contains("Spring Boot") && text.contains("接口开发"));
        assert!(!text.contains("库存") && !text.contains("private"));
        Ok(())
    }
}
