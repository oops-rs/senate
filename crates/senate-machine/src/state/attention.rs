use super::*;
use crate::host::evidence::{History, Hook};

impl Store {
    pub(crate) fn attention_history(&self, session: &Session) -> Result<History, StoreError> {
        Ok(self.conn().query_row(
            "SELECT hook_state, hook_at, viewed_at, completed_at FROM sessions WHERE session_id=?1 AND incarnation=?2",
            params![session.session_id, session.incarnation.cast_signed()], |r| {
                let signal = match r.get::<_,Option<i64>>(0)? {
                    Some(0) => Some(Hook::Ready),
                    Some(1) => Some(Hook::Working),
                    Some(2) => Some(Hook::Stopped),
                    Some(3) => Some(Hook::Conflicting),
                    _ => None,
                };
                Ok(History { hook: signal.zip(r.get(1)?), read_at: r.get(2)?, completed_at: r.get(3)? })
            }).optional()?.unwrap_or_default())
    }

    pub(crate) fn observe_hook(
        &self,
        session: &Session,
        hook: Hook,
        at: i64,
    ) -> Result<(), StoreError> {
        let signal = match hook {
            Hook::Ready => 0,
            Hook::Working => 1,
            Hook::Stopped => 2,
            Hook::Conflicting => 3,
        };
        self.conn().execute(
            "UPDATE sessions SET hook_state=CASE
                WHEN hook_at=?4 AND hook_state IN (1,2,3) AND ?3 IN (1,2) AND hook_state!=?3 THEN 3
                ELSE ?3 END, hook_at=?4, completed_at=NULL
            WHERE session_id=?1 AND incarnation=?2 AND (hook_at IS NULL OR hook_at<=?4)",
            params![
                session.session_id,
                session.incarnation.cast_signed(),
                signal,
                at
            ],
        )?;
        Ok(())
    }

    pub(crate) fn remember_completion(&self, session: &Session, at: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET completed_at=?3 WHERE session_id=?1 AND incarnation=?2
            AND (completed_at IS NULL OR completed_at<?3) AND (hook_at IS NULL OR hook_at<=?3)",
            params![session.session_id, session.incarnation.cast_signed(), at],
        )?;
        Ok(())
    }

    pub(crate) fn viewed_through(&self, session: &Session, at: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE sessions SET viewed_at=?3 WHERE session_id=?1 AND incarnation=?2
            AND (viewed_at IS NULL OR viewed_at<?3)",
            params![session.session_id, session.incarnation.cast_signed(), at],
        )?;
        Ok(())
    }
}
