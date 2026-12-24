//! Shared CLI and MCP mandate inputs and display.
use senate_core::{
    CommitteeId, Locale,
    joint::{JointInfo, JointMandate, JointParticipants, JointScope, JointStatus},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub fn mandate(
    name: CommitteeId,
    committees: Vec<CommitteeId>,
    scope: &str,
    participants: &str,
    ttl: Option<&str>,
    goal: Option<String>,
    locale: Locale,
) -> Result<JointMandate, String> {
    let scope = match scope {
        "execute" => JointScope::Execute,
        "discuss" => JointScope::Discuss,
        _ => {
            return Err(locale
                .pick(
                    "scope 必须是 execute 或 discuss。",
                    "Scope must be execute or discuss.",
                )
                .into());
        }
    };
    let participants = match participants {
        "chairs" => JointParticipants::Chairs,
        "all" => JointParticipants::AllMembers,
        _ => {
            return Err(locale
                .pick(
                    "participants 必须是 chairs 或 all。",
                    "Participants must be chairs or all.",
                )
                .into());
        }
    };
    let ttl_secs = ttl
        .map(|s| {
            crate::cleanup::parse_duration(s)
                .map(|d| d.as_secs())
                .map_err(|_| {
                    locale
                        .pick(
                            "有效期格式无效，例如 7d。",
                            "Invalid TTL. Use a duration such as 7d.",
                        )
                        .to_owned()
                })
        })
        .transpose()?;
    let mandate = JointMandate {
        name,
        committees,
        scope,
        participants,
        ttl_secs,
        goal: goal.map(|g| g.trim().to_owned()),
    };
    mandate.validate(chrono::Utc::now(), locale)?;
    Ok(mandate)
}

/// The name of a proposal that gives none: a mandate for one task.
pub const TASK: &str = "task";

pub(crate) fn command(mandate: &JointMandate) -> String {
    let committees = mandate
        .committees
        .iter()
        .map(CommitteeId::as_str)
        .collect::<Vec<_>>()
        .join(",");
    let ttl = mandate
        .ttl_secs
        .map_or_else(|| "--no-expiry".to_owned(), |s| format!("--ttl {s}s"));
    let participants = match mandate.participants {
        JointParticipants::Chairs => "chairs",
        JointParticipants::AllMembers => "all",
    };
    let scope = match mandate.scope {
        JointScope::Execute => "execute",
        JointScope::Discuss => "discuss",
    };
    let goal = mandate
        .goal
        .as_deref()
        .map(|goal| format!(" --goal '{}'", goal.replace('\'', r"'\''")))
        .unwrap_or_default();
    format!(
        "senate committee joint open {} --committees {committees} --scope {scope} --participants {participants} {ttl}{goal}",
        mandate.name
    )
}

pub fn describe(info: &JointInfo, locale: Locale) -> String {
    let joint = &info.joint;
    let status = match info.status {
        JointStatus::Active => locale.pick("生效", "active"),
        JointStatus::Expired => locale.pick("已过期", "expired"),
        JointStatus::Dissolved => locale.pick("已解散", "dissolved"),
    };
    let m = &joint.mandate;
    let committees = m
        .committees
        .iter()
        .map(CommitteeId::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let scope = match m.scope {
        JointScope::Execute => locale.pick("执行", "execute"),
        JointScope::Discuss => locale.pick("讨论", "discuss"),
    };
    let participants = match m.participants {
        JointParticipants::Chairs => locale.pick("主席", "chairs"),
        JointParticipants::AllMembers => locale.pick("全体成员", "all members"),
    };
    let expiry = joint.expires_at.map_or_else(
        || locale.pick("永不过期", "no expiry").to_owned(),
        |t| t.to_rfc3339(),
    );
    let mut line = format!(
        "{}  {status}  {committees}  {scope}  {participants}  {expiry}  {}",
        m.name,
        joint.authorized_by.in_text()
    );
    if let Some(goal) = &m.goal {
        line.push_str(&locale.pick(format!("\n  目标：{goal}"), format!("\n  goal: {goal}")));
    }
    line
}

/// The reply to a chair's proposal: where it was posted, and what the chair
/// may have left out. Flattened so a reader expecting only the receipt
/// still reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposed {
    #[serde(flatten)]
    pub posted: crate::ipc::Posted,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependents: Vec<Dependent>,
}

/// A committee outside a proposed mandate whose manifest names a member.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Dependent {
    pub committee: CommitteeId,
    pub depends_on: CommitteeId,
    pub manifest: String,
}

/// The manifests read for dependencies: Rust, Swift and npm.
const MANIFESTS: [&str; 3] = ["Cargo.toml", "Package.swift", "package.json"];
/// A manifest larger than this is not a manifest worth reading for a hint.
const MANIFEST_BYTES: u64 = 1 << 20;

/// Committees, not in `members`, whose directory's manifest names a member:
/// likely reverse-dependents left out of the mandate. Read on demand from
/// the directories given, never cached, so it is never staler than the disk.
pub fn omitted_dependents(
    dirs: &[(CommitteeId, PathBuf)],
    members: &[CommitteeId],
) -> Vec<Dependent> {
    let member_dirs: BTreeSet<&Path> = dirs
        .iter()
        .filter(|(c, _)| members.contains(c))
        .map(|(_, d)| d.as_path())
        .collect();
    let mut found = BTreeSet::new();
    for (committee, dir) in dirs {
        if members.contains(committee) || member_dirs.contains(dir.as_path()) {
            continue;
        }
        for manifest in MANIFESTS {
            let path = dir.join(manifest);
            let Some(text) = std::fs::metadata(&path)
                .ok()
                .filter(|m| m.is_file() && m.len() <= MANIFEST_BYTES)
                .and_then(|_| std::fs::read_to_string(&path).ok())
            else {
                continue;
            };
            // Its own name is no dependency (`senate-app` on `senate`).
            let text = text.replace(committee.as_str(), " ");
            for member in members.iter().filter(|m| names(&text, m.as_str())) {
                found.insert(Dependent {
                    committee: committee.clone(),
                    depends_on: member.clone(),
                    manifest: manifest.to_owned(),
                });
            }
        }
    }
    found.into_iter().collect()
}

