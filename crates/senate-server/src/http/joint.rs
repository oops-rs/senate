use super::{ApiFailure, AppState, CallerCommittee, LocalPerson, Person};
use crate::hub::ServerHub;
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use chrono::Utc;
use senate_core::{
    Address, Appended, CommitteeId, Event, EventId, ExecutionAuthMode, ExecutionAuthPayload, Hub,
    Kind, Locator, NewEvent, Origin,
    joint::{JointCommittee, JointDissolve, JointInfo, JointMandate, JointParticipants},
    meta,
};
use serde_json::json;

fn person_at_desk(
    state: &AppState,
    person: &Person,
    local: Option<Extension<LocalPerson>>,
) -> Result<(), ApiFailure> {
    let roster = state.hub.roster_now();
    if local.is_some()
        && roster
            .principal(&person.0)
            .is_some_and(|p| p.kind.is_person())
        && roster
            .office()
            .and_then(|o| o.desk_owner().cloned())
            .is_some_and(|owner| {
                owner.name() == &person.0 || roster.owner_of(&owner) == Some(&person.0)
            })
    {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(state.hub.locale().pick(
            "请由 Speaker 本人通过受信任的守护进程确认。",
            "The human Speaker must confirm through the trusted daemon.",
        )))
    }
}

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<Vec<JointInfo>>, ApiFailure> {
    let now = Utc::now();
    let mut visible = Vec::new();
    for joint in state.hub.joints().await? {
        let mut allowed = true;
        for c in &joint.mandate.committees {
            if !state
                .hub
                .can_access_committee(&person.0, c, caller.0.as_ref())
                .await?
            {
                allowed = false;
                break;
            }
        }
        if allowed {
            visible.push(joint.info(now));
        }
    }
    Ok(Json(visible))
}

pub(super) async fn open(
    State(state): State<AppState>,
    person: Person,
    local: Option<Extension<LocalPerson>>,
    Json(mandate): Json<JointMandate>,
) -> Result<Json<JointInfo>, ApiFailure> {
    person_at_desk(&state, &person, local)?;
    let hub = &state.hub;
    let _guard = hub.joint_gate.lock().await;
    let created_at = Utc::now();
    let expires_at = mandate
        .validate(created_at, hub.locale())
        .map_err(ApiFailure::bad_request)?;
    let (open, _) = hub.committees_by_archive().await?;
    if !mandate.committees.iter().all(|c| open.contains(c)) {
        return Err(ApiFailure::bad_request(hub.locale().pick(
            "只能指定已存在且未归档的委员会。",
            "Every named committee must exist and be open.",
        )));
    }
    for c in &mandate.committees {
        if hub.is_committee_private(c).await? {
            return Err(ApiFailure::forbidden(hub.locale().pick(
                "私密委员会不能参与联席委员会。",
                "Private committees cannot join a joint committee.",
            )));
        }
    }
    let joint = JointCommittee {
        mandate,
        authorized_by: Address::senior(&person.0),
        created_at,
        expires_at,
        dissolved_at: None,
    };
    if !hub.insert_joint(&joint).await? {
        return Err(ApiFailure::conflict(hub.locale().pick(
            "联席委员会名称已使用。",
            "Joint committee name is already in use.",
        )));
    }
    Ok(Json(joint.info(Utc::now())))
}

pub(super) async fn dissolve(
    State(state): State<AppState>,
    person: Person,
    local: Option<Extension<LocalPerson>>,
    Path(name): Path<CommitteeId>,
    body: Option<Json<JointDissolve>>,
) -> Result<Json<JointInfo>, ApiFailure> {
    person_at_desk(&state, &person, local)?;
    let hub = &state.hub;
    let summary = body.and_then(|Json(b)| b.summary);
    if summary
        .as_deref()
        .is_some_and(|s| s.chars().count() > senate_core::joint::SUMMARY_CHARS)
    {
        return Err(ApiFailure::bad_request(hub.locale().pick(
            "总结最多 2000 个字符。",
            "The summary is at most 2000 characters.",
        )));
    }
    let _guard = hub.joint_gate.lock().await;
    let mut joint = hub
        .joints()
        .await?
        .into_iter()
        .find(|j| j.mandate.name == name)
        .ok_or_else(|| {
            ApiFailure::not_found(
                hub.locale()
                    .pick("找不到联席委员会。", "Joint committee not found."),
            )
        })?;
    let newly = joint.dissolved_at.is_none();
    joint.dissolved_at.get_or_insert_with(Utc::now);
    hub.save_joint(&joint).await?;
    if newly {
        roll_up(hub, &joint, summary.as_deref()).await;
    }
    Ok(Json(joint.info(Utc::now())))
}

