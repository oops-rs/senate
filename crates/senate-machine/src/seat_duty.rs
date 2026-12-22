//! What a Senate's [`SeatDutyPolicy`] asks of this machine before it seats
//! an agent: `senate spawn`, MCP `spawn` and `open_committee`, and
//! `senate join` pass [`gate`] first.
//!
//! - `off`: nothing is asked, and nothing here says anything.
//! - `warn`: the seat is taken, with one line reminding to set a duty.
//! - `require`: a seat with no duty, or one that says too little
//!   ([`check_duty_quality`]), is refused before anything starts, with the
//!   template a duty follows.
//!
//! The duty weighed is the one given, else the machine's default
//! (`[agent] duty`), which the bridge posts for a seat that has none. A
//! person, the Speaker and the seats working its desk are never asked
//! ([`senate_core::seat_duty_exempt`]): the caller leaves them out.

use senate_core::{Locale, SeatDutyPolicy, check_duty_quality, duty_template, normalize_duty};

/// Whether an agent may take its seat with `duty` (else `default`, the
/// machine's `[agent] duty`) under `policy`: `Ok(Some(line))` when it may
/// and should read a reminder, `Err(reason)` when it may not.
pub fn gate(
    policy: SeatDutyPolicy,
    duty: Option<&str>,
    default: Option<&str>,
    locale: Locale,
) -> Result<Option<String>, String> {
    if policy.is_off() {
        return Ok(None);
    }
    let given = [duty, default]
        .into_iter()
        .flatten()
        .map(normalize_duty)
        .find(|d| !d.is_empty());
    let problem = match &given {
        None => Some(missing(locale)),
        Some(duty) => check_duty_quality(duty, locale)
            .err()
            .map(|e| match locale {
                Locale::Zh => format!("{e}{}", duty_template(locale)),
                Locale::En => format!("{e} {}", duty_template(locale)),
            }),
    };
    match (policy, problem) {
        (_, None) => Ok(None),
        (SeatDutyPolicy::Require, Some(problem)) => Err(locale.pick(
            format!("本 Senate 要求 Agent 席位声明职责（seat_duty_policy = \"require\"）：{problem}"),
            format!(
                "this Senate requires a duty of every agent seat (seat_duty_policy = \"require\"): {problem}"
            ),
        )),
        (_, Some(problem)) => Ok(Some(locale.pick(
            format!(
                "提示：本 Senate 希望 Agent 席位声明职责（seat_duty_policy = \"warn\"），没有职责的席位不会收到 Speaker 分派的未点名问题。{problem}"
            ),
            format!(
                "Note: this Senate asks every agent seat for a duty (seat_duty_policy = \"warn\"), and the Speaker routes no unaddressed question to a seat without one. {problem}"
            ),
        ))),
    }
}

/// What `senate join` weighs for the coding session it runs in, whose
/// seat `identity` is: [`gate`], unless nothing new is seated. A session
/// working the Speaker's desk is never asked; neither is one that stays
/// on the committee where it already has a duty (`joining`: the committee
/// named, `None` when the directory keeps its own) and gives no other.
pub fn join_gate(
    identity: &crate::ipc::SessionIdentity,
    joining: Option<&senate_core::CommitteeId>,
    duty: Option<&str>,
    default: Option<&str>,
    locale: Locale,
) -> Result<Option<String>, String> {
    if identity.desk.is_some() {
        return Ok(None);
    }
    let stays = joining.is_none_or(|c| identity.caller.committee.as_ref() == Some(c));
    if duty.is_none() && stays && identity.duty.is_some() {
        return Ok(None);
    }
    gate(identity.seat_duty_policy, duty, default, locale)
}

