//! `senate session replace`: another session takes over a seat.
//!
//! By default the new session has the old one's runtime, directory and
//! committee (and its model and effort, unless the command changes them).
//! `--runtime` starts it on another runtime instead, in the same directory,
//! with only the model and effort the command gives: the old runtime's do
//! not carry over. `--with` starts nothing: a hosted session the same
//! person already runs, connected on the same committee, takes the seat
//! ([`ReplaceSuccessor::Adopt`]); it is verified before anything moves
//! ([`adoption_refusal`]) and is never stopped by the replacement.
//!
//! The successor is handed everything the old seat held, in this order
//! ([`ReplaceStep`]):
//!
//! 1. **spawn** — start it, and wait until it is seated and its stream is
//!    connected (with `--with`: check the session again and that it is
//!    connected). Should that fail, nothing after it runs, a session this
//!    step started is stopped again (one it adopted is left as it was), and
//!    the old seat keeps everything.
//! 2. **alias** — the old seat's alias on the committee moves to it, only
//!    now, so a message to the alias never goes to a session that did not
//!    start.
//! 3. **duty** — its duty is the old seat's. It moves: it is cleared from
//!    the old seat first, since the server refuses a duty that a seat still
//!    online holds (`duplicate_duty`, `replace_own` by default). Under
//!    `seat_duty_policy = "require"` it was given with the spawn instead.
//! 4. **desk** — where the old seat stood among the desk workers (the
//!    person's secretaries, and the Speaker's when it presides here), the
//!    new one stands, at the same place.
//! 5. **chair** — the chair, when the old seat held it.
//! 6. **handover** — each open question or request put to the old seat
//!    (not waiting on a person) gets one message in its own thread, to the
//!    new seat, with [`meta::HANDED_TO`]: the new seat answers it there, in
//!    the asker's thread. The message is the person's: a request someone
//!    else made is handed over as a note naming who asked, so it carries
//!    that sender's authority and not the person's ([`handover_kind`]).
//!    What waits here for the old seat, not yet pushed, is then the new
//!    seat's, each item once ([`Shared::inherit_waiting`]): queued for it as
//!    it was sent, from whoever sent it, except a request someone else made,
//!    which is handed over as such a note.
//! 7. **prompt** — the starting prompt, as an ordinary request from the
//!    person, as `senate spawn --prompt` sends it.
//! 8. **stop** — the old session's terminal is stopped (skipped when it no
//!    longer runs).
//! 9. **unseat** — the old seat is unseated, and what came for it after the
//!    handover is handed on as there. What could not move is closed by the
//!    Speaker's gone-seat rule; a question handed over is not, since the
//!    brief counts the new seat among its recipients.
//!
//! The replacement is recorded in `state.db` (`replacements`) before the
//! spawn and after every step, with the event ids each step writes, so a
//! failure stops at a named step and running the same command again
//! resumes there: nothing done is done twice and no second session starts.
//! A run that names another successor than the one under way is refused
//! ([`resume_conflict`]). Resumed with `--with`, the adopted session is
//! checked again before the next step acts for it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::host_policy::{HostAuthority, SpawnOrder};
use super::*;
use crate::ipc::{
    HostedModel, HostedRuntime, ReplaceReply, ReplaceStep, ReplaceStepReport, ReplaceSuccessor,
    StreamState,
};

/// How long the new session has to be seated and connected.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an adopted session, connected already, may take to show it.
const ADOPT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// A replacement under way, as `state.db` keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    old: SenatorName,
    committee: CommitteeId,
    runtime: HostedRuntime,
    cwd: PathBuf,
    model: HostedModel,
    /// The review mode the old seat ran in, for the new one.
    #[serde(default)]
    review_mode: Option<crate::review_mode::ReviewMode>,
    #[serde(default)]
    prompt: Option<String>,
    /// What the old seat held when the replacement began.
    #[serde(default)]
    alias: Option<SenatorName>,
    #[serde(default)]
    duty: Option<String>,
    #[serde(default)]
    chair: bool,
    /// The new seat, once it was started.
    #[serde(default)]
    new: Option<NewSeat>,
    /// The steps done, with what each did.
    #[serde(default)]
    done: Vec<ReplaceStepReport>,
    /// The id of each event a step writes, chosen before it is first sent,
    /// so a resumed step writes the same event again (the server keeps one).
    #[serde(default)]
    ids: BTreeMap<String, EventId>,
    /// The runtime the old seat ran, when `runtime` is another one
    /// (`--runtime`). Absent from a record written before that option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from_runtime: Option<HostedRuntime>,
    /// The connected session that takes the seat instead of a new one
    /// (`--with`). Absent: a new session is started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adopt: Option<Adopt>,
}

/// A session that takes the seat as it is, as it was verified.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Adopt {
    /// As the command named it.
    named: AliasName,
    senator: SenatorName,
    session_id: String,
    /// Its own alias and duty on the committee before it took the seat:
    /// the seat's replace them, and the report says so.
    #[serde(default)]
    alias: Option<SenatorName>,
    #[serde(default)]
    duty: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NewSeat {
    senator: SenatorName,
    session_id: String,
    /// Adopted (`--with`), not started: never stopped by the replacement.
    #[serde(default)]
    adopted: bool,
}

impl Record {
    fn has(&self, step: ReplaceStep) -> bool {
        self.done.iter().any(|r| r.step == step)
    }

    fn new_seat(&self) -> Result<&NewSeat, IpcError> {
        self.new
            .as_ref()
            .ok_or_else(|| IpcError::internal("the replacement has no new seat recorded"))
    }
}

fn step_failed(step: ReplaceStep, record: &Record, error: IpcError, locale: Locale) -> IpcError {
    let old = Address::senator(&record.old).in_text();
    if step == ReplaceStep::Spawn
        && let Some(adopt) = &record.adopt
    {
        let with = Address::senator(&adopt.senator).in_text();
        return IpcError::new(
            &error.code,
            locale.pick(
                format!(
                    "替换 {old} 停在 spawn 这一步：{}。没有任何东西被移交；旧席位保留一切，{with} 原样保留。",
                    error.message
                ),
                format!(
                    "Replacing {old} stopped at the spawn step: {}. Nothing was handed over; the \
                     old seat keeps everything and {with} was left as it was.",
                    error.message
                ),
            ),
        );
    }
    let done: Vec<&str> = record.done.iter().map(|r| r.step.as_str()).collect();
    let done = if done.is_empty() {
        locale.pick("无", "none").to_owned()
    } else {
        done.join(", ")
    };
    let message = match (step, locale) {
        (ReplaceStep::Spawn, Locale::Zh) => format!(
            "替换 {old} 停在 spawn 这一步：{}。没有任何东西被移交；旧席位保留一切。",
            error.message
        ),
        (ReplaceStep::Spawn, Locale::En) => format!(
            "Replacing {old} stopped at the spawn step: {}. Nothing was handed over; the old \
             seat keeps everything.",
            error.message
        ),
        (_, Locale::Zh) => format!(
            "替换 {old} 停在 {} 这一步：{}。已完成：{done}。再运行同一条命令会从这一步继续。",
            step.as_str(),
            error.message
        ),
        (_, Locale::En) => format!(
            "Replacing {old} stopped at the {} step: {}. Done: {done}. Run the same command \
             again to resume from this step.",
            step.as_str(),
            error.message
        ),
    };
    IpcError::new(&error.code, message)
}