/// Leave the record of a dissolved mandate in each member committee's own
/// log. The mandate is already dissolved: a committee that cannot take the
/// note (archived since) is logged and skipped, never a reason to fail.
async fn roll_up(hub: &ServerHub, joint: &JointCommittee, summary: Option<&str>) {
    let Some(body) = joint.roll_up(summary, hub.locale()) else {
        return;
    };
    let ended = joint
        .dissolved_at
        .map_or(0, |t| t.timestamp_millis().cast_unsigned());
    for committee in &joint.mandate.committees {
        let note = NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, &body).with_id(
            EventId::derived(
                ended,
                &format!("joint-dissolved:{}:{committee}", joint.mandate.name),
            ),
        );
        if let Err(error) = hub.append(note).await {
            tracing::warn!(%committee, joint = %joint.mandate.name, "joint roll-up note not recorded: {error}");
        }
    }
}

fn copy_id(root: &Event) -> EventId {
    EventId::derived(
        root.ts.timestamp_millis().cast_unsigned(),
        &format!("joint:{}:{}", root.committee, root.id),
    )
}

fn conflict(hub: &ServerHub) -> ApiFailure {
    ApiFailure::conflict(hub.locale().pick(
        "事件 ID 已用于其他消息，或未完成的投递已失去授权。",
        "Event ID belongs to another message or its pending delivery is no longer authorized.",
    ))
}

/// Look up a previous receipt before selecting a mandate. A retry cannot
/// acquire a new mandate, change the recipient, or deliver a revoked request.
async fn existing_receipt(
    hub: &ServerHub,
    event: &NewEvent,
    target: &CommitteeId,
) -> Result<Option<(Event, bool)>, ApiFailure> {
    let Some(root) = hub.joint_event(&event.committee, &event.id).await? else {
        return Ok(None);
    };
    if !root.meta.contains_key(meta::JOINT) {
        return Ok(None);
    }
    crate::hub::AppendReceipt::check_replay(hub, &root).await?;
    if root.from != event.from
        || root.kind != event.kind
        || root.body != event.body
        || root.refs != event.refs
        || root.meta.get(meta::INTENDED) != event.meta.get(meta::INTENDED)
        || crate::rules::BRIDGE_KEYS
            .iter()
            .any(|&key| root.meta.get(key) != event.meta.get(key))
    {
        return Err(conflict(hub));
    }
    let copy = hub.joint_event(target, &copy_id(&root)).await?;
    if let Some(delivery) = &copy
        && (delivery.from != Address::Speaker
            || delivery.meta.get(meta::JOINT) != root.meta.get(meta::JOINT)
            || delivery.to.len() != 1
            || Some(&json!(delivery.to[0])) != root.meta.get(meta::JOINT_RECIPIENT)
            || !Origin::of(delivery).is_some_and(|origin| {
                origin.thread == root.seq
                    && origin.locator.committee() == Some(&root.committee)
                    && origin.locator.address() == &root.from
            }))
    {
        return Err(conflict(hub));
    }
    Ok(Some((root, copy.is_some())))
}

