//! Fold observations on one session incarnation. All times are Unix milliseconds.
use crate::ipc::{AttentionTier, SessionActivity};

pub(crate) const DONE_DEBOUNCE: i64 = 1_500;
const FRESH: i64 = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hook {
    Ready,
    Working,
    Stopped,
    Conflicting,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct History {
    pub hook: Option<(Hook, i64)>,
    pub read_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evidence {
    Inactive,
    Prompt(i64),
    Working(i64),
    Idle(i64),
    Completed(i64),
    Unverifiable,
}

impl Evidence {
    pub fn attention(self, read_at: Option<i64>) -> (AttentionTier, Option<i64>) {
        use AttentionTier as T;
        match self {
            Self::Inactive => (T::Inactive, None),
            Self::Prompt(at) => (T::NeedsYou, Some(at)),
            Self::Working(at) => (T::Working, Some(at)),
            Self::Completed(at) if read_at.is_none_or(|read| read < at) => {
                (T::DoneUnread, Some(at))
            }
            Self::Idle(at) | Self::Completed(at) => (T::Idle, Some(at)),
            // The five-tier queue has a neutral bucket. No time or verified
            // runtime activity is asserted for an unknown state.
            Self::Unverifiable => (T::Idle, None),
        }
    }

    pub fn activity(self) -> Option<SessionActivity> {
        match self {
            Self::Prompt(_) => Some(SessionActivity::Prompt),
            Self::Working(_) => Some(SessionActivity::Active),
            Self::Completed(_) | Self::Idle(_) => Some(SessionActivity::Idle),
            Self::Inactive | Self::Unverifiable => None,
        }
    }
}

impl History {
    pub fn project(
        self,
        now: i64,
        running: bool,
        prompt: Option<i64>,
        input: Option<i64>,
        output: Option<i64>,
        view: Option<i64>,
    ) -> (Evidence, AttentionTier, Option<i64>) {
        // Once a viewer has resumed interacting and the terminal answered,
        // a stop hook for the previous turn cannot describe the new turn.
        let hook = self.hook.filter(|&(kind, at)| {
            matches!(kind, Hook::Working | Hook::Conflicting)
                || !input
                    .zip(output)
                    .is_some_and(|(typed, wrote)| typed > at && wrote >= typed)
        });
        let evidence = fold(now, running, prompt, hook, output);
        let read = self.read_at.max(view);
        let attention = if evidence == Evidence::Unverifiable {
            let completion = self.completed_at.max(
                hook.and_then(|(kind, at)| (kind == Hook::Stopped && at <= now).then_some(at)),
            );
            completion
                .filter(|&at| read.is_none_or(|read| read < at))
                .map_or((AttentionTier::Idle, None), |at| {
                    (AttentionTier::DoneUnread, Some(at))
                })
        } else {
            evidence.attention(read)
        };
        (evidence, attention.0, attention.1)
    }
}

pub(crate) fn fold(
    now: i64,
    running: bool,
    prompt: Option<i64>,
    hook: Option<(Hook, i64)>,
    output: Option<i64>,
) -> Evidence {
    if !running {
        return Evidence::Inactive;
    }
    if let Some(at) = prompt {
        return Evidence::Prompt(at);
    }
    let age = |at| now.saturating_sub(at);
    if let Some((signal, at)) = hook {
        if at > now {
            return Evidence::Unverifiable;
        }
        if age(at) <= FRESH && !(signal == Hook::Ready && output.is_some_and(|wrote| wrote > at)) {
            return match signal {
                Hook::Working => Evidence::Working(at),
                Hook::Ready => Evidence::Idle(at),
                Hook::Conflicting => Evidence::Unverifiable,
                Hook::Stopped if age(at) < DONE_DEBOUNCE => Evidence::Working(at),
                Hook::Stopped => Evidence::Completed(at),
            };
        }
    }
    if let Some(at) = output.filter(|at| hook.is_none_or(|(_, hook_at)| *at > hook_at)) {
        return match age(at) {
            0..DONE_DEBOUNCE => Evidence::Working(at),
            DONE_DEBOUNCE..=FRESH => Evidence::Completed(at),
            _ => Evidence::Unverifiable,
        };
    }
    Evidence::Unverifiable
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_hooks_cannot_claim_a_turn_or_a_completion() {
        assert_eq!(
            fold(
                9000,
                true,
                None,
                Some((Hook::Conflicting, 8900)),
                Some(9000)
            ),
            Evidence::Unverifiable
        );
    }

    #[test]
    fn unseen_completion_survives_signal_expiry_and_reading_is_monotonic() {
        let history = History {
            completed_at: Some(20),
            ..Default::default()
        };
        assert_eq!(
            history.project(FRESH + 21, true, None, None, Some(20), None),
            (Evidence::Unverifiable, AttentionTier::DoneUnread, Some(20))
        );
        assert_eq!(
            history.project(FRESH + 21, true, None, None, Some(20), Some(20)),
            (Evidence::Unverifiable, AttentionTier::Idle, None)
        );
    }
    #[test]
    fn sources_and_completion_boundary() {
        let now = 200_000;
        let working = Some((Hook::Working, now - 100));
        assert_eq!(fold(now, false, Some(1), working, None), Evidence::Inactive);
        assert_eq!(fold(now, true, Some(1), working, None), Evidence::Prompt(1));
        assert_eq!(
            fold(now, true, None, working, Some(now - 9000)),
            Evidence::Working(now - 100)
        );
        let stop = Some((Hook::Stopped, now - 1500));
        assert_eq!(
            fold(now - 1, true, None, stop, Some(now - 1)),
            Evidence::Working(now - 1500)
        );
        assert_eq!(
            fold(now, true, None, stop, Some(now)),
            Evidence::Completed(now - 1500)
        );
        assert_eq!(
            fold(now, true, None, Some((Hook::Working, 1)), Some(now)),
            Evidence::Working(now)
        );
        for output in [None, Some(1), Some(now + 1)] {
            assert_eq!(fold(now, true, None, None, output), Evidence::Unverifiable);
        }
        assert_eq!(
            fold(now, true, None, Some((Hook::Working, now + 1)), Some(now)),
            Evidence::Unverifiable
        );
        let done = fold(now, true, None, None, Some(now - 1500));
        assert_eq!(done.attention(None).0, AttentionTier::DoneUnread);
        assert_eq!(done.attention(Some(now - 1500)).0, AttentionTier::Idle);
        assert_eq!(
            fold(now, true, None, Some((Hook::Working, now)), None),
            Evidence::Working(now)
        );
    }
}
