//! Rendering a committee brief within a character budget.

use chrono::{DateTime, Utc};
use sins::{
    Address, Brief, Locale, OrderScope, PresenceState, Seq, brief::BriefDecision,
    continuity::short_commit,
};
use std::collections::HashMap;
use std::fmt::Write as _;

/// Default budget used by the MCP resource.
pub const DEFAULT_MARKDOWN_CHARS: usize = 8_000;

/// Senate's localized Markdown presentation of a structured brief.
pub trait BriefMarkdown {
    /// The brief as Markdown in `locale`, at most `max_chars` characters.
    /// Sections are dropped from the end (participants, then presence, then
    /// checkpoints, then open questions) before decisions are cut, and the
    /// oldest decisions go first. Ages are relative to now.
    fn to_markdown(&self, locale: Locale, max_chars: usize) -> String {
        self.to_markdown_at(locale, max_chars, Utc::now())
    }

    /// Render with ages relative to a caller-supplied time.
    fn to_markdown_at(&self, locale: Locale, max_chars: usize, now: DateTime<Utc>) -> String;
}

impl BriefMarkdown for Brief {
    fn to_markdown_at(&self, locale: Locale, max_chars: usize, now: DateTime<Utc>) -> String {
        let mut header = header_markdown(self, locale);
        header.push_str(&governance_markdown(self, locale));
        let mut decisions = self.decisions.as_slice();
        let tails = [
            decision_notes_markdown(self, locale, now),
            digest_markdown(self, locale),
            memory_markdown(self, locale),
            open_questions_markdown(self, locale),
            checkpoints_markdown(self, locale, now),
            presence_markdown(self, locale),
            participants_markdown(self, locale),
        ];
        loop {
            let mut out = header.clone();
            out.push_str(&decisions_markdown(decisions, self.decisions.len(), locale));
            for tail in &tails {
                if out.chars().count() + tail.chars().count() > max_chars {
                    break;
                }
                out.push_str(tail);
            }
            if out.chars().count() <= max_chars || decisions.is_empty() {
                return cut(&out, max_chars);
            }
            decisions = &decisions[1..];
        }
    }
}
fn header_markdown(brief: &Brief, locale: Locale) -> String {
    let (committee, head) = (&brief.committee, brief.head);
    let mut out = match locale {
        Locale::Zh => format!("# 简报：{committee}（截至 seq {head}）\n"),
        Locale::En => format!("# Brief: {committee} (through seq {head})\n"),
    };
    if let Some(top) = &brief.top {
        let heading = match (locale, top.through, top.stale) {
            (Locale::Zh, None, false) => format!("当前最关键的三件事（seq {}）", top.seq),
            (Locale::En, None, false) => format!("Top of mind (seq {})", top.seq),
            (Locale::Zh, Some(through), false) => {
                format!(
                    "当前最关键的三件事（seq {}，覆盖至 seq {through}）",
                    top.seq
                )
            }
            (Locale::En, Some(through), false) => {
                format!("Top of mind (seq {}, through seq {through})", top.seq)
            }
            (Locale::Zh, Some(through), true) => format!(
                "当前最关键的三件事（seq {}，覆盖至 seq {through}，已过期——其后有新决定）",
                top.seq
            ),
            (Locale::En, Some(through), true) => format!(
                "Top of mind (seq {}, through seq {through}, stale — newer decisions recorded)",
                top.seq
            ),
            (Locale::Zh, None, true) => {
                format!(
                    "当前最关键的三件事（seq {}，已过期——其后有新决定）",
                    top.seq
                )
            }
            (Locale::En, None, true) => {
                format!(
                    "Top of mind (seq {}, stale — newer decisions recorded)",
                    top.seq
                )
            }
        };
        let _ = write!(out, "\n## {heading}\n\n{}\n", top.body.trim());
    }
    if !brief.groups.is_empty() {
        let _ = write!(
            out,
            "\n## {}\n\n",
            locale.pick("已绑定的群", "Bound groups")
        );
        for g in &brief.groups {
            let name = g.group_name.as_deref().unwrap_or(&g.group_id);
            let _ = match locale {
                Locale::Zh => writeln!(out, "- {name}（{}:{}）", g.platform, g.group_id),
                Locale::En => writeln!(out, "- {name} ({}:{})", g.platform, g.group_id),
            };
        }
    }
    out
}

