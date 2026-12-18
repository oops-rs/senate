//! Optional team onboarding with a browser grant. The app secret never
//! leaves the server. Existing credentials can only be sent to their issuer.
use super::*;
use crate::config::AgentDefaults;
use anyhow::{bail, ensure};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use std::{fs, io, path::Path, time::Instant};
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

#[derive(Args, Default)]
#[group(id = "Enrollment")]
pub(super) struct Options {
    #[arg(long, conflicts_with_all = ["local", "person"], help = cli_help::locale().pick(
        "使用内置默认服务器，通过浏览器登录（已弃用，请改用 --server <url>）。",
        "Sign in to the built-in default server through a browser (deprecated: use --server <url>).",
    ))]
    commons: bool,
    #[arg(long, conflicts_with_all = ["local", "person"], help = cli_help::locale().pick(
        "所属团队，不授予额外权限。",
        "Team label. Grants no access.",
    ))]
    team: Option<String>,
    #[arg(long, conflicts_with_all = ["local", "person"], help = cli_help::locale().pick(
        "默认席位职责。",
        "Default seat duty.",
    ))]
    duty: Option<String>,
    #[arg(long, conflicts_with_all = ["local", "person", "config_only"], help = cli_help::locale().pick(
        "Senate 服务器地址（HTTPS，回环地址可用 HTTP），通过浏览器设备登录。",
        "Senate server URL (HTTPS, or HTTP on loopback) to sign in to through a browser.",
    ))]
    server: Option<String>,
    #[arg(long, conflicts_with_all = ["local", "person"], help = cli_help::locale().pick(
        "仅修改已有配置的团队和职责，不访问网络或安装服务。",
        "Change only the team and duty of an existing profile, with no network access or service install.",
    ))]
    config_only: bool,
}
impl Options {
    pub(super) fn requested(&self, path: &Path, local: bool, person: bool) -> bool {
        self.commons
            || self.team.is_some()
            || self.server.is_some()
            || self.duty.is_some()
            || self.config_only
            || (!local
                && !person
                && BridgeConfig::load_unchecked(path).is_ok_and(|c| {
                    let url = c.server_url.trim_end_matches('/');
                    // An enrolled profile: older ones carry
                    // `workspace_analysis = true`, all carry a team.
                    url == commons::DEFAULT_SERVER
                        || (!url.is_empty()
                            && (c.agent.workspace_analysis == Some(true) || c.agent.team.is_some()))
                }))
    }
}

fn field<'a>(doc: &'a DocumentMut, key: &str, l: Locale) -> anyhow::Result<Option<&'a str>> {
    doc.get(key)
        .map(|v| {
            v.as_str().with_context(|| {
                l.pick(
                    format!("senate.toml 中的 {key} 类型错误"),
                    format!("{key} in senate.toml has the wrong type"),
                )
            })
        })
        .transpose()
}

/// Set the team, and the duty with its team prefix. A value already
/// there is left as written.
fn update(doc: &mut DocumentMut, team: &str, duty: Option<&str>, l: Locale) -> anyhow::Result<()> {
    ensure!(
        !team.is_empty() && team.chars().count() <= 80 && !team.chars().any(char::is_control),
        "{}",
        l.pick(
            "团队须为 1 至 80 个可打印字符",
            "Use 1 to 80 printable characters for the team"
        )
    );
    if doc.get("agent").is_none() {
        doc["agent"] = Item::Table(Table::new());
    }
    let agent = doc["agent"]
        .as_table_like_mut()
        .context(l.pick("[agent] 必须是配置表", "[agent] must be a table"))?;
    let text = |key: &str, zh: &'static str, en: &'static str| {
        agent
            .get(key)
            .map(|v| v.as_str().map(str::to_owned).context(l.pick(zh, en)))
            .transpose()
    };
    let previous = text("team", "无效团队", "Invalid [agent] team")?.unwrap_or_default();
    let old = text("duty", "无效职责", "Invalid [agent] duty")?;
    let prefix = format!("所属团队：{previous}。");
    if let Some(text) = duty.or_else(|| old.as_deref().and_then(|s| s.strip_prefix(&prefix))) {
        let rendered = format!("所属团队：{team}。{}", text.trim());
        ensure!(
            !text.trim().is_empty()
                && rendered.chars().count() <= 300
                && !rendered.chars().any(char::is_control),
            "{}",
            l.pick(
                "职责须为单行非空文本，含团队前缀最多 300 字符",
                "Use a single non-empty line for the duty, at most 300 characters with the team prefix"
            )
        );
        if old.as_deref() != Some(&rendered) {
            set(agent, "duty", rendered);
        }
    }
    if previous != team {
        set(agent, "team", team);
    }
    Ok(())
}

