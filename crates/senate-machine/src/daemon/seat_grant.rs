//! Person-scoped seat collaborator grants ([`senate_core::seat_grant`]).
//!
//! `senate seat grant`, `senate seat revoke`, and `senate seat grants`:
//! - `grant` is Speaker-level (`RequestEffect::Presence` + Touch ID / app
//!   confirmation); `granted_by` is always stamped as this machine's human
//!   principal (`self.config.person`).
//! - `revoke` is local-operator-only (`RequestEffect::Operator`, refused behind
//!   SSH). A paired device may grant or revoke only with its `app_speaker`
//!   grant and Face ID / Touch ID ([`crate::remote`]'s app scopes).
//! - Both are refused from any agent's process tree with `NOT_A_PERSON`, and
//!   the server validates ownership, primary seat identity, grantee and bounds
//!   again before storing the root note.

use super::*;

impl Shared {
    /// `senate seat grant`: write the person's [`senate_core::SeatGrant`] as a
    /// root `note` in their own name (`id` is the grant's `grant_id`).
    pub(super) async fn on_seat_grant(
        &self,
        mut grant: senate_core::SeatGrant,
        id: EventId,
    ) -> Result<Posted, IpcError> {
        grant.note = grant
            .note
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        grant
            .check_bounds(chrono::Utc::now())
            .map_err(IpcError::bad_request)?;
        let body = seat_grant_summary(&grant, self.locale);
        let event = NewEvent::new(grant.committee.clone(), Kind::Note, self.person(), body)
            .with_meta(meta::SEAT_GRANT, grant.value())
            .with_id(id.clone());
        let posted = self.post_receipt(event).await?.0;
        tracing::info!(
            committee = %grant.committee,
            grant_id = %id,
            seq = %posted.seq,
            target_seat = %grant.target_seat,
            grantee = %grant.grantee,
            include_their_agents = grant.include_their_agents,
            expires_at = ?grant.expires_at,
            "the person granted collaborator access to a seat"
        );
        Ok(posted)
    }

    /// `senate seat revoke`: revoke an existing seat grant on `committee`.
    pub(super) async fn on_seat_grant_revoke(
        &self,
        committee: CommitteeId,
        grant_id: EventId,
        reason: Option<String>,
        id: EventId,
    ) -> Result<Posted, IpcError> {
        let reason = reason
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty());
        let revoke = senate_core::SeatGrantRevocation {
            grant_id: grant_id.clone(),
            reason: reason.clone(),
        };
        revoke.check().map_err(IpcError::bad_request)?;
        let page = self
            .api
            .seat_grants(&committee)
            .await
            .map_err(server_error)?;
        if !page.grants.iter().any(|r| r.grant_id == grant_id) {
            return Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{committee} 上没有席位授权 {grant_id}"),
                Locale::En => format!("no seat grant {grant_id} on committee {committee}"),
            }));
        }
        let body = match (self.locale, &reason) {
            (Locale::Zh, Some(r)) => format!("撤销席位授权 {grant_id}：{r}"),
            (Locale::Zh, None) => format!("撤销席位授权 {grant_id}"),
            (Locale::En, Some(r)) => format!("Revoked seat grant {grant_id}: {r}"),
            (Locale::En, None) => format!("Revoked seat grant {grant_id}"),
        };
        let event = NewEvent::new(committee.clone(), Kind::Note, self.person(), body)
            .with_meta(meta::SEAT_GRANT_REVOKE, revoke.value())
            .with_id(id);
        let posted = self.post_receipt(event).await?.0;
        tracing::info!(
            %committee,
            %grant_id,
            seq = %posted.seq,
            "the person revoked a seat grant"
        );
        Ok(posted)
    }

    /// `senate seat grants`: folded seat grants on `committee`.
    pub(super) async fn on_seat_grants(
        &self,
        committee: CommitteeId,
    ) -> Result<senate_core::SeatGrantsPage, IpcError> {
        self.api.seat_grants(&committee).await.map_err(server_error)
    }
}

/// One-line summary for the grant note's body.
pub(crate) fn seat_grant_summary(grant: &senate_core::SeatGrant, l: Locale) -> String {
    let scope = if grant.include_their_agents {
        l.pick("（含其名下 agent）", " (and their agents)")
    } else {
        ""
    };
    let base = match (l, grant.expires_at) {
        (Locale::Zh, Some(ts)) => {
            let at = ts.format("%Y-%m-%d %H:%M UTC");
            format!(
                "席位授权：允许 [senator::{}]{scope} 直接向 [senator::{}] 发起请求，{at} 过期",
                grant.grantee, grant.target_seat
            )
        }
        (Locale::Zh, None) => format!(
            "席位授权：允许 [senator::{}]{scope} 直接向 [senator::{}] 发起请求，永久有效",
            grant.grantee, grant.target_seat
        ),
        (Locale::En, Some(ts)) => {
            let at = ts.format("%Y-%m-%d %H:%M UTC");
            format!(
                "Seat grant: allow [senator::{}]{scope} to send requests directly to [senator::{}], expires {at}",
                grant.grantee, grant.target_seat
            )
        }
        (Locale::En, None) => format!(
            "Seat grant: allow [senator::{}]{scope} to send requests directly to [senator::{}], never expires",
            grant.grantee, grant.target_seat
        ),
    };
    match (&grant.note, l) {
        (Some(note), Locale::Zh) => format!("{base}：{note}"),
        (Some(note), Locale::En) => format!("{base}: {note}"),
        (None, _) => base,
    }
}