/// Active agendas, open proposals and active standing orders; nothing
/// when there are none.
fn governance_markdown(brief: &Brief, locale: Locale) -> String {
    let mut out = String::new();
    if !brief.agendas.is_empty() {
        let _ = write!(out, "\n## {}\n\n", locale.pick("议程", "Agendas"));
        for a in &brief.agendas {
            let title = one_line(&a.title);
            let _ = match locale {
                Locale::Zh => write!(out, "- {title}（{}，seq {}）", a.name, a.seq),
                Locale::En => write!(out, "- {title} ({}, seq {})", a.name, a.seq),
            };
            if !a.summary.is_empty() {
                let _ = write!(out, "{}{}", colon(locale), one_line(&a.summary));
            }
            out.push('\n');
        }
    }
    if brief.open_proposals > 0 {
        let heading = match locale {
            Locale::Zh => format!("待表决的议案（{} 项）", brief.open_proposals),
            Locale::En => format!("Open proposals ({})", brief.open_proposals),
        };
        let _ = write!(out, "\n## {heading}\n\n");
        for p in &brief.proposals {
            let effect = match (p.effect.as_str(), locale) {
                ("agenda", Locale::Zh) => "议程",
                ("standing_order", Locale::Zh) => "常设令",
                (_, Locale::Zh) => "决定",
                ("agenda", Locale::En) => "agenda",
                ("standing_order", Locale::En) => "standing order",
                (_, Locale::En) => "decision",
            };
            let _ = writeln!(
                out,
                "- seq {} · {} · {}{}{}",
                p.seq,
                effect,
                p.author.in_text(),
                colon(locale),
                one_line(&p.title)
            );
        }
    }
    if !brief.orders.is_empty() {
        let _ = write!(
            out,
            "\n## {}\n\n",
            locale.pick("生效中的常设令", "Standing orders in force")
        );
        for o in &brief.orders {
            let mut how = Vec::new();
            if let Some(schedule) = &o.schedule {
                how.push(format!("cron {schedule}"));
            }
            if o.intake {
                how.push(locale.pick("接收外部事项", "takes intake").to_owned());
            }
            if let OrderScope::Worktree { machine, repo } = &o.scope {
                how.push(match locale {
                    Locale::Zh => format!("在 {machine} 的 {repo} 工作树中运行"),
                    Locale::En => format!("runs in a worktree of {repo} on {machine}"),
                });
            }
            let _ = writeln!(
                out,
                "- {} · rev {}{}{} ({})",
                o.name,
                o.revision,
                colon(locale),
                one_line(&o.title),
                how.join(", ")
            );
        }
    }
    out
}

/// What follows "None recorded yet." under Decisions: the agents' own
/// DECISIONS notes, said to be exactly that. Like every tail it is
/// left out when the brief has no room for it.
fn decision_notes_markdown(brief: &Brief, locale: Locale, now: DateTime<Utc>) -> String {
    if brief.decision_notes.is_empty() {
        return String::new();
    }
    let mut out = String::from(locale.pick(
        "\n各 agent 在最近的检查点里记下的决定（它们自己的 DECISIONS 笔记，未经任何人确认）：\n\n",
        "\nWhat agents noted as decided in their latest checkpoints (their own DECISIONS \
             notes, confirmed by no one):\n\n",
    ));
    for n in &brief.decision_notes {
        let _ = writeln!(
            out,
            "- {} · seq {} · {}{}",
            Address::senator(&n.agent).in_text(),
            n.seq,
            age(now, n.ts, locale),
            colon(locale).trim_end()
        );
        for line in n.notes.lines().filter(|line| !line.trim().is_empty()) {
            let _ = writeln!(out, "  {}", line.trim_end());
        }
    }
    out
}