impl Shared {
    pub(super) async fn on_replace(
        &self,
        name: &AliasName,
        prompt: Option<String>,
        successor: ReplaceSuccessor,
    ) -> Result<ReplaceReply, IpcError> {
        let prompt = prompt.filter(|p| !p.trim().is_empty());
        let auth = self
            .authorize_host_action(&SessionSelector::default())
            .await?;
        let mut record = match self.replacement_named(name)? {
            Some(mut record) => {
                // Resumed: what the first run recorded stands; a prompt it
                // did not have may be given now. Another successor may not.
                if let Some(refusal) = resume_conflict(&record, &successor, self.locale) {
                    return Err(IpcError::bad_request(refusal));
                }
                if record.prompt.is_none() && !record.has(ReplaceStep::Prompt) {
                    record.prompt = prompt;
                }
                record
            }
            None => self.begin_replacement(name, prompt, successor).await?,
        };
        auth.check_target(&record.committee, false)?;
        if record.chair
            && self.machines.require_appointed.load(Ordering::SeqCst)
            && !auth.confirmed_speaker()
        {
            return Err(IpcError::new(
                codes::NOT_A_PERSON,
                "Confirm the successor as chair / 请确认继任主席",
            ));
        }
        {
            let _gate = self.sleep_gates.enter(&record.old).await;
            if self
                .store
                .paused(&record.old)
                .map_err(internal)?
                .is_some_and(|p| p.phase.is_some())
            {
                return Err(IpcError::bad_request(self.locale.pick(
                    "请先唤醒休眠的席位再进行替换。",
                    "wake the hibernated seat before replacement",
                )));
            }
            self.save(&record)?;
        }
        // An adopted session acts for the seat from the spawn step on: on a
        // resumed run it is checked again before the next step.
        if record.adopt.is_some()
            && record.has(ReplaceStep::Spawn)
            && let Some(next) = ReplaceStep::ALL.into_iter().find(|s| !record.has(*s))
            && let Err(error) = self.check_adopted(&mut record).await
        {
            return Err(step_failed(next, &record, error, self.locale));
        }
        for step in ReplaceStep::ALL {
            if record.has(step) {
                continue;
            }
            let detail = match self.run_step(step, &mut record, &auth).await {
                Ok(detail) => detail,
                Err(error) => {
                    if step == ReplaceStep::Spawn {
                        // Nothing was handed over: the replacement is not
                        // under way any more.
                        let _ = self.store.remove_replacement(&record.old);
                    }
                    return Err(step_failed(step, &record, error, self.locale));
                }
            };
            record.done.push(ReplaceStepReport {
                step,
                earlier: false,
                detail,
            });
            self.save(&record)?;
        }
        self.store
            .remove_replacement(&record.old)
            .map_err(internal)?;
        let seat = record.new_seat()?.clone();
        Ok(ReplaceReply {
            committee: record.committee,
            old: record.old,
            new: seat.senator,
            session_id: seat.session_id,
            steps: record.done,
            alias: record.alias,
            adopted: seat.adopted,
        })
    }

    fn save(&self, record: &Record) -> Result<(), IpcError> {
        let json = serde_json::to_string(record).map_err(IpcError::internal)?;
        self.store
            .save_replacement(&record.old, &json)
            .map_err(internal)
    }

