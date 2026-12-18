//! Model-free chat coordinator when a `ChatSurface` is mounted without the
//! in-process built-in model session (`senate-speaker`).
//!
//! Owns the deterministic communication responsibilities of the Speaker's
//! office on a mounted chat platform:
//!
//! 1. **Unbound & direct ingress**: handles `/bind <committee>` from authorized
//!    roster people (recording [`BindingPayload`] and [`MirrorRef`] receipts),
//!    refuses guests, and answers non-bind unbound or direct messages with
//!    deterministic instructions.
//! 2. **Deterministic slash commands in bound groups**: `/bind`, `/unbind`,
//!    `/status`, `/brief`, `/memory`, `/forget`, `/correct`, `/decide`, and
//!    `/tell <target> <message>` without any model dependency.
//! 3. **Semantic delegation of free-text mentions**: routes non-command `@bot`
//!    mentions in bound groups onto the committee log as `Kind::Question`
//!    addressed `to: [Address::Speaker]` (`on_behalf_of` the human sender) and
//!    records a [`MirrorRef`] so an external desk secretary or human Speaker
//!    sees it on the desk/docket and their `Kind::Answer` threads back to chat.
//! 4. **Durable outbound relay & crash recovery**: advances the `"speaker"`
//!    cursor per committee, checks `Admin::mirrors_of_seq` before posting,
//!    supplies deterministic [`senate_core::operation_id`] keys to
//!    [`ChatSurface::post`], and persists [`MirrorRef`] entries so restarts
//!    produce zero duplicate posts.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use senate_core::{
    Address, BindingAction, BindingPayload, ChatSurface, CommitteeId, DirectReply, Event,
    GroupRole, HubError, Kind, Locale, MemoryPayload, Mirror, MirrorRef, NewEvent, PostTarget,
    Roster, Seq, Source, SurfaceError, UnboundMention, derived_event_id, is_provisional, meta,
    operation_id, unbound_operation_id,
};
use serde_json::json;
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::component::{Component, ComponentContext};

const CURSOR_NAME: &str = "speaker";
const READ_PAGE: usize = 128;

struct Channels {
    unbound: mpsc::Receiver<UnboundMention>,
    direct: Option<mpsc::Receiver<DirectReply>>,
}

/// Supervised model-free chat coordinator component.
pub(crate) struct ChatCoordinator {
    surface: Arc<dyn ChatSurface>,
    locale: Locale,
    channels: Mutex<Option<Channels>>,
}

impl ChatCoordinator {
    pub(crate) fn new(
        surface: Arc<dyn ChatSurface>,
        unbound: mpsc::Receiver<UnboundMention>,
        direct: Option<mpsc::Receiver<DirectReply>>,
        locale: Locale,
    ) -> Self {
        Self {
            surface,
            locale,
            channels: Mutex::new(Some(Channels { unbound, direct })),
        }
    }
}

#[async_trait]
impl Component for ChatCoordinator {
    fn name(&self) -> &str {
        "chat-coordinator"
    }

    async fn run(&self, ctx: ComponentContext) -> anyhow::Result<()> {
        let Some(mut channels) = self.channels.lock().await.take() else {
            ctx.shutdown.cancelled().await;
            return Ok(());
        };
        let epoch = ctx.admin.epoch().await?;
        let mut runner = Runner {
            hub: ctx.admin,
            surface: self.surface.clone(),
            locale: self.locale,
            epoch,
            historical: BTreeMap::new(),
            visibility: BTreeMap::new(),
            loaded: BTreeMap::new(),
        };
        let mut log_rx = runner.hub.subscribe();
        runner.catch_up_all().await?;

        loop {
            tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(()),
                maybe_unbound = channels.unbound.recv() => {
                    if let Some(mention) = maybe_unbound
                        && let Err(error) = runner.on_unbound(mention).await
                    {
                        tracing::warn!(%error, "chat coordinator unbound handling failed");
                    }
                }
                maybe_direct = recv_direct(&mut channels.direct) => {
                    if let Some(reply) = maybe_direct
                        && let Err(error) = runner.on_direct(reply).await
                    {
                        tracing::warn!(%error, "chat coordinator direct reply failed");
                    }
                }
                item = log_rx.recv() => {
                    match item {
                        Ok(event) => {
                            if let Err(error) = runner.catch_up_committee(&event.committee).await {
                                tracing::warn!(committee = %event.committee, %error, "chat coordinator catch-up failed");
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            runner.catch_up_all().await?;
                        }
                        Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    }
                }
            }
        }
    }
}