/// Replace one string value, keeping the comment and spacing around it.
fn set(table: &mut dyn TableLike, key: &str, text: impl Into<String>) {
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(slot) => {
            let decor = slot.decor().clone();
            *slot = text.into().into();
            *slot.decor_mut() = decor;
        }
        None => {
            table.insert(key, value(text.into()));
        }
    }
}

fn save(path: &Path, original: Option<&str>, content: &str, l: Locale) -> anyhow::Result<()> {
    if original == Some(content) {
        return Ok(());
    }
    let parent = path
        .parent()
        .context(l.pick("无效的配置路径", "Invalid profile path"))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(content.as_bytes())?;
    file.as_file().sync_all()?;
    if let Some(old) = original {
        ensure!(
            !path.is_symlink() && fs::read_to_string(path)? == old,
            "{}",
            l.pick(
                "配置已被修改，请重新运行",
                "senate.toml changed meanwhile. Run setup again."
            )
        );
        file.persist(path).map_err(|e| e.error)?;
    } else {
        file.persist_noclobber(path).map_err(|e| e.error)?;
    }
    Ok(())
}

/// `commons::client`, which takes HTTPS only, plus plain HTTP on a loopback
/// host, as the daemon's API client allows.
fn client(base: &str, l: Locale) -> anyhow::Result<Client> {
    let https = match base.strip_prefix("http://") {
        Some(rest) if senate_a2a::client::is_loopback_url(base) => format!("https://{rest}"),
        _ => base.to_owned(),
    };
    commons::client(&https).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            l.pick(
                "请使用不含凭证、参数和片段的 HTTPS 地址（回环地址可用 HTTP）",
                "Use an HTTPS URL without credentials, query or fragment (HTTP only on loopback)"
            )
        )
    })
}

/// Send `req`, refusing a redirect: the client follows none, so a
/// credential never reaches the address it names.
async fn send(req: RequestBuilder, l: Locale) -> anyhow::Result<Response> {
    let res = req.send().await?;
    ensure!(
        !res.status().is_redirection(),
        "{}",
        l.pick(
            format!(
                "服务端返回重定向（{}），已拒绝跟随。请用 --server 指定最终地址。",
                res.status()
            ),
            format!(
                "The server answered with a redirect ({}), which Senate does not follow. Pass the final address with --server.",
                res.status()
            )
        )
    );
    Ok(res)
}

#[derive(Deserialize)]
struct Ticket {
    request: String,
    device_secret: String,
    user_code: String,
}
#[derive(Deserialize)]
struct Grant {
    person: Name,
    token: String,
    #[serde(default)]
    rotated: bool,
    token_id: Option<i64>,
}
#[derive(Deserialize)]
struct Me {
    person: Name,
}

async fn verify(
    http: &Client,
    base: &str,
    person: &str,
    token: &str,
    l: Locale,
) -> anyhow::Result<bool> {
    ensure!(
        token.bytes().all(|b| b.is_ascii_graphic()),
        "{}",
        l.pick("无效的设备凭据", "Invalid device credential")
    );
    let res = send(http.get(format!("{base}/v1/me")).bearer_auth(token), l).await?;
    if res.status() == StatusCode::UNAUTHORIZED {
        return Ok(false);
    }
    ensure!(
        res.status().is_success(),
        "{}",
        l.pick(
            format!("无法验证现有凭据（{}）", res.status()),
            format!("Could not verify the stored credential ({})", res.status())
        )
    );
    ensure!(
        res.json::<Me>().await?.person.as_str() == person,
        "{}",
        l.pick(
            "服务端账号与本地账号不一致，未写入配置",
            "The server's account differs from the profile's person. Nothing was written."
        )
    );
    Ok(true)
}