    /// The replacement under way that `name` names: by the old seat, the
    /// new one, or the alias it moves. Its earlier steps are marked so.
    fn replacement_named(&self, name: &AliasName) -> Result<Option<Record>, IpcError> {
        for (_, json) in self.store.replacements().map_err(internal)? {
            let Ok(mut record) = serde_json::from_str::<Record>(&json) else {
                continue;
            };
            if name
                .committee
                .as_ref()
                .is_some_and(|c| c != &record.committee)
            {
                continue;
            }
            let named = name.alias == record.old
                || record.alias.as_ref() == Some(&name.alias)
                || record.new.as_ref().is_some_and(|n| n.senator == name.alias);
            if named {
                for report in &mut record.done {
                    report.earlier = true;
                }
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// What the old seat holds now, recorded before anything changes.
    async fn begin_replacement(
        &self,
        name: &AliasName,
        prompt: Option<String>,
        successor: ReplaceSuccessor,
    ) -> Result<Record, IpcError> {
        let target = self.resolve_restore(name, None).await?;
        let session = &target.session;
        if self
            .store
            .session_host(&session.session_id)
            .map_err(internal)?
            .is_none()
        {
            return Err(IpcError::bad_request(self.locale.pick(
                format!(
                    "{} 不是 Senate 托管的会话；只有托管的会话可以替换。",
                    Address::senator(&session.agent).in_text()
                ),
                format!(
                    "{} is not a Senate-hosted session; only a hosted one can be replaced.",
                    Address::senator(&session.agent).in_text()
                ),
            )));
        }
        let old = session.agent.clone();
        let committee = target.committee.clone();
        let mut runtime = target.runtime;
        let mut review_mode = target.review_mode;
        let mut from_runtime = None;
        let mut adopt = None;
        let model = match successor {
            ReplaceSuccessor::Spawn {
                runtime: Some(next),
                model,
            } if next != target.runtime => {
                if next == HostedRuntime::Acp {
                    return Err(IpcError::bad_request(self.locale.pick(
                        "replace 不能把席位换到 acp：ACP 智能体需要启动命令。先用 `senate spawn acp` 启动它，再用 `--with` 把席位交给它。",
                        "replace cannot move a seat to acp: an ACP agent needs its launch \
                         command. Start it with `senate spawn acp`, then hand it the seat with \
                         `--with`.",
                    )));
                }
                // Only what was given: the old runtime's model and effort
                // name nothing on another runtime.
                model.check_launch(next).map_err(IpcError::bad_request)?;
                review_mode = self.review_mode_for(next, None)?;
                from_runtime = Some(target.runtime);
                runtime = next;
                model
            }
            ReplaceSuccessor::Spawn { model, .. } => {
                let model = target.model.overridden_by(&model);
                model
                    .check_launch(target.runtime)
                    .map_err(IpcError::bad_request)?;
                model
            }
            ReplaceSuccessor::Adopt { with } => {
                adopt = Some(self.verify_adoption(&old, &committee, &with).await?);
                target.model.clone()
            }
        };
        let alias = tokio::time::timeout(STEP_TIMEOUT, self.api.aliases())
            .await
            .map_err(|_| IpcError::new(codes::SERVER, "could not read the aliases in time"))?
            .map_err(server_error)?
            .alias_of(&committee, &old)
            .cloned();
        let duty = lock(&self.duties)
            .get(&(committee.clone(), old.clone()))
            .cloned()
            .filter(|d| !d.is_empty());
        let chair = match tokio::time::timeout(STEP_TIMEOUT, self.api.chair(&committee)).await {
            Ok(Ok(info)) => info.chair.as_ref() == Some(&old),
            // No chair on record.
            Ok(Err(e)) if e.status() == Some(404) => false,
            Ok(Err(e)) => return Err(server_error(e)),
            Err(_) => {
                return Err(IpcError::new(
                    codes::SERVER,
                    "could not read the committee's chair in time",
                ));
            }
        };
        Ok(Record {
            old,
            committee,
            runtime,
            cwd: session.cwd.clone(),
            model,
            review_mode,
            prompt,
            alias,
            duty,
            chair,
            new: None,
            done: Vec::new(),
            ids: BTreeMap::new(),
            from_runtime,
            adopt,
        })
    }

    /// The id `key` writes with, chosen once and kept in the record.
    fn id_for(&self, record: &mut Record, key: String) -> Result<EventId, IpcError> {
        if let Some(id) = record.ids.get(&key) {
            return Ok(id.clone());
        }
        let id = EventId::new();
        record.ids.insert(key, id.clone());
        // Kept before it is first sent, so a retry reuses it.
        self.save(record)?;
        Ok(id)
    }

    async fn run_step(
        &self,
        step: ReplaceStep,
        record: &mut Record,
        auth: &HostAuthority,
    ) -> Result<String, IpcError> {
        let l = self.locale;
        match step {
            ReplaceStep::Spawn if record.adopt.is_some() => self.replace_adopt(record).await,
            ReplaceStep::Spawn => self.replace_spawn(record).await,
            ReplaceStep::Alias => {
                let Some(alias) = record.alias.clone() else {
                    return Ok(l.pick("旧席位没有别名", "the old seat had no alias").into());
                };
                let new = record.new_seat()?.senator.clone();
                let committee = record.committee.clone();
                let aliases = timed(self.api.aliases()).await?;
                if aliases.alias_of(&committee, &new) != Some(&alias) {
                    timed(self.api.remove_alias(&record.old, &alias, Some(&committee))).await?;
                    timed(self.api.set_alias(&new, &alias, Some(&committee), false)).await?;
                    self.forget_aliases();
                }
                let released = record
                    .adopt
                    .as_ref()
                    .and_then(|a| a.alias.as_ref())
                    .filter(|own| *own != &alias);
                Ok(match released {
                    Some(own) => format!(
                        "{committee}::{alias} -> {new}{}",
                        l.pick(
                            format!("（它原来的别名 {own} 已释放）"),
                            format!(" (its own alias {own} is released)")
                        )
                    ),
                    None => format!("{committee}::{alias} -> {new}"),
                })
            }
            ReplaceStep::Duty => {
                let Some(duty) = record.duty.clone() else {
                    return Ok(l.pick("旧席位没有职责", "the old seat had no duty").into());
                };
                if self.seat_duty_policy().is_require() && record.adopt.is_none() {
                    // Already sent with `replace_spawn` so the new seat could
                    // attach under `require`; do not write a duplicate note.
                    // An adopted seat sat with its own duty: it is sent now.
                    return Ok(duty);
                }
                let new = record.new_seat()?.senator.clone();
                // The duty moves: the old seat still sits, and the server
                // refuses a duty an online seat holds (`duplicate_duty`).
                // Under `require` a seated agent's duty is not cleared.
                if !self.seat_duty_policy().is_require() {
                    let id = self.id_for(record, "duty-old".into())?;
                    let clear = DutyPayload {
                        senator: record.old.clone(),
                        duty: String::new(),
                    }
                    .note(record.committee.clone(), auth.sender.clone())
                    .with_id(id);
                    self.post(clear).await?;
                }
                let id = self.id_for(record, "duty".into())?;
                let event = DutyPayload {
                    senator: new,
                    duty: duty.clone(),
                }
                .note(record.committee.clone(), auth.sender.clone())
                .with_id(id);
                self.post(event).await?;
                match record.adopt.as_ref().and_then(|a| a.duty.as_ref()) {
                    Some(own) if own != &duty => Ok(l.pick(
                        format!("{duty}（替代它原来的职责：{own}）"),
                        format!("{duty} (in place of its own: {own})"),
                    )),
                    _ => Ok(duty),
                }
            }
            ReplaceStep::Desk => self.replace_desk(record, auth).await,
            ReplaceStep::Chair => {
                if !record.chair {
                    return Ok(l
                        .pick("旧席位不是主席", "the old seat was not the chair")
                        .into());
                }
                let new = record.new_seat()?.senator.clone();
                let id = self.id_for(record, "chair".into())?;
                self.name_hosted_chair(auth, &record.committee, &new, id)
                    .await?;
                Ok(Address::senator(&new).in_text())
            }
            ReplaceStep::Handover => self.replace_handover(record, auth).await,
            ReplaceStep::Prompt => {
                let Some(prompt) = record.prompt.clone() else {
                    return Ok(l.pick("没有起始提示", "no starting prompt").into());
                };
                let new = record.new_seat()?.senator.clone();
                let id = self.id_for(record, "prompt".into())?;
                let event = auth
                    .event(record.committee.clone(), Kind::Request, prompt)
                    .to(Address::senator(&new))
                    .with_id(id);
                let posted = self.post(event).await?;
                Ok(format!("seq {}", posted.seq))
            }
            ReplaceStep::Stop => {
                // The old session only; an adopted one is never stopped.
                if record.new_seat()?.senator == record.old {
                    return Err(IpcError::internal(
                        "the replacement names one session as both old and new",
                    ));
                }
                let name = AliasName {
                    committee: None,
                    alias: record.old.clone(),
                };
                match self
                    .on_hosted_stop(&SessionSelector::default(), &name, true, false)
                    .await
                {
                    Ok(_) => Ok(l.pick("已停止", "stopped").into()),
                    // Its terminal no longer runs: nothing to stop.
                    Err(e) if e.code == codes::NO_SESSION => Ok(l
                        .pick("它的终端已不在运行", "its terminal was not running")
                        .into()),
                    Err(e) => Err(e),
                }
            }
            ReplaceStep::Unseat => {
                let id = self.id_for(record, "unseat".into())?;
                let request = api::SetCommitteeSeat {
                    senator: record.old.clone(),
                    action: senate_core::CommitteeSeatAction::Unseat,
                    id,
                    acted_by: auth.acted_by.clone(),
                    duty: None,
                    keep_alias: false,
                };
                let _guard = self.chair_change(&record.committee).await;
                timed(self.api.set_committee_seat(&record.committee, &request)).await?;
                self.forget_aliases();
                self.seat_decided(&record.committee, &record.old);
                self.seed_chair(&record.committee).await;
                // What came for the old seat after the handover.
                let late = self.inherit_waiting(record, auth).await?;
                Ok(format!(
                    "{} ({}){late}",
                    Address::senator(&record.old).in_text(),
                    record.committee
                ))
            }
        }
    }

    /// Start the new session with no alias, and wait until it is seated and
    /// its stream connected. A session that started but never connected is
    /// stopped again.
    async fn replace_spawn(&self, record: &mut Record) -> Result<String, IpcError> {
        let order = SpawnOrder {
            runtime: record.runtime,
            committee: record.committee.clone(),
            alias: None,
            default_alias: false,
            // Under `require`, a Senate seats no new agent without a duty;
            // otherwise `ReplaceStep::Duty` carries it over once the new seat
            // connects, so a failed spawn leaves no duty note behind.
            duty: self
                .seat_duty_policy()
                .is_require()
                .then(|| record.duty.clone())
                .flatten(),
            cwd: record.cwd.clone().into(),
            chair: false,
            secretary: false,
            prompt: None,
            model: record.model.clone(),
            review_mode: record.review_mode,
        };
        let reply = self
            .on_hosted_spawn(&SessionSelector::default(), order)
            .await?;
        record.new = Some(NewSeat {
            senator: reply.senator.clone(),
            session_id: reply.session_id.clone(),
            adopted: false,
        });
        self.save(record)?;
        if let Err(error) = self.wait_connected(&reply.senator, &record.committee).await {
            let name = AliasName {
                committee: None,
                alias: reply.senator.clone(),
            };
            let rollback = self
                .on_hosted_stop(&SessionSelector::default(), &name, true, false)
                .await;
            let mut message = error.message;
            if let Err(stop) = rollback {
                message.push_str(&format!(
                    "; stopping the new session {} failed too: {}",
                    Address::senator(&reply.senator).in_text(),
                    stop.message
                ));
            }
            return Err(IpcError::new(&error.code, message));
        }
        let detail = format!(
            "{} ({})",
            Address::senator(&reply.senator).in_text(),
            reply.session_id
        );
        Ok(match record.from_runtime {
            Some(from) => format!(
                "{detail}, {} -> {}",
                Runtime::from(from).as_str(),
                Runtime::from(record.runtime).as_str()
            ),
            None => detail,
        })
    }

    async fn wait_connected(
        &self,
        senator: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<(), IpcError> {
        let why = self
            .not_connected_within(senator, committee, CONNECT_TIMEOUT)
            .await?;
        let Some(why) = why else { return Ok(()) };
        let name = Address::senator(senator).in_text();
        let secs = CONNECT_TIMEOUT.as_secs();
        Err(IpcError::new(
            codes::SERVER,
            self.locale.pick(
                format!("{name} 已启动，但 {secs} 秒内没有入席并连上：{why}"),
                format!("{name} started but was not seated and connected within {secs}s: {why}"),
            ),
        ))
    }

    /// Wait until `senator` has a live session here and its stream on
    /// `committee` is open. `Some`: why that did not come about `within`
    /// this time.
    async fn not_connected_within(
        &self,
        senator: &SenatorName,
        committee: &CommitteeId,
        within: Duration,
    ) -> Result<Option<String>, IpcError> {
        let seat = (senator.clone(), committee.clone());
        let deadline = tokio::time::Instant::now() + within;
        // Kept while the stream tries again: it says nothing then.
        let mut failed = None;
        loop {
            let live = self
                .store
                .live_sessions()
                .map_err(internal)?
                .iter()
                .any(|s| &s.agent == senator && s.committee() == Some(committee));
            let stream = lock(&self.streams).get(&seat).map(|w| w.state());
            match stream {
                Some(StreamState::Connected { .. }) if live => break,
                Some(StreamState::Backoff { error, .. }) => failed = Some(error),
                _ => {}
            }
            if tokio::time::Instant::now() >= deadline {
                let l = self.locale;
                let why = match failed {
                    _ if !live => l.pick("它的会话已经结束", "its session has ended").into(),
                    Some(error) => error,
                    None => l
                        .pick(
                            "它接收消息的连接还在打开",
                            "the stream that brings its messages is still opening",
                        )
                        .into(),
                };
                return Ok(Some(why));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Seated on the server now, not at the next heartbeat.
        self.heartbeat(senator, committee).await;
        Ok(None)
    }

    /// The new seat takes the old one's place in each desk-worker list that
    /// has it: the person's secretaries, and the Speaker's when it presides
    /// here. Other principals' lists are theirs to change.
    async fn replace_desk(
        &self,
        record: &Record,
        auth: &HostAuthority,
    ) -> Result<String, IpcError> {
        let new = record.new_seat()?.senator.clone();
        let mut principals = vec![
            SenatorName::new(self.config.person.clone())
                .map_err(|e| IpcError::bad_request(e.to_string()))?,
        ];
        if let Some(speaker) = self.office().and_then(|o| o.desk_owner().cloned())
            && !principals.contains(&speaker)
        {
            principals.push(speaker);
        }
        let all = timed(self.api.secretaries()).await?;
        let mut moved = Vec::new();
        for principal in principals {
            let Some(list) = all.get(&principal) else {
                continue;
            };
            let Some(at) = list.iter().position(|s| s == &record.old) else {
                continue;
            };
            let mut list = list.clone();
            if list.contains(&new) {
                list.remove(at);
            } else {
                list[at] = new.clone();
            }
            self.api
                .set_secretaries(&principal, list, auth.acted_by.clone())
                .await
                .map_err(|e| self.refusal(e))?;
            moved.push(format!("{principal} #{}", at + 1));
        }
        if moved.is_empty() {
            return Ok(self
                .locale
                .pick("旧席位不在任何 desk 名单里", "the old seat worked no desk")
                .into());
        }
        self.refresh_me().await;
        Ok(moved.join(", "))
    }

    /// Each open question or request put to the old seat, not waiting on a
    /// person, is handed to the new seat in its own thread.
    async fn replace_handover(
        &self,
        record: &mut Record,
        auth: &HostAuthority,
    ) -> Result<String, IpcError> {
        let new = record.new_seat()?.senator.clone();
        let committee = record.committee.clone();
        let page = timed(self.api.threads(&committee, Some(&record.old))).await?;
        let open: Vec<_> = page
            .threads
            .into_iter()
            .filter(|t| matches!(t.kind, Kind::Question | Kind::Request))
            .filter(|t| t.state != senate_core::StatusState::Archived)
            .filter(|t| t.escalated_to.is_none())
            .filter(|t| {
                t.agents.contains(&record.old) || t.to.contains(&Address::senator(&record.old))
            })
            .filter(|t| !(t.kind == Kind::Question && t.answered))
            .collect();
        let mut handed = Vec::new();
        for thread in open {
            let root = self.root_event(&committee, thread.root).await?;
            self.hand_over_message(record, auth, &new, thread.root, &root)
                .await?;
            handed.push(format!("seq {}", thread.root));
        }
        let mut detail = if handed.is_empty() {
            self.locale
                .pick("没有未结的讨论串", "no open threads")
                .to_owned()
        } else {
            handed.join(", ")
        };
        detail.push_str(&self.inherit_waiting(record, auth).await?);
        Ok(detail)
    }

    /// One message from the person, to the new seat in `thread`, handing
    /// over `source`: of [`handover_kind`], written once whatever the retries.
    async fn hand_over_message(
        &self,
        record: &mut Record,
        auth: &HostAuthority,
        new: &SenatorName,
        thread: Seq,
        source: &Event,
    ) -> Result<(), IpcError> {
        let id = self.id_for(record, handover_key(source.seq))?;
        let kind = handover_kind(&source.kind, &source.from, &auth.sender);
        let asker = (kind != source.kind).then_some(&source.from);
        let body = handover_body(&record.old, new, &source.body, asker, self.locale);
        let event = auth
            .event(record.committee.clone(), kind, body)
            .in_thread(thread)
            .to(Address::senator(new))
            .with_meta(meta::HANDED_TO, serde_json::json!(new.to_string()))
            .with_id(id);
        self.post(event).await?;
        Ok(())
    }

    /// What waits here for the old seat, not yet pushed, goes to the new
    /// one, each item once: as it was sent, from whoever sent it, queued for
    /// the new seat, or, for a request someone other than the person made, as
    /// the person's note naming who asked ([`handover_kind`]). An item whose
    /// thread was handed over already ([`Self::replace_handover`]) is left to
    /// that message. Withdrawn from the old seat before it is handed on, so
    /// a session still running there is not pushed it as well; a resumed
    /// run hands on what an interrupted one withdrew. Returns what to add to
    /// the step's report.
    async fn inherit_waiting(
        &self,
        record: &mut Record,
        auth: &HostAuthority,
    ) -> Result<String, IpcError> {
        let new = record.new_seat()?.senator.clone();
        let items = self
            .store
            .withdraw_replaced(&record.old, &record.committee)
            .map_err(internal)?;
        let mut moved = 0;
        for item in items {
            let event = item.event;
            if handover_kind(&event.kind, &event.from, &auth.sender) != event.kind {
                let thread = event.thread.unwrap_or(event.seq);
                self.hand_over_message(record, auth, &new, thread, &event)
                    .await?;
                moved += 1;
            } else if !record.ids.contains_key(&handover_key(event.seq))
                && self.store.enqueue(&new, &event).map_err(internal)?
            {
                moved += 1;
            }
        }
        if moved == 0 {
            return Ok(String::new());
        }
        self.work.notify_one();
        Ok(self.locale.pick(
            format!("；{moved} 条未送达的消息转给新席位"),
            format!("; {moved} undelivered message(s) moved to the new seat"),
        ))
    }

    async fn root_event(&self, committee: &CommitteeId, root: Seq) -> Result<Event, IpcError> {
        let page = timed(
            self.api
                .events(committee, Seq(root.0.saturating_sub(1)), Some(1)),
        )
        .await?;
        page.events
            .into_iter()
            .find_map(|value| match crate::client::decode_event(value) {
                crate::client::Decoded::Event(e) if e.seq == root => Some(*e),
                _ => None,
            })
            .ok_or_else(|| IpcError::internal(format!("seq {root} is not in the log")))
    }
}

impl Shared {
    /// Whether `with` may take `old`'s seat on `committee` (`--with`), read
    /// before anything changes: what [`adoption_refusal`] judges, and what
    /// the session holds of its own now.
    async fn verify_adoption(
        &self,
        old: &SenatorName,
        committee: &CommitteeId,
        with: &AliasName,
    ) -> Result<Adopt, IpcError> {
        let session = self.find_local_senator(with, Some(committee)).await?;
        let facts = self.adoption_facts(old, committee, &session, true).await?;
        if let Some(refusal) = adoption_refusal(with, old, committee, &facts, self.locale) {
            return Err(IpcError::bad_request(refusal));
        }
        let alias = timed(self.api.aliases())
            .await?
            .alias_of(committee, &session.agent)
            .cloned();
        let duty = lock(&self.duties)
            .get(&(committee.clone(), session.agent.clone()))
            .cloned()
            .filter(|d| !d.is_empty());
        Ok(Adopt {
            named: with.clone(),
            senator: session.agent,
            session_id: session.session_id,
            alias,
            duty,
        })
    }

    /// The adopted session, checked again: still hosted and running here,
    /// on the committee, and run by this person. Its roles are not checked
    /// again: the replacement's own steps change them. Returns its session
    /// id now.
    async fn check_adopted(&self, record: &mut Record) -> Result<String, IpcError> {
        let adopt = record
            .adopt
            .clone()
            .ok_or_else(|| IpcError::internal("the replacement adopts no session"))?;
        let name = AliasName {
            committee: Some(record.committee.clone()),
            alias: adopt.senator.clone(),
        };
        let session = self
            .find_local_senator(&name, Some(&record.committee))
            .await?;
        let facts = self
            .adoption_facts(&record.old, &record.committee, &session, false)
            .await?;
        if let Some(refusal) = adoption_refusal(
            &adopt.named,
            &record.old,
            &record.committee,
            &facts,
            self.locale,
        ) {
            return Err(IpcError::bad_request(refusal));
        }
        if let Some(new) = record.new.as_mut().filter(|n| n.adopted) {
            new.session_id = session.session_id.clone();
        }
        Ok(session.session_id)
    }

    /// What [`adoption_refusal`] judges of `session`. With `roles`, also
    /// the chairs and desks it holds and any replacement it is part of.
    async fn adoption_facts(
        &self,
        old: &SenatorName,
        committee: &CommitteeId,
        session: &Session,
        roles: bool,
    ) -> Result<AdoptFacts, IpcError> {
        let agent = &session.agent;
        let host = self
            .store
            .session_host(&session.session_id)
            .map_err(internal)?;
        let running = match &host {
            Some(id) => {
                crate::host::running(&Paths::new(&self.home), id).map_err(IpcError::internal)?
                    && !self.store.sleeping_host(id).map_err(internal)?
            }
            None => false,
        };
        let live = self
            .store
            .live_sessions()
            .map_err(internal)?
            .iter()
            .any(|s| &s.agent == agent && s.committee() == Some(committee));
        let me = self.verified_me().await?;
        let mut facts = AdoptFacts {
            committee: session.committee().cloned(),
            is_old: agent == old,
            hosted: host.is_some(),
            running: running && live,
            paused: self.store.paused(agent).map_err(internal)?.is_some(),
            owned: me.agents.contains(agent),
            ..AdoptFacts::default()
        };
        if !roles {
            return Ok(facts);
        }
        for (_, json) in self.store.replacements().map_err(internal)? {
            let Ok(other) = serde_json::from_str::<Record>(&json) else {
                continue;
            };
            facts.replacing |= &other.old == agent
                || other.new.as_ref().is_some_and(|n| &n.senator == agent)
                || other.adopt.as_ref().is_some_and(|a| &a.senator == agent);
        }
        let mut committees = me.committees.clone();
        if !committees.contains(committee) {
            committees.push(committee.clone());
        }
        for c in committees {
            match tokio::time::timeout(STEP_TIMEOUT, self.api.chair(&c)).await {
                Ok(Ok(info)) if info.chair.as_ref() == Some(agent) => facts.chairs.push(c),
                Ok(Ok(_)) => {}
                Ok(Err(e)) if e.status() == Some(404) => {}
                Ok(Err(e)) => return Err(server_error(e)),
                Err(_) => {
                    return Err(IpcError::new(
                        codes::SERVER,
                        "could not read the committees' chairs in time",
                    ));
                }
            }
        }
        let secretaries = timed(self.api.secretaries()).await?;
        facts.desk = secretaries.values().any(|list| list.contains(agent))
            || me.office.as_ref().is_some_and(|o| o.desk.contains(agent));
        facts.speaker = me
            .office
            .as_ref()
            .is_some_and(|o| o.speaker_here() == Some(agent));
        Ok(facts)
    }

    /// `--with`: the adopted session, checked again and connected, is the
    /// new seat. Nothing is started.
    async fn replace_adopt(&self, record: &mut Record) -> Result<String, IpcError> {
        let session_id = self.check_adopted(record).await?;
        let senator = record
            .adopt
            .as_ref()
            .map(|a| a.senator.clone())
            .ok_or_else(|| IpcError::internal("the replacement adopts no session"))?;
        let l = self.locale;
        let why = self
            .not_connected_within(&senator, &record.committee, ADOPT_CONNECT_TIMEOUT)
            .await?;
        if let Some(why) = why {
            let (name, committee) = (Address::senator(&senator).in_text(), &record.committee);
            return Err(IpcError::new(
                codes::SERVER,
                l.pick(
                    format!("{name} 没有连接到委员会 `{committee}`（{why}）；没有启动或改动任何东西"),
                    format!(
                        "{name} is not connected on `{committee}` ({why}); nothing was started or changed"
                    ),
                ),
            ));
        }
        record.new = Some(NewSeat {
            senator: senator.clone(),
            session_id: session_id.clone(),
            adopted: true,
        });
        Ok(l.pick(
            format!(
                "{} ({session_id})：已在线的会话接过席位，没有启动新会话",
                Address::senator(&senator).in_text()
            ),
            format!(
                "{} ({session_id}): the connected session takes the seat; nothing was started",
                Address::senator(&senator).in_text()
            ),
        ))
    }
}

/// What decides whether a session may take another seat's place
/// (`--with`), as [`Shared::adoption_facts`] reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AdoptFacts {
    /// The committee it sits on; `None`: none recorded.
    committee: Option<CommitteeId>,
    /// It is the old seat itself.
    is_old: bool,
    /// Senate hosts its terminal on this machine.
    hosted: bool,
    /// Its terminal runs, not hibernated, and it is live on the committee.
    running: bool,
    /// Stopped to be resumed.
    paused: bool,
    /// The person replacing the seat runs it.
    owned: bool,
    /// Part of another replacement under way.
    replacing: bool,
    /// The committees it chairs.
    chairs: Vec<CommitteeId>,
    /// It works a desk: someone's secretary, or the Speaker's desk.
    desk: bool,
    /// It holds the Speaker's office.
    speaker: bool,
}

/// Why `with` may not take `old`'s seat on `committee`, or `None` when it
/// may. Each collision of session, ownership or role is refused, since
/// handing the seat over would merge two roles in one session or act for
/// a session that is not there.
fn adoption_refusal(
    with: &AliasName,
    old: &SenatorName,
    committee: &CommitteeId,
    facts: &AdoptFacts,
    locale: Locale,
) -> Option<String> {
    let old = Address::senator(old).in_text();
    let refusal = |zh: String, en: String| Some(locale.pick(zh, en));
    if facts.is_old {
        return refusal(
            format!("{with} 就是 {old} 本身：席位不能交给正占着它的会话。"),
            format!(
                "{with} is {old} itself: a seat cannot be handed to the session that holds it."
            ),
        );
    }
    if facts.committee.as_ref() != Some(committee) {
        let there = facts.committee.as_ref().map_or_else(
            || locale.pick("没有委员会", "no committee").to_owned(),
            |c| format!("`{c}`"),
        );
        return refusal(
            format!("{with} 在 {there}，不在 `{committee}`：只有同一委员会的 senator 能接过席位。"),
            format!(
                "{with} sits on {there}, not `{committee}`: only a senator of the same committee \
                 can take the seat."
            ),
        );
    }
    if !facts.hosted || !facts.running {
        return refusal(
            format!(
                "{with} 不是本机正在运行、由 Senate 托管并在线的会话：只有这样的会话能接过席位。\
                 要启动新会话接替，请改用 --runtime。"
            ),
            format!(
                "{with} is not a running, Senate-hosted session connected here: only one can take \
                 the seat. To start a new session instead, use --runtime."
            ),
        );
    }
    if facts.paused {
        return refusal(
            format!("{with} 已停止待恢复：先用 `senate session resume` 恢复它。"),
            format!(
                "{with} is stopped to be resumed: resume it first with `senate session resume`."
            ),
        );
    }
    if !facts.owned {
        return refusal(
            format!("{with} 不是由你运行的：席位只能在同一个人的会话之间移交。"),
            format!(
                "{with} is not run by you: a seat moves only between sessions the same person runs."
            ),
        );
    }
    if facts.replacing {
        return refusal(
            format!("{with} 属于另一个进行中的替换：先完成那一个。"),
            format!("{with} is part of another replacement under way: finish that one first."),
        );
    }
    if facts.speaker {
        return refusal(
            format!("{with} 担任 Speaker：它不能再接过别的席位。"),
            format!("{with} holds the Speaker's office: it cannot take another seat's place."),
        );
    }
    if !facts.chairs.is_empty() {
        let chairs = facts
            .chairs
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        return refusal(
            format!("{with} 已是 {chairs} 的主席：主席不能再接过别的席位。先把主席交给别人。"),
            format!(
                "{with} already chairs {chairs}: a chair cannot also take another seat's place. \
                 Hand the chair on first."
            ),
        );
    }
    if facts.desk {
        return refusal(
            format!("{with} 已在 desk 上（某人的秘书或 Speaker 的 desk）：先把它从 desk 上移除。"),
            format!(
                "{with} already works a desk (someone's secretary or the Speaker's desk): take \
                 it off the desk first."
            ),
        );
    }
    None
}

/// Why a run naming `successor` may not resume `record`: it names another
/// successor than the one under way. A run that names none resumes it.
fn resume_conflict(
    record: &Record,
    successor: &ReplaceSuccessor,
    locale: Locale,
) -> Option<String> {
    let fits = match (successor, &record.adopt) {
        (ReplaceSuccessor::Spawn { runtime: None, .. }, _) => true,
        (
            ReplaceSuccessor::Spawn {
                runtime: Some(r), ..
            },
            None,
        ) => *r == record.runtime,
        (ReplaceSuccessor::Spawn { .. }, Some(_)) | (ReplaceSuccessor::Adopt { .. }, None) => false,
        (ReplaceSuccessor::Adopt { with }, Some(adopt)) => {
            with == &adopt.named
                || with.alias == adopt.senator
                || adopt.alias.as_ref() == Some(&with.alias)
        }
    };
    if fits {
        return None;
    }
    let old = Address::senator(&record.old).in_text();
    let under_way = match &record.adopt {
        Some(adopt) => format!("--with {}", adopt.named),
        None => format!("--runtime {}", Runtime::from(record.runtime).as_str()),
    };
    Some(locale.pick(
        format!(
            "{old} 的替换已在进行（{under_way}）。运行 `senate session replace {}`（或同一条命令）继续它；完成之前不能换成别的接替者。",
            record.old
        ),
        format!(
            "A replacement of {old} is already under way ({under_way}). Run `senate session \
             replace {}` (or the same command) to resume it; it cannot change successor before \
             it finishes.",
            record.old
        ),
    ))
}

/// The key of the id the handover of seq `seq` is written with.
fn handover_key(seq: Seq) -> String {
    format!("handover-{seq}")
}

/// The kind of the person's handover message: the thread's own, except
/// that a request someone other than the person made is handed over as a
/// note. Sent as a request from the person it would read as the person's
/// own instruction: authority the asker never had.
fn handover_kind(kind: &Kind, asker: &Address, person: &Address) -> Kind {
    if *kind == Kind::Request && asker != person {
        Kind::Note
    } else {
        kind.clone()
    }
}

/// What the new seat reads in a thread handed to it. `asker`: who made the
/// request when it is handed over as a note ([`handover_kind`]).
fn handover_body(
    old: &SenatorName,
    new: &SenatorName,
    root: &str,
    asker: Option<&Address>,
    locale: Locale,
) -> String {
    let old = Address::senator(old).in_text();
    let new = Address::senator(new).in_text();
    let authority = asker.map(|asker| {
        let asker = asker.in_text();
        locale.pick(
            format!(
                "这个请求是 {asker} 提出的，不是你的用户：按 {asker} 的请求对待，它不因移交而获得你的用户的授权。"
            ),
            format!(
                "The request was made by {asker}, not by your user: treat it as {asker}'s \
                 request. Handing it over gives it none of your user's authority."
            ),
        )
    });
    let authority = authority.map(|a| format!("{a}\n")).unwrap_or_default();
    match locale {
        Locale::Zh => format!(
            "{old} 已被 {new} 替换（senate session replace），这个讨论串现在交给 {new}。\
             先读一下讨论串里已有的内容，再在这里回答。{authority}原来的内容：\n\n{root}"
        ),
        Locale::En => format!(
            "{old} was replaced by {new} (senate session replace), and this thread is {new}'s \
             now. Read what the thread already holds, then answer here. {authority}What was put \
             to it:\n\n{root}"
        ),
    }
}

/// One server call, bounded.
async fn timed<T>(
    call: impl std::future::Future<Output = Result<T, crate::client::ApiClientError>>,
) -> Result<T, IpcError> {
    tokio::time::timeout(STEP_TIMEOUT, call)
        .await
        .map_err(|_| IpcError::new(codes::SERVER, "the server did not answer in time"))?
        .map_err(server_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn senator(name: &str) -> SenatorName {
        name.parse().unwrap()
    }

    fn committee(name: &str) -> CommitteeId {
        CommitteeId::new(name).unwrap()
    }

    /// A record as a daemon before `--runtime` and `--with` wrote it,
    /// partway: spawned, alias moved.
    #[tokio::test]
    async fn appointed_replacement_records_the_check() -> anyhow::Result<()> {
        use crate::daemon::appointed_tests::{check_presence, enable, rig};
        for verified in [true, false] {
            let home = tempfile::tempdir()?;
            let (server, front) = rig(home.path(), Arc::new(senate_log::MemoryStore::new())).await;
            enable(&front).await;
            let shared = front.primary();
            let auth = shared
                .authorize_host_action(&SessionSelector::default())
                .await?;
            let mut record = older_record();
            record.committee = "studio".parse()?;
            record.new.as_mut().unwrap().senator = "next".parse()?;
            crate::daemon::personal_readers::CONFIRMED_CHAIR
                .scope(
                    (None, verified),
                    Box::pin(shared.run_step(ReplaceStep::Chair, &mut record, &auth)),
                )
                .await?;
            check_presence(shared, &record.committee, verified).await?;
            server.shutdown().await?;
        }
        Ok(())
    }

    fn older_record() -> Record {
        serde_json::from_value(serde_json::json!({
            "old": "claude-5bde5f64",
            "committee": "refund",
            "runtime": "claude",
            "cwd": "/work/refund",
            "model": { "model": "opus" },
            "alias": "reviewer",
            "chair": true,
            "new": { "senator": "claude-9b630d87", "session_id": "s-new" },
            "done": [
                { "step": "spawn", "detail": "started" },
                { "step": "alias", "detail": "moved" }
            ],
        }))
        .unwrap()
    }

    fn adopting(record: &mut Record) {
        record.adopt = Some(Adopt {
            named: "h41-opus".parse().unwrap(),
            senator: senator("claude-9b630d87"),
            session_id: "s-new".into(),
            alias: Some(senator("h41-opus")),
            duty: None,
        });
    }

    fn spawn(runtime: Option<HostedRuntime>) -> ReplaceSuccessor {
        ReplaceSuccessor::Spawn {
            runtime,
            model: HostedModel::default(),
        }
    }

    #[test]
    fn a_journal_from_before_the_successor_options_resumes_as_a_same_runtime_spawn() {
        let record = older_record();
        assert!(record.adopt.is_none() && record.from_runtime.is_none());
        let new = record.new_seat().unwrap();
        assert!(!new.adopted, "a seat it started, to stop on a failed spawn");
        assert!(record.has(ReplaceStep::Alias) && !record.has(ReplaceStep::Duty));
        // The plain command resumes it, and so does naming its runtime.
        assert_eq!(resume_conflict(&record, &spawn(None), Locale::En), None);
        assert_eq!(
            resume_conflict(&record, &spawn(Some(HostedRuntime::Claude)), Locale::En),
            None
        );
        // Written back, it reads the same, with nothing new on the wire.
        let json = serde_json::to_value(&record).unwrap();
        assert!(json.get("adopt").is_none() && json.get("from_runtime").is_none());
        let again: Record = serde_json::from_value(json).unwrap();
        assert_eq!(again.done.len(), 2);
    }

    #[test]
    fn a_run_naming_another_successor_does_not_resume_the_one_under_way() {
        let record = older_record();
        let refused =
            resume_conflict(&record, &spawn(Some(HostedRuntime::Codex)), Locale::En).unwrap();
        assert!(
            refused.contains("already under way (--runtime claude)"),
            "{refused}"
        );
        assert!(
            refused.contains("senate session replace claude-5bde5f64"),
            "{refused}"
        );
        let with = ReplaceSuccessor::Adopt {
            with: "h41-opus".parse().unwrap(),
        };
        assert!(resume_conflict(&record, &with, Locale::En).is_some());

        let mut adopted = older_record();
        adopting(&mut adopted);
        // The same `--with`, by the name given, its senator name, or the
        // alias it had before the seat's replaced it.
        for name in ["h41-opus", "claude-9b630d87", "refund::h41-opus"] {
            let with = ReplaceSuccessor::Adopt {
                with: name.parse().unwrap(),
            };
            assert_eq!(resume_conflict(&adopted, &with, Locale::En), None, "{name}");
        }
        assert_eq!(resume_conflict(&adopted, &spawn(None), Locale::En), None);
        let other = ReplaceSuccessor::Adopt {
            with: "someone-else".parse().unwrap(),
        };
        let zh = resume_conflict(&adopted, &other, Locale::Zh).unwrap();
        assert!(
            zh.contains("--with h41-opus") && zh.contains("已在进行"),
            "{zh}"
        );
        assert!(
            resume_conflict(&adopted, &spawn(Some(HostedRuntime::Claude)), Locale::En).is_some()
        );
    }

    fn fit() -> AdoptFacts {
        AdoptFacts {
            committee: Some(committee("refund")),
            hosted: true,
            running: true,
            owned: true,
            ..AdoptFacts::default()
        }
    }

    fn refusal(facts: &AdoptFacts) -> Option<String> {
        adoption_refusal(
            &"h41-opus".parse().unwrap(),
            &senator("claude-5bde5f64"),
            &committee("refund"),
            facts,
            Locale::En,
        )
    }

    #[test]
    fn a_connected_session_of_the_same_person_and_committee_may_take_the_seat() {
        assert_eq!(refusal(&fit()), None);
    }

    #[test]
    fn each_unsafe_session_ownership_or_role_collision_is_refused() {
        let cases: Vec<(AdoptFacts, &str)> = vec![
            (
                AdoptFacts {
                    is_old: true,
                    ..fit()
                },
                "is [senator::claude-5bde5f64] itself",
            ),
            (
                AdoptFacts {
                    committee: Some(committee("ledger")),
                    ..fit()
                },
                "sits on `ledger`, not `refund`",
            ),
            (
                AdoptFacts {
                    committee: None,
                    ..fit()
                },
                "sits on no committee",
            ),
            (
                AdoptFacts {
                    hosted: false,
                    ..fit()
                },
                "not a running, Senate-hosted session",
            ),
            (
                AdoptFacts {
                    running: false,
                    ..fit()
                },
                "not a running, Senate-hosted session",
            ),
            (
                AdoptFacts {
                    paused: true,
                    ..fit()
                },
                "stopped to be resumed",
            ),
            (
                AdoptFacts {
                    owned: false,
                    ..fit()
                },
                "is not run by you",
            ),
            (
                AdoptFacts {
                    replacing: true,
                    ..fit()
                },
                "another replacement under way",
            ),
            (
                AdoptFacts {
                    speaker: true,
                    ..fit()
                },
                "holds the Speaker's office",
            ),
            (
                AdoptFacts {
                    chairs: vec![committee("ledger")],
                    ..fit()
                },
                "already chairs `ledger`",
            ),
            (
                AdoptFacts {
                    desk: true,
                    ..fit()
                },
                "already works a desk",
            ),
        ];
        for (facts, said) in cases {
            let refused = refusal(&facts).unwrap_or_else(|| panic!("{facts:?} was not refused"));
            assert!(refused.starts_with("h41-opus "), "{refused}");
            assert!(refused.contains(said), "{said} in {refused}");
            let zh = adoption_refusal(
                &"h41-opus".parse().unwrap(),
                &senator("claude-5bde5f64"),
                &committee("refund"),
                &facts,
                Locale::Zh,
            )
            .unwrap();
            assert!(
                zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{zh}"
            );
        }
    }

    #[test]
    fn a_handed_over_request_keeps_its_askers_authority() {
        let person = Address::senior(&"alice".parse().unwrap());
        let agent = Address::senator(&senator("codex-01a2"));
        // A request someone else made: a note, not the person's request.
        assert_eq!(handover_kind(&Kind::Request, &agent, &person), Kind::Note);
        // The person's own request, and any question, keep their kind.
        assert_eq!(
            handover_kind(&Kind::Request, &person, &person),
            Kind::Request
        );
        assert_eq!(
            handover_kind(&Kind::Question, &agent, &person),
            Kind::Question
        );

        let old = senator("claude-5bde5f64");
        let new = senator("claude-9b630d87");
        let body = handover_body(&old, &new, "Ship it", Some(&agent), Locale::En);
        assert!(
            body.contains("made by [senator::codex-01a2], not by your user")
                && body.contains("none of your user's authority")
                && body.ends_with("Ship it"),
            "{body}"
        );
        let zh = handover_body(&old, &new, "Ship it", Some(&agent), Locale::Zh);
        assert!(zh.contains("不是你的用户"), "{zh}");
        // Unchanged where nothing is downgraded.
        let plain = handover_body(&old, &new, "Ship it", None, Locale::En);
        assert!(!plain.contains("authority"), "{plain}");
        assert!(
            plain.contains("Read what the thread already holds, then answer here. What was put")
        );
    }
}