async fn recv_direct(rx: &mut Option<mpsc::Receiver<DirectReply>>) -> Option<DirectReply> {
    match rx {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

struct Runner {
    hub: Arc<senate_core::Admin>,
    surface: Arc<dyn ChatSurface>,
    locale: Locale,
    epoch: String,
    /// Group -> opening bind seq at each committee's replay cursor.
    historical: BTreeMap<CommitteeId, BTreeMap<String, Seq>>,
    /// Folded privacy state per committee so private windows are never mirrored.
    visibility: BTreeMap<CommitteeId, senate_core::VisibilityFold>,
    /// Loaded `"speaker"` cursor per committee after private-window lookahead.
    loaded: BTreeMap<CommitteeId, Seq>,
}

impl Runner {
    fn platform(&self) -> &str {
        self.surface.platform()
    }

    fn observe_binding(&mut self, event: &Event) {
        let Some(binding) = super::binding_of(event, self.platform()) else {
            return;
        };
        let groups = self.historical.entry(event.committee.clone()).or_default();
        match binding.action {
            BindingAction::Bind => {
                groups.insert(binding.group_id, event.seq);
            }
            BindingAction::Unbind => {
                groups.remove(&binding.group_id);
            }
        }
    }

    // A queued notification can lag a rebind, even one back to this committee.
    async fn group_history(&self, group: &str) -> Result<Vec<(Event, BindingAction)>, HubError> {
        Ok(self
            .hub
            .bindings()
            .await?
            .into_iter()
            .filter_map(|e| {
                let binding = super::binding_of(&e, self.platform())?;
                (binding.group_id == group).then_some((e, binding.action))
            })
            .collect())
    }

    // As in BindingTable, any bind supersedes ours, but only an unbind
    // from our committee can revoke our binding.
    fn same_epoch(
        &self,
        committee: &CommitteeId,
        group: &str,
        history: &[(Event, BindingAction)],
    ) -> bool {
        let Some(&since) = self
            .historical
            .get(committee)
            .and_then(|groups| groups.get(group))
        else {
            return false;
        };
        history
            .iter()
            .filter(|(e, action)| *action == BindingAction::Bind || &e.committee == committee)
            .max_by_key(|(e, _)| (e.ts, e.seq))
            .is_some_and(|(e, _)| &e.committee == committee && e.seq == since)
    }

    async fn still_bound(&self, committee: &CommitteeId, group: &str) -> Result<bool, HubError> {
        Ok(self.same_epoch(committee, group, &self.group_history(group).await?))
    }

    async fn catch_up_all(&mut self) -> Result<(), HubError> {
        self.historical.clear();
        self.visibility.clear();
        self.loaded.clear();
        for committee in self.hub.committees().await? {
            self.catch_up_committee(&committee).await?;
        }
        Ok(())
    }

    async fn ensure_committee_loaded(&mut self, committee: &CommitteeId) -> Result<Seq, HubError> {
        if let Some(&cursor) = self.loaded.get(committee) {
            return Ok(cursor);
        }
        let mut cursor = self.hub.cursor(committee, CURSOR_NAME).await?;
        let mut vis = senate_core::VisibilityFold::default();
        let mut after = Seq::ZERO;
        while after < cursor {
            let page = self.hub.read(committee, after, READ_PAGE).await?;
            let Some(last) = page.last() else {
                break;
            };
            after = last.seq;
            for event in page.iter().filter(|e| e.seq <= cursor) {
                self.observe_binding(event);
                vis.observe(event);
            }
        }
        // Look ahead past `cursor` for private windows so restarting never
        // backfills private-era events to external chat groups.
        let mut scan_after = cursor;
        let mut skip_to: Option<Seq> = None;
        let mut scan_vis = vis.clone();
        loop {
            let page = self.hub.read(committee, scan_after, READ_PAGE).await?;
            let Some(last) = page.last() else {
                break;
            };
            scan_after = last.seq;
            for event in &page {
                let was_private = scan_vis.is_private();
                let is_vis = senate_core::CommitteeVisibility::of(event).is_some();
                scan_vis.observe(event);
                if was_private || scan_vis.is_private() || is_vis {
                    skip_to = Some(event.seq);
                }
            }
        }
        if let Some(target) = skip_to
            && target > cursor
        {
            let mut replay_after = cursor;
            while replay_after < target {
                let page = self.hub.read(committee, replay_after, READ_PAGE).await?;
                let Some(last) = page.last() else {
                    break;
                };
                replay_after = last.seq;
                for event in page.iter().filter(|e| e.seq <= target) {
                    self.observe_binding(event);
                    vis.observe(event);
                }
            }
            cursor = target;
            self.hub.set_cursor(committee, CURSOR_NAME, cursor).await?;
        }
        self.visibility.insert(committee.clone(), vis);
        self.loaded.insert(committee.clone(), cursor);
        Ok(cursor)
    }

    async fn catch_up_committee(&mut self, committee: &CommitteeId) -> Result<(), HubError> {
        let mut cursor = self.ensure_committee_loaded(committee).await?;
        loop {
            let page = self.hub.read(committee, cursor, READ_PAGE).await?;
            if page.is_empty() {
                break;
            }
            for event in page {
                self.observe_binding(&event);
                let skip_private = {
                    let vis = self.visibility.entry(committee.clone()).or_default();
                    let was_private = vis.is_private();
                    let is_vis = senate_core::CommitteeVisibility::of(&event).is_some();
                    vis.observe(&event);
                    let now_private = vis.is_private();
                    was_private || now_private || is_vis
                };
                if skip_private {
                    if event.kind == Kind::Chat {
                        self.on_private_chat_event(&event).await?;
                    }
                } else {
                    self.process_event(&event).await?;
                }
                cursor = event.seq;
                self.loaded.insert(committee.clone(), cursor);
                self.hub.set_cursor(committee, CURSOR_NAME, cursor).await?;
            }
        }
        Ok(())
    }

    async fn on_direct(&self, reply: DirectReply) -> Result<(), HubError> {
        let text = self.locale.pick(
            "当前未启用内置会话模型；请在已绑定的委员会群中使用固定命令（如 /status、/brief、/tell <席位> <内容>），或由群内消息转交秘书处理。",
            "No built-in conversational model is enabled. Use bound committee groups (/status, /brief, /tell <seat> <text>) or mention the bot in a bound group for the Speaker's desk.",
        );
        let op = unbound_operation_id("direct", &reply.message_ref);
        let _ = self.surface.post_direct(&reply.sender_id, text, &op).await;
        Ok(())
    }

    async fn on_unbound(&self, mention: UnboundMention) -> Result<(), HubError> {
        if mention.sender_is_bot || mention.sender_bot_id.is_some() {
            return Ok(());
        }
        let target = PostTarget::Reply {
            message_ref: mention.message_ref.clone(),
            in_thread: true,
        };
        let op = unbound_operation_id(&mention.group_id, &mention.message_ref);
        let Some(cmd) = parse_slash(&mention.text) else {
            let help = self.locale.pick(
                "此群尚未绑定委员会。请由名册成员发送 `/bind <committee>` 完成绑定。",
                "This group is not bound to a committee yet. Have a person on the roster send `/bind <committee>`.",
            );
            post_allowing_definitive(&*self.surface, target, help, &op).await?;
            return Ok(());
        };
        if !cmd.verb.eq_ignore_ascii_case("bind") {
            let help = self.locale.pick(
                "请先使用 `/bind <committee>` 将此群绑定到委员会。",
                "Bind this group to a committee first with `/bind <committee>`.",
            );
            post_allowing_definitive(&*self.surface, target, help, &op).await?;
            return Ok(());
        }

        let roster = self.hub.roster().await?;
        if !roster.is_human_person_address(&mention.sender) {
            let refused = self.locale.pick(
                "只有名册上的人可以绑定群。",
                "Only a person on the roster can bind a group.",
            );
            post_allowing_definitive(&*self.surface, target, refused, &op).await?;
            return Ok(());
        }
        let Ok(committee) = CommitteeId::new(cmd.args) else {
            let usage = self
                .locale
                .pick("用法：/bind <committee>。", "Usage: /bind <committee>.");
            post_allowing_definitive(&*self.surface, target, usage, &op).await?;
            return Ok(());
        };
        let can_read = mention
            .sender
            .as_senator()
            .is_some_and(|s| roster.can_read_committee(s.name(), &committee));
        let is_private = self.hub.is_committee_private(&committee).await?;
        if !can_read || is_private {
            let refused = self.locale.pick(
                "无法将外部群绑定到私有或无权访问的委员会。",
                "Cannot bind an external chat group to a private or unauthorized committee.",
            );
            post_allowing_definitive(&*self.surface, target, refused, &op).await?;
            return Ok(());
        }

        let source = Source {
            platform: self.platform().to_owned(),
            group_id: mention.group_id.clone(),
            group_name: mention.group_name.clone(),
            simulated: false,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        };
        let label = source.group_name.as_deref().unwrap_or(&source.group_id);
        let bind_id = derived_event_id(&[
            "coord-bind",
            self.platform(),
            &mention.group_id,
            &mention.message_ref,
        ]);
        let bind_event = NewEvent::new(
            committee.clone(),
            Kind::Binding,
            Address::Speaker,
            self.locale
                .pick(format!("绑定群 {label}"), format!("Bound group {label}")),
        )
        .with_id(bind_id)
        .on_behalf_of(mention.sender)
        .with_binding(&BindingPayload {
            action: BindingAction::Bind,
            platform: source.platform.clone(),
            group_id: source.group_id.clone(),
            group_name: source.group_name.clone(),
            role: GroupRole::People,
        })
        .with_mirror(Mirror {
            platform: self.platform().to_owned(),
            message_ref: mention.message_ref.clone(),
            thread_ref: mention.thread_ref.clone(),
        })
        .with_source(source);
        let appended = self.hub.append(bind_event).await?;
        self.hub
            .put_mirror(MirrorRef {
                committee: committee.clone(),
                seq: appended.event.seq,
                platform: self.platform().to_owned(),
                target: format!("{}#bind-origin", mention.group_id),
                message_ref: mention.message_ref.clone(),
                thread_ref: mention.thread_ref.clone(),
            })
            .await?;

        let reply = self.locale.pick(
            format!("已绑定到委员会 {committee}。"),
            format!("Bound to committee {committee}."),
        );
        if let Some(posted) = post_allowing_definitive(&*self.surface, target, &reply, &op).await? {
            self.hub
                .put_mirror(MirrorRef {
                    committee,
                    seq: appended.event.seq,
                    platform: self.platform().to_owned(),
                    target: format!("{}#bind-confirmation", mention.group_id),
                    message_ref: posted.message_ref,
                    thread_ref: posted.thread_ref,
                })
                .await?;
        }
        Ok(())
    }

    async fn process_event(&self, event: &Event) -> Result<(), HubError> {
        if event.kind == Kind::Chat {
            return self.on_chat_event(event).await;
        }
        self.mirror_committee_event(event).await
    }

    async fn on_private_chat_event(&self, event: &Event) -> Result<(), HubError> {
        let Some(source) = &event.source else {
            return Ok(());
        };
        if source.platform != self.platform() || event.is_bot_chat() {
            return Ok(());
        }
        let Some(mirror) = &event.mirror else {
            return Ok(());
        };
        let reply_target = PostTarget::Reply {
            message_ref: mirror.message_ref.clone(),
            in_thread: true,
        };
        let roster = self.hub.roster().await?;
        let is_person = roster.is_human_person_address(&event.from);
        if let Some(cmd) = parse_slash(&event.body) {
            if !self.still_bound(&event.committee, &source.group_id).await? {
                return Ok(());
            }
            if cmd.verb.eq_ignore_ascii_case("unbind") {
                if let Some(markdown) = self
                    .execute_slash(event, source, mirror, &cmd, &roster, is_person)
                    .await?
                {
                    self.reply_once(event, reply_target, "cmd", &markdown)
                        .await?;
                }
            } else {
                let refused = self.locale.pick(
                    "私有委员会不支持在外部群中执行操作；如需解除群绑定请发送 `/unbind`。",
                    "Private committees cannot be accessed from external chat groups; use `/unbind` to detach this group.",
                );
                self.reply_once(event, reply_target, "private-refused", refused)
                    .await?;
            }
        }
        Ok(())
    }

    async fn on_chat_event(&self, event: &Event) -> Result<(), HubError> {
        if self.hub.is_committee_private(&event.committee).await? {
            return self.on_private_chat_event(event).await;
        }
        let Some(source) = &event.source else {
            return Ok(());
        };
        if source.platform != self.platform() || event.is_bot_chat() {
            return Ok(());
        }
        let addressed = event.to.contains(&Address::Speaker)
            || matches!(
                event
                    .meta
                    .get("addressing")
                    .and_then(serde_json::Value::as_str),
                Some("mention" | "reply")
            );
        let slash = parse_slash(&event.body);
        if !addressed && slash.is_none() {
            return Ok(());
        }
        let Some(mirror) = &event.mirror else {
            return Ok(());
        };
        let reply_target = PostTarget::Reply {
            message_ref: mirror.message_ref.clone(),
            in_thread: true,
        };
        // A stale command cannot authorize a reply. Only a switch interrupted
        // after its own unbind can still have work to finish.
        if !self.still_bound(&event.committee, &source.group_id).await? {
            if let Some(cmd) = slash
                && cmd.verb.eq_ignore_ascii_case("bind")
                && let Ok(next) = CommitteeId::new(cmd.args)
                && let Some(markdown) = self.finish_rebind(event, source, mirror, &next).await?
            {
                self.reply_once(event, reply_target, "cmd", &markdown)
                    .await?;
            }
            return Ok(());
        }
        let roster = self.hub.roster().await?;
        if let Some(senator) = event.from.as_senator()
            && roster.is_principal(senator)
            && !roster.can_read_committee(senator.name(), &event.committee)
        {
            let refused = self.locale.pick(
                "你无权访问此委员会。",
                "You are not authorized to access this committee.",
            );
            self.reply_once(event, reply_target, "acl-refused", refused)
                .await?;
            return Ok(());
        }
        let is_person = roster.is_human_person_address(&event.from);

        if let Some(cmd) = slash {
            let response = self
                .execute_slash(event, source, mirror, &cmd, &roster, is_person)
                .await?;
            if let Some(markdown) = response {
                self.reply_once(event, reply_target, "cmd", &markdown)
                    .await?;
            }
            return Ok(());
        }

        // Free-text mention in a bound group: if not already attached to an
        // agent thread (`ChatGateway` automatically threads replies onto
        // existing mirrored log threads), create a durable Speaker-desk
        // question so an external desk secretary or human Speaker receives it,
        // and link its mirror to the user's message so answers thread back.
        if event.thread.is_some() {
            return Ok(());
        }
        let seq_s = event.seq.to_string();
        let mut question = NewEvent::new(
            event.committee.clone(),
            Kind::Question,
            Address::Speaker,
            event.body.trim(),
        )
        .with_id(derived_event_id(&[
            "coord-desk",
            event.committee.as_str(),
            &seq_s,
        ]))
        .on_behalf_of(event.from.clone())
        .to(Address::Speaker);
        if event.is_simulated() {
            question = question.with_source(source.clone());
        }
        let appended = self.hub.append(question).await?;
        self.hub
            .put_mirror(MirrorRef {
                committee: event.committee.clone(),
                seq: appended.event.seq,
                platform: self.platform().to_owned(),
                target: format!("{}#origin", source.group_id),
                message_ref: mirror.message_ref.clone(),
                thread_ref: mirror.thread_ref.clone(),
            })
            .await?;

        // When no external agent is currently connected on the Speaker's desk,
        // give the human an immediate deterministic receipt so the mention is
        // never met with silence.
        let mut desk_live = false;
        if let Some(office) = roster.office() {
            for worker in office.agent_workers() {
                if self.hub.is_agent_connected(&event.committee, worker).await {
                    desk_live = true;
                    break;
                }
            }
        }
        if !desk_live {
            let note = self.locale.pick(
                format!(
                    "已登记到 Speaker 待办（seq {}）。当前无内置会话模型；也可使用 `/tell <席位> <内容>` 直接转达。",
                    appended.event.seq
                ),
                format!(
                    "Queued on the Speaker's desk (seq {}). No built-in model is active; use `/tell <seat> <text>` to route directly.",
                    appended.event.seq
                ),
            );
            self.reply_once(event, reply_target, "desk-queued", &note)
                .await?;
        }
        Ok(())
    }

    async fn execute_slash(
        &self,
        event: &Event,
        source: &Source,
        mirror: &Mirror,
        cmd: &Slash<'_>,
        roster: &Roster,
        is_person: bool,
    ) -> Result<Option<String>, HubError> {
        let l = self.locale;
        let committee = &event.committee;
        let seq_s = event.seq.to_string();
        match cmd.verb.to_lowercase().as_str() {
            "status" => {
                let presence = self.hub.presence(committee).await?;
                let board = self.hub.tasks(committee).await?;
                let chair = self.hub.committee_chair(committee).await?;
                let open_count = board
                    .threads(None)
                    .into_iter()
                    .filter(|t| {
                        !t.answered
                            && !matches!(
                                t.state,
                                senate_core::StatusState::Archived
                                    | senate_core::StatusState::Suspended
                            )
                    })
                    .count();
                let mut lines = Vec::new();
                lines.push(l.pick(
                    format!(
                        "委员会 `{committee}` · 在席 {} · 未结事项 {open_count}",
                        presence.agents.len()
                    ),
                    format!(
                        "Committee `{committee}` · {} seat(s) · {open_count} open thread(s)",
                        presence.agents.len()
                    ),
                ));
                if let Some(chair) = chair {
                    lines.push(l.pick(
                        format!("主席：[senator::{chair}]"),
                        format!("Chair: [senator::{chair}]"),
                    ));
                }
                for agent in &presence.agents {
                    lines.push(format!(
                        "- [senator::{}] · {:?}",
                        agent.agent, agent.state
                    ));
                }
                Ok(Some(lines.join("\n")))
            }
            "brief" => {
                let brief = self.hub.brief(committee).await?;
                let mut lines = Vec::new();
                lines.push(l.pick(
                    format!("委员会 `{committee}` 简报"),
                    format!("Brief for `{committee}`"),
                ));
                if let Some(top) = &brief.top {
                    lines.push(top.body.clone());
                }
                lines.push(l.pick(
                    format!(
                        "有效决策：{} · 待答问题：{} · 记忆条目：{}",
                        brief.decisions.len(),
                        brief.open_questions.len(),
                        brief.memory.len()
                    ),
                    format!(
                        "Decisions: {} · Open questions: {} · Memory points: {}",
                        brief.decisions.len(),
                        brief.open_questions.len(),
                        brief.memory.len()
                    ),
                ));
                for d in brief.decisions.iter().rev().take(5) {
                    lines.push(format!("- [seq {}] {}", d.seq, d.body));
                }
                Ok(Some(lines.join("\n")))
            }
            "memory" | "记忆" => {
                let hits = self
                    .hub
                    .memory_search(committee, cmd.args, 20, false)
                    .await?;
                if hits.is_empty() {
                    return Ok(Some(
                        l.pick("没有匹配的记忆条目。", "No matching memory points.")
                            .into(),
                    ));
                }
                let lines: Vec<String> = hits
                    .into_iter()
                    .map(|hit| {
                        let refs: Vec<String> = hit
                            .point
                            .refs
                            .iter()
                            .map(|r| format!("seq {r}"))
                            .collect();
                        if refs.is_empty() {
                            format!("- seq {} · {}", hit.point.seq, hit.point.text)
                        } else {
                            format!(
                                "- seq {} · {} (from {})",
                                hit.point.seq,
                                hit.point.text,
                                refs.join(", ")
                            )
                        }
                    })
                    .collect();
                Ok(Some(lines.join("\n")))
            }
            "forget" | "忘掉" => {
                if !is_person {
                    return Ok(Some(
                        l.pick(
                            "只有名册成员可以修改记忆。",
                            "Only a person on the roster can edit memory.",
                        )
                        .into(),
                    ));
                }
                if event.is_simulated() {
                    return Ok(Some(
                        l.pick(
                            "模拟消息不会更改记忆。",
                            "Simulated messages do not change memory.",
                        )
                        .into(),
                    ));
                }
                let targets: Option<Vec<Seq>> = cmd
                    .args
                    .split(|c: char| c.is_whitespace() || c == ',' || c == '，')
                    .filter(|w| !w.is_empty())
                    .map(|w| w.trim_start_matches('#').parse::<u64>().ok().map(Seq))
                    .collect();
                let Some(targets) = targets.filter(|t| !t.is_empty()) else {
                    return Ok(Some(
                        l.pick("用法：/forget <seq>…", "Usage: /forget <seq>…")
                            .into(),
                    ));
                };
                let brief = self.hub.brief(committee).await?;
                for target in &targets {
                    if !brief.memory.iter().any(|p| p.seq == *target) {
                        return Ok(Some(l.pick(
                            format!("seq {target} 不是有效记忆条目。"),
                            format!("seq {target} is not a point in force."),
                        )));
                    }
                }
                let del = NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, "")
                    .with_id(derived_event_id(&[
                        "coord-forget",
                        committee.as_str(),
                        &seq_s,
                    ]))
                    .on_behalf_of(event.from.clone())
                    .with_meta(meta::MEMORY, MemoryPayload::Delete { targets }.to_value());
                let appended = self.hub.append(del).await?;
                Ok(Some(l.pick(
                    format!("记忆已更新（seq {}）。", appended.event.seq),
                    format!("Memory updated (seq {}).", appended.event.seq),
                )))
            }
            "correct" | "更正" => {
                if !is_person {
                    return Ok(Some(
                        l.pick(
                            "只有名册成员可以修改记忆。",
                            "Only a person on the roster can edit memory.",
                        )
                        .into(),
                    ));
                }
                if event.is_simulated() {
                    return Ok(Some(
                        l.pick(
                            "模拟消息不会更改记忆。",
                            "Simulated messages do not change memory.",
                        )
                        .into(),
                    ));
                }
                let Some((raw_seq, text)) = cmd.args.split_once(char::is_whitespace) else {
                    return Ok(Some(
                        l.pick("用法：/correct <seq> <内容>", "Usage: /correct <seq> <text>")
                            .into(),
                    ));
                };
                let text = text.trim();
                let Ok(num) = raw_seq.trim_start_matches('#').parse::<u64>() else {
                    return Ok(Some(
                        l.pick("用法：/correct <seq> <内容>", "Usage: /correct <seq> <text>")
                            .into(),
                    ));
                };
                if text.is_empty() {
                    return Ok(Some(
                        l.pick("用法：/correct <seq> <内容>", "Usage: /correct <seq> <text>")
                            .into(),
                    ));
                }
                let target = Seq(num);
                let brief = self.hub.brief(committee).await?;
                let exists = brief.memory.iter().any(|p| p.seq == target)
                    || brief.digest.as_ref().is_some_and(|d| d.seq == target);
                if !exists {
                    return Ok(Some(l.pick(
                        format!("seq {target} 不是有效记忆条目。"),
                        format!("seq {target} is not a point in force."),
                    )));
                }
                let corr = NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, text)
                    .with_id(derived_event_id(&[
                        "coord-correct",
                        committee.as_str(),
                        &seq_s,
                    ]))
                    .on_behalf_of(event.from.clone())
                    .with_meta(
                        meta::MEMORY,
                        MemoryPayload::Correct {
                            target,
                            refs: Vec::new(),
                        }
                        .to_value(),
                    );
                let appended = self.hub.append(corr).await?;
                Ok(Some(l.pick(
                    format!("记忆已更新（seq {}）。", appended.event.seq),
                    format!("Memory updated (seq {}).", appended.event.seq),
                )))
            }
            "decide" => {
                if !is_person {
                    return Ok(Some(
                        l.pick(
                            "只有名册成员可以记录决策。",
                            "Only a person on the roster can record a decision.",
                        )
                        .into(),
                    ));
                }
                if event.is_simulated() {
                    return Ok(Some(
                        l.pick(
                            "模拟消息不会记录正式决策。",
                            "Simulated messages do not record decisions.",
                        )
                        .into(),
                    ));
                }
                let Some((supersedes, body)) = parse_decide_args(cmd.args) else {
                    return Ok(Some(
                        l.pick(
                            "用法：/decide [--supersedes <seq>] <决策>",
                            "Usage: /decide [--supersedes <seq>] <decision>",
                        )
                        .into(),
                    ));
                };
                let mut dec = NewEvent::new(
                    committee.clone(),
                    Kind::Decision,
                    event.from.clone(),
                    body,
                )
                .with_id(derived_event_id(&[
                    "coord-decide",
                    committee.as_str(),
                    &seq_s,
                ]));
                if let Some(sup) = supersedes {
                    dec = dec.with_meta(meta::SUPERSEDES, json!(sup.0));
                }
                let appended = self.hub.append(dec).await?;
                self.hub
                    .put_mirror(MirrorRef {
                        committee: committee.clone(),
                        seq: appended.event.seq,
                        platform: self.platform().to_owned(),
                        target: source.group_id.clone(),
                        message_ref: mirror.message_ref.clone(),
                        thread_ref: mirror.thread_ref.clone(),
                    })
                    .await?;
                Ok(Some(l.pick(
                    format!("已记录决策（seq {}）。", appended.event.seq),
                    format!("Decision recorded (seq {}).", appended.event.seq),
                )))
            }
            "unbind" => {
                if !is_person {
                    return Ok(Some(
                        l.pick(
                            "只有名册成员可以解绑群。",
                            "Only a person on the roster can unbind a group.",
                        )
                        .into(),
                    ));
                }
                if event.is_simulated() {
                    return Ok(Some(
                        l.pick(
                            "模拟消息不会更改群绑定。",
                            "Simulated messages do not change group bindings.",
                        )
                        .into(),
                    ));
                }
                let label = source.group_name.as_deref().unwrap_or(&source.group_id);
                let unbind = NewEvent::new(
                    committee.clone(),
                    Kind::Binding,
                    Address::Speaker,
                    l.pick(format!("解绑群 {label}"), format!("Unbound group {label}")),
                )
                .with_id(derived_event_id(&[
                    "coord-unbind",
                    committee.as_str(),
                    &seq_s,
                ]))
                .on_behalf_of(event.from.clone())
                .with_binding(&BindingPayload {
                    action: BindingAction::Unbind,
                    platform: source.platform.clone(),
                    group_id: source.group_id.clone(),
                    group_name: source.group_name.clone(),
                    role: GroupRole::People,
                });
                self.hub.append(unbind).await?;
                Ok(Some(l.pick(
                    format!("已解除与委员会 `{committee}` 的绑定。"),
                    format!("Unbound from committee `{committee}`."),
                )))
            }
            "bind" => {
                if !is_person {
                    return Ok(Some(
                        l.pick(
                            "只有名册成员可以绑定群。",
                            "Only a person on the roster can bind a group.",
                        )
                        .into(),
                    ));
                }
                if event.is_simulated() {
                    return Ok(Some(
                        l.pick(
                            "模拟消息不会更改群绑定。",
                            "Simulated messages do not change group bindings.",
                        )
                        .into(),
                    ));
                }
                let Ok(next_committee) = CommitteeId::new(cmd.args) else {
                    return Ok(Some(
                        l.pick("用法：/bind <committee>", "Usage: /bind <committee>")
                            .into(),
                    ));
                };
                let can_read = event
                    .from
                    .as_senator()
                    .is_some_and(|s| roster.can_read_committee(s.name(), &next_committee));
                let next_private = self.hub.is_committee_private(&next_committee).await?;
                if !can_read || next_private {
                    return Ok(Some(
                        l.pick(
                            "无法将外部群绑定到私有或无权访问的委员会。",
                            "Cannot bind an external chat group to a private or unauthorized committee.",
                        )
                        .into(),
                    ));
                }
                if &next_committee == committee {
                    return Ok(Some(l.pick(
                        format!("此群已绑定到委员会 {committee}。"),
                        format!("Already bound to committee {committee}."),
                    )));
                }
                let label = source.group_name.as_deref().unwrap_or(&source.group_id);
                let unbind = NewEvent::new(
                    committee.clone(),
                    Kind::Binding,
                    Address::Speaker,
                    l.pick(format!("解绑群 {label}"), format!("Unbound group {label}")),
                )
                .with_id(rebind_unbind_id(event))
                .on_behalf_of(event.from.clone())
                .with_binding(&BindingPayload {
                    action: BindingAction::Unbind,
                    platform: source.platform.clone(),
                    group_id: source.group_id.clone(),
                    group_name: source.group_name.clone(),
                    role: GroupRole::People,
                });
                self.hub.append(unbind).await?;

                self.finish_rebind(event, source, mirror, &next_committee).await
            }
            "tell" => {
                let Some(at) = cmd.args.find(char::is_whitespace) else {
                    return Ok(Some(
                        l.pick("用法：/tell <席位> <内容>", "Usage: /tell <seat> <text>")
                            .into(),
                    ));
                };
                let raw_target = cmd.args[..at].trim().trim_start_matches('@');
                let body = cmd.args[at..].trim();
                if raw_target.is_empty() || body.is_empty() {
                    return Ok(Some(
                        l.pick("用法：/tell <席位> <内容>", "Usage: /tell <seat> <text>")
                            .into(),
                    ));
                }
                let Some(recipient) = self.resolve_tell_target(committee, raw_target, roster).await?
                else {
                    return Ok(Some(l.pick(
                        format!("找不到席位或成员 `{raw_target}`。"),
                        format!("Unknown seat or member `{raw_target}`."),
                    )));
                };
                let is_question = looks_like_question(body);
                if event.from.as_guest().is_some() && !is_question {
                    return Ok(Some(
                        l.pick(
                            "访客只能向席位提问（请以问号结尾），不能下达指令或更改状态。",
                            "Guests may only ask questions (end with `?`), not send instructions or notes to seats.",
                        )
                        .into(),
                    ));
                }
                let kind = if is_question {
                    Kind::Question
                } else {
                    Kind::Note
                };
                let mut relay = NewEvent::new(committee.clone(), kind, Address::Speaker, body)
                    .with_id(derived_event_id(&[
                        "coord-tell",
                        committee.as_str(),
                        &seq_s,
                    ]))
                    .on_behalf_of(event.from.clone())
                    .to(recipient.clone());
                if event.is_simulated() {
                    relay = relay.with_source(source.clone());
                }
                let appended = self.hub.append(relay).await?;
                self.hub
                    .put_mirror(MirrorRef {
                        committee: committee.clone(),
                        seq: appended.event.seq,
                        platform: self.platform().to_owned(),
                        target: format!("{}#origin", source.group_id),
                        message_ref: mirror.message_ref.clone(),
                        thread_ref: mirror.thread_ref.clone(),
                    })
                    .await?;
                Ok(Some(l.pick(
                    format!("已转达给 {}（seq {}）。", recipient.in_text(), appended.event.seq),
                    format!("Relayed to {} (seq {}).", recipient.in_text(), appended.event.seq),
                )))
            }
            _ => Ok(Some(
                l.pick(
                    "未知命令。可用命令：/status、/brief、/memory、/forget、/correct、/decide、/tell、/bind、/unbind。",
                    "Unknown command. Available commands: /status, /brief, /memory, /forget, /correct, /decide, /tell, /bind, /unbind.",
                )
                .into(),
            )),
        }
    }

    // Used both immediately after the unbind and when replay finds only
    // that first append. Never borrow an unrelated unbind to resume a switch.
    async fn finish_rebind(
        &self,
        event: &Event,
        source: &Source,
        mirror: &Mirror,
        next_committee: &CommitteeId,
    ) -> Result<Option<String>, HubError> {
        let committee = &event.committee;
        let roster = self.hub.roster().await?;
        if event.is_simulated()
            || committee == next_committee
            || !roster.is_human_person_address(&event.from)
            || !event.from.as_senator().is_some_and(|s| {
                roster.can_read_committee(s.name(), committee)
                    && roster.can_read_committee(s.name(), next_committee)
            })
            || self.hub.is_committee_private(committee).await?
            || self.hub.is_committee_private(next_committee).await?
        {
            return Ok(None);
        }
        let mut history = self.group_history(&source.group_id).await?;
        history.sort_by_key(|(e, _)| (e.ts, e.seq));
        let Some((unbind, BindingAction::Unbind)) = history.pop() else {
            return Ok(None);
        };
        if &unbind.committee != committee
            || unbind.seq <= event.seq
            || unbind.id != rebind_unbind_id(event)
            || unbind.on_behalf_of.as_ref() != Some(&event.from)
            || !self.same_epoch(committee, &source.group_id, &history)
        {
            return Ok(None);
        }
        let l = self.locale;
        let label = source.group_name.as_deref().unwrap_or(&source.group_id);
        let bind = NewEvent::new(
            next_committee.clone(),
            Kind::Binding,
            Address::Speaker,
            l.pick(format!("绑定群 {label}"), format!("Bound group {label}")),
        )
        .with_id(derived_event_id(&[
            "coord-rebind-new",
            next_committee.as_str(),
            committee.as_str(),
            &event.id.to_string(),
        ]))
        .on_behalf_of(event.from.clone())
        .with_binding(&BindingPayload {
            action: BindingAction::Bind,
            platform: source.platform.clone(),
            group_id: source.group_id.clone(),
            group_name: source.group_name.clone(),
            role: GroupRole::People,
        })
        .with_mirror(mirror.clone())
        .with_source(source.clone());
        self.hub.append(bind).await?;
        Ok(Some(l.pick(
            format!("已切换到委员会 {next_committee}。"),
            format!("Bound to committee {next_committee}."),
        )))
    }

    async fn resolve_tell_target(
        &self,
        committee: &CommitteeId,
        raw: &str,
        roster: &Roster,
    ) -> Result<Option<Address>, HubError> {
        if raw.eq_ignore_ascii_case("chair") {
            return Ok(Some(Address::Chair));
        }
        if raw.eq_ignore_ascii_case("speaker") {
            return Ok(Some(Address::Speaker));
        }
        if let Ok(addr) = raw.parse::<Address>() {
            return Ok(Some(addr));
        }
        let aliases = self.hub.aliases().await?;
        if let Ok(senator) = raw.parse::<senate_core::SenatorName>() {
            if let Some(primary) = aliases.get(committee, &senator) {
                return Ok(Some(Address::senator(primary)));
            }
            if roster.knows(&senator) {
                return Ok(Some(Address::senator(&senator)));
            }
        }
        if let Some(principal) = roster.resolve(raw)
            && let Ok(senator) = senate_core::SenatorName::new(principal.handle.clone())
        {
            return Ok(Some(Address::senator(&senator)));
        }
        Ok(None)
    }

    async fn reply_once(
        &self,
        event: &Event,
        target: PostTarget,
        tag: &str,
        markdown: &str,
    ) -> Result<(), HubError> {
        let group_id = event
            .source
            .as_ref()
            .map_or("chat", |s| s.group_id.as_str());
        let mirror_target = format!("{group_id}#{tag}");
        let existing = self
            .hub
            .mirrors_of_seq(&event.committee, event.seq, self.platform())
            .await?;
        if existing.iter().any(|m| m.target == mirror_target) {
            return Ok(());
        }
        let op = operation_id(&self.epoch, &event.committee, event.seq, &mirror_target);
        if let Some(posted) =
            post_allowing_definitive(&*self.surface, target, markdown, &op).await?
        {
            self.hub
                .put_mirror(MirrorRef {
                    committee: event.committee.clone(),
                    seq: event.seq,
                    platform: self.platform().to_owned(),
                    target: mirror_target,
                    message_ref: posted.message_ref,
                    thread_ref: posted.thread_ref,
                })
                .await?;
        }
        Ok(())
    }

    async fn mirror_committee_event(&self, event: &Event) -> Result<(), HubError> {
        if event.is_simulated() || self.hub.is_committee_private(&event.committee).await? {
            return Ok(());
        }
        let should_mirror = (event.kind == Kind::Answer && !is_provisional(event))
            || event.kind == Kind::Decision
            || senate_core::brief::is_seat_removed(event)
            || event.meta.contains_key(meta::CHILD_OFFLINE);
        if !should_mirror {
            return Ok(());
        }
        let Some(groups) = self.historical.get(&event.committee) else {
            return Ok(());
        };
        if groups.is_empty() {
            return Ok(());
        }
        let existing = self
            .hub
            .mirrors_of_seq(&event.committee, event.seq, self.platform())
            .await?;
        let root_mirrors = match event.thread {
            Some(root) => {
                let mut refs = self
                    .hub
                    .mirrors_of_seq(&event.committee, root, self.platform())
                    .await?;
                if refs.is_empty()
                    && let Some(root_ev) = self.hub.get(&event.committee, root).await?
                    && let (Some(src), Some(mir)) = (root_ev.source, root_ev.mirror)
                    && src.platform == self.platform()
                {
                    refs.push(MirrorRef {
                        committee: event.committee.clone(),
                        seq: root,
                        platform: src.platform,
                        target: src.group_id,
                        message_ref: mir.message_ref,
                        thread_ref: mir.thread_ref,
                    });
                }
                refs
            }
            None => Vec::new(),
        };

        let markdown = format_outbound(event);
        for group in groups.keys() {
            if existing
                .iter()
                .any(|m| m.target == *group || m.target.starts_with(&format!("{group}#")))
            {
                continue;
            }
            let reply_ref = root_mirrors
                .iter()
                .find(|m| m.target == *group || m.target.starts_with(&format!("{group}#")))
                .map(|m| m.message_ref.clone());
            let target = match reply_ref {
                Some(message_ref) => PostTarget::Reply {
                    message_ref,
                    in_thread: true,
                },
                None => PostTarget::NewRoot {
                    group_id: group.clone(),
                },
            };
            if !self.still_bound(&event.committee, group).await? {
                continue;
            }
            let op = operation_id(&self.epoch, &event.committee, event.seq, group);
            if let Some(posted) =
                post_allowing_definitive(&*self.surface, target, &markdown, &op).await?
            {
                self.hub
                    .put_mirror(MirrorRef {
                        committee: event.committee.clone(),
                        seq: event.seq,
                        platform: self.platform().to_owned(),
                        target: group.clone(),
                        message_ref: posted.message_ref,
                        thread_ref: posted.thread_ref,
                    })
                    .await?;
            }
        }
        Ok(())
    }
}

