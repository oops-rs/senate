//! What `seat_duty_policy = "require"` refuses
//! ([`senate_core::SeatDutyPolicy`]). `off` and `warn` refuse nothing here:
//! a client reminds, and the Speaker routes around a seat with no duty.
//!
//! - **A new seat.** An agent the committee has never seen takes its seat
//!   with a duty that passes [`check_duty_quality`]: one already set in the
//!   log (by itself, its owner or the chair; a duty note is a write, and a
//!   write takes no seat), or one given on an explicit join
//!   ([`SetCommitteeSeat::duty`](senate_core::api::SetCommitteeSeat::duty)),
//!   which is written as the seat's duty before it is seated. Without one
//!   its stream, heartbeat, cursor and join are 400.
//! - **A seat already there.** One the committee's presence knows, one
//!   explicitly unseated, and one with a duty of any quality reconnects and
//!   beats as it always did: turning the policy on locks nobody out.
//! - **A duty note.** An active seat's duty is not cleared, and a new duty
//!   passes [`check_duty_quality`]. A seat unseated from the committee is
//!   cleared freely.
//!
//! People, the built-in session, the Speaker and every secretary are never
//! asked ([`exempt`]).

use senate_core::{
    Address, CommitteeId, DutyPayload, Hub, Locale, Roster, SenatorName, check_duty_quality,
    duty_template, normalize_duty, seat_duty_exempt,
};

use super::{ApiFailure, AppState};

/// Whether the policy leaves `senator` alone: anyone but an agent's
/// ordinary seat.
fn exempt(roster: &Roster, senator: &SenatorName) -> bool {
    roster.built_in() == Some(senator)
        || seat_duty_exempt(senator, &roster.people(), roster.office().as_ref())
        || roster
            .secretaries()
            .values()
            .any(|secretaries| secretaries.contains(senator))
}

/// How the committee knows an agent's seat.
enum Seat {
    /// Never seen here: no presence, no explicit seat, no duty.
    New,
    /// Seated here, now or before.
    Known,
    /// Explicitly unseated.
    Unseated,
}

async fn seat(
    state: &AppState,
    committee: &CommitteeId,
    agent: &SenatorName,
) -> Result<Seat, ApiFailure> {
    if state.hub.is_explicitly_unseated(committee, agent).await? {
        return Ok(Seat::Unseated);
    }
    let page = state.hub.presence(committee).await?;
    let known = page.duties.contains_key(agent) || page.agents.iter().any(|p| &p.agent == agent);
    Ok(if known { Seat::Known } else { Seat::New })
}

fn required(locale: Locale) -> &'static str {
    locale.pick(
        "本 Senate 要求 Agent 席位声明职责（seat_duty_policy = \"require\"）",
        "this Senate requires a duty of every agent seat (seat_duty_policy = \"require\")",
    )
}

/// `agent` is about to take a seat on `committee` (a stream, a heartbeat,
/// a cursor, an explicit join): under `require`, a seat new to the
/// committee has a sound duty first. `offered` is the duty the request
/// itself gives, written as the seat's duty when it is the one that lets
/// the agent in.
pub(super) async fn check_seat(
    state: &AppState,
    committee: &CommitteeId,
    agent: &SenatorName,
    offered: Option<&str>,
) -> Result<(), ApiFailure> {
    if !state.hub.seat_duty_policy().is_require() {
        return Ok(());
    }
    let roster = state.hub.roster_now();
    if exempt(&roster, agent) {
        return Ok(());
    }
    if !matches!(seat(state, committee, agent).await?, Seat::New) {
        return Ok(());
    }
    let locale = state.hub.locale();
    let who = Address::senator(agent).in_text();
    let Some(duty) = offered.map(normalize_duty).filter(|d| !d.is_empty()) else {
        return Err(ApiFailure::bad_request(locale.pick(
            format!(
                "{}：{who} 在 `{committee}` 是新席位，还没有职责，不能入席。请先设置职责（`senate join {committee} --duty '…'`、`senate spawn --duty '…'` 或 `senate senator duty`）。{}",
                required(locale),
                duty_template(locale)
            ),
            format!(
                "{}: {who} is new to `{committee}` and has no duty there, so it is not seated. Set one first (`senate join {committee} --duty '…'`, `senate spawn --duty '…'` or `senate senator duty`). {}",
                required(locale),
                duty_template(locale)
            ),
        )));
    };
    let payload = DutyPayload {
        senator: agent.clone(),
        duty,
    };
    payload.check().map_err(ApiFailure::bad_request)?;
    check_duty_quality(&payload.duty, locale).map_err(|e| refused_quality(locale, &e))?;
    state
        .hub
        .resolve_and_append(payload.note(committee.clone(), Address::senator(agent)))
        .await?;
    Ok(())
}

fn refused_quality(locale: Locale, error: &senate_core::DutyQualityError) -> ApiFailure {
    ApiFailure::bad_request(locale.pick(
        format!("{}：{error}", required(locale)),
        format!("{}: {error}", required(locale)),
    ))
}

/// A duty note the sender may write ([`super::check_duty`]): under
/// `require`, it neither clears the duty of an agent seated on the
/// committee nor sets one that says too little.
pub(super) async fn check_note(
    state: &AppState,
    roster: &Roster,
    committee: &CommitteeId,
    payload: &DutyPayload,
) -> Result<(), ApiFailure> {
    if !state.hub.seat_duty_policy().is_require() || exempt(roster, &payload.senator) {
        return Ok(());
    }
    let locale = state.hub.locale();
    let duty = normalize_duty(&payload.duty);
    if !duty.is_empty() {
        return check_duty_quality(&duty, locale).map_err(|e| refused_quality(locale, &e));
    }
    if !matches!(seat(state, committee, &payload.senator).await?, Seat::Known) {
        // Unseated, or never here: nothing routes to it.
        return Ok(());
    }
    let who = Address::senator(&payload.senator).in_text();
    Err(ApiFailure::bad_request(locale.pick(
        format!(
            "{}：{who} 仍在 `{committee}` 入席，职责不能清空。请改设新的职责，或先让该席位退席。{}",
            required(locale),
            duty_template(locale)
        ),
        format!(
            "{}: {who} is seated on `{committee}`, so its duty is not cleared. Set another one, or unseat the agent first. {}",
            required(locale),
            duty_template(locale)
        ),
    )))
}
