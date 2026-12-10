use senate_core::api::{
    DirectoryMember, DirectoryPresence, DirectoryReply, DirectoryRole, FederationMemoryReply,
};
use senate_core::{Locale, Retired};
use std::fmt::Write;

use crate::format::one_line;

pub fn directory(reply: &DirectoryReply, l: Locale) -> String {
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
        // A chaired committee shows its chair and live seats; the absent
        // rest are mostly ended one-shot workers, counted rather than listed.
        let shown = |m: &&DirectoryMember| {
            c.chair.is_none()
                || m.role == DirectoryRole::Chair
                || m.presence != DirectoryPresence::Absent
        };
        let omitted = c.members.iter().filter(|m| !shown(m)).count();
        for m in c.members.iter().filter(shown) {
            let role = match m.role {
                DirectoryRole::Chair => l.pick("主席", "chair"),
                DirectoryRole::Member => l.pick("成员", "member"),
                DirectoryRole::Secretary => l.pick("秘书", "secretary"),
            };
            let presence = match m.presence {
                DirectoryPresence::Online if m.hosted == Some(false) => {
                    l.pick("在线（手动拉取）", "online (manual pull)")
                }
                DirectoryPresence::Online => l.pick("在线", "online"),
                DirectoryPresence::Idle => l.pick("空闲", "idle"),
                DirectoryPresence::Disconnected => l.pick("失联", "disconnected"),
                DirectoryPresence::Absent => l.pick("缺席", "absent"),
            };
            let _ = write!(out, "\n  {}", m.address);
            if let Some(alias) = &m.alias {
                let _ = write!(out, " ({alias})");
            }
            if let Some(name) = &m.display_name {
                let _ = write!(out, " ({})", one_line(name));
            }
            let _ = write!(out, " · {role} · {presence}");
            if let Some(duty) = &m.duty {
                let _ = write!(out, " · {}", one_line(duty));
            }
            if let Some(card) = &m.card {
                let _ = write!(out, " · {}", serde_json::json!(card));
            }
        }
        if omitted > 0 {
            let _ = match l {
                Locale::Zh => write!(out, "\n  （另有 {omitted} 个已离线）"),
                Locale::En => write!(out, "\n  (+{omitted} absent)"),
            };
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

pub fn memory(reply: &FederationMemoryReply, l: Locale) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::api::DirectoryCommittee;
    use senate_core::{Address, CommitteeId, Name, SenatorName, Seq};

    fn member(name: &str, role: DirectoryRole, presence: DirectoryPresence) -> DirectoryMember {
        DirectoryMember {
            hosted: None,
            address: Address::senator(&SenatorName::new(Name::new(name).unwrap()).unwrap()),
            alias: None,
            display_name: None,
            role,
            duty: None,
            card: None,
            presence,
        }
    }

    fn reply(chair: Option<&str>, members: Vec<DirectoryMember>) -> DirectoryReply {
        DirectoryReply {
            senate: Name::new("home").unwrap(),
            committees: vec![DirectoryCommittee {
                id: CommitteeId::new("senate").unwrap(),
                chair: chair.map(|c| SenatorName::new(Name::new(c).unwrap()).unwrap()),
                card: None,
                active_members: 2,
                head: Seq(7),
                last_activity: None,
                members,
            }],
            parent: None,
            children: Vec::new(),
        }
    }

    fn crowd() -> Vec<DirectoryMember> {
        use DirectoryPresence::*;
        use DirectoryRole::*;
        vec![
            member("chief", Chair, Absent),
            member("builder", Member, Online),
            member("napper", Member, Idle),
            member("lost", Member, Disconnected),
            member("done-1", Member, Absent),
            member("done-2", Member, Absent),
            member("old-sec", Secretary, Absent),
        ]
    }

    #[test]
    fn chaired_committee_lists_chair_and_live_seats_and_counts_absent() {
        let out = directory(&reply(Some("chief"), crowd()), Locale::En);
        for shown in ["chief", "builder", "napper", "lost"] {
            assert!(out.contains(&format!("senator::{shown}")), "{out}");
        }
        for hidden in ["done-1", "done-2", "old-sec"] {
            assert!(!out.contains(hidden), "{out}");
        }
        assert!(out.contains("senator::chief · chair · absent"), "{out}");
        assert!(out.ends_with("\n  (+3 absent)"), "{out}");

        let zh = directory(&reply(Some("chief"), crowd()), Locale::Zh);
        assert!(zh.ends_with("\n  （另有 3 个已离线）"), "{zh}");
    }

    #[test]
    fn a_person_is_listed_with_the_name_people_use() {
        use DirectoryPresence::*;
        use DirectoryRole::*;
        let members = || {
            vec![
                DirectoryMember {
                    display_name: Some("魏德宏".into()),
                    ..member("weidehong", Member, Online)
                },
                member("builder", Member, Online),
            ]
        };
        for l in [Locale::En, Locale::Zh] {
            let out = directory(&reply(None, members()), l);
            assert!(out.contains("\n  senator::weidehong (魏德宏) · "), "{out}");
            assert!(out.contains("\n  senator::builder · "), "{out}");
        }
    }

    #[test]
    fn an_online_seat_that_only_pulls_is_marked_manual_pull() {
        use DirectoryPresence::*;
        use DirectoryRole::*;
        let with = |name: &str, hosted| DirectoryMember {
            hosted,
            ..member(name, Member, Online)
        };
        let members = || {
            vec![
                with("outside", Some(false)),
                with("hosted", Some(true)),
                with("older", None),
            ]
        };
        let en = directory(&reply(None, members()), Locale::En);
        assert!(
            en.contains("senator::outside · member · online (manual pull)"),
            "{en}"
        );
        assert!(en.contains("senator::hosted · member · online\n"), "{en}");
        assert!(en.ends_with("senator::older · member · online"), "{en}");
        let zh = directory(&reply(None, members()), Locale::Zh);
        assert!(
            zh.contains("senator::outside · 成员 · 在线（手动拉取）"),
            "{zh}"
        );
        assert!(zh.contains("senator::hosted · 成员 · 在线\n"), "{zh}");
    }

    #[test]
    fn committee_without_chair_lists_everyone() {
        let out = directory(&reply(None, crowd()), Locale::En);
        for name in ["builder", "done-1", "done-2", "old-sec"] {
            assert!(out.contains(&format!("senator::{name}")), "{out}");
        }
        assert!(!out.contains("absent)"), "{out}");
    }

    #[test]
    fn no_note_when_nothing_is_omitted() {
        use DirectoryPresence::*;
        use DirectoryRole::*;
        let members = vec![member("chief", Chair, Online), member("b", Member, Idle)];
        let out = directory(&reply(Some("chief"), members), Locale::En);
        assert!(!out.contains("absent"), "{out}");
    }
}
