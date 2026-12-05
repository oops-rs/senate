use senate_core::api::{DirectoryPresence, DirectoryReply, DirectoryRole, FederationMemoryReply};
use senate_core::{Locale, Retired};
use std::fmt::Write;

use crate::format::one_line;

pub(crate) fn directory(reply: &DirectoryReply, l: Locale) -> String {
    let mut out = format!("{} · {}", reply.senate, l.pick("组织目录", "Directory"));
    for c in &reply.committees {
        let _ = write!(
            out,
            "\n{} · {} {} · {} {} · seq {}",
            c.id,
            l.pick("主席", "chair"),
            c.chair.as_ref().map_or("—", |s| s.as_str()),
            c.active_members,
            l.pick("活跃", "active"),
            c.head
        );
        if let Some(card) = &c.card {
            let _ = write!(out, " · {}", serde_json::json!(card));
        }
        for m in &c.members {
            let role = match m.role {
                DirectoryRole::Chair => l.pick("主席", "chair"),
                DirectoryRole::Member => l.pick("成员", "member"),
                DirectoryRole::Secretary => l.pick("秘书", "secretary"),
            };
            let presence = match m.presence {
                DirectoryPresence::Online => l.pick("在线", "online"),
                DirectoryPresence::Idle => l.pick("空闲", "idle"),
                DirectoryPresence::Disconnected => l.pick("失联", "disconnected"),
                DirectoryPresence::Absent => l.pick("缺席", "absent"),
            };
            let _ = write!(out, "\n  {}", m.address);
            if let Some(alias) = &m.alias {
                let _ = write!(out, " ({alias})");
            }
            let _ = write!(out, " · {role} · {presence}");
            if let Some(duty) = &m.duty {
                let _ = write!(out, " · {}", one_line(duty));
            }
            if let Some(card) = &m.card {
                let _ = write!(out, " · {}", serde_json::json!(card));
            }
        }
    }
    if let Some(parent) = &reply.parent {
        let _ = write!(
            out,
            "\n{} · {parent}",
            l.pick("上级 Senate", "Parent Senate")
        );
    }
    for child in &reply.children {
        let _ = write!(
            out,
            "\n{} · {} · Speaker {}",
            l.pick("下级 Senate", "Child Senate"),
            child.name,
            child.speaker
        );
        for seat in &child.seats {
            let _ = write!(
                out,
                "\n  {} · {} · {}",
                seat.committee,
                seat.senator,
                seat.presence.label(l)
            );
            if let Some(alias) = &seat.alias {
                let _ = write!(out, " ({alias})");
            }
            if let Some(duty) = &seat.duty {
                let _ = write!(out, " · {}", one_line(duty));
            }
        }
    }
    if reply.committees.is_empty() && reply.parent.is_none() && reply.children.is_empty() {
        let _ = write!(
            out,
            "\n{}",
            l.pick("没有匹配的条目。", "No matching entries.")
        );
    }
    out
}

pub(crate) fn memory(reply: &FederationMemoryReply, l: Locale) -> String {
    if reply.points.is_empty() {
        return l
            .pick("没有匹配的委员会记忆。", "No matching committee memory.")
            .into();
    }
    let mut out = l
        .pick("委员会记忆（来自同伴）", "Committee memory (peer input)")
        .to_owned();
    for p in &reply.points {
        let _ = write!(
            out,
            "\n- {} · seq {} · {} · {}",
            p.committee,
            p.seq,
            p.ts.to_rfc3339(),
            one_line(&p.text)
        );
        for source in &p.sources {
            let _ = write!(
                out,
                " · {} {} seq {}",
                l.pick("来源", "from"),
                p.committee,
                source.seq
            );
            if let Some(thread) = source.thread {
                let _ = write!(out, " ({} {thread})", l.pick("讨论串", "thread"));
            }
            if let Some(commit) = &source.commit {
                let _ = write!(out, " ({} {})", l.pick("提交", "commit"), one_line(commit));
            }
        }
        if let Some(retired) = p.retired {
            let (label, seq) = match retired {
                Retired::Superseded(seq) => (l.pick("已被取代", "replaced"), seq),
                Retired::Deleted(seq) => (l.pick("已删除", "deleted"), seq),
            };
            let _ = write!(out, " · {label} · seq {seq}");
        }
    }
    out
}
