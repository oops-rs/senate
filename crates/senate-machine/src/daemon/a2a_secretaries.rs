//! The daemon's side of `[[a2a_secretaries]]` ([`crate::a2a_secretary`]):
//! who a virtual A2A-secretary session is, and what the machine shows of
//! each configured one.

use senate_core::roster::Office;

use super::*;
use crate::a2a_secretary::{self, A2aSecretary};
use crate::ipc::{A2aConnection, A2aSecretaryRow};

/// The configured secretary `selector` claims to be, once it is both
/// declared on this machine and on the Speaker's desk: the two halves of
/// its authority. `Err`: which half is missing.
pub(super) fn authorized<'a>(
    configured: &'a [A2aSecretary],
    office: Option<&Office>,
    selector: &SessionSelector,
    locale: Locale,
) -> Result<&'a A2aSecretary, IpcError> {
    let claimed = selector.session_id.as_deref().unwrap_or_default();
    let declared = a2a_secretary::senator_of(selector)
        .and_then(|name| configured.iter().find(|decl| decl.name == name))
        .ok_or_else(|| {
            IpcError::new(
                codes::NOT_PRESIDING,
                locale.pick(
                    format!("`{claimed}` 不是本机 senate.toml 中 [[a2a_secretaries]] 配置的 A2A 秘书。"),
                    format!("`{claimed}` is not an A2A secretary configured in this machine's senate.toml ([[a2a_secretaries]])."),
                ),
            )
        })?;
    if !office.is_some_and(|office| {
        office
            .agent_workers()
            .any(|worker| worker == &declared.name)
    }) {
        let who = Address::senator(&declared.name).in_text();
        return Err(IpcError::new(
            codes::NOT_PRESIDING,
            locale.pick(
                format!("A2A 秘书 {who} 不在 Speaker 办公桌上：须先由本人将其任命为秘书，才能启动、恢复或停止托管会话。"),
                format!("A2A secretary {who} is not on the Speaker's desk: a person appoints it a secretary first; until then it may not start, restore, or stop a hosted senator."),
            ),
        ));
    }
    Ok(declared)
}

impl Shared {
    /// Every configured A2A secretary, as the daemon sees it now.
    pub(super) fn a2a_secretary_rows(&self) -> Vec<A2aSecretaryRow> {
        if self.config.a2a_secretaries.is_empty() {
            return Vec::new();
        }
        let health = self.managed_health.snapshot();
        let office = self.office();
        self.config
            .a2a_secretaries
            .iter()
            .map(|decl| {
                let status = health.iter().find(|status| status.name == decl.name);
                let card = self.a2a_live.card(&decl.name);
                secretary_row(
                    decl,
                    status,
                    card,
                    self.a2a_live.connection(&decl.name),
                    office.as_ref(),
                )
            })
            .collect()
    }
}