fn digest_markdown(brief: &Brief, locale: Locale) -> String {
    let Some(digest) = &brief.digest else {
        return String::new();
    };
    let mut out = match locale {
        Locale::Zh => format!(
            "\n## 近况（seq {}，截至 seq {}）\n\n",
            digest.seq, digest.payload.through
        ),
        Locale::En => format!(
            "\n## Latest discussion (seq {}, through seq {})\n\n",
            digest.seq, digest.payload.through
        ),
    };
    for point in &digest.payload.points {
        let _ = writeln!(
            out,
            "- {}{}",
            one_line(&point.text),
            refs_words(&point.refs, locale)
        );
    }
    out
}

fn memory_markdown(brief: &Brief, locale: Locale) -> String {
    if brief.memory.is_empty() {
        return String::new();
    }
    let mut out = format!("\n## {}\n\n", locale.pick("我们知道的", "What we know"));
    for point in &brief.memory {
        let _ = writeln!(
            out,
            "- seq {} · {}{}",
            point.seq,
            one_line(&point.text),
            refs_words(&point.refs, locale)
        );
    }
    out
}

fn open_questions_markdown(brief: &Brief, locale: Locale) -> String {
    if brief.open_questions.is_empty() {
        return String::new();
    }
    let mut out = format!("\n## {}\n\n", locale.pick("待回答的问题", "Open questions"));
    for q in &brief.open_questions {
        let to =
            q.to.iter()
                .map(Address::in_text)
                .collect::<Vec<_>>()
                .join(locale.pick("、", ", "));
        let _ = writeln!(
            out,
            "- seq {} · {} → {to}{}{}",
            q.seq,
            q.from.in_text(),
            colon(locale),
            one_line(&q.body)
        );
    }
    out
}

fn checkpoints_markdown(brief: &Brief, locale: Locale, now: DateTime<Utc>) -> String {
    if brief.checkpoints.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\n## {}\n\n",
        locale.pick("最近检查点", "Latest checkpoints")
    );
    let summaries: Vec<_> = brief
        .checkpoints
        .iter()
        .map(|c| one_line(&c.body))
        .collect();
    let latest: HashMap<_, _> = summaries
        .iter()
        .zip(&brief.checkpoints)
        .map(|(summary, c)| (summary, c.seq))
        .collect();
    for (c, summary) in brief.checkpoints.iter().zip(&summaries) {
        let at = match (&c.branch, &c.commit) {
            (Some(branch), Some(commit)) => {
                let pushed = match c.pushed {
                    Some(true) => locale.pick("，已推送", ", pushed"),
                    Some(false) => locale.pick("，未推送", ", not pushed"),
                    None => "",
                };
                format!(" · {branch}@{}{pushed}", short_commit(commit))
            }
            _ => c
                .refs
                .as_ref()
                .and_then(|r| r.branch.as_deref().or(r.commit.as_deref()))
                .map(|r| format!(" · {r}"))
                .unwrap_or_default(),
        };
        let _ = write!(
            out,
            "- {} {}{at} · {} · seq {}",
            Address::senator(&c.agent).in_text(),
            locale.pick("最近检查点", "latest checkpoint"),
            age(now, c.ts, locale),
            c.seq
        );
        if !summary.is_empty() && latest.get(summary) == Some(&c.seq) {
            let _ = write!(out, "{}{summary}", colon(locale));
        }
        out.push('\n');
    }
    out
}

fn presence_markdown(brief: &Brief, locale: Locale) -> String {
    if brief.presence.is_empty() {
        return String::new();
    }
    let mut out = format!("\n## {}\n\n", locale.pick("在场", "Presence"));
    for p in &brief.presence {
        let _ = write!(
            out,
            "- {} {}",
            Address::senator(&p.agent).in_text(),
            crate::continuity::presence_label(p.state, p.paused, p.hosted, locale)
        );
        if let Some(owner) = &p.new_owner {
            let _ = write!(out, " → {}", Address::senator(owner).in_text());
        }
        if p.state != PresenceState::Online {
            let since = p.since.format("%Y-%m-%d %H:%M UTC");
            let _ = match locale {
                Locale::Zh => write!(out, "（自 {since} 起）"),
                Locale::En => write!(out, " since {since}"),
            };
        }
        if let Some(lag) = p.lag.filter(|l| *l > 0) {
            let behind = lag_words(lag, locale);
            let _ = match locale {
                Locale::Zh => write!(out, " · 在 {} 上{behind}", brief.committee),
                Locale::En => write!(out, " · {behind} on {}", brief.committee),
            };
        }
        if let Some(duty) = &p.duty {
            let _ = match locale {
                Locale::Zh => write!(out, " · 职责：{duty}"),
                Locale::En => write!(out, " · duty: {duty}"),
            };
        }
        out.push('\n');
    }
    out
}

