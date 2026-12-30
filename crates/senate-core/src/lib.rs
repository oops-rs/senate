//! Senate product policies and compatibility paths over SINS.
pub use sins::*;
pub mod api;
pub mod brief_render;
pub mod derived_ids;
mod duty_guidance;
mod former_triggers;
pub mod handover;
pub mod personal;
mod rsvp_seat;
pub mod secretary_dispatch;
pub mod surface;
pub mod work;

pub use brief_render::BriefMarkdown;
pub use derived_ids::card_hash;
pub use duty_guidance::duty_template;
pub use former_triggers::FormerTriggers;
pub use rsvp_seat::{UnresolvedSeat, resolve_rsvp_seat};
pub use secretary_dispatch::{
    DeskTurnSelection, DispatchDecision, DispatchUrgency, SecretaryCandidate, SecretaryCapability,
    select_desk_turn, select_secretary_candidate,
};
pub use surface::*;
pub use work::{BranchNaming, DEFAULT_BRANCH_PREFIX};

pub mod messaging {
    pub use crate::{derived_ids, surface};
    pub use sins::messaging::*;
}
pub mod desk {
    pub use crate::secretary_dispatch;
    pub use sins::desk::*;
}
pub mod task {
    pub use crate::work;
    pub use sins::task::*;
}
