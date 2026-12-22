//! Scoped execution authorization for cross-committee requests.
//!
//! Two narrow ways for a person's authorization to reach a forwarded
//! request when the desk secretary working it holds no execution proxy:
//!
//! - a secretary's `speaker_forward(authorize)` becomes a one-shot
//!   confirmation by the person of that one forward, of that one desk item,
//!   to that one resolved seat; once confirmed, the root is posted with the
//!   person's own `Direct` authorization, the secretary named only as who
//!   asked ([`meta::INITIATED_BY`]);
//! - a request already forwarded without authorization is authorized in its
//!   existing thread by one follow-up grant
//!   ([`ExecutionAuthPayload::grant_of`]) pushed to the original assignees.
//!
//! What the person confirms is a [`PersonAuthPlan`]: it is shown to them and
//! checked again, unchanged, before anything is posted. Nothing here grants a
//! proxy or keeps any authority past the one act.
use super::desk_decision::actor;
use super::*;
use crate::ipc::{Authorized, DeskOutcome, Forwarded};
use senate_core::{ExecutionAuthMode, ExecutionAuthPayload, Origin, api::Me};
use sha2::{Digest, Sha256};

/// The most characters of a request's text a confirmation prompt shows.
const SUMMARY_CHARS: usize = 120;

/// One act a person is asked to confirm, sealed to exactly what it is about.
#[derive(Debug, Clone)]
pub(super) struct PersonAuthPlan {
    /// The person confirming: the desk's human owner.
    pub(super) person: Name,
    /// Who acts for the office when the person writes in person.
    pub(super) actor: SenatorName,
    /// The desk worker that asked, when one did.
    pub(super) secretary: Option<SenatorName>,
    pub(super) note: Option<String>,
    pub(super) subject: Subject,
}

// Shown to the person only where they can confirm in person (macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(super) enum Subject {
    /// Forward the desk item `committee#seq` to `destination`, authorized.
    Forward {
        committee: CommitteeId,
        seq: Seq,
        item_id: EventId,
        digest: String,
        /// Exact canonical destination (`committee::senator::<primary>`) used
        /// for post-confirmation TOCTOU revalidation and audit logs.
        destination: String,
        /// Compact trusted recipient label (`committee::<alias|short_name>`)
        /// shown in the system Touch ID dialog.
        display_destination: String,
        origin: Option<String>,
        summary: String,
    },
    /// Authorize the forwarded root `committee#root` in its thread.
    Grant {
        committee: CommitteeId,
        root: Seq,
        root_id: EventId,
        digest: String,
        /// Canonical assignee list for detail/audit views.
        assignees: String,
        /// Compact trusted assignee label(s) shown in the system Touch ID dialog.
        display_assignees: String,
        origin: String,
        summary: String,
    },
}

/// A plan to confirm, or an authorization that is already there.
pub(super) enum Planned {
    Confirm(PersonAuthPlan),
    Done(Authorized),
}

