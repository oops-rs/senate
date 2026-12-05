//! Shared CLI and MCP mandate inputs and display.
use senate_core::{
    CommitteeId, Locale,
    joint::{JointInfo, JointMandate, JointParticipants, JointScope, JointStatus},
};

pub(crate) fn mandate(
    name: CommitteeId,
    committees: Vec<CommitteeId>,
    scope: &str,
    participants: &str,
    ttl: Option<&str>,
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
    };
    mandate.validate(chrono::Utc::now(), locale)?;
    Ok(mandate)
}

pub(crate) fn describe(info: &JointInfo, locale: Locale) -> String {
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
    format!(
        "{}  {status}  {committees}  {scope}  {participants}  {expiry}  {}",
        m.name,
        joint.authorized_by.in_text()
    )
}