fn secretary_row(
    decl: &A2aSecretary,
    status: Option<&senate_core::managed::Status>,
    card: Option<crate::ipc::A2aCard>,
    live: Option<(usize, chrono::DateTime<chrono::Utc>)>,
    office: Option<&Office>,
) -> A2aSecretaryRow {
    let connection = A2aConnection::of(status);
    // Only a seat the supervisor reports online is working or connected.
    let live = live.filter(|_| connection == A2aConnection::Connected);
    A2aSecretaryRow {
        name: decl.name.clone(),
        session_id: decl.session_id(),
        url: decl.url.clone(),
        committees: decl.committees(),
        allowed_committees: decl.allowed_committees.clone(),
        connection,
        error: status
            .filter(|_| connection != A2aConnection::Connected)
            .and_then(|status| status.last_error.clone()),
        restarts: status.map_or(0, |status| status.restarts),
        active_turns: live.map_or(0, |(turns, _)| u32::try_from(turns).unwrap_or(u32::MAX)),
        connected_at: live.map(|(_, since)| since),
        on_desk: office
            .is_some_and(|office| office.agent_workers().any(|worker| worker == &decl.name)),
        duty: decl.duty.clone().or_else(|| {
            card.as_ref()
                .map(|card| senate_core::duty::normalize(&card.description))
                .filter(|duty| !duty.is_empty())
        }),
        card,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use senate_core::managed::{Protocol, State, Status};

    fn decl(extra: &str) -> A2aSecretary {
        toml::from_str(&format!(
            "name = 'orca'\nurl = 'https://orca.example/'\n{extra}"
        ))
        .unwrap()
    }

    fn office(desk: &[&str]) -> Office {
        serde_json::from_value(serde_json::json!({
            "speaker": "senator::alice",
            "kind": "person",
            "desk": desk,
        }))
        .unwrap()
    }

    fn status(state: State, restarts: u64, error: Option<&str>) -> Status {
        Status {
            name: "orca".parse().unwrap(),
            committee: "office".parse().unwrap(),
            protocol: Protocol::A2a,
            state,
            restarts,
            last_error: error.map(Into::into),
        }
    }

    #[test]
    fn authority_needs_the_declaration_and_the_desk() {
        let configured = [decl("allowed_committees = ['ios-*']")];
        let orca = a2a_secretary::selector(&"orca".parse().unwrap());
        let on_desk = office(&["orca"]);
        let found = authorized(&configured, Some(&on_desk), &orca, Locale::En).unwrap();
        assert_eq!(found.allowed_committees, ["ios-*"]);

        // Declared, but no person put it on the desk (or the office is unknown).
        for office in [Some(office(&["scribe"])), None] {
            let error = authorized(&configured, office.as_ref(), &orca, Locale::En).unwrap_err();
            assert_eq!(error.code, codes::NOT_PRESIDING);
            assert!(
                error.message.contains("not on the Speaker's desk"),
                "{error:?}"
            );
        }
        let zh = authorized(&configured, None, &orca, Locale::Zh).unwrap_err();
        assert!(zh.message.contains("办公桌"), "{zh:?}");

        // On the desk, but not declared on this machine: a desk worker's
        // name alone carries nothing without a process to prove it.
        let scribe = a2a_secretary::selector(&"scribe".parse().unwrap());
        let desk = office(&["orca", "scribe"]);
        let error = authorized(&configured, Some(&desk), &scribe, Locale::En).unwrap_err();
        assert_eq!(error.code, codes::NOT_PRESIDING);
        assert!(error.message.contains("[[a2a_secretaries]]"), "{error:?}");
        assert!(authorized(&[], Some(&desk), &orca, Locale::En).is_err());
    }

    #[test]
    fn a_row_maps_health_to_a_connection_and_never_carries_headers() {
        let decl = decl(
            "headers = { authorization = 'Bearer s3cret' }\ncommittees = ['ios-bugfix']\nallowed_committees = ['ios-*']",
        );
        let card = crate::ipc::A2aCard {
            name: "Orca".into(),
            description: "Routes the desk\nfrom Feishu".into(),
            skills: vec!["triage".into(), "dispatch".into()],
        };
        let desk = office(&["orca"]);

        let starting = secretary_row(&decl, None, None, None, None);
        assert_eq!(starting.connection, A2aConnection::Starting);
        assert_eq!(starting.session_id, "a2a:secretary-orca");
        assert_eq!(starting.committees.len(), 2);
        assert!(!starting.on_desk && starting.duty.is_none() && starting.card.is_none());
        assert_eq!(
            secretary_row(
                &decl,
                Some(&status(State::Reconnecting, 0, None)),
                None,
                None,
                None
            )
            .connection,
            A2aConnection::Starting
        );

        let online = status(State::Online, 2, Some("an earlier failure"));
        let since = chrono::Utc::now();
        let live = Some((3, since));
        let connected = secretary_row(&decl, Some(&online), Some(card.clone()), live, Some(&desk));
        assert_eq!(connected.connection, A2aConnection::Connected);
        assert_eq!((connected.restarts, connected.active_turns), (2, 3));
        assert_eq!(connected.connected_at, Some(since));
        assert!(connected.on_desk && connected.error.is_none());
        assert_eq!(
            connected.duty.as_deref(),
            Some("Routes the desk from Feishu")
        );
        assert_eq!(connected.card, Some(card));

        let failed = status(State::Error, 1, Some("A2A agent discovery failed"));
        // A turn counter left over from the lost connection is not shown.
        let row = secretary_row(&decl, Some(&failed), None, live, Some(&desk));
        assert_eq!(row.connection, A2aConnection::Failed);
        assert_eq!((row.active_turns, row.connected_at), (0, None));
        assert_eq!(row.error.as_deref(), Some("A2A agent discovery failed"));
        let retrying = status(State::Reconnecting, 1, Some("A2A agent discovery failed"));
        assert_eq!(
            secretary_row(&decl, Some(&retrying), None, None, None).connection,
            A2aConnection::Reconnecting
        );

        let wire = serde_json::to_string(&row).unwrap();
        assert!(
            !wire.contains("s3cret") && !wire.contains("authorization"),
            "{wire}"
        );
        assert_eq!(serde_json::from_str::<A2aSecretaryRow>(&wire).unwrap(), row);
    }
}