/// Serialize eligibility and both appends with mandate changes. Only message content
/// is copied. Control metadata supplied by an agent never gains office authority.
pub(super) async fn route(
    hub: &ServerHub,
    event: &NewEvent,
    target: &CommitteeId,
    address: &Address,
) -> Result<Option<Appended>, ApiFailure> {
    let Some(agent) = event.from.as_senator() else {
        return Ok(None);
    };
    if event.thread.is_some()
        || event.on_behalf_of.is_some()
        || !matches!(event.kind, Kind::Question | Kind::Note | Kind::Request)
        || !event
            .meta
            .keys()
            .all(|k| k == meta::INTENDED || crate::rules::BRIDGE_KEYS.contains(&k.as_str()))
    {
        return Ok(None);
    }
    if !hub.roster_now().is_agent(agent) {
        return Ok(None);
    }
    let _guard = hub.joint_gate.lock().await;
    let mandates = hub.joints().await?;
    if mandates.is_empty() {
        return Ok(None);
    }
    let previous = match existing_receipt(hub, event, target).await? {
        Some((root, true)) => {
            return Ok(Some(Appended {
                event: root,
                duplicate: true,
            }));
        }
        Some((root, false)) => Some(root),
        None => None,
    };
    let fallback = || {
        if previous.is_some() {
            Err(conflict(hub))
        } else {
            Ok(None)
        }
    };
    let now = Utc::now();
    let relevant: Vec<_> = mandates
        .into_iter()
        .filter(|j| {
            j.covers(&event.committee, target, &event.kind, now)
                && previous
                    .as_ref()
                    .is_none_or(|root| root.meta[meta::JOINT] == j.mandate.name.as_str())
        })
        .collect();
    if relevant.is_empty() {
        return fallback();
    }
    let is_chair = hub.chair(&event.committee).await?.chair.as_ref() == Some(agent);
    let is_member = is_chair
        || hub
            .committee_agents(&event.committee)
            .await?
            .contains(agent);
    let Some(joint) = relevant.into_iter().find(|j| {
        is_chair || (is_member && j.mandate.participants == JointParticipants::AllMembers)
    }) else {
        return fallback();
    };
    let recipient = match address {
        Address::Chair => hub.chair(target).await?.chair.map(Address::Senator),
        Address::Senator(s)
            if hub.chair(target).await?.chair.as_ref() == Some(s)
                || hub.committee_agents(target).await?.contains(s) =>
        {
            Some(address.clone())
        }
        _ => None,
    };
    let Some(recipient) = recipient else {
        return fallback();
    };
    if !joint.covers(&event.committee, target, &event.kind, Utc::now()) {
        return fallback();
    }
    if previous
        .as_ref()
        .is_some_and(|root| root.meta[meta::JOINT_RECIPIENT] != json!(recipient))
    {
        return Err(conflict(hub));
    }
    let stamp = |e: NewEvent| {
        e.with_meta(meta::JOINT, json!(joint.mandate.name))
            .with_meta(meta::JOINT_AUTHORIZER, json!(joint.authorized_by))
    };
    let mut source = stamp(event.clone()).with_meta(meta::JOINT_RECIPIENT, json!(recipient));
    source.to.clear();
    let receipt = hub.append(source).await?;
    let root = &receipt.event;
    let conflict = || conflict(hub);
    if root.from != event.from
        || root.kind != event.kind
        || root.body != event.body
        || root.meta.get(meta::INTENDED) != event.meta.get(meta::INTENDED)
        || root.meta.get(meta::JOINT) != Some(&json!(joint.mandate.name))
    {
        return Err(conflict());
    }
    let pinned: Address = serde_json::from_value(
        root.meta
            .get(meta::JOINT_RECIPIENT)
            .cloned()
            .ok_or_else(conflict)?,
    )
    .map_err(|_| conflict())?;
    let origin = Origin {
        locator: Locator::at(hub.senate_path(), root.committee.clone(), root.from.clone()),
        thread: root.seq,
    };
    let mut copy = stamp(NewEvent::new(
        target.clone(),
        root.kind.clone(),
        Address::Speaker,
        &root.body,
    ))
    .with_id(copy_id(root))
    .to(pinned.clone())
    .with_meta(meta::ORIGIN, origin.value());
    copy.refs.clone_from(&root.refs);
    if root.kind == Kind::Request {
        let person = joint
            .authorized_by
            .as_senator()
            .ok_or_else(conflict)?
            .name()
            .clone();
        copy = copy.with_meta(
            meta::EXECUTION_AUTH,
            ExecutionAuthPayload {
                authorized_by: person,
                mode: ExecutionAuthMode::Joint {
                    name: joint.mandate.name.clone(),
                },
                note: None,
                target_event_id: None,
            }
            .value(),
        );
    }
    let delivery = hub.append(copy).await?;
    if delivery.duplicate
        && (delivery.event.from != Address::Speaker
            || delivery.event.to != [pinned]
            || Origin::of(&delivery.event) != Some(origin)
            || delivery.event.meta.get(meta::JOINT) != root.meta.get(meta::JOINT))
    {
        return Err(conflict());
    }
    Ok(Some(receipt))
}
