//! Durable evidence that an agent read a message or progressed past it.

use super::*;
use senate_core::{CheckpointPayload, CheckpointTrigger, StatusPayload, StatusState, meta};

pub(super) fn install(conn: &Connection) -> Result<(), StoreError> {
    // Catch-up can finish before the independent stream inserts its row.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS queue_already_read AFTER INSERT ON queue
         WHEN NEW.status = 'pending' AND NEW.seq <= (
             SELECT seq FROM delivery_reads WHERE agent = NEW.agent AND committee = NEW.committee
         ) BEGIN
             UPDATE queue SET status = 'delivered', via = 'catch_up',
                 delivered_at = NEW.enqueued_at, seen_at = NEW.enqueued_at
             WHERE agent = NEW.agent AND committee = NEW.committee AND seq = NEW.seq;
         END;",
    )?;
    Ok(())
}

fn acknowledge(
    conn: &Connection,
    agent: &SenatorName,
    committee: &CommitteeId,
    range: std::ops::RangeInclusive<Seq>,
    session: Option<&str>,
    via: &str,
) -> Result<usize, StoreError> {
    Ok(conn.execute(
        "UPDATE queue SET status = 'delivered', recovering = 0, redelivered = 0, seen_at = ?5,
             delivered_at = COALESCE(delivered_at, ?5), session_id = COALESCE(session_id, ?6),
             via = CASE WHEN status = 'delivered' THEN via ELSE ?7 END
         WHERE agent = ?1 AND committee = ?2 AND seq BETWEEN ?3 AND ?4
             AND status != 'cancelled' AND seen_at IS NULL",
        params![
            agent_text(agent),
            committee.as_str(),
            seq_sql(*range.start()),
            seq_sql(*range.end()),
            now_ms(),
            session,
            via
        ],
    )?)
}

impl Store {
    /// Freeze the existing backlog before hooks or routing can claim it.
    /// Its original state survives another crash during reconciliation.
    pub(crate) fn begin_delivery_recovery(
        &self,
    ) -> Result<Vec<(SenatorName, CommitteeId)>, StoreError> {
        let conn = self.conn();
        conn.execute(
            "UPDATE queue SET recovering = 1 WHERE status IN ('pending', 'queued', 'inflight')",
            [],
        )?;
        let mut stmt =
            conn.prepare("SELECT DISTINCT agent, committee FROM queue WHERE recovering = 1")?;
        Ok(stmt
            .query_map([], |r| Ok((agent_col(r, 0)?, committee_col(r, 1)?)))?
            .collect::<Result<_, _>>()?)
    }