/// Server text fit for one terminal line: no escape sequences, control or
/// bidirectional characters, at most 200 characters.
fn one_line(text: &str) -> String {
    let mut clean = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                Some(']') => {
                    // An OSC string ends at BEL, ST or ESC '\\'.
                    let end = chars.find(|c| matches!(c, '\u{7}' | '\u{1b}' | '\u{9c}'));
                    if end == Some('\u{1b}') {
                        chars.next();
                    }
                }
                _ => {}
            },
            '\u{9b}' => {
                chars.find(|c| ('@'..='~').contains(c));
            }
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => clean.push(' '),
            c => clean.push(c),
        }
    }
    let words = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    match words.char_indices().nth(200) {
        Some((at, _)) => format!("{}…", &words[..at]),
        None => words,
    }
}

fn hex_field(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|c| c.is_ascii_hexdigit())
}
fn browser(url: &str) {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(windows))]
    let mut cmd = std::process::Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    let _ = cmd.arg(url).spawn();
}

/// How long to wait between claims. Unit tests poll a scripted server,
/// so they neither wait nor open a browser.
const POLL: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(2)
};

async fn authorize(
    http: &Client,
    base: &str,
    doc: &mut DocumentMut,
    l: Locale,
) -> anyhow::Result<()> {
    let expected = field(doc, "person", l)?;
    if let (Some(person), Some(token)) = (expected, field(doc, "token", l)?)
        && !token.is_empty()
        && verify(http, base, person, token, l).await?
    {
        println!(
            "{}",
            l.pick(
                format!("连接验证通过 · {person}"),
                format!("Connection verified · {person}")
            )
        );
        return Ok(());
    }
    let res = send(
        http.post(format!("{base}/v1/device/start"))
            .json(&serde_json::json!({})),
        l,
    )
    .await?;
    ensure!(
        res.status() != StatusCode::NOT_FOUND,
        "{}",
        l.pick(
            "服务端未启用设备登录，请检查设备登录开关和反向代理",
            "The server has device login disabled. Check its device login setting and reverse proxy."
        )
    );
    ensure!(
        res.status() == StatusCode::OK,
        "{}",
        l.pick(
            format!("发起设备登录失败：{}", res.status()),
            format!("Could not start device login: {}", res.status())
        )
    );
    let ticket: Ticket = res.json().await?;
    ensure!(
        hex_field(&ticket.request, 48)
            && hex_field(&ticket.device_secret, 48)
            && hex_field(&ticket.user_code, 8),
        "{}",
        l.pick("无效的设备登录请求", "Invalid device login response")
    );
    let url = format!("{base}/v1/device/verify?request={}", ticket.request);
    let code = &ticket.user_code;
    println!(
        "{}",
        l.pick(
            format!("请在本机浏览器输入验证码 {code} 并完成登录（5 分钟内有效）。\n{url}"),
            format!(
                "Enter code {code} in the browser on this machine and finish signing in (valid for 5 minutes).\n{url}"
            )
        )
    );
    if !cfg!(test) {
        browser(&url);
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(300) {
        let claim = http
            .post(format!("{base}/v1/device/claim"))
            .json(&serde_json::json!({
                "request": ticket.request,
                "device_secret": ticket.device_secret,
                "expected_person": expected,
            }));
        let res = send(claim, l).await?;
        match res.status() {
            StatusCode::ACCEPTED => {
                tokio::time::sleep(POLL).await;
                continue;
            }
            StatusCode::OK => {}
            StatusCode::CONFLICT => bail!(
                "{}",
                l.pick(
                    "账号不匹配，已保留原配置",
                    "The signed-in account does not match. The profile is unchanged."
                )
            ),
            StatusCode::FORBIDDEN => {
                #[derive(Deserialize)]
                struct Denied {
                    reason: String,
                }
                let reason = res
                    .json::<Denied>()
                    .await
                    .map(|d| one_line(&d.reason))
                    .unwrap_or_default();
                bail!(
                    "{}",
                    l.pick(
                        format!("服务端策略拒绝了此次登录：{reason}。已保留原配置"),
                        format!("The server's policy denied this sign-in: {reason}. The profile is unchanged.")
                    )
                )
            }
            StatusCode::BAD_REQUEST => bail!(
                "{}",
                l.pick(
                    "设备登录请求无效或已过期，请重新运行 senate setup",
                    "The device login request is invalid or has expired. Run senate setup again."
                )
            ),
            other => bail!(
                "{}",
                l.pick(
                    format!("设备登录失败：{other}"),
                    format!("Device login failed: {other}")
                )
            ),
        }
        let grant: Grant = res.json().await?;
        ensure!(
            expected.is_none_or(|p| p == grant.person.as_str()) && !grant.token.is_empty(),
            "{}",
            l.pick(
                "授权账号不匹配或凭据无效",
                "The granted account does not match, or its credential is empty."
            )
        );
        ensure!(
            verify(http, base, grant.person.as_str(), &grant.token, l).await?,
            "{}",
            l.pick("新凭据验证失败", "The new credential failed verification.")
        );
        if grant.rotated {
            println!(
                "{}",
                l.pick(
                    "已达到设备凭据上限，最早的设备凭据已失效。",
                    "Device credential limit reached. The oldest device credential was revoked."
                )
            );
        }
        if let Some(id) = grant.token_id {
            println!(
                "{}",
                l.pick(
                    format!("已签发设备凭据 #{id}，可在服务端吊销。"),
                    format!("Issued device credential #{id}. Your server can revoke it.")
                )
            );
        }
        doc["person"] = value(grant.person.to_string());
        doc["token"] = value(grant.token);
        doc["server_url"] = value(base);
        if doc.get("locale").is_none() {
            doc["locale"] = value("zh");
        }
        return Ok(());
    }
    bail!("{}", l.pick("设备登录超时", "Device login timed out"))
}

/// What `senate join` reads of the profile to decide on analysis.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Analysis {
    server_url: String,
    agent: AgentDefaults,
}