// Keep the original key so interrupted switches from older logs can resume.
fn rebind_unbind_id(event: &Event) -> senate_core::EventId {
    derived_event_id(&[
        "coord-rebind-old",
        event.committee.as_str(),
        &event.seq.to_string(),
    ])
}

fn format_outbound(event: &Event) -> String {
    if event.from == Address::Speaker {
        if let Some(actor) = event
            .meta
            .get(meta::ACTED_BY)
            .and_then(serde_json::Value::as_str)
        {
            format!("[speaker::{actor}] {}", event.body)
        } else {
            event.body.clone()
        }
    } else {
        format!("{} {}", event.from.in_text(), event.body)
    }
}

async fn post_allowing_definitive(
    surface: &dyn ChatSurface,
    target: PostTarget,
    markdown: &str,
    operation_id: &str,
) -> Result<Option<senate_core::Posted>, HubError> {
    match surface.post(target, markdown, operation_id).await {
        Ok(posted) => Ok(Some(posted)),
        Err(SurfaceError::Unsupported(_) | SurfaceError::Rejected(_)) => Ok(None),
        Err(error @ SurfaceError::Unavailable(_)) => Err(HubError::Unavailable(error.to_string())),
    }
}

struct Slash<'a> {
    verb: &'a str,
    args: &'a str,
}