    pub(crate) fn recovering_for(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<Vec<QueueItem>, StoreError> {
        self.items("agent = ?1 AND committee = ?2 AND recovering = 1 AND status IN ('pending', 'queued', 'inflight')", &[&agent_text(agent), &committee.as_str()])
    }

    pub(crate) fn confirm_interrupted(
        &self,
        observed: &std::collections::BTreeSet<ItemKey>,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for (agent, committee, seq) in observed {
            acknowledge(&tx, agent, committee, *seq..=*seq, None, "transcript")?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn withdraw_settled(&self, keys: &[ItemKey]) -> Result<(), StoreError> {
        self.transition(
            keys,
            ItemStatus::Cancelled,
            None,
            Some("settled"),
            "seen_at IS NULL AND ((recovering = 1 AND status IN ('pending', 'queued', 'inflight'))
                OR status = 'delivered')",
            None,
        )?;
        Ok(())
    }

    /// Release the original batch only after positive acknowledgements have
    /// been applied. A speculative Claude retry lost its transcript watch:
    /// restore the known transport receipt instead of sending it again.
    pub(crate) fn resume_deliveries(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let args = params![agent_text(agent), committee.as_str()];
        tx.execute(
            "UPDATE queue SET status = 'delivered', redelivered = 0, recovering = 0,
                 delivered_at = COALESCE(delivered_at, enqueued_at)
             WHERE agent = ?1 AND committee = ?2 AND recovering = 1
                 AND status IN ('pending', 'queued', 'inflight') AND (
                 seen_at IS NOT NULL OR acted_at IS NOT NULL OR (redelivered = 1 AND (
                     via = 'inbox' OR (via = 'hook' AND session_id IN (
                         SELECT session_id FROM sessions WHERE runtime = 'claude')))))",
            args,
        )?;
        tx.execute(
            "UPDATE queue SET recovering = 0,
                 redelivered = CASE WHEN status = 'inflight' THEN 1 ELSE redelivered END,
                 session_id = CASE WHEN status = 'inflight' THEN NULL ELSE session_id END,
                 status = CASE WHEN status = 'inflight' THEN 'pending' ELSE status END
             WHERE agent = ?1 AND committee = ?2 AND recovering = 1",
            args,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Individually read messages, including a claim whose I/O is outstanding.
    pub fn mark_read(
        &self,
        keys: &[ItemKey],
        session: &str,
        incarnation: u64,
    ) -> Result<Vec<ItemKey>, StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if !current_incarnation(&tx, session, incarnation)? {
            return Ok(Vec::new());
        }
        let mut read = Vec::new();
        for key in keys {
            if acknowledge(
                &tx,
                &key.0,
                &key.1,
                key.2..=key.2,
                Some(session),
                "catch_up",
            )? > 0
            {
                read.push(key.clone());
            }
        }
        tx.commit()?;
        Ok(read)
    }

    pub(crate) fn read_through(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
        session: Option<(&str, u64)>,
    ) -> Result<(), StoreError> {
        if seq == Seq::ZERO {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some((id, generation)) = session
            && !current_incarnation(&tx, id, generation)?
        {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO delivery_reads (agent, committee, seq) VALUES (?1, ?2, ?3)
             ON CONFLICT(agent, committee) DO UPDATE SET seq = MAX(seq, excluded.seq)",
            params![agent_text(agent), committee.as_str(), seq_sql(seq)],
        )?;
        acknowledge(
            &tx,
            agent,
            committee,
            Seq::ZERO..=seq,
            session.map(|(id, _)| id),
            "catch_up",
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn record_progress(
        &self,
        agent: &SenatorName,
        event: &Event,
    ) -> Result<usize, StoreError> {
        record(&self.conn(), agent, event)
    }
}

/// Fold progress in log order with intake. A replayed action can never
/// acknowledge a subsequent follow-up, even when those rows already exist.
pub(super) fn record(
    conn: &Connection,
    agent: &SenatorName,
    event: &Event,
) -> Result<usize, StoreError> {
    if event.meta.contains_key(meta::DELIVERY_CHECK) || senate_core::is_provisional(event) {
        return Ok(0);
    }
    let mine = event.from.as_senator() == Some(agent);
    if mine
        && CheckpointPayload::of(event).is_some_and(|p| {
            matches!(
                p.trigger,
                CheckpointTrigger::Tool | CheckpointTrigger::Handoff
            )
        })
    {
        return acknowledge(
            conn,
            agent,
            &event.committee,
            Seq::ZERO..=event.seq,
            None,
            "checkpoint",
        );
    }
    let Some(root) = event.thread else {
        return Ok(0);
    };
    if mine {
        return Ok(conn.execute(
            "UPDATE queue SET status = 'delivered', recovering = 0, redelivered = 0,
                 acted_at = ?5, seen_at = COALESCE(seen_at, ?5), delivered_at = COALESCE(delivered_at, ?5),
                 via = CASE WHEN status = 'delivered' THEN via ELSE 'thread' END
             WHERE agent = ?1 AND committee = ?2 AND seq < ?4 AND acted_at IS NULL
                 AND status != 'cancelled' AND seq <= ?6 AND (seq = ?3 OR json_extract(event, '$.thread') = ?3)",
            params![agent_text(agent), event.committee.as_str(), seq_sql(root), seq_sql(event.seq), now_ms(),
                seq_sql(senate_core::task::seen_by_author(event).unwrap_or(event.seq))],
        )?);
    }
    if StatusPayload::of(event).is_some_and(|p| p.state == StatusState::Archived) {
        return Ok(conn.execute(
            "UPDATE queue SET status = 'cancelled', recovering = 0, redelivered = 0, via = 'archived'
             WHERE agent = ?1 AND committee = ?2 AND seq < ?4 AND seen_at IS NULL
                 AND status != 'cancelled' AND (seq = ?3 OR json_extract(event, '$.thread') = ?3)",
            params![
                agent_text(agent),
                event.committee.as_str(),
                seq_sql(root),
                seq_sql(event.seq)
            ],
        )?);
    }
    Ok(0)
}