pub(super) fn run(
    options: Options,
    path: &Path,
    preview: bool,
    yes: bool,
    output: Output,
) -> anyhow::Result<()> {
    let l = BridgeConfig::locale_at(path);
    ensure!(
        !path.is_symlink(),
        "{}",
        l.pick("配置路径不得为软链接", "senate.toml must not be a symlink")
    );
    let original = if path.try_exists()? {
        Some(fs::read_to_string(path)?)
    } else {
        None
    };
    let mut doc = original
        .as_deref()
        .unwrap_or_default()
        .parse::<DocumentMut>()
        .map_err(|_| {
            anyhow::anyhow!(
                "{}",
                l.pick("senate.toml 格式有误", "senate.toml is not valid TOML")
            )
        })?;
    ensure!(
        original.is_none() || field(&doc, "person", l)?.is_some(),
        "{}",
        l.pick("本地配置缺少 person", "The profile has no person")
    );
    ensure!(
        !options.config_only || original.is_some(),
        "{}",
        l.pick(
            "请先完成设备登录：senate setup --server <url>",
            "Sign in first: senate setup --server <url>"
        )
    );
    let existing = field(&doc, "server_url", l)?.map(|s| s.trim_end_matches('/'));
    let fallback = options.server.is_none() && existing.is_none();
    let base = options
        .server
        .as_deref()
        .or(existing)
        .unwrap_or(commons::DEFAULT_SERVER)
        .trim_end_matches('/')
        .to_owned();
    if !options.config_only {
        if fallback {
            eprintln!(
                "{}",
                l.pick(
                    format!(
                        "senate：未指定服务器，将使用内置默认地址 {base}。此回退已弃用，请改用 senate setup --server <url>。"
                    ),
                    format!(
                        "senate: no server given, so setup uses the built-in host {base}. This fallback is deprecated: run senate setup --server <url>."
                    )
                )
            );
        }
        ensure!(
            original.is_none() || existing == Some(&base),
            "{}",
            l.pick(
                "服务地址与已有配置不一致，不发送凭据",
                "The server differs from the profile's server_url. No credential was sent."
            )
        );
        client(&base, l)?;
    }
    let old = doc
        .get("agent")
        .and_then(|a| a.get("team"))
        .and_then(Item::as_str)
        .unwrap_or_default();
    let mut team = options.team.unwrap_or_default();
    if team.is_empty() && !preview && !yes && on_a_terminal() {
        print!(
            "{}",
            l.pick(
                format!("所属团队（回车保留 {old}）："),
                format!("Team (Enter keeps {old}): ")
            )
        );
        io::stdout().flush()?;
        io::stdin().read_line(&mut team)?;
    }
    let team = if team.trim().is_empty() {
        old.to_owned()
    } else {
        team.trim().to_owned()
    };
    if preview && team.is_empty() {
        println!(
            "{}",
            l.pick(
                "请使用 --team 指定团队，未修改配置",
                "Pass --team to preview. Nothing was changed."
            )
        );
        return Ok(());
    }
    update(&mut doc, &team, options.duty.as_deref(), l)?;
    println!("{}{team}", l.pick("所属团队：", "Team: "));
    if !options.config_only {
        println!(
            "{}",
            l.pick(
                format!("验证身份并配置客户端及服务：{base}"),
                format!("Verify your identity, then configure the client and service: {base}")
            )
        );
    }
    let profile: Analysis = toml::from_str(&doc.to_string()).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            l.pick(
                "senate.toml 中的 [agent] 设置无效",
                "Invalid [agent] settings in senate.toml"
            )
        )
    })?;
    let host = if options.config_only {
        profile.server_url.trim_end_matches('/')
    } else {
        &base
    };
    if workspace::analyzes(host, &profile.agent) {
        let host = if host.is_empty() {
            l.pick("本机 Senate", "the local Senate")
        } else {
            host
        };
        println!(
            "{}",
            l.pick(
                format!(
                    "senate join 加入具名委员会时，会在本地读取目录名、语言和模块，推断席位职责并发布到 {host}。关闭方法：在 senate.toml 设置 [agent] workspace_analysis = false，或使用 senate join --no-duty。"
                ),
                format!(
                    "When senate join names a committee, Senate reads the directory name, languages and modules locally, infers a seat duty and posts it to {host}. To turn this off, set [agent] workspace_analysis = false in senate.toml or pass senate join --no-duty."
                )
            )
        );
    }
    if preview {
        return Ok(());
    }
    if !yes {
        ensure!(
            on_a_terminal(),
            "{}",
            l.pick(
                "非交互模式请用 --yes 确认配置，或 --preview 预览",
                "Without a terminal, add --yes to apply or --preview to preview."
            )
        );
        print!("{}", l.pick("执行配置？[y/N] ", "Apply this setup? [y/N] "));
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "y" | "yes" | "是"
        ) {
            return Ok(());
        }
    }
    super::require_host_operator()?;
    if !options.config_only {
        runtime(false)?
            .block_on(async { authorize(&client(&base, l)?, &base, &mut doc, l).await })?;
    }
    let updated = doc.to_string();
    toml::from_str::<BridgeConfig>(&updated).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            l.pick(
                "生成的配置无法由 Senate 读取，已保留原配置",
                "Senate could not read the resulting profile. The original is kept."
            )
        )
    })?;
    save(path, original.as_deref(), &updated, l)?;
    if !options.config_only {
        super::onboarding::finish_remote(output)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const EN: Locale = Locale::En;
    const HEX48: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn preserves_profile_and_detects_external_edits() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("senate.toml");
        let source = "# retained\nperson='alice'\ntoken='mock'\n[agent]\nduty='manual'\n";
        save(&path, None, source, EN)?;
        let mut doc = source.parse::<DocumentMut>()?;
        update(&mut doc, "QA", None, EN)?;
        assert_eq!(doc["agent"]["duty"].as_str(), Some("manual"));
        assert!(doc["agent"].get("workspace_analysis").is_none());
        update(&mut doc, "QA", Some("测试"), EN)?;
        update(&mut doc, "Team2", None, EN)?;
        assert_eq!(doc["agent"]["duty"].as_str(), Some("所属团队：Team2。测试"));
        save(&path, Some(source), &doc.to_string(), EN)?;
        assert!(save(&path, Some(source), source.trim(), EN).is_err());
        assert!(fs::read_to_string(&path)?.contains("# retained"));
        assert_eq!(
            BridgeConfig::load_unchecked(&path)?.agent.team.as_deref(),
            Some("Team2")
        );
        let mut doc = "[agent]\nteam = 'QA'   # team\nduty = \"所属团队：QA。测试\"  # duty\n"
            .parse::<DocumentMut>()?;
        update(&mut doc, "QA2", None, EN)?;
        assert_eq!(
            doc.to_string(),
            "[agent]\nteam = \"QA2\"   # team\nduty = \"所属团队：QA2。测试\"  # duty\n"
        );
        Ok(())
    }

    #[test]
    fn enrollment_takes_https_or_loopback_http_and_rejects_a_malformed_ticket() {
        for bad in [
            "http://example.test",
            "http://127.0.0.1.example.test",
            "http://user@127.0.0.1:1",
            "http://127.0.0.1:1?x=y",
            "https://user@example.test",
            "https://example.test?x=y",
            "https://example.test/#x",
        ] {
            assert!(client(bad, EN).is_err(), "{bad}");
        }
        for good in [
            "https://example.test",
            "http://127.0.0.1:1",
            "http://localhost:1",
            "http://[::1]:1",
        ] {
            assert!(client(good, EN).is_ok(), "{good}");
        }
        assert!(!hex_field("abcd&123", 8));
        assert!(!hex_field("123", 8));
        assert!(hex_field("abcde123", 8));
    }

    /// One request as the fake server saw it.
    #[derive(Debug)]
    struct Seen {
        path: String,
        auth: Option<String>,
        body: serde_json::Value,
    }

    /// A loopback HTTP/1.1 server. Each request gets the first scripted
    /// reply for its path (500 when none is left), and a 3xx names
    /// `/elsewhere` on the same server.
    struct Fake {
        base: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Fake {
        async fn start(replies: Vec<(&'static str, u16, serde_json::Value)>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (log, location) = (Arc::clone(&seen), format!("{base}/elsewhere"));
            tokio::spawn(async move {
                let mut replies = replies;
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let end = loop {
                        let n = sock.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "request ended early");
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let head = String::from_utf8(buf[..end].to_vec()).unwrap();
                    let header = |name: &str| {
                        head.lines().find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                        })
                    };
                    let len: usize = header("content-length").map_or(0, |v| v.parse().unwrap());
                    while buf.len() < end + len {
                        let n = sock.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "body ended early");
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let path = head.split(' ').nth(1).unwrap().to_owned();
                    let body = serde_json::from_slice(&buf[end..end + len])
                        .unwrap_or(serde_json::Value::Null);
                    let (status, reply) = match replies.iter().position(|r| r.0 == path) {
                        Some(i) => {
                            let (_, status, reply) = replies.remove(i);
                            let reply = match reply {
                                serde_json::Value::String(text) => text,
                                json => json.to_string(),
                            };
                            (status, reply)
                        }
                        None => (500, String::new()),
                    };
                    log.lock().unwrap().push(Seen {
                        path,
                        auth: header("authorization"),
                        body,
                    });
                    let redirect = if (300..400).contains(&status) {
                        format!("Location: {location}\r\n")
                    } else {
                        String::new()
                    };
                    let response = format!(
                        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{redirect}\r\n{reply}",
                        reply.len()
                    );
                    sock.write_all(response.as_bytes()).await.unwrap();
                    let _ = sock.shutdown().await;
                }
            });
            Self { base, seen }
        }

        fn paths(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.path.clone())
                .collect()
        }

        async fn authorize(&self, doc: &mut DocumentMut) -> anyhow::Result<()> {
            authorize(&client(&self.base, EN)?, &self.base, doc, EN).await
        }
    }

    fn ticket() -> serde_json::Value {
        // Fields a client does not know, such as `expires_in`, are ignored.
        serde_json::json!({"request": HEX48, "device_secret": HEX48, "user_code": "abcd1234", "expires_in": 300})
    }

    #[tokio::test]
    async fn device_login_writes_the_grant_after_pending_claims() {
        let fake = Fake::start(vec![
            ("/v1/device/start", 200, ticket()),
            ("/v1/device/claim", 202, serde_json::json!({})),
            ("/v1/device/claim", 202, serde_json::json!({})),
            (
                "/v1/device/claim",
                200,
                serde_json::json!({"person": "alice", "token": "tok-new", "rotated": true, "token_id": 7}),
            ),
            ("/v1/me", 200, serde_json::json!({"person": "alice"})),
        ])
        .await;
        let mut doc = DocumentMut::new();
        fake.authorize(&mut doc).await.unwrap();
        assert_eq!(doc["person"].as_str(), Some("alice"));
        assert_eq!(doc["token"].as_str(), Some("tok-new"));
        assert_eq!(doc["server_url"].as_str(), Some(fake.base.as_str()));
        assert_eq!(
            fake.paths(),
            [
                "/v1/device/start",
                "/v1/device/claim",
                "/v1/device/claim",
                "/v1/device/claim",
                "/v1/me"
            ]
        );
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen[0].body, serde_json::json!({}));
        assert_eq!(
            seen[1].body,
            serde_json::json!({"request": HEX48, "device_secret": HEX48, "expected_person": null})
        );
        assert_eq!(seen[4].auth.as_deref(), Some("Bearer tok-new"));
    }

    #[tokio::test]
    async fn disabled_mismatched_and_redirected_logins_change_nothing() {
        let source = "person='alice' # kept\ntoken=''\n";
        let cases = [
            (
                vec![("/v1/device/start", 404, serde_json::json!({}))],
                "device login disabled",
            ),
            (
                vec![
                    ("/v1/device/start", 200, ticket()),
                    ("/v1/device/claim", 409, serde_json::json!({})),
                ],
                "does not match",
            ),
            (
                vec![
                    ("/v1/device/start", 200, ticket()),
                    (
                        "/v1/device/claim",
                        403,
                        serde_json::json!({"reason": "\u{1b}[31mNot\u{202e} in\nQA\u{1b}]0;x\u{7}"}),
                    ),
                ],
                "policy denied this sign-in: Not in QA. The profile",
            ),
            (
                vec![
                    ("/v1/device/start", 200, ticket()),
                    (
                        "/v1/device/claim",
                        400,
                        "Invalid or expired device request".into(),
                    ),
                ],
                "invalid or has expired",
            ),
            (
                vec![
                    ("/v1/device/start", 200, ticket()),
                    (
                        "/v1/device/claim",
                        502,
                        "<html>upstream \u{1b}[2J</html>".into(),
                    ),
                ],
                "Device login failed: 502 Bad Gateway",
            ),
            (
                vec![
                    ("/v1/device/start", 200, ticket()),
                    ("/v1/device/claim", 500, serde_json::json!({})),
                ],
                "Device login failed: 500 Internal Server Error",
            ),
            (
                vec![("/v1/device/start", 302, serde_json::json!({}))],
                "redirect (302 Found)",
            ),
            (
                vec![
                    ("/v1/device/start", 200, ticket()),
                    ("/v1/device/claim", 307, serde_json::json!({})),
                ],
                "redirect (307 Temporary Redirect)",
            ),
        ];
        for (replies, expected) in cases {
            let fake = Fake::start(replies).await;
            let mut doc = source.parse::<DocumentMut>().unwrap();
            let err = fake.authorize(&mut doc).await.unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            assert!(
                !err.contains("upstream") && !err.contains('\u{1b}'),
                "{err}"
            );
            assert_eq!(doc.to_string(), source);
            assert!(!fake.paths().contains(&"/elsewhere".to_owned()));
            if let Some(claim) = fake.seen.lock().unwrap().get(1) {
                assert_eq!(claim.body["expected_person"], "alice");
            }
        }
        // The stored token goes to its issuer only, never to a redirect.
        let fake = Fake::start(vec![("/v1/me", 301, serde_json::json!({}))]).await;
        let mut doc = "person='alice'\ntoken='tok-old'\n".parse().unwrap();
        let err = fake.authorize(&mut doc).await.unwrap_err().to_string();
        assert!(err.contains("redirect"), "{err}");
        assert_eq!(fake.paths(), ["/v1/me"]);
    }

    #[test]
    fn server_text_is_one_short_plain_line() {
        assert_eq!(
            one_line("a\u{1b}[1;31mb\u{9b}0mc\td\u{2066}e\u{1b}]8;;x\u{1b}\\f"),
            "abc def"
        );
        let long = one_line(&"字".repeat(300));
        assert_eq!(long.chars().count(), 201);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn messages_follow_the_profile_locale() {
        assert!(
            update(&mut DocumentMut::new(), "", None, Locale::Zh)
                .unwrap_err()
                .to_string()
                .contains("团队")
        );
        assert!(
            update(&mut DocumentMut::new(), "", None, EN)
                .unwrap_err()
                .to_string()
                .contains("team")
        );
    }

    /// A profile Commons enrollment wrote before `workspace_analysis` was
    /// no longer set by setup.
    const OLD: &str = "# Commons\nperson = 'alice'\ntoken = \"tok-alice\"\nserver_url = 'https://commons.wenext.technology'\nlocale = 'zh'\n\n[agent]\nteam = 'QA'   # team\nduty = \"所属团队：QA。测试\"\nworkspace_analysis = true\n";

    #[tokio::test]
    async fn an_old_commons_profile_reenrolls_by_reusing_its_token_and_keeps_every_key() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("senate.toml");
        fs::write(&path, OLD).unwrap();
        assert!(Options::default().requested(&path, false, false));
        // Every key stays as written when setup keeps the team.
        let mut doc = OLD.parse::<DocumentMut>().unwrap();
        update(&mut doc, "QA", None, EN).unwrap();
        assert_eq!(doc.to_string(), OLD);
        // The same profile on a loopback server: one /v1/me with its token.
        let fake = Fake::start(vec![(
            "/v1/me",
            200,
            serde_json::json!({"person": "alice"}),
        )])
        .await;
        let local = OLD.replace("https://commons.wenext.technology", &fake.base);
        let mut doc = local.parse::<DocumentMut>().unwrap();
        fake.authorize(&mut doc).await.unwrap();
        assert_eq!(doc.to_string(), local);
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/v1/me");
        assert_eq!(seen[0].auth.as_deref(), Some("Bearer tok-alice"));
    }

    #[test]
    fn only_an_enrolled_profile_routes_plain_setup_to_enrollment() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("senate.toml");
        for (profile, enrolled) in [
            ("person='alice'\n[local]\nlisten='127.0.0.1:7000'\n", false),
            (
                "person='alice'\n[local]\n[agent]\nteam='QA'\nworkspace_analysis=true\n",
                false,
            ),
            (
                "person='alice'\nserver_url='https://senate.example'\ntoken='t'\n",
                false,
            ),
            (
                "person='alice'\nserver_url='https://senate.example'\n[agent]\nteam='QA'\n",
                true,
            ),
            (
                "person='alice'\nserver_url='https://senate.example'\n[agent]\nworkspace_analysis=true\n",
                true,
            ),
        ] {
            fs::write(&path, profile).unwrap();
            let options = Options::default();
            assert_eq!(
                options.requested(&path, false, false),
                enrolled,
                "{profile}"
            );
            assert!(!options.requested(&path, true, false), "{profile}");
        }
    }

    #[test]
    fn previews_send_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("senate.toml");
        let output = Output {
            terminal: None,
            verbose: false,
        };
        let options = || Options {
            team: Some("QA".into()),
            ..Options::default()
        };
        // A new profile, then an enrolled one, at the loopback server.
        run(
            Options {
                server: Some(base.clone()),
                ..options()
            },
            &path,
            true,
            false,
            output,
        )
        .unwrap();
        assert!(!path.exists());
        let profile = OLD.replace("https://commons.wenext.technology", &base);
        fs::write(&path, &profile).unwrap();
        run(options(), &path, true, false, output).unwrap();
        run(
            Options {
                config_only: true,
                ..options()
            },
            &path,
            true,
            false,
            output,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), profile);
        // Nothing connected: the backlog is empty.
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
