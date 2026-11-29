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
//!   ([`ExecutionAuthPayload::grant_of`]), never delivered again.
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
        destination: String,
        origin: Option<String>,
        summary: String,
    },
    /// Authorize the forwarded root `committee#root` in its thread.
    Grant {
        committee: CommitteeId,
        root: Seq,
        root_id: EventId,
        digest: String,
        assignees: String,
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
    /// What the person is shown: who asks, what exactly, where it goes.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(super) fn reason(&self) -> String {
        // "Desk secretary [senator::x] asks to forward ..." or, the
        // person's own, "Forward ...".
        let asks = |verb: &str| {
            self.secretary.as_ref().map_or_else(
                || {
                    let mut chars = verb.chars();
                    chars
                        .next()
                        .map(|c| c.to_uppercase().chain(chars).collect())
                        .unwrap_or_default()
                },
                |secretary| {
                    format!(
                        "Desk secretary {} asks to {verb}",
                        Address::senator(secretary).in_text()
                    )
                },
            )
        };
        let note = self
            .note
            .as_deref()
            .map(|note| format!(" Note: {}.", one_line(note, SUMMARY_CHARS)))
            .unwrap_or_default();
        match &self.subject {
            Subject::Forward {
                committee,
                seq,
                destination,
                origin,
                summary,
                ..
            } => {
                let from = origin
                    .as_deref()
                    .map(|origin| format!(" (from {origin})"))
                    .unwrap_or_default();
                format!(
                    "{} request {committee} #{seq}{from} to {destination} with your direct execution authorization, once: \"{summary}\".{note}",
                    asks("forward")
                )
            }
            Subject::Grant {
                committee,
                root,
                assignees,
                origin,
                summary,
                ..
            } => format!(
                "{} execution of the already-forwarded request {committee} #{root} (from {origin}) for {assignees}, in its existing thread, once: \"{summary}\".{note}",
                asks("authorize")
            ),
        }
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
        committee: event.committee.clone(),
        seq: event.seq,
        to: event.to.clone(),
        thread: event.thread,
        duplicate,
        intended: None,
        notes: Vec::new(),
        unseen_escalation: None,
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
                target,
                &id,
                Some(auth),
                plan.secretary.as_ref(),
            )
            .await?;
        Ok(Forwarded {
            posted,
            note,
            to: intended,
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
        // A secretary's forward leaves only where it went: find the root
        // there that names this thread as its origin.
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
            format!("这个已转交的请求现已{badge}：在这个 thread 里按原请求执行，不会再次投递。"),
            format!(
                "This already-forwarded request is now {badge}: carry it out in this thread as asked; it is not delivered again."
            ),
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
        let origin = Origin::of(&root)
            .map(|origin| format!("{} #{}", origin.locator, origin.thread))
            .unwrap_or_default();
        let assignees = root
            .to
            .iter()
            .map(|to| format!("{}::{to}", root.committee))
            .collect::<Vec<_>>()
            .join(", ");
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
    fn the_prompt_names_who_asks_what_and_where() {
        let plan = |subject| PersonAuthPlan {
            person: Name::new("wendell").unwrap(),
            actor: "wendell".parse().unwrap(),
            secretary: Some("secretary".parse().unwrap()),
            note: Some("logs\nonly".into()),
            subject,
        };
        let forward = plan(Subject::Forward {
            committee: CommitteeId::new("office").unwrap(),
            seq: Seq(228),
            item_id: EventId::new(),
            digest: String::new(),
            destination: "senate::senator::codex".into(),
            origin: Some("[senator::secretary]".into()),
            summary: "Fix the diagnostic logging".into(),
        });
        assert_eq!(
            forward.reason(),
            "Desk secretary [senator::secretary] asks to forward request office #228 (from [senator::secretary]) to senate::senator::codex with your direct execution authorization, once: \"Fix the diagnostic logging\". Note: logs."
        );
        assert_eq!(
            forward.subject_line(),
            "forward office#228 -> senate::senator::codex"
        );
        let grant = PersonAuthPlan {
            secretary: None,
            note: None,
            ..plan(Subject::Grant {
                committee: CommitteeId::new("senate").unwrap(),
                root: Seq(267),
                root_id: EventId::new(),
                digest: String::new(),
                assignees: "senate::senator::codex".into(),
                origin: "/x::office::senator::secretary #228".into(),
                summary: "Fix the diagnostic logging".into(),
            })
        };
        assert_eq!(
            grant.reason(),
            "Authorize execution of the already-forwarded request senate #267 (from /x::office::senator::secretary #228) for senate::senator::codex, in its existing thread, once: \"Fix the diagnostic logging\"."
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