/// The machine's default duty (`[agent] duty` of the configuration at
/// `path`), normalized: what the bridge posts for a seat that has none.
/// `None` when unset, blank, or the file cannot be read.
pub fn default_duty(path: &std::path::Path) -> Option<String> {
    #[derive(serde::Deserialize, Default)]
    struct Agent {
        #[serde(default)]
        duty: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct File {
        #[serde(default)]
        agent: Agent,
    }
    let text = std::fs::read_to_string(path).ok()?;
    let file: File = toml::from_str(&text).ok()?;
    file.agent
        .duty
        .as_deref()
        .map(normalize_duty)
        .filter(|d| !d.is_empty())
}

/// No duty was given at all: how to give one, and what one looks like.
fn missing(locale: Locale) -> String {
    locale.pick(
        format!(
            "没有给出职责。请用 `--duty`（MCP 工具的 `duty` 参数）或 `senate senator duty` 设置。{}",
            duty_template(locale)
        ),
        format!(
            "no duty was given. Set one with `--duty` (`duty` on the MCP tools) or `senate senator duty`. {}",
            duty_template(locale)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOUND: &str = "senate-machine / seat duty gate";

    #[test]
    fn off_asks_nothing() {
        for duty in [None, Some(""), Some("abc"), Some("todo"), Some(SOUND)] {
            assert_eq!(gate(SeatDutyPolicy::Off, duty, None, Locale::En), Ok(None));
        }
    }

    #[test]
    fn a_sound_duty_passes_every_policy_in_silence() {
        for policy in [SeatDutyPolicy::Warn, SeatDutyPolicy::Require] {
            for locale in Locale::ALL {
                assert_eq!(gate(policy, Some(SOUND), None, locale), Ok(None));
                assert_eq!(gate(policy, Some("iOS 调试"), None, locale), Ok(None));
                // The machine's default stands in for one not given.
                assert_eq!(gate(policy, None, Some(SOUND), locale), Ok(None));
                assert_eq!(gate(policy, Some("  "), Some(SOUND), locale), Ok(None));
            }
        }
    }

    #[test]
    fn require_refuses_a_missing_or_poor_duty_with_the_template() {
        let missing = gate(SeatDutyPolicy::Require, None, None, Locale::En).unwrap_err();
        assert!(
            missing.contains("seat_duty_policy = \"require\""),
            "{missing}"
        );
        assert!(missing.contains("no duty was given"), "{missing}");
        assert!(missing.contains("--duty"), "{missing}");
        assert!(
            missing.contains("<repo/module> + <specific work>"),
            "{missing}"
        );
        let blank = gate(SeatDutyPolicy::Require, Some(" \n "), None, Locale::En).unwrap_err();
        assert_eq!(blank, missing);

        for (duty, why) in [
            ("abc", "too short"),
            ("todo", "placeholder"),
            ("12345", "punctuation or digits"),
        ] {
            let poor = gate(SeatDutyPolicy::Require, Some(duty), None, Locale::En).unwrap_err();
            assert!(poor.contains(why), "{duty}: {poor}");
            assert!(poor.contains("commons / Feishu approval DM"), "{poor}");
        }
        // What was given is weighed, not the default behind it.
        assert!(
            gate(
                SeatDutyPolicy::Require,
                Some("tbd"),
                Some(SOUND),
                Locale::En
            )
            .is_err()
        );
        // A poor default is no duty either.
        assert!(gate(SeatDutyPolicy::Require, None, Some("general"), Locale::En).is_err());

        let zh = gate(SeatDutyPolicy::Require, None, None, Locale::Zh).unwrap_err();
        assert!(zh.contains("没有给出职责"), "{zh}");
        assert!(zh.contains("<仓库/模块> + <具体工作>"), "{zh}");
        let zh = gate(SeatDutyPolicy::Require, Some("测试"), None, Locale::Zh).unwrap_err();
        assert!(zh.contains("占位词"), "{zh}");
        assert!(zh.contains("commons / 飞书审批私信与重启对账"), "{zh}");
    }

    fn identity(
        policy: SeatDutyPolicy,
        committee: Option<&str>,
        duty: Option<&str>,
        desk: bool,
    ) -> crate::ipc::SessionIdentity {
        crate::ipc::SessionIdentity {
            caller: crate::ipc::CallerSession {
                session_id: "s-1".into(),
                senator: "claude-0464fbf3".parse().unwrap(),
                committee: committee.map(|c| c.parse().unwrap()),
            },
            alias: None,
            duty: duty.map(str::to_owned),
            member: true,
            chairs: Vec::new(),
            desk: desk.then_some(crate::ipc::DeskRole::Secretary),
            reason: None,
            next_step: None,
            seat_duty_policy: policy,
        }
    }

    #[test]
    fn join_asks_only_a_seat_that_is_new_and_not_the_desks() {
        let refund: senate_core::CommitteeId = "refund-v2".parse().unwrap();
        let other: senate_core::CommitteeId = "payments".parse().unwrap();
        let join = |identity: &crate::ipc::SessionIdentity, joining, duty| {
            join_gate(identity, joining, duty, None, Locale::En)
        };
        for policy in [
            SeatDutyPolicy::Off,
            SeatDutyPolicy::Warn,
            SeatDutyPolicy::Require,
        ] {
            // A desk worker is never asked.
            let desk = identity(policy, None, None, true);
            assert_eq!(join(&desk, Some(&refund), None), Ok(None), "{policy}");
            // A seat staying where it has a duty is not asked again.
            let seated = identity(policy, Some("refund-v2"), Some("reviews"), false);
            assert_eq!(join(&seated, Some(&refund), None), Ok(None), "{policy}");
            assert_eq!(join(&seated, None, None), Ok(None), "{policy}");
            // A sound duty passes anywhere.
            let new = identity(policy, None, None, false);
            assert_eq!(join(&new, Some(&refund), Some(SOUND)), Ok(None));
        }

        let off = identity(SeatDutyPolicy::Off, None, None, false);
        assert_eq!(join(&off, Some(&refund), None), Ok(None));
        assert_eq!(join(&off, Some(&refund), Some("abc")), Ok(None));

        let warn = identity(SeatDutyPolicy::Warn, None, None, false);
        let reminder = join(&warn, Some(&refund), None).unwrap().unwrap();
        assert!(
            reminder.contains("seat_duty_policy = \"warn\""),
            "{reminder}"
        );
        assert!(join(&warn, Some(&refund), Some("abc")).unwrap().is_some());

        let require = identity(SeatDutyPolicy::Require, None, None, false);
        let refused = join(&require, Some(&refund), None).unwrap_err();
        assert!(
            refused.contains("<repo/module> + <specific work>"),
            "{refused}"
        );
        assert!(join(&require, Some(&refund), Some("todo")).is_err());
        // Moving to another committee is a new seat there; and a duty given
        // is weighed even where the seat has one.
        let seated = identity(
            SeatDutyPolicy::Require,
            Some("refund-v2"),
            Some("reviews"),
            false,
        );
        assert!(join(&seated, Some(&other), None).is_err());
        assert!(join(&seated, Some(&refund), Some("tbd")).is_err());
        // The machine's default stands in.
        assert_eq!(
            join_gate(&require, Some(&refund), None, Some(SOUND), Locale::En),
            Ok(None)
        );
    }

    #[test]
    fn the_default_duty_is_read_from_the_agent_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("senate.toml");
        assert_eq!(default_duty(&path), None, "no file");
        std::fs::write(&path, "person = \"wendell\"\n").unwrap();
        assert_eq!(default_duty(&path), None, "no section");
        std::fs::write(&path, "[agent]\nduty = \"  \"\n").unwrap();
        assert_eq!(default_duty(&path), None, "blank");
        std::fs::write(&path, "[agent]\nduty = \" reviews  the server crate \"\n").unwrap();
        assert_eq!(
            default_duty(&path).as_deref(),
            Some("reviews the server crate")
        );
    }

    #[test]
    fn warn_lets_it_through_with_a_reminder() {
        let missing = gate(SeatDutyPolicy::Warn, None, None, Locale::En)
            .unwrap()
            .unwrap();
        assert!(missing.contains("seat_duty_policy = \"warn\""), "{missing}");
        assert!(missing.contains("no duty was given"), "{missing}");
        assert!(
            missing.contains("<repo/module> + <specific work>"),
            "{missing}"
        );
        let poor = gate(SeatDutyPolicy::Warn, Some("abc"), None, Locale::En)
            .unwrap()
            .unwrap();
        assert!(poor.contains("too short"), "{poor}");
        let zh = gate(SeatDutyPolicy::Warn, None, None, Locale::Zh)
            .unwrap()
            .unwrap();
        assert!(zh.contains("提示"), "{zh}");
        assert!(zh.contains("<仓库/模块> + <具体工作>"), "{zh}");
    }
}