fn participants_markdown(brief: &Brief, locale: Locale) -> String {
    if brief.participants.is_empty() {
        return String::new();
    }
    let list = brief
        .participants
        .iter()
        .map(|p| match locale {
            Locale::Zh => format!("{}（seq {}）", p.address.in_text(), p.last_seq),
            Locale::En => format!("{} (seq {})", p.address.in_text(), p.last_seq),
        })
        .collect::<Vec<_>>()
        .join(locale.pick("、", ", "));
    format!(
        "\n## {}\n\n{list}\n",
        locale.pick("最近活跃", "Recently active")
    )
}

fn decisions_markdown(shown: &[BriefDecision], total: usize, locale: Locale) -> String {
    let mut out = format!("\n## {}\n\n", locale.pick("决定", "Decisions"));
    if total == 0 {
        out.push_str(locale.pick("尚无记录。\n", "None recorded yet.\n"));
        return out;
    }
    if shown.len() < total {
        let omitted = total - shown.len();
        let _ = match locale {
            Locale::Zh => writeln!(
                out,
                "（更早的 {omitted} 条决定已省略，可用 search 查找。）\n"
            ),
            Locale::En if omitted == 1 => {
                writeln!(out, "(1 older decision omitted; use search.)\n")
            }
            Locale::En => writeln!(out, "({omitted} older decisions omitted; use search.)\n"),
        };
    }
    for d in shown {
        let _ = writeln!(
            out,
            "- seq {} · {} · {}{}{}",
            d.seq,
            d.ts.format("%Y-%m-%d"),
            d.by.in_text(),
            colon(locale),
            d.body.trim()
        );
    }
    out
}

/// ` (from seq 3, 7)` after a point, or nothing without refs.
fn refs_words(refs: &[Seq], locale: Locale) -> String {
    if refs.is_empty() {
        return String::new();
    }
    let list = refs
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match locale {
        Locale::Zh => format!("（出自 seq {list}）"),
        Locale::En => format!(" (from seq {list})"),
    }
}

/// What separates who from what they said.
fn colon(locale: Locale) -> &'static str {
    locale.pick("：", ": ")
}

fn cut(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        None => s.to_string(),
        Some((i, _)) => format!("{}…", &s[..i]),
    }
}

/// `now - ts` in the largest whole unit: `3 min ago`, `2 h ago`, `4 d ago`;
/// `3 分钟前`, `2 小时前`, `4 天前`.
fn age(now: DateTime<Utc>, ts: DateTime<Utc>, locale: Locale) -> String {
    let secs = (now - ts).num_seconds().max(0);
    match (secs, locale) {
        (s, Locale::Zh) if s < 60 => "刚刚".to_string(),
        (s, Locale::En) if s < 60 => "just now".to_string(),
        (s, Locale::Zh) if s < 3_600 => format!("{} 分钟前", s / 60),
        (s, Locale::En) if s < 3_600 => format!("{} min ago", s / 60),
        (s, Locale::Zh) if s < 86_400 => format!("{} 小时前", s / 3_600),
        (s, Locale::En) if s < 86_400 => format!("{} h ago", s / 3_600),
        (s, Locale::Zh) => format!("{} 天前", s / 86_400),
        (s, Locale::En) => format!("{} d ago", s / 86_400),
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `N events behind`, in words.
fn lag_words(lag: u64, locale: Locale) -> String {
    match locale {
        Locale::Zh => format!("落后 {lag} 条事件"),
        Locale::En if lag == 1 => "1 event behind".to_string(),
        Locale::En => format!("{lag} events behind"),
    }
}

#[cfg(test)]
mod tests;
