//! Durable notice IDs and progress. A server retry must use the event IDs
//! assigned before its first append, even across a daemon restart.

use rusqlite::{Connection, OptionalExtension, params};
use senate_core::EventId;

use crate::host_approval::{HostApprovalState, OpenClaude};

use super::{Store, StoreError, parse_host_id};

impl Store {
    pub(crate) fn hosted_approval_states(
        &self,
    ) -> Result<Vec<(EventId, HostApprovalState)>, StoreError> {
        let conn = self.conn();
        states(&conn)
    }

    pub(crate) fn edit_hosted_approvals(
        &self,
        id: &EventId,
        edit: impl FnOnce(&mut HostApprovalState) -> bool,
    ) -> Result<bool, StoreError> {
        let id = id.to_string();
        let conn = self.conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT state FROM hosted_approvals WHERE host_id = ?1",
                [&id],
                |row| row.get(0),
            )
            .optional()?;
        let mut state = raw
            .as_deref()
            .map(from_json)
            .transpose()?
            .unwrap_or_default();
        if !edit(&mut state) {
            return Ok(false);
        }
        save(&conn, &id, state)?;
        Ok(true)
    }
}

pub(super) fn reset_epoch(db: &Connection) -> Result<(), StoreError> {
    for (id, mut state) in states(db)? {
        // Old log receipts and archive targets are meaningless in the new
        // epoch. Preserve the runtime's evidence that a prompt is pending.
        state.notices.retain(|notice| notice.archive.is_none());
        for notice in &mut state.notices {
            notice.id = EventId::new();
            notice.recipient = None;
            notice.seq = None;
            notice.append_attempted = false;
            notice.failures = 0;
        }
        save(db, &id.to_string(), state)?;
    }
    Ok(())
}

fn states(db: &Connection) -> Result<Vec<(EventId, HostApprovalState)>, StoreError> {
    let mut stmt = db.prepare("SELECT host_id, state FROM hosted_approvals")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let raw: String = row.get(1)?;
        out.push((parse_host_id(&id)?, from_json(&raw)?));
    }
    Ok(out)
}

fn save(db: &Connection, id: &str, state: HostApprovalState) -> Result<(), StoreError> {
    if state.is_empty() {
        db.execute("DELETE FROM hosted_approvals WHERE host_id = ?1", [id])?;
    } else {
        let raw = serde_json::to_string(&state).map_err(json_error)?;
        db.execute(
            "INSERT INTO hosted_approvals (host_id, state) VALUES (?1, ?2)
             ON CONFLICT(host_id) DO UPDATE SET state = excluded.state",
            params![id, raw],
        )?;
    }
    Ok(())
}

fn from_json(raw: &str) -> Result<HostApprovalState, StoreError> {
    let mut state = parse(raw)?;
    // Saved before open requests were kept. Which ones were open is unknown,
    // so one of no name stands for them until the turn or the dialog ends.
    if state.claude_open.is_empty()
        && let Some(saved) = &state.claude
    {
        let at = saved.at;
        state.claude_open.push(OpenClaude {
            fingerprint: String::new(),
            at,
        });
    }
    Ok(state)
}

fn parse(raw: &str) -> Result<HostApprovalState, StoreError> {
    serde_json::from_str(raw).map_err(json_error)
}

fn json_error(error: serde_json::Error) -> StoreError {
    StoreError::Corrupt(format!("invalid hosted approval state: {error}"))
}

#[cfg(test)]
#[test]
fn a_claude_request_saved_without_the_open_ones_is_never_the_sole_one() {
    let saved = serde_json::json!({
        "session_id": "work",
        "claude": {"tool": "Bash", "fingerprint": "old", "at": 5},
        "notices": [],
    });
    let mut state = from_json(&saved.to_string()).unwrap();
    assert!(state.sole_claude().is_none(), "others may have been open");
    // Typing in the terminal drops the candidate, then the next one comes.
    state.claude = None;
    let mut state = from_json(&serde_json::to_string(&state).unwrap()).unwrap();
    state.claude_open.push(OpenClaude {
        fingerprint: "new".into(),
        at: 9,
    });
    state.claude = Some(crate::host_approval::ClaudeCandidate {
        tool: "Bash".into(),
        fingerprint: "new".into(),
        at: 9,
        confirmation_label: None,
    });
    assert!(state.sole_claude().is_none(), "the old dialog may be shown");
    // The turn ended or the dialog went away.
    state.claude_open.retain(|open| open.at > 5);
    assert!(state.sole_claude().is_some());
}

#[cfg(test)]
#[test]
fn an_answer_settles_its_claude_request_only_when_no_other_came_in() {
    let open = |at: u64| OpenClaude {
        fingerprint: at.to_string(),
        at,
    };
    let candidate = |at: u64| crate::host_approval::ClaudeCandidate {
        tool: "Bash".into(),
        fingerprint: at.to_string(),
        at,
        confirmation_label: None,
    };
    let mut state = HostApprovalState {
        claude_open: vec![open(5)],
        ..Default::default()
    };
    state.answered_claude(5);
    assert!(state.claude_open.is_empty());
    // The next one came while the answer was typed.
    state.claude_open = vec![open(5), open(9)];
    state.claude = Some(candidate(9));
    state.answered_claude(5);
    assert!(
        state.sole_claude().is_none(),
        "the first may still be shown"
    );
}