fn strip_leading_mentions(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start();
        let Some(after_at) = trimmed.strip_prefix('@') else {
            return trimmed;
        };
        if after_at.is_empty() || after_at.starts_with(char::is_whitespace) {
            return trimmed;
        }
        let end = after_at
            .find(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | ',' | '，'))
            .unwrap_or(after_at.len());
        let next = after_at[end..]
            .trim_start_matches([':', '：', ',', '，'])
            .trim_start();
        if next.is_empty() {
            return trimmed;
        }
        s = next;
    }
}

fn parse_slash(text: &str) -> Option<Slash<'_>> {
    let trimmed = strip_leading_mentions(text.trim());
    let rest = trimmed
        .strip_prefix('/')
        .or_else(|| trimmed.strip_prefix('／'))?;
    let (verb, args) = match rest.find(char::is_whitespace) {
        Some(at) => (&rest[..at], rest[at..].trim()),
        None => (rest, ""),
    };
    (!verb.is_empty()).then_some(Slash { verb, args })
}

fn parse_decide_args(args: &str) -> Option<(Option<Seq>, &str)> {
    let args = args.trim();
    if let Some(rest) = args.strip_prefix("--supersedes") {
        let rest = rest.trim_start();
        let at = rest.find(char::is_whitespace)?;
        let seq = rest[..at].trim_start_matches('#').parse::<u64>().ok()?;
        let body = rest[at..].trim();
        (!body.is_empty()).then_some((Some(Seq(seq)), body))
    } else {
        (!args.is_empty()).then_some((None, args))
    }
}

fn looks_like_question(body: &str) -> bool {
    let trimmed = body.trim_end();
    if trimmed.ends_with('?') || trimmed.ends_with('？') || trimmed.ends_with('吗') {
        return true;
    }
    let first = trimmed
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        first.as_str(),
        "what"
            | "why"
            | "how"
            | "when"
            | "where"
            | "who"
            | "which"
            | "is"
            | "are"
            | "can"
            | "could"
            | "should"
            | "would"
            | "does"
            | "do"
            | "did"
    )
}
