//! Which committees here take part with the Senate above.
//!
//! A machine's Senate under another one ([`crate::BridgeConfig::uplink`])
//! shares with it the committees its person named, and no other. The
//! uplink of `senated --machine` passes nothing on for any other, and
//! this daemon looks nothing up there and writes nothing there for a
//! session on one. A committee of the same name above names none here, and
//! nor does a message from there.
//!
//! A private committee takes no part while it is private, named or not. The
//! secretary's own ([`never()`]) cannot be named: every machine has one, by
//! the same name.
//!
//! What a person says to a seat above in their own name is theirs, and is
//! not asked here.

use async_trait::async_trait;
use senate_core::{CommitteeId, HubError, Locale};

/// The list of them, kept with the hosted Senate's log. It is a handle,
/// never a route: a compute node's API calls run with this machine's own
/// identity, so a route here would answer to every node.
#[async_trait]
pub trait Sharing: Send + Sync {
    /// Those that take part now, by name.
    async fn shared(&self) -> Result<Vec<CommitteeId>, HubError>;
    /// Name `committee`. What was said on it until now stays here.
    async fn share(&self, committee: &CommitteeId) -> Result<(), HubError>;
    /// Take it off the list. From then on nothing of it goes up, and what
    /// waits on a person above for it is taken back there.
    async fn stop(&self, committee: &CommitteeId) -> Result<(), HubError>;
}

/// Whether `committee` can never be shared: the one of the machine's own
/// secretary.
pub fn never(committee: &CommitteeId) -> bool {
    committee.as_str() == crate::a2a_secretary::OFFICE
}

/// Why nothing of `committee`, which is not shared, passes between this
/// Senate and the one above.
pub fn refusal(committee: &CommitteeId, l: Locale) -> String {
    if never(committee) {
        return l.pick(
            format!("委员会 {committee} 属于本机的 secretary，不能和上级 Senate 共享。"),
            format!(
                "Committee {committee} is for this machine's own secretary: it cannot be shared \
                 with the Senate above."
            ),
        );
    }
    l.pick(
        format!(
            "委员会 {committee} 没有和上级 Senate 共享，不与它往来。需要时由本人运行 \
             `senate committee share {committee}`。"
        ),
        format!(
            "Committee {committee} is not shared with the Senate above: nothing passes between \
             them. The person can share it: `senate committee share {committee}`."
        ),
    )
}

/// The committees `shared` with the Senate above, for a status line.
pub fn words(shared: &[CommitteeId], l: Locale) -> String {
    if shared.is_empty() {
        return l
            .pick(
                "没有共享任何委员会（`senate committee share <委员会>`）",
                "no committee is shared with it (`senate committee share <committee>`)",
            )
            .to_owned();
    }
    let names: Vec<&str> = shared.iter().map(CommitteeId::as_str).collect();
    l.pick(
        format!("共享的委员会：{}", names.join("、")),
        format!("shared committees: {}", names.join(", ")),
    )
}