impl PersonAuthPlan {
    /// Short, natural action phrase shown in macOS Touch ID (`localizedReason`).
    ///
    /// macOS prepends `"Senate is trying to "` (EN) / `"Senate 正试图"` (ZH),
    /// so this phrase starts with a lowercase verb in English and stays short:
    /// exact task reference, trusted compact recipient, and one-time semantics,
    /// without raw UUIDs, URLs, long summaries, or redundant notes.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(super) fn reason(&self, locale: Locale) -> String {
        match &self.subject {
            Subject::Forward {
                committee,
                seq,
                display_destination,
                ..
            } => match locale {
                Locale::En => format!(
                    "forward and authorize {committee} #{seq} for {display_destination} once"
                ),
                Locale::Zh => {
                    format!("一次性转发并授权 {committee} #{seq} 给 {display_destination}")
                }
            },
            Subject::Grant {
                committee,
                root,
                display_assignees,
                ..
            } => match locale {
                Locale::En => format!(
                    "authorize already-forwarded {committee} #{root} for {display_assignees} once"
                ),
                Locale::Zh => {
                    format!("一次性补授权已转发的 {committee} #{root} 给 {display_assignees}")
                }
            },
        }
    }

    /// Verbose approval detail preserved in `Prompt.display` (never dumped into
    /// the short Touch ID `localizedReason`). Deduplicates `origin` when it
    /// names the same seat as the requesting secretary.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(super) fn detail(&self) -> String {
        let mut lines = Vec::new();
        let secretary_text = self
            .secretary
            .as_ref()
            .map(|s| Address::senator(s).in_text());
        if let Some(secretary) = &secretary_text {
            lines.push(format!("Secretary: {secretary}"));
        }
        match &self.subject {
            Subject::Forward {
                committee,
                seq,
                destination,
                origin,
                summary,
                digest,
                ..
            } => {
                lines.push(format!("Task: {committee} #{seq}"));
                if let Some(origin) = origin.as_deref().filter(|o| !o.is_empty())
                    && secretary_text.as_deref() != Some(origin)
                {
                    lines.push(format!("Origin: {origin}"));
                }
                lines.push(format!("Recipient: {destination}"));
                if !summary.is_empty() {
                    lines.push(format!("Summary: {summary}"));
                }
                if let Some(note) = self.note.as_deref() {
                    lines.push(format!("Note: {}", one_line(note, SUMMARY_CHARS)));
                }
                lines.push(format!("Seal: {digest}"));
            }
            Subject::Grant {
                committee,
                root,
                assignees,
                origin,
                summary,
                digest,
                ..
            } => {
                lines.push(format!("Task: {committee} #{root} (already forwarded)"));
                if !origin.is_empty() && secretary_text.as_deref() != Some(origin.as_str()) {
                    lines.push(format!("Origin: {origin}"));
                }
                lines.push(format!("Recipients: {assignees}"));
                if !summary.is_empty() {
                    lines.push(format!("Summary: {summary}"));
                }
                if let Some(note) = self.note.as_deref() {
                    lines.push(format!("Note: {}", one_line(note, SUMMARY_CHARS)));
                }
                lines.push(format!("Seal: {digest}"));
            }
        }
        lines.join("\n")
    }

    /// The act, for the daemon's audit log.
    pub(super) fn subject_line(&self) -> String {
        match &self.subject {
            Subject::Forward {
                committee,
                seq,
                destination,
                ..
            } => format!("forward {committee}#{seq} -> {destination}"),
            Subject::Grant {
                committee, root, ..
            } => format!("grant {committee}#{root}"),
        }
    }
}

/// Format one recipient seat compactly for the Touch ID dialog using trusted
/// committee aliases, falling back to `senate_core::alias::short_name` (never a
/// raw 36-char UUID).
pub(super) fn compact_seat(
    committee: &CommitteeId,
    address: &Address,
    aliases: Option<&senate_core::alias::KnownAliases>,
) -> String {
    match address {
        Address::Senator(primary) => {
            let label = match aliases {
                Some(senate_core::alias::KnownAliases::Scoped(table)) => table
                    .alias_of(committee, primary)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| senate_core::alias::short_name(primary)),
                Some(senate_core::alias::KnownAliases::Unscoped(map)) => map
                    .iter()
                    .find_map(|(alias, target)| (target == primary).then(|| alias.to_string()))
                    .unwrap_or_else(|| senate_core::alias::short_name(primary)),
                None => senate_core::alias::short_name(primary),
            };
            format!("{committee}::{label}")
        }
        Address::Chair => format!("{committee}::chair"),
        Address::Speaker => format!("{committee}::speaker"),
        other => format!("{committee}::{other}"),
    }
}