/// Whether `text` names `name` as a package or path: not inside a longer
/// word (`senates`, `my-senate`), though `senate-core` or `../senate/`
/// count.
fn names(text: &str, name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    text.match_indices(name).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(word)
            && !text[at + name.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// The non-blocking warning for a proposal receipt; empty when none.
pub fn dependents_warning(dependents: &[Dependent], locale: Locale) -> String {
    if dependents.is_empty() {
        return String::new();
    }
    let rows = dependents
        .iter()
        .map(|d| {
            locale.pick(
                format!(
                    "- {}（{} 引用了 {}）",
                    d.committee, d.manifest, d.depends_on
                ),
                format!("- {} ({} names {})", d.committee, d.manifest, d.depends_on),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    locale.pick(
        format!("提示：以下委员会可能依赖成员委员会，但未列入授权（仅供参考）：\n{rows}"),
        format!(
            "Note: these committees may depend on a member but are not in the mandate (a hint only):\n{rows}"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> CommitteeId {
        CommitteeId::new(s).expect("committee id")
    }

    #[test]
    fn mandate_command_quotes_the_goal() {
        let mut mandate = mandate(
            id("audit"),
            vec![id("a"), id("b")],
            "execute",
            "chairs",
            Some("7d"),
            Some("Ship the v2 wire format".into()),
            Locale::En,
        )
        .expect("valid mandate");
        assert!(command(&mandate).ends_with(" --goal 'Ship the v2 wire format'"));
        mandate.goal = Some("it's done; rm -rf /".into());
        assert!(command(&mandate).ends_with(r" --goal 'it'\''s done; rm -rf /'"));
    }

    #[test]
    fn mandate_keeps_a_trimmed_goal_and_rejects_a_bad_one() {
        let make = |goal: &str| {
            mandate(
                id("audit"),
                vec![id("a"), id("b")],
                "execute",
                "chairs",
                Some("7d"),
                Some(goal.to_owned()),
                Locale::En,
            )
        };
        assert_eq!(
            make("  Ship v2 together ").expect("valid").goal.as_deref(),
            Some("Ship v2 together")
        );
        assert!(make("line one\nline two").is_err());
        assert!(make("   ").is_err());
    }

    #[test]
    fn scan_names_omitted_reverse_dependents_only() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = |name: &str, file: &str, text: &str| {
            let d = root.path().join(name);
            std::fs::create_dir_all(&d).expect("dir");
            std::fs::write(d.join(file), text).expect("manifest");
            d
        };
        let dirs = vec![
            (
                id("core"),
                dir("core", "Cargo.toml", "[package]\nname = \"core\"\n"),
            ),
            (
                id("app"),
                dir(
                    "app",
                    "Cargo.toml",
                    "[dependencies]\ncore-proto = { path = \"../core/proto\" }\n",
                ),
            ),
            (
                id("web"),
                dir(
                    "web",
                    "package.json",
                    r#"{"dependencies":{"@acme/core":"^2"}}"#,
                ),
            ),
            (
                id("ios"),
                dir(
                    "ios",
                    "Package.swift",
                    r#".package(url: "https://example.com/acme/hardcore.git", from: "1.0.0")"#,
                ),
            ),
            (
                id("core-tools"),
                dir(
                    "core-tools",
                    "Cargo.toml",
                    "[package]\nname = \"core-tools\"\n",
                ),
            ),
            (
                id("billing"),
                dir("billing", "Cargo.toml", "[dependencies]\nserde = \"1\"\n"),
            ),
        ];
        let found = omitted_dependents(&dirs, &[id("core"), id("billing")]);
        let pairs: Vec<_> = found
            .iter()
            .map(|d| {
                (
                    d.committee.as_str(),
                    d.depends_on.as_str(),
                    d.manifest.as_str(),
                )
            })
            .collect();
        // `hardcore` is a different word and `core-tools` only names itself.
        assert_eq!(
            pairs,
            [
                ("app", "core", "Cargo.toml"),
                ("web", "core", "package.json")
            ]
        );
        assert!(omitted_dependents(&dirs, &[id("core"), id("app"), id("web")]).is_empty());
        let warning = dependents_warning(&found, Locale::En);
        assert!(warning.contains("- app (Cargo.toml names core)"));
        assert!(dependents_warning(&[], Locale::En).is_empty());
    }

    #[test]
    fn proposal_reply_reads_as_a_plain_receipt_and_back() {
        let posted: crate::ipc::Posted = serde_json::from_value(
            serde_json::json!({"committee":"a","seq":7,"to":[],"duplicate":false}),
        )
        .expect("receipt");
        let reply = Proposed {
            posted: posted.clone(),
            dependents: vec![Dependent {
                committee: id("app"),
                depends_on: id("a"),
                manifest: "Cargo.toml".into(),
            }],
        };
        let json = serde_json::to_value(&reply).expect("json");
        let plain: crate::ipc::Posted = serde_json::from_value(json.clone()).expect("old reader");
        assert_eq!(plain, posted);
        let back: Proposed = serde_json::from_value(json).expect("new reader");
        assert_eq!(back, reply);
        let old: Proposed = serde_json::from_value(serde_json::to_value(&posted).expect("json"))
            .expect("an older daemon's reply");
        assert!(old.dependents.is_empty());
    }
}