/// Format a list of recipient seats compactly for the Touch ID dialog (at most 2
/// named seats, then ` +N` so broadcasts stay concise).
fn compact_assignees(
    committee: &CommitteeId,
    addresses: &[Address],
    aliases: Option<&senate_core::alias::KnownAliases>,
) -> String {
    let mut labels: Vec<String> = Vec::new();
    for address in addresses {
        let label = compact_seat(committee, address, aliases);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    match labels.as_slice() {
        [] => committee.to_string(),
        [only] => only.clone(),
        [first, second] => format!("{first}, {second}"),
        [first, second, rest @ ..] => format!("{first}, {second} +{}", rest.len()),
    }
}

/// The text of a request as one short, printable line: no controls, no
/// bidirectional overrides or invisible format characters.
fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let clean: String = line
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
                )
        })
        .collect();
    if clean.chars().count() > max {
        let cut: String = clean.chars().take(max).collect();
        format!("{cut}…")
    } else {
        clean
    }
}

/// What the person's confirmation is sealed to besides the event's id: its
/// kind and exact text.
fn digest(event: &Event) -> String {
    let mut hash = Sha256::new();
    hash.update(event.kind.to_string().as_bytes());
    hash.update([0]);
    hash.update(event.body.as_bytes());
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A request the Speaker's office forwarded here from another committee.
fn is_forwarded_root(event: &Event) -> bool {
    event.thread.is_none()
        && event.kind == Kind::Request
        && event.from == Address::Speaker
        && Origin::of(event).is_some_and(|origin| {
            origin.locator.committee() != Some(&event.committee)
                || origin.locator.senate().is_some()
        })
}

fn posted_of(event: &Event, duplicate: bool) -> Posted {
    Posted {
        handoff: None,
        committee: event.committee.clone(),
        seq: event.seq,
        to: event.to.clone(),
        thread: event.thread,
        duplicate,
        intended: None,
        notes: Vec::new(),
        unseen_escalation: None,
        delegation: None,
    }
}

fn stale(what: &str) -> IpcError {
    IpcError::new(
        codes::CONFIRMATION_STALE,
        format!("{what} changed while waiting for the person's confirmation; nothing was posted"),
    )
}

impl Shared {
    /// Whether `secretary` holds an active execution proxy, as the server
    /// says now. The server checks it again on the write.
    pub(super) async fn holds_execution_proxy(&self, secretary: &SenatorName) -> bool {
        self.refresh_me().await;
        let now = chrono::Utc::now();
        self.office().is_some_and(|office| {
            office
                .execution_proxies
                .iter()
                .any(|grant| &grant.secretary == secretary && grant.is_active(now))
        })
    }

    /// The person at this desk who can authorize in person: the Speaker
    /// themself, or the human owner of the agent serving as Speaker (as for
    /// the desk card's in-person decisions), and who acts for the office
    /// when they do. The server checks the same on the write.
    async fn person_at_desk(&self) -> Result<(Me, SenatorName), IpcError> {
        let me = self.api.me().await.map_err(server_error)?;
        let actor = actor(&me).ok_or_else(|| self.desk_no_authority())?;
        let human = SenatorName::new(me.person.clone())
            .is_ok_and(|person| self.people().is_person(&person));
        if !human {
            return Err(IpcError::new(
                codes::NOT_A_PERSON,
                "execution authorization needs the Speaker's desk to be held by this machine's human principal",
            ));
        }
        Ok((me, actor))
    }

    // ---- a secretary's forward, confirmed once by the person -------------------

    /// Check everything a confirmed forward needs before the person is asked:
    /// the item is on the desk, a request, for a seat of this Senate that
    /// resolves to one senator, and the person here owns the desk.
    pub(super) async fn plan_forward_auth(
        &self,
        secretary: &SenatorName,
        committee: CommitteeId,
        seq: Seq,
        note: Option<String>,
    ) -> Result<PersonAuthPlan, IpcError> {
        let (item, _) = self.docket_item(&committee, seq).await?;
        let event = item.event;
        if event.kind != Kind::Request {
            return Err(IpcError::bad_request(
                "execution authorization can only be attached to a request",
            ));
        }
        let (me, actor) = self.person_at_desk().await?;
        let destination = self.desk_destination(&event).await?;
        self.refresh_display_aliases().await;
        let aliases = lock(&self.display_aliases)
            .as_ref()
            .map(|(_, aliases)| aliases.clone());
        let display_destination = compact_seat(
            &destination.committee,
            &destination.address,
            aliases.as_ref(),
        );
        Ok(PersonAuthPlan {
            person: me.person,
            actor,
            secretary: Some(secretary.clone()),
            note: clean_note(note),
            subject: Subject::Forward {
                committee,
                seq,
                item_id: event.id.clone(),
                digest: digest(&event),
                destination: destination.name(),
                display_destination,
                origin: Some(
                    event
                        .on_behalf_of
                        .clone()
                        .unwrap_or(event.from.clone())
                        .in_text(),
                ),
                summary: one_line(&event.body, SUMMARY_CHARS),
            },
        })
    }

    /// The confirmed forward: the same item, still on the desk, unchanged,
    /// to the same seat, posted as the person's own direct authorization.
    pub(super) async fn forward_confirmed(
        &self,
        plan: &PersonAuthPlan,
        id: EventId,
    ) -> Result<Forwarded, IpcError> {
        let Subject::Forward {
            committee,
            seq,
            item_id,
            digest: sealed,
            destination,
            ..
        } = &plan.subject
        else {
            return Err(IpcError::internal("not a forward plan"));
        };
        let _decision = self.desk_decisions.lock().await;
        let (me, actor) = self.person_at_desk().await?;
        if me.person != plan.person || actor != plan.actor {
            return Err(stale("Who holds the Speaker's desk"));
        }
        let (item, _) = self
            .docket_item(committee, *seq)
            .await
            .map_err(|_| stale("The desk item (it is no longer on the desk)"))?;
        let event = item.event;
        if &event.id != item_id || &digest(&event) != sealed {
            return Err(stale("The desk item"));
        }
        let target = self.desk_destination(&event).await?;
        if &target.name() != destination {
            return Err(stale("The resolved destination"));
        }
        let intended = item
            .intended
            .ok_or_else(|| stale("The desk item's destination"))?;
        let auth = ExecutionAuthPayload {
            authorized_by: me.person.clone(),
            mode: ExecutionAuthMode::Direct,
            note: plan.note.clone(),
            target_event_id: None,
        };
        let (posted, note, _) = self
            .desk_forward(
                &me,
                &actor,
                &event,
                super::desk_decision::DeskForward {
                    target,
                    id: &id,
                    auth: Some(auth),
                    initiated_by: plan.secretary.as_ref(),
                },
            )
            .await?;
        Ok(Forwarded {
            posted,
            note,
            to: intended,
            execution_authorized: Some(true),
        })
    }

    // ---- authorizing a request already forwarded ------------------------------

    /// The forwarded root `committee#seq` names: the root itself, or the one
    /// the asker's item there was forwarded as (by its desk receipt).
    async fn forwarded_root(&self, committee: &CommitteeId, seq: Seq) -> Result<Event, IpcError> {
        let event = self.fetch_event(committee, seq).await?;
        if is_forwarded_root(&event) {
            return Ok(event);
        }
        let root = match event.thread {
            Some(root) => self.fetch_event(committee, root).await?,
            None => event,
        };
        let not_forwarded = || {
            IpcError::bad_request(format!(
                "{committee} #{seq} is neither a request forwarded from another committee nor one the desk forwarded"
            ))
        };
        let (_, events) = self.thread_events(committee, root.clone()).await?;
        let receipts = events
            .iter()
            .rev()
            .filter(|e| e.from == Address::Speaker && e.thread == Some(root.seq));
        let mut target_committee = None;
        for receipt in receipts {
            if let Some(Ok(DeskOutcome::Delivered {
                committee: there,
                seq: at,
                ..
            })) = receipt
                .meta
                .get(meta::DESK_OUTCOME)
                .map(|v| serde_json::from_value::<DeskOutcome>(v.clone()))
            {
                let forwarded = self.fetch_event(&there, at).await?;
                return forwarded_from(forwarded, committee, root.seq).ok_or_else(not_forwarded);
            }
            if target_committee.is_none()
                && let Some(to) = receipt
                    .meta
                    .get(meta::FORWARDED_TO)
                    .and_then(serde_json::Value::as_str)
                    .and_then(|to| to.parse::<senate_core::Locator>().ok())
            {
                target_committee = Some(to.committee().cloned().unwrap_or(committee.clone()));
            }
        }
        // Older secretary forwards recorded only the destination. Find the
        // root there that names this thread as its origin.
        let there = target_committee.ok_or_else(not_forwarded)?;
        let page = self.api.threads(&there, None).await.map_err(server_error)?;
        let found = page
            .threads
            .iter()
            .filter(|t| {
                t.from == Address::Speaker
                    && t.kind == Kind::Request
                    && t.origin.as_ref().is_some_and(|origin| {
                        origin.thread == root.seq && origin.locator.committee() == Some(committee)
                    })
            })
            .map(|t| t.root)
            .max()
            .ok_or_else(not_forwarded)?;
        let forwarded = self.fetch_event(&there, found).await?;
        forwarded_from(forwarded, committee, root.seq).ok_or_else(not_forwarded)
    }

    /// The forwarded root to authorize, and the grant already in its thread.
    async fn grant_target(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<(Event, Option<Event>), IpcError> {
        let root = self.forwarded_root(committee, seq).await?;
        if ExecutionAuthPayload::of(&root).is_some() {
            return Err(IpcError::bad_request(format!(
                "{} #{} already carries an execution authorization",
                root.committee, root.seq
            )));
        }
        let (_, events) = self.thread_events(&root.committee, root.clone()).await?;
        let existing = events
            .into_iter()
            .find(|e| e.thread == Some(root.seq) && ExecutionAuthPayload::grant_of(e).is_some());
        Ok((root, existing))
    }

    fn authorized(event: &Event, duplicate: bool) -> Authorized {
        let mode = ExecutionAuthPayload::of(event)
            .map(|auth| auth.mode_wire().to_owned())
            .unwrap_or_default();
        Authorized {
            posted: posted_of(event, duplicate),
            root: event.thread.unwrap_or(event.seq),
            mode,
        }
    }

    /// The grant in `root`'s thread, to whoever it is assigned to: one
    /// derived id, so a retry finds the first.
    async fn post_grant(
        &self,
        root: &Event,
        auth: &ExecutionAuthPayload,
        acted_by: &SenatorName,
        desk_person: Option<&Name>,
        initiated_by: Option<&SenatorName>,
    ) -> Result<Authorized, IpcError> {
        let badge = auth.badge(self.locale);
        let body = self.locale.pick(
            format!("此 thread 的原请求现已{badge}。"),
            format!("This already-forwarded request is now {badge}."),
        );
        let mut event = NewEvent::new(root.committee.clone(), Kind::Note, Address::Speaker, body)
            .with_to(root.to.clone())
            .in_thread(root.seq)
            .with_id(ExecutionAuthPayload::grant_id(root))
            .with_meta(meta::EXECUTION_AUTH, auth.value())
            .with_meta(meta::ACTED_BY, serde_json::json!(acted_by));
        if let Some(person) = desk_person {
            event = event.with_meta(meta::DESK_PERSON, serde_json::json!(person));
        }
        if let Some(secretary) = initiated_by {
            event = event.with_meta(meta::INITIATED_BY, serde_json::json!(secretary));
        }
        let posted = self.post(event).await?;
        if posted.duplicate {
            let stored = self.fetch_event(&posted.committee, posted.seq).await?;
            if stored.thread != Some(root.seq)
                || !ExecutionAuthPayload::grant_of(&stored)
                    .is_some_and(|grant| grant.target_event_id.as_ref() == Some(&root.id))
            {
                return Err(IpcError::bad_request(
                    "This grant ID does not name an execution grant for this request",
                ));
            }
            return Ok(Self::authorized(&stored, true));
        }
        Ok(Authorized {
            root: root.seq,
            mode: auth.mode_wire().to_owned(),
            posted,
        })
    }

    /// A desk secretary's grant under its active execution proxy (the
    /// server refuses it without one).
    pub(super) async fn on_authorize(
        &self,
        acted_by: &SenatorName,
        committee: CommitteeId,
        seq: Seq,
        note: Option<String>,
    ) -> Result<Authorized, IpcError> {
        let (root, existing) = self.grant_target(&committee, seq).await?;
        if let Some(existing) = existing {
            return Ok(Self::authorized(&existing, true));
        }
        self.refresh_me().await;
        let owner = self
            .office()
            .and_then(|o| o.desk_owner().cloned())
            .filter(|owner| self.people().is_person(owner))
            .ok_or_else(|| {
                IpcError::new(
                    codes::NOT_A_PERSON,
                    "execution proxy requires the Speaker to be a human principal",
                )
            })?;
        let auth = ExecutionAuthPayload {
            authorized_by: owner.name().clone(),
            mode: ExecutionAuthMode::SecretaryProxy {
                secretary: acted_by.clone(),
            },
            note: clean_note(note),
            target_event_id: Some(root.id.clone()),
        };
        self.post_grant(&root, &auth, acted_by, None, None).await
    }

    /// Check everything a grant needs before the person is asked. An
    /// authorization already granted is returned as it is.
    pub(super) async fn plan_grant_auth(
        &self,
        secretary: Option<&SenatorName>,
        committee: CommitteeId,
        seq: Seq,
        note: Option<String>,
    ) -> Result<Planned, IpcError> {
        let (root, existing) = self.grant_target(&committee, seq).await?;
        if let Some(existing) = existing {
            return Ok(Planned::Done(Self::authorized(&existing, true)));
        }
        let (me, actor) = self.person_at_desk().await?;
        self.refresh_display_aliases().await;
        let aliases = lock(&self.display_aliases)
            .as_ref()
            .map(|(_, aliases)| aliases.clone());
        let origin = Origin::of(&root)
            .map(|origin| format!("{} #{}", origin.locator, origin.thread))
            .unwrap_or_default();
        let assignees = root
            .to
            .iter()
            .map(|to| format!("{}::{to}", root.committee))
            .collect::<Vec<_>>()
            .join(", ");
        let display_assignees = compact_assignees(&root.committee, &root.to, aliases.as_ref());
        Ok(Planned::Confirm(PersonAuthPlan {
            person: me.person,
            actor,
            secretary: secretary.cloned(),
            note: clean_note(note),
            subject: Subject::Grant {
                committee: root.committee.clone(),
                root: root.seq,
                root_id: root.id.clone(),
                digest: digest(&root),
                assignees,
                display_assignees,
                origin,
                summary: one_line(&root.body, SUMMARY_CHARS),
            },
        }))
    }

    /// The confirmed grant: the same root, still unauthorized, as the
    /// person's own direct authorization.
    pub(super) async fn grant_confirmed(
        &self,
        plan: &PersonAuthPlan,
    ) -> Result<Authorized, IpcError> {
        let Subject::Grant {
            committee,
            root,
            root_id,
            digest: sealed,
            ..
        } = &plan.subject
        else {
            return Err(IpcError::internal("not a grant plan"));
        };
        let (me, actor) = self.person_at_desk().await?;
        if me.person != plan.person || actor != plan.actor {
            return Err(stale("Who holds the Speaker's desk"));
        }
        let (event, existing) = self.grant_target(committee, *root).await?;
        if &event.id != root_id || &digest(&event) != sealed {
            return Err(stale("The forwarded request"));
        }
        if let Some(existing) = existing {
            return Ok(Self::authorized(&existing, true));
        }
        let auth = ExecutionAuthPayload {
            authorized_by: me.person.clone(),
            mode: ExecutionAuthMode::Direct,
            note: plan.note.clone(),
            target_event_id: Some(event.id.clone()),
        };
        self.post_grant(
            &event,
            &auth,
            &actor,
            Some(&me.person),
            plan.secretary.as_ref(),
        )
        .await
    }

    /// The person's own grant from their terminal (`senate desk authorize`),
    /// after the daemon confirmed their presence.
    pub(super) async fn on_desk_authorize(
        &self,
        committee: CommitteeId,
        seq: Seq,
        note: Option<String>,
    ) -> Result<Authorized, IpcError> {
        match self.plan_grant_auth(None, committee, seq, note).await? {
            Planned::Done(done) => Ok(done),
            Planned::Confirm(plan) => self.grant_confirmed(&plan).await,
        }
    }
}

fn clean_note(note: Option<String>) -> Option<String> {
    note.as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
}

/// `event`, when it is the root forwarded from `committee`'s thread `thread`.
fn forwarded_from(event: Event, committee: &CommitteeId, thread: Seq) -> Option<Event> {
    let from_there = Origin::of(&event).is_some_and(|origin| {
        origin.thread == thread && origin.locator.committee() == Some(committee)
    });
    (is_forwarded_root(&event) && from_there).then_some(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_is_one_printable_line() {
        assert_eq!(
            one_line("\n  Ship it\u{202e}now\nsecond", 120),
            "Ship itnow"
        );
        assert_eq!(one_line("abcdef", 3), "abc…");
        assert_eq!(one_line("修复\u{0007}日志", 120), "修复日志");
    }

    #[test]
    fn the_prompt_is_concise_and_natural_in_en_and_zh() {
        let sec_uuid: SenatorName = "codex-01a216b1-b0ed-7db1-903e-c2bb26c6da70"
            .parse()
            .unwrap();
        let dst_uuid: SenatorName = "claude-4a3592c6-f1cf-4820-af7a-f402d689e181"
            .parse()
            .unwrap();
        let long_url = "https://github.com/oops-rs/lama-ludo-ios/pull/23?very_long_query=1234567890abcdef1234567890abcdef";
        let plan = |subject| PersonAuthPlan {
            person: Name::new("wendell").unwrap(),
            actor: "wendell".parse().unwrap(),
            secretary: Some(sec_uuid.clone()),
            note: Some("redundant long scope note that should stay in detail".into()),
            subject,
        };
        let forward = plan(Subject::Forward {
            committee: CommitteeId::new("office").unwrap(),
            seq: Seq(272),
            item_id: EventId::new(),
            digest: "deadbeef".into(),
            destination: format!("lama-ludo-ios::senator::{dst_uuid}"),
            display_destination: "lama-ludo-ios::main".into(),
            origin: Some(Address::senator(&sec_uuid).in_text()),
            summary: format!("Review {long_url}"),
        });

        let en = forward.reason(Locale::En);
        assert_eq!(
            en,
            "forward and authorize office #272 for lama-ludo-ios::main once"
        );
        assert!(en.chars().next().is_some_and(char::is_lowercase));
        assert!(!en.contains(sec_uuid.as_str()));
        assert!(!en.contains(dst_uuid.as_str()));
        assert!(!en.contains("https://"));
        assert!(!en.contains("redundant"));
        assert_eq!(
            forward.reason(Locale::Zh),
            "一次性转发并授权 office #272 给 lama-ludo-ios::main"
        );

        // Verbose detail retains full context and deduplicates origin == secretary.
        let detail = forward.detail();
        assert!(detail.contains(&format!("Secretary: [senator::{sec_uuid}]")));
        assert!(
            !detail.contains("Origin:"),
            "duplicate origin should be omitted: {detail}"
        );
        assert!(detail.contains(&format!("Recipient: lama-ludo-ios::senator::{dst_uuid}")));
        assert!(detail.contains("Summary: Review https://"));
        assert!(detail.contains("Note: redundant long scope note"));
        assert!(detail.contains("Seal: deadbeef"));
        assert_eq!(
            forward.subject_line(),
            format!("forward office#272 -> lama-ludo-ios::senator::{dst_uuid}")
        );

        // Already-forwarded grant wording is distinct from forward-and-authorize.
        let grant = PersonAuthPlan {
            secretary: Some(sec_uuid.clone()),
            note: Some("logs only".into()),
            ..plan(Subject::Grant {
                committee: CommitteeId::new("senate").unwrap(),
                root: Seq(267),
                root_id: EventId::new(),
                digest: "cafebabe".into(),
                assignees: format!("senate::senator::{dst_uuid}"),
                display_assignees: "senate::main".into(),
                origin: "/x::office::senator::other #228".into(),
                summary: format!("Inspect {long_url}"),
            })
        };
        assert_eq!(
            grant.reason(Locale::En),
            "authorize already-forwarded senate #267 for senate::main once"
        );
        assert_eq!(
            grant.reason(Locale::Zh),
            "一次性补授权已转发的 senate #267 给 senate::main"
        );
        assert_ne!(
            grant.reason(Locale::En).split_whitespace().next(),
            forward.reason(Locale::En).split_whitespace().next()
        );
        let grant_detail = grant.detail();
        assert!(grant_detail.contains("Origin: /x::office::senator::other #228"));
        assert!(grant_detail.contains("Task: senate #267 (already forwarded)"));
    }

    #[test]
    fn compact_seat_prefers_trusted_alias_and_shortens_uuid_fallback() {
        let committee = CommitteeId::new("lama-ludo-ios").unwrap();
        let primary: SenatorName = "claude-4a3592c6-f1cf-4820-af7a-f402d689e181"
            .parse()
            .unwrap();
        let addr = Address::senator(&primary);

        // Without aliases: unambiguous 8-hex runtime prefix, never full 36-char UUID.
        assert_eq!(
            compact_seat(&committee, &addr, None),
            "lama-ludo-ios::claude-4a3592c6"
        );

        // With a committee alias: trusted compact alias.
        let mut table = senate_core::alias::CommitteeAliases::default();
        table
            .set(&committee, "main".parse().unwrap(), primary.clone())
            .unwrap();
        let known = senate_core::alias::KnownAliases::Scoped(table);
        assert_eq!(
            compact_seat(&committee, &addr, Some(&known)),
            "lama-ludo-ios::main"
        );

        // Role addresses stay concise.
        assert_eq!(
            compact_seat(&committee, &Address::Chair, Some(&known)),
            "lama-ludo-ios::chair"
        );

        // Multiple assignees stay compact (+N after two).
        let s1: SenatorName = "claude-11111111-1111-1111-1111-111111111111"
            .parse()
            .unwrap();
        let s2: SenatorName = "codex-22222222-2222-2222-2222-222222222222"
            .parse()
            .unwrap();
        assert_eq!(
            compact_assignees(
                &committee,
                &[addr, Address::senator(&s1), Address::senator(&s2)],
                Some(&known),
            ),
            "lama-ludo-ios::main, lama-ludo-ios::claude-11111111 +1"
        );
    }

    #[test]
    fn the_seal_covers_kind_and_text() {
        let event = |body: &str| {
            NewEvent::new(
                CommitteeId::new("c").unwrap(),
                Kind::Request,
                Address::Speaker,
                body,
            )
            .into_event(Seq(1), chrono::Utc::now())
        };
        assert_eq!(digest(&event("a")), digest(&event("a")));
        assert_ne!(digest(&event("a")), digest(&event("b")));
    }
}
