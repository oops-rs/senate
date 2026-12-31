//! The machine under a parent: its Senate registered with the Senate above
//! as a child, and what crosses between the two logs.
//!
//! The two logs stay apart: nothing of either is copied wholesale into the
//! other. Only what one addresses to the other crosses, each time as a new
//! event written where it lands (with an id derived from the one it came
//! from, so crossing again stores nothing new):
//!
//! - **Registration.** `PUT <parent>/v1/children/<name>` with the
//!   machine's Speaker (`/<parent>::senator::<person>`), authenticated with
//!   the person's token there; on every (re)connect: at start, and after
//!   the Senate above stopped answering. A refusal is logged once and kept
//!   for `senate status` ([`UplinkStatus`], in the hosted Senate's
//!   directory), beside how the link is faring ([`UplinkHealth`]): since
//!   when it has been down, how many tries in a row failed, and how many
//!   events here the uplink has not read yet.
//! - **Down: the parent's items for the desk.** An event above addressed
//!   to `<name>::<committee>::speaker` becomes, on that committee here, a
//!   message from `committee` to `speaker` (the desk) of the same kind and
//!   body, with `meta.origin` (the sender above, as a complete qualified
//!   name, and the thread there) and `meta.intended` (the seat it was
//!   meant for, as the parent completed it, else this desk). The first
//!   such item of a thread above is a new root here; later ones are
//!   replies in that root's thread. When the seat it is meant for (named
//!   by `meta.intended`, or the one its thread here was brought to) sits
//!   on that committee here and is online, the item goes to that seat
//!   directly (`to: senator::<seat>`), so its answer goes up as the
//!   seat's; an offline or unknown seat, or none named, leaves it to the
//!   desk.
//! - **Up: the desk's answers.** An `answer` here in a thread whose root
//!   came from above is posted above, in the origin thread, from
//!   `<name>::<committee>::speaker`, `meta.answered_by` naming who answered
//!   here (and `meta.acted_by` when the answer carries it). A provisional
//!   answer stays here.
//! - **Up and back down: forwards above.** The desk's forward of an item
//!   meant for a seat above is posted there by the bridge (from
//!   `<name>::<committee>::speaker`, `meta.origin` naming the asker here);
//!   an answer above in that root's thread is relayed down into the
//!   asker's thread here, from `speaker`, `meta.answered_by` naming who
//!   answered above.
//! - **Up: a thread that waits on a person.** A seat here that parks a
//!   thread from above on a person (`status`: `suspended`, `escalated_to`)
//!   has that passed up as the same structured `status`, from
//!   `<name>::<committee>::speaker`, so the Senate above asks the person
//!   its own way (its inbox, its app, a direct message, a mention). The
//!   person is the same handle when the Senate above has that person, else
//!   whoever asked the thread there, else this Senate's owner there; the
//!   Senate above refuses anyone else. One it cannot take as a `status` (a
//!   Senate from before this answers 400) goes up as the `note` it always
//!   was (`meta.relay_asked_person`). While the command chain is on above,
//!   the Speaker there gets the question instead (`meta.redirected` keeps
//!   whom it was for), and may put it to a person: it is the same wait,
//!   whoever has it. When the thread stops waiting here (the person
//!   answered here, the seat took it back, it was closed), that goes up
//!   too, as a `status` withdrawing it: one per escalation,
//!   under one id whatever ended it, and never an `archived` (a thread
//!   closed here stays whoever's it is to close above). A hosted
//!   session's permission prompt (`meta.approval_wait`) is never passed
//!   up this way: it stays a `note` for information, answered on this
//!   machine only.
//! - **Down: the person's word.** What the person asked says above in
//!   that thread (their own reply or status from an app or the CLI, an
//!   approval or a refusal the Speaker's office there records as theirs,
//!   a chat reply it relays for them) goes to the seat that waits on it,
//!   in its thread here; the escalation is withdrawn here and above. So
//!   does what the Speaker there, or whoever has the question by then,
//!   says when that ends the wait above. Only what they say after the
//!   escalation got there counts; anybody else's word reaches the seat and
//!   ends nothing, and what a senator presiding as Speaker says on a
//!   person's behalf is nobody's word. When a thread
//!   was handed to several tasks here, a word goes to the one that asked
//!   last of what its author had seen. When the thread was handed on
//!   since, or it is not clear otherwise, the word stays in the thread it
//!   came down to and ends nothing, and the desk is asked to pass it on. A
//!   thread archived above by a person, or by whoever it waits on there, is
//!   archived here, in each of its tasks, and nothing is said back.
//!
//! # Which committees take part
//!
//! Those the person here named ([`senate_machine::sharing`]), as long as
//! they are not private. Any other takes no part in any of this, whether or
//! not the Senate above has one of that name: its seats are not declared,
//! nothing said on it meanwhile goes up, then or later, and nothing is
//! brought to it. That holds for the committee a thread was put to and for
//! the one its desk handed it to; what the desk then answers itself goes up,
//! without naming the seat it is from. A question or a request for such a
//! committee, or a person's answer, is answered above with a `note` that it
//! was not delivered, and what waited on a person there is taken back. Only
//! the answer to what its desk had forwarded up before still comes down to
//! whoever asked.
//!
//! # Polling
//!
//! Every [`POLL`] (2 s), or the bridge's sweep period when that is shorter
//! (tests), the uplink reads what is new: above, every committee `/v1/me`
//! names (`GET .../events?after=`); here, every committee of the log. The
//! cursors are kept in the hosted Senate's store registry, so a restart
//! goes on where it stopped:
//!
//! | Key | Value |
//! | --- | --- |
//! | `uplink:cursor:<committee>` | the last seq read above |
//! | `uplink:child-cursor:<committee>` | the last seq read here |
//! | `uplink:down:<committee>:<thread>` | the root here a thread above was brought to, and the tasks here it was handed to (`{committee, seq, linked}`) |
//! | `uplink:down:<committee>:<thread>:<here>` | the same for each further committee here that thread was put to |
//! | `uplink:up:<committee>:<seq>` | a root above the desk forwarded, and where it was asked here ([`Origin`]) |
//! | `uplink:escalated:<committee>:<thread>` | a thread here whose escalation is in force above (`{above, thread, desk, seq, at, asked, resolve}`) |
//! | `uplink:cursor-id:<committee>` | the event the cursor above is on (`{seq, id}`) |
//! | `uplink:late:here:<committee>:<thread>` | a thread here that is late (`{from, since}`) |
//! | `uplink:late:above:<committee>:<thread>` | a thread above that a notice of this Senate is late in |
//! | `uplink:epoch` | the epoch of the log above that all but `child-cursor`, `late:here` and `shared` belong to |
//! | `uplink:shared` | the committees here that take part ([`super::sharing`]) |
//!
//! # A Senate above that gives no clear answer
//!
//! It takes what is said to it, or refuses it itself (a 4xx in its own
//! words, or a 413 from anyone). Anything else (it is stopping or too
//! busy, a proxy stands in for it, its reply is lost) says nothing about
//! the event. Its thread is **late** from that event on: an entry says so,
//! the cursor goes on, and only that thread waits. A late thread is tried
//! less and less often, each time built again from the log, so whether it
//! may go up is asked at every try. The ids being derived, what did get
//! there the first time is not there twice.
//!
//! Before anyone is told that something was not delivered, the thread above
//! is read for it. Then whoever wrote it gets a `note` from `committee`
//! here, in words of this Senate. An event with no clear answer for a day
//! ([`GIVE_UP`]), and [`ENOUGH`] tries since the link was last up, is given
//! up: its author is told that nobody knows. What cannot be read proves
//! nothing, neither that something is there nor that it is not. A committee
//! above that cannot be read holds up no other, and nothing is said on it
//! meanwhile.
//!
//! # A log above that was reset
//!
//! A seq above means something within one epoch of that log only
//! ([`senate_core::api`]), and the cursor, `down`, `up` and `escalated`
//! entries are all seqs above. So the uplink follows the epoch the way the bridge daemon
//! does for its own cursors: every answer of the Senate above names its
//! epoch, and one that is not the recorded one means the log there was
//! reset. Everything kept about the old log is dropped, the new epoch is
//! recorded, and the uplink registers again (the registration went with
//! the log) and reads from the start. The first epoch seen is recorded as
//! it is, unless entries are already on file with no epoch beside them
//! (kept by a build from before this): nothing says which log those are
//! about, so that counts as a reset too. Reading a log again brings
//! nothing down twice, the ids being derived.
//!
//! A cursor beyond a committee's head (409 `cursor_ahead`) is the same
//! fact found from the other side, by a Senate above that names no epoch:
//! what is kept about that committee is dropped, except where its threads
//! were brought to, and it is read from the start. So is another event where the cursor stands: the log was restored
//! from a backup and went on from there. A thread there may have the number
//! of one that is gone, so before anything goes up, the thread above is
//! compared with the root it became here.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use senate_core::api::{Me, code};
use senate_core::{
    Address, ChildSeat, ChildSeats, CommitteeId, CommitteeVisibility, Event, EventId, HubError,
    Kind, Locale, Locator, Name, NewEvent, Origin, People, PresenceState, Redirected, SenatePath,
    SenatorId, SenatorName, Seq, StatusPayload, StatusState, TaskBoard, ThreadSummary,
    is_provisional, meta, seen_by_author,
};
#[cfg(test)]
use senate_log::LogStore;
use senate_machine::client::{ApiClient, ApiClientError, Decoded, decode_event};
use senate_machine::ipc::{Registration, UplinkStatus};
use senate_machine::sharing::Sharing;
use senate_server::Admin;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub use senate_core::api::{MAX_BACKOFF, UPLINK_POLL as POLL};

use super::sharing::Shared;

/// Bound on one request to the Senate above.
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long a thread is late with one event, at least, before that is given
/// up and its author told: the Senate above answers, but not to this.
const GIVE_UP: chrono::Duration = chrono::Duration::hours(24);
/// The tries that have failed by then since the link was last up.
const ENOUGH: u32 = 10;
/// So many tries in a row with no clear answer end a pass.
const UNCLEAR: u32 = 3;
/// The most late threads [`UplinkHealth::late`] lists.
const LATE_CAP: usize = 20;
/// Events read per page.
pub(super) const PAGE: usize = 200;
/// The most events here [`UplinkHealth::pending_events`] counts.
const PENDING_CAP: usize = 10_000;

/// Registry key prefixes.
pub(super) const CURSOR: &str = "uplink:cursor:";
const CURSOR_ID: &str = "uplink:cursor-id:";
pub(super) const CHILD_CURSOR: &str = "uplink:child-cursor:";
const DOWN: &str = "uplink:down:";
const UP: &str = "uplink:up:";
const ESCALATED: &str = "uplink:escalated:";
const LATE: &str = "uplink:late:";
const LATE_HERE: &str = "uplink:late:here:";
const LATE_ABOVE: &str = "uplink:late:above:";
/// The epoch of the log above that the [`CURSOR`], [`DOWN`], [`UP`],
/// [`ESCALATED`] and [`LATE_ABOVE`] entries belong to.
const EPOCH: &str = "uplink:epoch";

/// What the uplink needs to run.
pub struct UplinkConfig {
    /// The Senate above: its address and the person's token there.
    pub url: String,
    pub token: String,
    /// The machine's Senate's name, which it registers under.
    pub name: Name,
    /// The Speaker's name as a senator of the Senate above (the person,
    /// unless `[local] speaker` names another principal there).
    pub speaker: senate_core::SenatorName,
    /// The parent's path, when it answered at start (the hosted Senate's
    /// `parent`). `None`: learned at the first answer, which registers and
    /// tells the hosted Senate ([`Admin::set_parent`]).
    pub parent: Option<SenatePath>,
    /// Where [`UplinkStatus`] is written.
    pub dir: std::path::PathBuf,
    pub poll: Duration,
    pub locale: Locale,
}

/// The uplink, running.
pub struct Uplink {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Uplink {
    /// Start the uplink of the hosted Senate `hub`.
    pub fn spawn(hub: Arc<Admin>, config: UplinkConfig) -> Result<Self, ApiClientError> {
        let above = ApiClient::new(&config.url, &config.token)?;
        let stop = CancellationToken::new();
        let mut worker = Worker::new(hub, above, config);
        let token = stop.clone();
        let task = tokio::spawn(async move { worker.run(token).await });
        Ok(Self { stop, task })
    }

    /// Stop it and wait.
    pub async fn shutdown(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

/// How the link to the Senate above is faring, written into
/// [`UplinkStatus::FILE`] beside the [`UplinkStatus`] fields (a reader
/// from before these ignores them; `senate status` shows them). Every
/// field is left out while it says nothing, so a healthy link's file is
/// what it always was.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkHealth {
    /// Since when the Senate above has not been reachable (or would not
    /// have this Senate): the first failure after the link was up, or the
    /// first try at start. Cleared once it registers and a pass succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disconnected_since: Option<chrono::DateTime<chrono::Utc>>,
    /// Tries in a row that failed since then.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub consecutive_failures: u32,
    /// Events on the committees that take part past the uplink's cursors
    /// (`uplink:child-cursor:*`), which it has not read yet, and those of
    /// late threads. Most of them never go up: those that do (answers,
    /// escalations, forwards) are among them. At most `PENDING_CAP`.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub pending_events: usize,
    /// When the oldest of them was written, when there are any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_pending_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The threads that are late, the ones late longest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub late: Vec<LateThread>,
}

/// A thread with something to say above that the Senate there has neither
/// taken nor refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LateThread {
    /// `<committee>:<thread>`, of the log it is late in.
    pub thread: String,
    /// The thread is one above: a notice to it is late.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub above: bool,
    pub since: chrono::DateTime<chrono::Utc>,
    /// What the last try came to, when there was one since the start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

impl UplinkHealth {
    /// One more try that did not get through, at `now`.
    fn failed(&mut self, now: chrono::DateTime<chrono::Utc>) {
        self.disconnected_since.get_or_insert(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    /// The Senate above took this Senate and a pass went through.
    fn connected(&mut self) {
        self.disconnected_since = None;
        self.consecutive_failures = 0;
    }
}

/// [`UplinkStatus::FILE`] as the uplink writes it: the registration, and
/// how the link fares.
#[derive(Serialize)]
struct UplinkRecord<'a> {
    #[serde(flatten)]
    status: &'a UplinkStatus,
    #[serde(flatten)]
    health: &'a UplinkHealth,
}

impl UplinkRecord<'_> {
    /// Write it to `dir` (best effort: status is informational), replacing
    /// the file whole so a reader never sees half of it.
    fn write(&self, dir: &std::path::Path) {
        let path = dir.join(UplinkStatus::FILE);
        let written = serde_json::to_string_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|text| {
                let staged = path.with_extension("json.tmp");
                std::fs::write(&staged, text)?;
                std::fs::rename(&staged, &path)
            });
        if let Err(e) = written {
            tracing::debug!("{}: {e}", path.display());
        }
    }
}

/// The wait after one more failed try to register: the poll period after
/// the first, then doubling, never above [`MAX_BACKOFF`] (or the poll
/// period, when that is longer).
pub fn next_backoff(previous: Duration, poll: Duration) -> Duration {
    (previous * 2).max(poll).min(MAX_BACKOFF.max(poll))
}

/// Where a thread above was brought to on one committee here.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Brought {
    committee: CommitteeId,
    seq: Seq,
    /// The task and seat here linked last, for a version from before
    /// `linked`, which knows of no other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recipient: Option<Task>,
    /// What was linked to the thread, the last one last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    linked: Vec<Linked>,
    /// Of some of its questions, from an earlier version, it is still to be
    /// read where they stand above.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unplaced: bool,
}

/// A task here, and the seat that has it.
type Task = (CommitteeId, Seq, Address);

/// What links a task here to a thread above: a question of its seat to a
/// person there, or that it was handed on to that seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Linked {
    task: Task,
    /// The event here that asks; `None` when the task was handed on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asks: Option<Seq>,
    /// Where the question stands above, once it was read there. For a task
    /// that was handed on, how far that log was read by then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<Seq>,
    /// Whom a question that stands there as a `note` asks: no wait is in
    /// force there then, to say who ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<Name>,
}

impl Linked {
    /// The same, now that it was read above as `there`.
    fn standing_as(&self, there: &Event) -> Self {
        let note = (there.kind == Kind::Note).then(|| there.meta.get(meta::RELAY_ASKED_PERSON));
        Self {
            at: Some(there.seq),
            asked: note.flatten().and_then(|name| name.as_str()?.parse().ok()),
            ..self.clone()
        }
    }

    fn is_question_seen_in(&self, event: &Event) -> bool {
        self.asks.is_some() && self.at.is_some_and(|at| can_have_seen(event, at))
    }
}

/// Whose a word from above is, in the thread here that it came down to.
enum Whose {
    /// That task's; whether it has it already.
    Task(Task, bool),
    /// It is not known which task's.
    Unclear,
    /// Nobody else's: no task is linked, or it is in that thread already.
    Desk,
}

impl Brought {
    fn new(committee: CommitteeId, seq: Seq) -> Self {
        Self {
            committee,
            seq,
            recipient: None,
            linked: Vec::new(),
            unplaced: false,
        }
    }

    fn link(&mut self, link: Linked) {
        let same = |l: &Linked| l.task == link.task && l.asks == link.asks;
        // A question that is said again stands where it did.
        if link.asks.is_some() && link.at.is_none() && self.linked.iter().any(same) {
            return;
        }
        self.linked.retain(|l| !same(l));
        self.recipient = Some(link.task.clone());
        self.linked.push(link);
    }

    /// The tasks linked, each once.
    fn tasks(&self) -> Vec<&Task> {
        let mut tasks: Vec<&Task> = Vec::new();
        for link in &self.linked {
            if !tasks.contains(&&link.task) {
                tasks.push(&link.task);
            }
        }
        tasks
    }

    /// The last question that the author of `event` above can have seen.
    fn question(&self, event: &Event) -> Option<&Linked> {
        let seen = self.linked.iter().filter(|l| l.is_question_seen_in(event));
        seen.max_by_key(|l| l.at)
    }

    /// Whether the thread was handed on to another task after `question`,
    /// and before `event` above, or when is not known.
    fn handed_since(&self, question: &Linked, event: &Event) -> bool {
        let since = |at| Some(at) >= question.at && event.seq > at;
        let mut handed = self.linked.iter().filter(|l| l.asks.is_none());
        handed.any(|l| l.task != question.task && l.at.is_none_or(since))
    }

    /// The last task that the thread was handed on to before `event` above.
    fn handed(&self, event: &Event) -> Option<&Linked> {
        let handed = self.linked.iter().filter(|l| l.asks.is_none());
        let before = |l: &&Linked| l.at.is_none_or(|at| event.seq > at);
        handed.filter(before).max_by_key(|l| l.at)
    }
}

/// Whether `there` above is what the question `event` here was passed up as.
fn is_sent_as(event: &Event, there: &Event) -> bool {
    ["uplink:escalate", "uplink:up"]
        .iter()
        .any(|what| derived(event, what) == there.id)
}

/// Whether what `event` says above can be about what stands there at `at`:
/// it was there by then, and its author had seen it (when they say what
/// they saw).
fn can_have_seen(event: &Event, at: Seq) -> bool {
    said_at(event) > at && seen_by_author(event).is_none_or(|seen| seen >= at)
}

/// When what `event` says above was said there: what the Speaker's office
/// passes on from a chat platform, when the person wrote it.
fn said_at(event: &Event) -> Seq {
    let chat = event.meta.get(meta::RELAYED_FROM).and_then(|v| v.as_u64());
    match chat {
        Some(chat) if event.from == Address::Speaker && event.source.is_some() => {
            event.seq.min(Seq(chat))
        }
        _ => event.seq,
    }
}

/// A thread here whose escalation was passed up and is in force above:
/// kept by the thread here (`uplink:escalated:<committee>:<thread>`) until
/// it is withdrawn, from here or from above.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Escalated {
    /// The thread above it was passed up in.
    above: CommitteeId,
    thread: Seq,
    /// The committee here whose desk that thread was put to: who reports
    /// on it above (`<name>::<desk>::speaker`).
    desk: CommitteeId,
    /// The status here that parked the thread.
    seq: Seq,
    /// Where that status is stored above: only what is said there after
    /// it answers it.
    at: Seq,
    /// The person above it is for. Their word ends it, and so does that of
    /// whoever the Senate above put it to instead ([`Asked`]).
    asked: Name,
    /// The id its withdrawal is appended above under, whatever ends it:
    /// one escalation is withdrawn there once, however often either log
    /// is read again.
    resolve: EventId,
}

impl Escalated {
    /// Whether what `event` says above can be about this wait.
    fn is_answered_by(&self, event: &Event) -> bool {
        can_have_seen(event, self.at)
    }
}

/// What became above of a question of this Senate, as its thread there is
/// read from the root on. While questions go up one level at a time there, one
/// for a person is put to the Speaker, who decides or puts it to a person.
#[derive(Debug, Default)]
struct Asked {
    /// The status there that it stands by: its own, or the one by which
    /// whoever had it gave it to somebody else, or back. `None` before it
    /// was read, and once it is over.
    stands: Option<Seq>,
    /// The event there that ended it.
    over: Option<Seq>,
}

impl Asked {
    /// The question stands above at `at`, and `event` left its thread as
    /// `there`.
    fn follow(&mut self, at: Seq, event: &Event, there: Option<&ThreadSummary>) {
        if event.seq == at {
            self.stands = Some(at);
        }
        if self.stands.is_none() {
            return;
        }
        let waiting = there.and_then(|there| there.waiting.as_ref());
        let put = there.and_then(|there| there.escalation.as_ref());
        let first = put.and_then(|put| put.passed_on.as_deref());
        let in_force = [
            waiting.map(|w| w.seq),
            put.map(|put| put.seq),
            first.map(|w| w.seq),
        ];
        if in_force.contains(&self.stands) {
            return;
        }
        // It keeps the name of whoever asked when somebody else hands it on.
        let handed = waiting.filter(|w| w.seq == event.seq && w.by != event.from);
        self.stands = handed.map(|w| w.seq);
        if self.stands.is_none() {
            self.over = Some(event.seq);
        }
    }
}

/// What the uplink knows of the Senate above, from its last `/v1/me`.
#[derive(Debug, Clone)]
struct Above {
    people: People,
    /// Its built-in Speaker session, which nobody acts as over HTTP.
    built_in: Option<SenatorName>,
    /// The person whose token this Senate registers with: its owner there.
    person: Name,
    /// Its archived committees.
    archived: Vec<CommitteeId>,
}

impl Above {
    fn of(me: &Me) -> Self {
        Self {
            people: me.people.clone(),
            built_in: me.office.as_ref().and_then(|o| o.built_in.clone()),
            person: me.person.clone(),
            archived: me.archived.clone(),
        }
    }

    fn is_person(&self, name: &Name) -> bool {
        self.people.handles().any(|h| h == name)
    }

    /// [`Self::word_of`], of what a seat that waits on a person takes for
    /// their word.
    fn says_word(&self, event: &Event) -> Option<Address> {
        self.word_of(event)
            .filter(|_| matches!(event.kind, Kind::Answer | Kind::Note))
    }

    /// The person above whose own word `event` there is, if it is one's:
    /// written by them (an app, the CLI, an approval recorded as theirs),
    /// relayed for them by the Speaker's office from a chat platform
    /// (`source`, which only the server sets), or written for them by its
    /// built-in session (a direct approval: nobody acts as that session
    /// over HTTP). Never a simulated message, nor what a senator presiding
    /// as Speaker says on somebody's behalf.
    fn word_of(&self, event: &Event) -> Option<Address> {
        if event.is_simulated() || event.source.as_ref().is_some_and(|s| s.sender_is_bot) {
            return None;
        }
        if self.people.is_person_address(&event.from) {
            return Some(event.from.clone());
        }
        let behalf = event
            .on_behalf_of
            .as_ref()
            .filter(|a| self.people.is_person_address(a))?;
        let by_built_in = self.built_in.as_ref().is_some_and(|built_in| {
            event.meta.get(meta::ACTED_BY).and_then(|v| v.as_str()) == Some(built_in.as_str())
        });
        (event.from == Address::Speaker && (event.source.is_some() || by_built_in))
            .then(|| behalf.clone())
    }
}

/// When a committee here became private or public.
#[derive(Default)]
struct Privacy {
    /// How far its log was read for that.
    read: Seq,
    /// Each change, and whether it is private from there on.
    changes: Vec<(Seq, bool)>,
}

struct Worker {
    hub: Arc<Admin>,
    above: ApiClient,
    config: UplinkConfig,
    registered: bool,
    /// The committees here that take part, as the person named them.
    sharing: Shared,
    /// The committees above, as its last `/v1/me` listed them: only on
    /// those are seats declared.
    listed: Vec<CommitteeId>,
    /// The registration last written, to log a change once.
    last: Option<Registration>,
    /// How long to wait before the next try to register: the poll period
    /// after a first failure, doubled by each next one up to
    /// [`MAX_BACKOFF`]; zero once registered.
    backoff: Duration,
    /// The Senate above as its last `/v1/me` described it.
    known: Option<Above>,
    /// The registration last noted, and how the link fares: written
    /// together to [`UplinkStatus::FILE`].
    status: Option<UplinkStatus>,
    health: UplinkHealth,
    /// What was last written of `health`, to write only a change.
    written: Option<UplinkHealth>,
    /// Why the last pass ended early, to log it once.
    trouble: Option<String>,
    /// The committees above that could not be read in this pass: nothing is
    /// said on them, what was said there meanwhile is not known.
    unread: HashSet<CommitteeId>,
    /// When each committee here became private or public: a log is read for
    /// it once.
    privacy: tokio::sync::Mutex<HashMap<CommitteeId, Privacy>>,
    /// When this pass began to read above.
    began: Instant,
    /// Those that failed when they were last asked for, and when that was.
    failing: HashMap<CommitteeId, Instant>,
    /// How the late threads fare, by their registry key. Kept in memory:
    /// after a restart they are tried at once.
    tries: HashMap<String, Tries>,
    /// The tries in a row, in this pass, that got no clear answer.
    unclear: u32,
    /// The event at hand is given up unless there is a clear answer now.
    last_try: bool,
    /// The Senate above took or refused something of the event at hand.
    clear: AtomicBool,
}

/// A thread that is late (`uplink:late:<side>:<committee>:<thread>`): from
/// the event `from` on, what it has to say above is still to be said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Late {
    from: Seq,
    /// Since when nothing of it got through.
    since: chrono::DateTime<chrono::Utc>,
}

/// How a late thread fares since the start.
#[derive(Debug, Clone)]
struct Tries {
    /// How many failed since the link was last up.
    failed: u32,
    last: Instant,
    /// How long to wait after `last`.
    wait: Duration,
    why: String,
}

/// The event the cursor above stands on: another one there means that the
/// log was set back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stands {
    seq: Seq,
    id: EventId,
}

/// What came with an event above.
struct Context {
    parent: SenatePath,
    above: Above,
    /// [`Worker::settled_above`].
    settled: HashMap<Seq, Seq>,
    /// The ids of what this Senate itself said there after it.
    said: HashSet<EventId>,
    /// The ids here of what anyone else did ([`Worker::hear`]).
    came: HashSet<EventId>,
}

impl Context {
    fn new(parent: SenatePath, above: Above) -> Self {
        Self {
            parent,
            above,
            settled: HashMap::new(),
            said: HashSet::new(),
            came: HashSet::new(),
        }
    }
}

/// How many events on `committees` here lie past the uplink's cursors
/// (`uplink:child-cursor:<committee>`), up to `cap`, and when the oldest
/// of them was written.
async fn pending_here(
    hub: &Admin,
    committees: &[CommitteeId],
    cap: usize,
) -> Result<(usize, Option<chrono::DateTime<chrono::Utc>>), String> {
    let mut count = 0;
    let mut oldest: Option<chrono::DateTime<chrono::Utc>> = None;
    for committee in committees {
        let key = format!("{CHILD_CURSOR}{committee}");
        let mut cursor: Seq = hub
            .checkpoint(&key)
            .await
            .map_err(|e| e.to_string())?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or(Seq::ZERO);
        while count < cap {
            let events = hub
                .read(committee, cursor, PAGE.min(cap - count))
                .await
                .map_err(|e| e.to_string())?;
            let Some(last) = events.last() else {
                break;
            };
            cursor = last.seq;
            if let Some(first) = events.first() {
                oldest = Some(oldest.map_or(first.ts, |o| o.min(first.ts)));
            }
            count += events.len();
        }
    }
    Ok((count, oldest))
}

/// Why a pass stopped.
enum Pass {
    /// The Senate above did not answer: register again when it does.
    Lost(String),
    /// The Senate above gave no clear answer about one event ([`refused`]
    /// says what is one): its thread is late.
    Later(String),
    /// The same, after a wait as long as [`TIMEOUT`]: the pass ends.
    Slow(String),
    /// Nothing was asked: this committee above could not be read in this
    /// pass. That says nothing about the event.
    Unread(CommitteeId),
    /// Anything else: logged, tried again next time.
    Failed(String),
}

impl Worker {
    fn new(hub: Arc<Admin>, above: ApiClient, config: UplinkConfig) -> Self {
        Self {
            sharing: Shared::new(hub.clone(), config.url.clone(), config.dir.clone()),
            hub,
            above,
            config,
            registered: false,
            listed: Vec::new(),
            last: None,
            backoff: Duration::ZERO,
            known: None,
            status: None,
            health: UplinkHealth::default(),
            written: None,
            trouble: None,
            unread: HashSet::new(),
            privacy: tokio::sync::Mutex::default(),
            began: Instant::now(),
            failing: HashMap::new(),
            tries: HashMap::new(),
            unclear: 0,
            last_try: false,
            clear: AtomicBool::new(false),
        }
    }

    async fn run(&mut self, stop: CancellationToken) {
        // Not before the list is there: the first time it depends on which
        // Senate the last status here is about, and that is written next.
        let mut wait = Duration::ZERO;
        while let Err(e) = self.sharing.shared().await {
            tracing::warn!("uplink: reading which committees are shared: {e}");
            wait = next_backoff(wait, self.config.poll);
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
        loop {
            let mut wait = self.config.poll;
            if !self.registered {
                self.register().await;
                if self.registered {
                    self.backoff = Duration::ZERO;
                } else {
                    // The Senate above is not there (or will not have us):
                    // ask less and less often, this Senate runs meanwhile.
                    self.backoff = next_backoff(self.backoff, self.config.poll);
                    wait = self.backoff;
                    // What fails now says nothing about any one event.
                    self.tries.values_mut().for_each(|t| t.failed = 0);
                }
            }
            if self.registered {
                match self.pass().await {
                    Ok(()) => {
                        self.trouble = None;
                        self.health.connected();
                    }
                    Err(Pass::Lost(e)) => {
                        tracing::info!("the Senate above stopped answering: {e}");
                        self.registered = false;
                        self.health.failed(chrono::Utc::now());
                        self.note(Registration::Unreachable { error: e });
                    }
                    Err(Pass::Later(e) | Pass::Slow(e) | Pass::Failed(e)) => {
                        // Every pass may end the same way for a while.
                        if self.trouble.as_ref() != Some(&e) {
                            tracing::warn!("uplink: {e}");
                        }
                        self.trouble = Some(e);
                    }
                    Err(Pass::Unread(_)) => {}
                }
            } else {
                self.health.failed(chrono::Utc::now());
            }
            self.count_pending().await;
            self.write_status();
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// The parent's path: as it was at start, or as it answers now.
    fn parent(&self) -> Option<&SenatePath> {
        self.config.parent.as_ref()
    }

    /// The Speaker, as the Senate above knows it.
    fn speaker(&self) -> SenatorId {
        let name = self.config.speaker.clone();
        match self.parent() {
            Some(parent) => SenatorId::of(parent.clone(), name),
            None => SenatorId::here(name),
        }
    }

    /// Record where the registration stands, for `senate status`; a change
    /// is logged once.
    fn note(&mut self, registration: Registration) {
        let status = UplinkStatus::now(
            &self.config.url,
            self.parent().cloned(),
            self.config.name.clone(),
            self.speaker(),
            registration.clone(),
        );
        self.status = Some(status);
        self.written = None;
        self.write_status();
        if self.last.as_ref() != Some(&registration) {
            match &registration {
                Registration::Refused { reason } => tracing::warn!(
                    senate = %self.config.name,
                    "the Senate above refused this child Senate: {reason}"
                ),
                Registration::Registered => tracing::info!(
                    senate = %self.config.name,
                    above = %self.config.url,
                    "registered as a child Senate"
                ),
                _ => {}
            }
            self.last = Some(registration);
        }
    }

    /// Write the registration last noted with how the link fares, when
    /// either changed since the last write.
    fn write_status(&mut self) {
        let Some(status) = &self.status else {
            return;
        };
        if self.written.as_ref() == Some(&self.health) {
            return;
        }
        UplinkRecord {
            status,
            health: &self.health,
        }
        .write(&self.config.dir);
        self.written = Some(self.health.clone());
    }

    /// Count the events here the uplink has not read yet
    /// ([`UplinkHealth::pending_events`]) and when the oldest was written.
    /// A store that cannot be read leaves the last count.
    async fn count_pending(&mut self) {
        let shared = match self.sharing.shared().await {
            Ok(shared) => shared,
            Err(e) => return tracing::debug!("uplink: counting what waits here: {e}"),
        };
        match pending_here(self.hub.as_ref(), &shared, PENDING_CAP).await {
            Ok((count, oldest)) => {
                self.health.pending_events = count;
                self.health.oldest_pending_at = oldest;
            }
            Err(e) => return tracing::debug!("uplink: counting what waits here: {e}"),
        }
        let Ok(mut late) = self.late(LATE).await else {
            return;
        };
        late.sort_by_key(|(_, late)| late.since);
        let keys: HashSet<&String> = late.iter().map(|(key, _)| key).collect();
        self.tries.retain(|key, _| keys.contains(key));
        self.health.late.clear();
        for (key, late) in &late {
            let Some((above, committee, thread)) = place(key) else {
                continue;
            };
            if above && self.not_listed(&committee) {
                continue;
            }
            // One above has a notice to send, about an event there.
            let waiting = match above {
                true => vec![late.since],
                false => match self.late_here(&committee, thread, late.from).await {
                    Ok(events) => events.iter().map(|e| e.ts).collect(),
                    Err(_) => continue,
                },
            };
            // One on a committee that takes no part has only the end of a
            // wait to say.
            if above || shared.contains(&committee) {
                self.health.pending_events += waiting.len();
                let oldest = waiting.first().copied();
                let known = self.health.oldest_pending_at;
                self.health.oldest_pending_at = known.into_iter().chain(oldest).min();
            }
            if self.health.late.len() < LATE_CAP {
                self.health.late.push(LateThread {
                    thread: format!("{committee}:{thread}"),
                    above,
                    since: late.since,
                    reason: self.tries.get(key).map(|t| one_line(&t.why)),
                });
            }
        }
    }

    /// Ask the Senate above who it is, and register there.
    async fn register(&mut self) {
        let me = match tokio::time::timeout(TIMEOUT, self.above.me()).await {
            Ok(Ok(me)) => me,
            Ok(Err(e)) if e.status().is_some() => {
                self.note(Registration::Refused {
                    reason: e.to_string(),
                });
                return;
            }
            Ok(Err(e)) => {
                self.note(Registration::Unreachable {
                    error: e.to_string(),
                });
                return;
            }
            Err(_) => {
                self.note(Registration::Unreachable {
                    error: "timed out".into(),
                });
                return;
            }
        };
        if self.config.parent.is_none() {
            let parent = me.senate_path();
            self.config.parent = Some(parent.clone());
            // This Senate started without it: what it reports (`Me`, and
            // so `senate status`) names its parent from now on.
            if self.hub.set_parent(parent.clone()) {
                tracing::info!(
                    senate = %self.hub.senate_path().expect("hosted Senate path"),
                    parent = %parent,
                    "the Senate above answered; this Senate now knows its parent"
                );
            }
        }
        let speaker = self.speaker();
        match tokio::time::timeout(
            TIMEOUT,
            self.above.register_child(&self.config.name, &speaker),
        )
        .await
        {
            Ok(Ok(_)) => {
                self.registered = true;
                self.note(Registration::Registered);
            }
            Ok(Err(e)) if e.code() == Some(code::IN_PERSON) => {
                let reason = self.config.locale.pick(
                    "那边开着命令链，这时只凭令牌不能登记新的下级 Senate。\
                     请先在那边关闭命令链，直到这边登记好",
                    "the command chain is on there, and a token alone registers no new child \
                     Senate while it is: switch it off there until this one is registered",
                );
                self.note(Registration::Refused {
                    reason: reason.into(),
                });
            }
            Ok(Err(ApiClientError::Api { message, .. })) => {
                self.note(Registration::Refused { reason: message });
            }
            Ok(Err(e)) => self.note(Registration::Unreachable {
                error: e.to_string(),
            }),
            Err(_) => self.note(Registration::Unreachable {
                error: "timed out".into(),
            }),
        }
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, key: &str) -> Result<Option<T>, Pass> {
        let value = self
            .hub
            .checkpoint(key)
            .await
            .map_err(|e| Pass::Failed(format!("reading {key}: {e}")))?;
        value
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| Pass::Failed(format!("decoding {key}: {e}")))
    }

    async fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<(), Pass> {
        let value = serde_json::to_value(value).map_err(|e| Pass::Failed(e.to_string()))?;
        self.hub
            .save_checkpoint(key, Some(value))
            .await
            .map_err(|e| Pass::Failed(format!("keeping {key}: {e}")))
    }

    async fn drop_key(&self, key: &str) -> Result<(), Pass> {
        self.hub
            .save_checkpoint(key, None)
            .await
            .map_err(|e| Pass::Failed(format!("dropping {key}: {e}")))
    }

    /// What is kept of where threads above were brought to, under the keys
    /// that start with `prefix`.
    async fn brought_of(&self, prefix: &str) -> Result<Vec<(String, Brought)>, Pass> {
        let found = self
            .hub
            .checkpoints(prefix)
            .await
            .map_err(|e| Pass::Failed(format!("reading {prefix}*: {e}")))?;
        let read = |(key, value)| match serde_json::from_value(value) {
            Ok(brought) => Ok((key, brought)),
            Err(e) => Err(Pass::Failed(format!("reading {key}: {e}"))),
        };
        found.into_iter().map(read).collect()
    }

    /// Link what an entry of an earlier version, `brought` under `key`,
    /// does not name: it has only the task linked last. What waits above
    /// names others, and their threads here what they asked.
    async fn recover_links(&self, key: &str, brought: &mut Brought) -> Result<(), Pass> {
        let Some(last) = brought.recipient.clone() else {
            return Ok(());
        };
        let mut threads = Vec::new();
        let waits = self.hub.checkpoints(ESCALATED).await;
        for (at, value) in waits.map_err(|e| Pass::Failed(format!("reading {ESCALATED}*: {e}")))? {
            let Ok(pending) = serde_json::from_value::<Escalated>(value) else {
                continue;
            };
            let place = at.strip_prefix(ESCALATED).and_then(|p| p.rsplit_once(':'));
            let place =
                place.and_then(|(c, t)| Some((CommitteeId::new(c).ok()?, Seq(t.parse().ok()?))));
            if let Some((committee, seq)) = place
                && *key == format!("{DOWN}{}:{}", pending.above, pending.thread)
                && pending.desk == brought.committee
            {
                threads.push((committee, seq, Some(pending)));
            }
        }
        if !threads
            .iter()
            .any(|(c, seq, _)| (c, seq) == (&last.0, &last.1))
        {
            threads.push((last.0.clone(), last.1, None));
        }
        for (committee, seq, pending) in threads {
            for event in self.thread_here(&committee, seq).await? {
                if event.from == Address::Speaker || self.asks(&event).is_none() {
                    continue;
                }
                let waits = pending.as_ref().filter(|p| p.seq == event.seq);
                brought.link(Linked {
                    task: (committee.clone(), seq, event.from),
                    asks: Some(event.seq),
                    at: waits.map(|pending| pending.at),
                    asked: None,
                });
            }
        }
        let mut asks = brought.linked.iter().filter(|link| link.asks.is_some());
        brought.unplaced = asks.any(|link| link.at.is_none());
        brought.link(Linked {
            task: last,
            asks: None,
            at: None,
            asked: None,
        });
        Ok(())
    }

    /// [`Self::brought`], with where each question stands. That is read
    /// again above for what an earlier version kept. While it cannot be, a
    /// word is late; in the end it is brought down without, to the desk.
    async fn placed(
        &self,
        above: &CommitteeId,
        thread: Seq,
    ) -> Result<Vec<(String, Brought)>, Pass> {
        let mut found = self.brought(above, thread).await?;
        for (key, brought) in found.iter_mut().filter(|(_, brought)| brought.unplaced) {
            match self.place_links(above, thread, brought).await {
                Err(unread) if self.gives_up(&unread) => continue,
                placed => placed?,
            }
            brought.unplaced = false;
            self.put(key, brought).await?;
        }
        Ok(found)
    }

    /// Note where the questions of `brought` stand in the thread `thread`
    /// on `above`.
    async fn place_links(
        &self,
        above: &CommitteeId,
        thread: Seq,
        brought: &mut Brought,
    ) -> Result<(), Pass> {
        let mut asked = Vec::new();
        for link in &brought.linked {
            let event = self.asked_as(link).await?;
            asked.extend(event.map(|event| (link.clone(), event)));
        }
        let mut found = Vec::new();
        let look = |there: &Event| {
            let ours = asked.iter().find(|(_, event)| is_sent_as(event, there));
            found.extend(ours.map(|(link, _)| link.standing_as(there)));
            false
        };
        self.find_above(above, thread, PAGE, look).await?;
        let last = brought.recipient.take();
        found.into_iter().for_each(|link| brought.link(link));
        brought.recipient = last;
        Ok(())
    }

    /// The event here that asks what `link` is about.
    async fn asked_as(&self, link: &Linked) -> Result<Option<Event>, Pass> {
        let Some(seq) = link.asks else {
            return Ok(None);
        };
        let asked = self.hub.get(&link.task.0, seq).await;
        asked.map_err(|e| Pass::Failed(format!("reading {seq} here: {e}")))
    }

    /// Where the thread `thread` on `above` was brought to: one entry per
    /// committee here, the first one's first.
    async fn brought(
        &self,
        above: &CommitteeId,
        thread: Seq,
    ) -> Result<Vec<(String, Brought)>, Pass> {
        let first = format!("{DOWN}{above}:{thread}");
        let further = format!("{first}:");
        let mut found = self.brought_of(&first).await?;
        found.retain(|(key, _)| *key == first || key.starts_with(&further));
        for (key, brought) in &mut found {
            if brought.linked.is_empty() && brought.recipient.is_some() {
                self.recover_links(key, brought).await?;
                self.put(key, brought).await?;
            }
        }
        Ok(found)
    }

    /// Where the thread `thread` on `above` was brought to on `committee`
    /// here, if it was, and the key for that.
    async fn brought_to(
        &self,
        above: &CommitteeId,
        thread: Seq,
        committee: &CommitteeId,
    ) -> Result<(String, Option<Brought>), Pass> {
        let first = format!("{DOWN}{above}:{thread}");
        let kept = self.brought(above, thread).await?;
        let taken = kept.iter().any(|(key, _)| *key == first);
        let mut kept = kept.into_iter();
        Ok(match kept.find(|(_, b)| &b.committee == committee) {
            Some((key, brought)) => (key, Some(brought)),
            None if taken => (format!("{first}:{committee}"), None),
            None => (first, None),
        })
    }

    /// Remove every registry entry whose key starts with `prefix`; how
    /// many there were.
    async fn forget(&self, prefix: &str) -> Result<usize, Pass> {
        let found = self
            .hub
            .checkpoints(prefix)
            .await
            .map_err(|e| Pass::Failed(format!("reading {prefix}*: {e}")))?;
        for (key, _) in &found {
            self.hub
                .save_checkpoint(key, None)
                .await
                .map_err(|e| Pass::Failed(format!("dropping {key}: {e}")))?;
        }
        Ok(found.len())
    }

    /// Compare an epoch the Senate above named with the recorded one, and
    /// when its log is another one now, drop what is kept about the old
    /// one. True when it was: this pass is over, and the next registers
    /// again and reads from the start.
    ///
    /// The first epoch seen is recorded, unless entries about the log
    /// above are on file with no epoch (then it counts as a change).
    /// `None` (a Senate from before epochs) tells nothing.
    async fn follow(&mut self, observed: Option<&str>) -> Result<bool, Pass> {
        let Some(observed) = observed.filter(|e| !e.is_empty()) else {
            return Ok(false);
        };
        let known = self
            .hub
            .checkpoint(EPOCH)
            .await
            .map_err(|e| Pass::Failed(format!("reading {EPOCH}: {e}")))?
            .and_then(|v| v.as_str().map(String::from));
        if known.as_deref() == Some(observed) {
            return Ok(false);
        }
        // The entries go first and the epoch is recorded last: stopped in
        // between, the next pass finds entries with no epoch and finishes.
        let mut dropped = 0;
        for prefix in [CURSOR, CURSOR_ID, DOWN, UP, ESCALATED, LATE_ABOVE] {
            dropped += self.forget(prefix).await?;
        }
        self.put(EPOCH, &observed).await?;
        if known.is_none() && dropped == 0 {
            tracing::info!(
                epoch = observed,
                "recorded the log epoch of the Senate above"
            );
            return Ok(false);
        }
        tracing::warn!(
            old = known.as_deref().unwrap_or("none recorded"),
            new = observed,
            dropped,
            "the log of the Senate above was reset (its epoch changed): dropped what was kept \
             about the old one; registering again and reading from the start"
        );
        // The registration there went with the log.
        self.registered = false;
        Ok(true)
    }

    /// The Senate above says the cursor on `committee` is beyond its log:
    /// drop what is kept about that committee.
    async fn forget_committee(&self, committee: &CommitteeId) -> Result<(), Pass> {
        // Where its threads were brought to is kept, for those it still has
        // ([`Self::forget_missing`], [`Self::forget_another`]); where the
        // questions stand is read again.
        for (key, mut brought) in self.brought_of(&format!("{DOWN}{committee}:")).await? {
            if brought.linked.is_empty() {
                self.recover_links(&key, &mut brought).await?;
            }
            brought.linked.iter_mut().for_each(|link| link.at = None);
            brought.unplaced = false;
            self.put(&key, &brought).await?;
        }
        let mut dropped = self.forget(&format!("{UP}{committee}:")).await?;
        dropped += self.forget(&format!("{LATE_ABOVE}{committee}:")).await?;
        self.drop_key(&format!("{CURSOR_ID}{committee}")).await?;
        // What was passed up in that committee's threads went with its log.
        let escalated = self
            .hub
            .checkpoints(ESCALATED)
            .await
            .map_err(|e| Pass::Failed(format!("reading {ESCALATED}*: {e}")))?;
        for (key, value) in escalated {
            if serde_json::from_value::<Escalated>(value).is_ok_and(|e| &e.above == committee) {
                self.drop_key(&key).await?;
                dropped += 1;
            }
        }
        let key = format!("{CURSOR}{committee}");
        self.hub
            .save_checkpoint(&key, None)
            .await
            .map_err(|e| Pass::Failed(format!("dropping {key}: {e}")))?;
        tracing::warn!(
            %committee,
            dropped,
            "the uplink's cursor is beyond the committee's log above (cursor_ahead), or on \
             another event than it was, so that log was reset or set back: dropped the committee's cursor and what was \
             kept about its threads; reading it from the start"
        );
        Ok(())
    }

    /// One pass: down, then up, what is new before what is late. Nothing
    /// goes up to a Senate this one has to register with again first.
    async fn pass(&mut self) -> Result<(), Pass> {
        self.unclear = 0;
        self.down().await?;
        if !self.registered {
            return Ok(());
        }
        self.declare().await?;
        self.unclear = 0;
        self.scan().await?;
        self.leave().await?;
        self.retry().await
    }

    /// Declare this Senate's seats above: every senator on each committee
    /// that takes part and that Senate has too, with its duty and presence
    /// here. The whole set every pass; it also tells the Senate above this
    /// one is online. Only seats cross, never content.
    async fn declare(&self) -> Result<(), Pass> {
        // An archived committee's seats are not declared: gone from above too.
        let (here, _) = self
            .hub
            .committees_by_archive()
            .await
            .map_err(|e| Pass::Failed(format!("listing the committees here: {e}")))?;
        let aliases = self
            .hub
            .aliases()
            .await
            .map_err(|e| Pass::Failed(format!("reading the aliases here: {e}")))?;
        let mut seats = Vec::new();
        for committee in self.listed.iter().filter(|c| here.contains(c)) {
            if self.apart(committee).await?.is_some() {
                continue;
            }
            let page =
                self.hub.presence(committee).await.map_err(|e| {
                    Pass::Failed(format!("reading the presence on {committee}: {e}"))
                })?;
            let duties = page.duties;
            seats.extend(page.agents.into_iter().map(|p| ChildSeat {
                dir: p.dir,
                branch: p.branch,
                committee: committee.clone(),
                duty: p.duty.or_else(|| duties.get(&p.agent).cloned()),
                alias: aliases.alias_of(committee, &p.agent).cloned(),
                senator: p.agent,
                presence: p.state,
                paused: p.paused,
            }));
        }
        let declared = tokio::time::timeout(
            TIMEOUT,
            self.above
                .put_child_seats(&self.config.name, &ChildSeats { seats }),
        )
        .await
        .map_err(|_| Pass::Lost("timed out".into()))?;
        match declared {
            Ok(_) => Ok(()),
            // In that Senate's own words: it does not know this one (any
            // more). Registering again is what a lost link does.
            Err(e) if e.status() == Some(404) && e.code() != Some("http") => {
                Err(Pass::Lost(e.to_string()))
            }
            Err(e) => Err(lost_or_failed(&e)),
        }
    }

    /// This Senate's path.
    fn here(&self) -> SenatePath {
        self.hub.senate_path().expect("hosted Senate path")
    }

    /// The late threads whose registry key starts with `side`.
    async fn late(&self, side: &str) -> Result<Vec<(String, Late)>, Pass> {
        let found = self
            .hub
            .checkpoints(side)
            .await
            .map_err(|e| Pass::Failed(format!("reading {side}*: {e}")))?;
        Ok(found
            .into_iter()
            .filter_map(|(key, late)| Some((key, serde_json::from_value(late).ok()?)))
            .collect())
    }

    /// Say above what `event` has to say there: one above with what came
    /// `with` it, else one here. True when that is done with, either way;
    /// false when there was no clear answer, and its thread (`key`, as it
    /// is `late` already) is late from it on.
    async fn attempt(
        &mut self,
        key: &str,
        late: Option<Late>,
        event: &Event,
        with: Option<&Context>,
    ) -> Result<bool, Pass> {
        let now = chrono::Utc::now();
        self.last_try = late.is_some_and(|late| self.spent(key, &late));
        self.clear.store(false, Ordering::Relaxed);
        let outcome = match with {
            Some(with) => self.on_above(event, with).await,
            None => self.on_here(event).await,
        };
        let mut asked = 1;
        let (why, lost) = match outcome {
            Err(Pass::Later(why) | Pass::Slow(why) | Pass::Lost(why))
                if self.last_try && with.is_some() =>
            {
                tracing::warn!(id = %event.id, "what this Senate had to say above to this is given up: {why}");
                return Ok(true);
            }
            Ok(()) => {
                if self.clear.load(Ordering::Relaxed) {
                    self.unclear = 0;
                }
                return Ok(true);
            }
            Err(Pass::Later(why)) => {
                self.unclear += 1;
                (why, false)
            }
            Err(Pass::Slow(why)) => {
                self.unclear = UNCLEAR;
                (why, false)
            }
            Err(Pass::Lost(why)) => (why, true),
            Err(Pass::Unread(committee)) => {
                // Its own reading failed, or was only not its turn.
                asked = u32::from(self.failed_now(&committee));
                (format!("{committee} above cannot be read now"), false)
            }
            Err(failed @ Pass::Failed(_)) => return Err(failed),
        };
        let from = event.seq;
        let since = late.map_or(now, |late| late.since);
        if late != Some(Late { from, since }) {
            tracing::warn!(id = %event.id, committee = %event.committee, seq = %from, "no clear answer from the Senate above about this; its thread is late: {why}");
            self.put(key, &Late { from, since }).await?;
        }
        self.tried(key, asked, &why);
        if lost {
            Err(Pass::Lost(why))
        } else {
            Ok(false)
        }
    }

    /// Whether the thread `key`, `late` as it is, was tried long enough.
    fn spent(&self, key: &str, late: &Late) -> bool {
        chrono::Utc::now() - late.since >= GIVE_UP
            && self.tries.get(key).is_some_and(|t| t.failed >= ENOUGH)
    }

    /// One more try for the late thread `key` came to `why`: how it fares.
    fn tried(&mut self, key: &str, asked: u32, why: &str) {
        let before = self.tries.get(key);
        let tries = Tries {
            failed: before.map_or(0, |t| t.failed) + asked,
            last: Instant::now(),
            wait: next_backoff(before.map_or(Duration::ZERO, |t| t.wait), self.config.poll),
            why: why.to_owned(),
        };
        self.tries.insert(key.to_owned(), tries);
    }

    /// Try the late threads that are due: the ones tried least first, then
    /// the ones tried longest ago.
    async fn retry(&mut self) -> Result<(), Pass> {
        let now = Instant::now();
        let mut due = self.late(LATE).await?;
        due.retain(|(key, _)| self.tries.get(key).is_none_or(|t| t.last + t.wait <= now));
        due.sort_by_key(|(key, _)| self.tries.get(key).map(|t| (t.failed, t.last)));
        for (key, mut late) in due {
            if self.unclear >= UNCLEAR {
                break;
            }
            let Some((above, committee, thread)) = place(&key) else {
                continue;
            };
            let (events, with) = if above {
                if self.unread.contains(&committee) || self.not_listed(&committee) {
                    continue;
                }
                match self.late_above(&committee, thread, late.from).await {
                    Ok(Some((events, with))) => (events, Some(with)),
                    Err(failed @ Pass::Failed(_)) => return Err(failed),
                    // However long: what waits behind it would be lost.
                    unread => {
                        self.unclear = match unread {
                            // Whether the link is lost shows at the next pass.
                            Err(Pass::Slow(_) | Pass::Lost(_)) => UNCLEAR,
                            _ => self.unclear + 1,
                        };
                        self.tried(&key, 1, "it cannot be read above now");
                        continue;
                    }
                }
            } else {
                (self.late_here(&committee, thread, late.from).await?, None)
            };
            let mut events = events.iter().peekable();
            loop {
                let Some(event) = events.next() else {
                    self.drop_key(&key).await?;
                    self.tries.remove(&key);
                    break;
                };
                if !self.attempt(&key, Some(late), event, with.as_ref()).await? {
                    break;
                }
                if self.clear.load(Ordering::Relaxed) {
                    late.since = chrono::Utc::now();
                    self.tries.remove(&key);
                }
                if let Some(next) = events.peek() {
                    late.from = next.seq;
                    self.put(&key, &late).await?;
                }
            }
        }
        Ok(())
    }

    /// Whether the Senate above shows this one no such `committee` now. What
    /// waits there is kept for when it does again. An archived one can still
    /// be read, and its threads answered.
    fn not_listed(&self, committee: &CommitteeId) -> bool {
        self.known
            .as_ref()
            .is_some_and(|a| !self.listed.contains(committee) && !a.archived.contains(committee))
    }

    /// Whether reading `committee` above failed in this pass: it was not
    /// only passed over.
    fn failed_now(&self, committee: &CommitteeId) -> bool {
        self.failing
            .get(committee)
            .is_some_and(|at| *at >= self.began)
    }

    /// The events of the thread `thread` on `committee` here from `from`
    /// on that the uplink has read.
    async fn late_here(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        from: Seq,
    ) -> Result<Vec<Event>, Pass> {
        let read = self.get(&format!("{CHILD_CURSOR}{committee}")).await?;
        let read: Seq = read.unwrap_or(Seq::ZERO);
        let mut events = self
            .hub
            .thread(committee, thread)
            .await
            .map_err(|e| Pass::Failed(format!("reading the thread {thread} here: {e}")))?;
        events.retain(|event| (from..=read).contains(&event.seq));
        Ok(events)
    }

    /// The same of a thread above, with what comes with them; `None` when
    /// they cannot be read now.
    async fn late_above(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        from: Seq,
    ) -> Result<Option<(Vec<Event>, Context)>, Pass> {
        let (Some(parent), Some(above)) = (self.parent().cloned(), self.known.clone()) else {
            return Ok(None);
        };
        let read = self.get(&format!("{CURSOR}{committee}")).await?;
        let read: Seq = read.unwrap_or(Seq::ZERO);
        let mut events = Vec::new();
        let mut with = Context::new(parent, above);
        let mut after = Seq(from.0.saturating_sub(1));
        loop {
            let page = self.above.events(committee, after, Some(PAGE));
            let Ok(page) = self.ask(committee, page).await? else {
                return Ok(None);
            };
            let (found, last) = decoded(page.events, after);
            self.hear(&mut with, &found);
            events.extend(
                found
                    .into_iter()
                    .filter(|e| e.seq <= read && e.thread.unwrap_or(e.seq) == thread),
            );
            if !page.has_more {
                break;
            }
            if last <= after {
                return Ok(None);
            }
            after = last;
        }
        with.settled = self.settled_above(&events);
        Ok(Some((events, with)))
    }

    /// Note in `with` what `events` above say of what crossed before.
    fn hear(&self, with: &mut Context, events: &[Event]) {
        let name = &self.config.name;
        for event in events {
            if matches!(&event.from, Address::Child { senate, .. } if senate == name) {
                with.said.insert(event.id.clone());
            } else {
                with.came.insert(derived(event, "uplink:down"));
            }
        }
    }

    /// What is new above.
    async fn down(&mut self) -> Result<(), Pass> {
        let me = tokio::time::timeout(TIMEOUT, self.above.me())
            .await
            .map_err(|_| Pass::Lost("timed out".into()))?
            .map_err(|e| lost_or_failed(&e))?;
        if self.follow(Some(&me.epoch)).await? {
            return Ok(());
        }
        let Some(parent) = self.parent().cloned() else {
            return Ok(());
        };
        self.listed.clone_from(&me.committees);
        let above = Above::of(&me);
        self.known = Some(above.clone());
        let mut with = Context::new(parent, above);
        // One that cannot be read holds up no other: those that failed are
        // read last, in turn.
        self.unread.clear();
        self.began = Instant::now();
        let mut committees = me.committees;
        // An archived one only while something waits there.
        let late = self.late(LATE_ABOVE).await?;
        let late = late.iter().filter_map(|(key, _)| place(key));
        let late: HashSet<CommitteeId> = late.map(|(_, committee, _)| committee).collect();
        committees.extend(me.archived.into_iter().filter(|c| late.contains(c)));
        committees.sort_by_key(|committee| self.failing.get(committee).copied());
        for committee in committees {
            if self.unclear >= UNCLEAR {
                self.unread.insert(committee);
                continue;
            }
            match self.read_above(&committee, &mut with).await {
                Ok(()) if !self.registered => return Ok(()),
                Ok(()) | Err(Pass::Unread(_)) => {
                    self.failing.remove(&committee);
                }
                Err(Pass::Later(why)) => {
                    if self
                        .failing
                        .insert(committee.clone(), Instant::now())
                        .is_none()
                    {
                        tracing::warn!(%committee, "this committee above cannot be read now: {why}");
                    }
                    self.unread.insert(committee);
                }
                Err(other) => return Err(other),
            }
        }
        Ok(())
    }

    /// What is new on `committee` above.
    async fn read_above(
        &mut self,
        committee: &CommitteeId,
        with: &mut Context,
    ) -> Result<(), Pass> {
        let key = format!("{CURSOR}{committee}");
        let id_key = format!("{CURSOR_ID}{committee}");
        let mut cursor: Seq = self.get(&key).await?.unwrap_or(Seq::ZERO);
        // Read again the event the cursor is on, to see that it still is.
        let mut stands: Option<Stands> = self
            .get(&id_key)
            .await?
            .filter(|at: &Stands| at.seq == cursor && cursor > Seq::ZERO);
        let mut next = Seq(cursor.0 - u64::from(stands.is_some()));
        let mut pending = Vec::new();
        loop {
            let page = match self
                .ask(committee, self.above.events(committee, next, Some(PAGE)))
                .await
            {
                Ok(Ok(page)) => page,
                Ok(Err(e)) => {
                    if self.follow(e.epoch()).await? {
                        return Ok(());
                    }
                    if e.is_cursor_ahead() && cursor > Seq::ZERO {
                        self.forget_committee(committee).await?;
                        (cursor, next, stands) = (Seq::ZERO, Seq::ZERO, None);
                        pending.clear();
                        continue;
                    }
                    return Err(Pass::Later(e.to_string()));
                }
                // Whether the link is lost shows at the next pass: this one
                // committee may be all that fails.
                Err(Pass::Slow(why) | Pass::Lost(why)) => {
                    self.unclear = UNCLEAR;
                    return Err(Pass::Later(why));
                }
                Err(other) => return Err(other),
            };
            if self.follow(page.epoch.as_deref()).await? {
                return Ok(());
            }
            let (mut events, last) = decoded(page.events, next);
            if let Some(at) = stands.take() {
                if events.first().is_none_or(|event| event.id != at.id) {
                    self.forget_committee(committee).await?;
                    (cursor, next) = (Seq::ZERO, Seq::ZERO);
                    continue;
                }
                events.remove(0);
            }
            pending.extend(events);
            if !page.has_more {
                next = next.max(last);
                break;
            }
            if last <= next {
                return Err(Pass::Later("a page there does not go on".into()));
            }
            next = last;
        }
        if cursor == Seq::ZERO {
            self.forget_missing(committee, &pending).await?;
        }
        with.settled = self.settled_above(&pending);
        with.said.clear();
        with.came.clear();
        self.hear(with, &pending);
        let mut late: HashSet<String> = self
            .late(LATE_ABOVE)
            .await?
            .into_iter()
            .map(|l| l.0)
            .collect();
        for event in &pending {
            let thread = event.thread.unwrap_or(event.seq);
            let key = format!("{LATE_ABOVE}{committee}:{thread}");
            if !late.contains(&key) && !self.attempt(&key, None, event, Some(with)).await? {
                late.insert(key);
                if self.unclear >= UNCLEAR {
                    next = event.seq;
                    break;
                }
            }
        }
        if next != cursor {
            // First what is only used with the cursor beside it.
            if let Some(event) = pending.iter().find(|event| event.seq == next) {
                let at = Stands {
                    seq: next,
                    id: event.id.clone(),
                };
                self.put(&id_key, &at).await?;
            }
            self.put(&key, &next).await?;
        }
        Ok(())
    }

    /// For each parent thread in `events`, the latest seq at which this
    /// child Senate already gave a final answer (or the parent archived the
    /// thread). On a fresh or wiped local log, older messages in those
    /// threads are already settled and are not brought down again.
    fn settled_above(&self, events: &[Event]) -> HashMap<Seq, Seq> {
        let name = &self.config.name;
        let mut settled = HashMap::new();
        for event in events {
            let Some(thread) = event.thread else {
                continue;
            };
            let our_answer = matches!(&event.from, Address::Child { senate, .. } if senate == name)
                && event.kind == Kind::Answer
                && !is_provisional(event);
            let archived = senate_core::StatusPayload::of(event)
                .is_some_and(|s| s.state == senate_core::StatusState::Archived);
            if our_answer || archived {
                settled
                    .entry(thread)
                    .and_modify(|s: &mut Seq| *s = (*s).max(event.seq))
                    .or_insert(event.seq);
            }
        }
        settled
    }

    /// One event above.
    async fn on_above(&self, event: &Event, with: &Context) -> Result<(), Pass> {
        let Context {
            parent,
            above,
            settled,
            said,
            came,
        } = with;
        if event.thread.is_none() {
            self.forget_another(event, came).await?;
        }
        let name = &self.config.name;
        let ours = matches!(&event.from, Address::Child { senate, .. } if senate == name);
        if ours {
            // A root the desk forwarded up: remember where it was asked.
            if let Some(origin) = Origin::of(event)
                && event.thread.is_none()
                && origin
                    .locator
                    .senate()
                    .is_some_and(|s| self.here().ends_with(s))
            {
                if self.asked_here(event, &origin).await? {
                    let key = format!("{UP}{}:{}", event.committee, event.seq);
                    self.put(&key, &origin).await?;
                }
            } else if event.kind == Kind::Answer
                && !is_provisional(event)
                && let Some(thread) = event.thread
            {
                self.mirror_own_answer_down(parent, event, thread).await?;
            } else if matches!(event.kind, Kind::Status | Kind::Note)
                && let Some(thread) = event.thread
            {
                self.note_question(event, thread).await?;
            }
            return Ok(());
        }
        // An answer in a root the desk forwarded up goes to the asker's
        // thread, whoever it is addressed to above.
        if event.kind == Kind::Answer
            && let Some(root) = event.thread
        {
            let key = format!("{UP}{}:{root}", event.committee);
            if let Some(origin) = self.get::<Origin>(&key).await? {
                if is_provisional(event) {
                    return Ok(());
                }
                return self.relay_down(parent, event, &origin).await;
            }
        }
        // A status is a step of its thread, addressed to nobody: a
        // person's, in a thread brought down, closes or resumes it here.
        if event.kind == Kind::Status {
            return match event.thread {
                Some(thread) => self.bring_status_down(parent, event, thread, above).await,
                None => Ok(()),
            };
        }
        let for_us = event.to.iter().find_map(|a| match a {
            Address::Child { senate, committee } if senate == name => Some(committee.clone()),
            _ => None,
        });
        if let Some(committee) = for_us {
            let thread = event.thread.unwrap_or(event.seq);
            if settled
                .get(&thread)
                .is_some_and(|&settled_at| event.seq < settled_at)
                && self.brought(&event.committee, thread).await?.is_empty()
            {
                return Ok(());
            }
            // It was refused, whatever would become of it now.
            if said.contains(&derived(event, "uplink:archived")) {
                return Ok(());
            }
            if self.apart(&committee).await?.is_some() {
                // Whoever waits for an answer is told there is none, once
                // each, and so is a person whose word in a thread reaches
                // nobody. Not another Senate: that could go on for ever.
                let word = event.thread.is_some() && above.says_word(event).is_some();
                if !word && !matches!(event.kind, Kind::Question | Kind::Request) {
                    return Ok(());
                }
                let body = format!(
                    "The committee {committee} of {name} takes nothing from the Senate above: \
                     this was not delivered."
                );
                return self.refuse_above(event, &committee, thread, body).await;
            }
            return self.bring_down(parent, event, committee, above).await;
        }
        Ok(())
    }

    /// Drop where threads were brought to that are not in `log`, all there
    /// is on `committee` above: it was set back since.
    async fn forget_missing(&self, committee: &CommitteeId, log: &[Event]) -> Result<(), Pass> {
        let roots = log.iter().filter(|event| event.thread.is_none());
        let roots: HashSet<String> = roots.map(|root| root.seq.to_string()).collect();
        let prefix = format!("{DOWN}{committee}:");
        for (key, _) in self.brought_of(&prefix).await? {
            let thread = key[prefix.len()..].split(':').next().unwrap_or_default();
            if !roots.contains(thread) {
                self.drop_key(&key).await?;
            }
        }
        Ok(())
    }

    /// Drop what is kept about another thread above that had the number of
    /// `event`, a root there: that log was set back before the cursor got
    /// past it. A thread can come down from its middle: then what it came
    /// from stands after `event`, and is in `came`.
    async fn forget_another(&self, event: &Event, came: &HashSet<EventId>) -> Result<(), Pass> {
        let key = format!("{UP}{}:{}", event.committee, event.seq);
        // One the desk forwarded is noted again below.
        if self.get::<Origin>(&key).await?.is_some() {
            self.drop_key(&key).await?;
        }
        for (key, b) in self.brought(&event.committee, event.seq).await? {
            let root = self.hub.get(&b.committee, b.seq).await;
            let root =
                root.map_err(|e| Pass::Failed(format!("reading the root {} here: {e}", b.seq)))?;
            if root.is_none_or(|root| {
                root.id != derived(event, "uplink:down") && !came.contains(&root.id)
            }) {
                self.drop_key(&key).await?;
            }
        }
        Ok(())
    }

    /// Whether what the desk forwarded up as `event` is what stands here at
    /// its `origin`. A log here that was set back or started again has
    /// something else at that seq, which the answer above is not for.
    async fn asked_here(&self, event: &Event, origin: &Origin) -> Result<bool, Pass> {
        let Some(committee) = origin.locator.committee() else {
            return Ok(false);
        };
        let asked = self
            .hub
            .get(committee, origin.thread)
            .await
            .map_err(|e| Pass::Failed(format!("reading {} here: {e}", origin.thread)))?;
        Ok(asked.is_some_and(|asked| asked.kind == event.kind && asked.body == event.body))
    }

    /// Our own final answer above in a thread already brought down here:
    /// normally the local thread already holds the answer that produced it
    /// (no-op). If it does not (for instance after restoring an older local
    /// log), mirror it down so the thread does not remain open on the desk;
    /// `meta::ORIGIN` above ensures `on_here` never echoes it back up.
    async fn mirror_own_answer_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        thread: Seq,
    ) -> Result<(), Pass> {
        let Address::Child {
            committee: desk, ..
        } = &event.from
        else {
            return Ok(());
        };
        let (_, brought) = self.brought_to(&event.committee, thread, desk).await?;
        let Some(brought) = brought else {
            return Ok(());
        };
        if self.apart(&brought.committee).await?.is_some() {
            return Ok(());
        }
        let existing = self
            .hub
            .thread(&brought.committee, brought.seq)
            .await
            .map_err(|e| Pass::Failed(format!("reading local thread {}: {e}", brought.seq)))?;
        let down_id = derived(event, "uplink:down");
        if existing
            .iter()
            .any(|local| local.id == down_id || derived(local, "uplink:up") == event.id)
        {
            return Ok(());
        }
        let origin = Origin {
            locator: Locator::at(
                parent.clone().absolute(),
                event.committee.clone(),
                event.from.clone(),
            ),
            thread,
        };
        let answered_by = event
            .meta
            .get(meta::ANSWERED_BY)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| origin.locator.to_string());
        let mut here = NewEvent::new(
            brought.committee,
            Kind::Answer,
            Address::Committee,
            &event.body,
        )
        .to(Address::Speaker)
        .in_thread(brought.seq)
        .with_id(down_id)
        .with_meta(meta::ORIGIN, origin.value())
        .with_meta(meta::ANSWERED_BY, serde_json::Value::String(answered_by));
        here.refs = event.refs.clone();
        self.store_here(here, event).await?;
        Ok(())
    }

    /// An item above for this Senate's desk: a message on `committee` here
    /// from `committee` to `speaker`.
    async fn bring_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        committee: CommitteeId,
        above: &Above,
    ) -> Result<(), Pass> {
        let thread = event.thread.unwrap_or(event.seq);
        let origin = Origin {
            locator: Locator::at(
                parent.clone().absolute(),
                event.committee.clone(),
                event.from.clone(),
            ),
            thread,
        };
        let intended = senate_core::locator::intended(event)
            .unwrap_or_else(|| Locator::at(self.here(), committee.clone(), Address::Speaker));
        // A person's own word above, when it is one: it answers the seat
        // here that waits on a person, whoever carried it.
        let word = above.says_word(event);
        let relayed = event.from == Address::Speaker && event.source.is_some();
        let entries = match relayed || word.is_some() {
            true => self.placed(&event.committee, thread).await?,
            false => self.brought(&event.committee, thread).await?,
        };
        // So does the word of whoever that question was put to there.
        let decides = !relayed
            && word.is_none()
            && matches!(event.kind, Kind::Answer | Kind::Note)
            && self.decides(event, &entries).await?;
        let answers = relayed || word.is_some() || decides;
        let brought = entries.iter().find(|(_, b)| b.committee == committee);
        let brought = brought.map(|(_, brought)| brought);
        // A new thread for a committee archived here: said above, in its
        // thread, and passed over (the committee takes no new threads). It
        // is new here also when the thread there was brought to another.
        if brought.is_none() && self.archived_here(&committee).await? {
            // Two Senates whose committees are archived would send each
            // other such notes for ever.
            if matches!(event.from, Address::Child { .. })
                && !matches!(event.kind, Kind::Question | Kind::Request)
            {
                return Ok(());
            }
            return self.refuse_archived(event, &committee, thread).await;
        }
        // The seat it is for: the one named, else the one its thread here
        // was brought to.
        let seat = match self.seat_of(&intended, &committee) {
            Some(seat) => Some(seat),
            None => match brought {
                Some(b) => self.seat_of_root(&committee, b.seq).await?,
                None => None,
            },
        };
        let to = match seat {
            Some(seat) if self.online_here(&committee, &seat).await? => Address::Senator(seat),
            _ => Address::Speaker,
        };
        // What was decided above is no decision of this Senate.
        let kind = match &event.kind {
            Kind::Decision => Kind::Note,
            kind => kind.clone(),
        };
        let mut here = NewEvent::new(committee.clone(), kind, Address::Committee, &event.body)
            .to(to)
            .with_id(derived(event, "uplink:down"))
            .with_meta(meta::ORIGIN, origin.value())
            .with_meta(
                meta::INTENDED,
                serde_json::Value::String(intended.to_string()),
            );
        here.refs = event.refs.clone();
        if here.kind == Kind::Answer {
            here = here.with_meta(
                meta::ANSWERED_BY,
                serde_json::json!(origin.locator.to_string()),
            );
        }
        // Platform source is server-owned above. A local senator, including
        // one presiding as Speaker, cannot supply it through the append API.
        if event.from == Address::Speaker
            && matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Note | Kind::Answer
            )
            && let Some(source) = &event.source
        {
            here.source = Some(source.clone());
            if !source.simulated {
                here.on_behalf_of = event
                    .on_behalf_of
                    .as_ref()
                    .filter(|a| {
                        a.as_guest().is_some()
                            || (!source.sender_is_bot && above.people.is_person_address(a))
                    })
                    .cloned();
            }
        }
        let mut answered = None;
        if let Some(b) = brought {
            here = here.in_thread(b.seq);
            let mut whose = match answers {
                true => self.whose_word(event, b, &entries).await?,
                false => Whose::Desk,
            };
            if let Whose::Task((committee, ..), again) = &whose
                && self.apart(committee).await?.is_some()
            {
                if *again {
                    return Ok(());
                }
                whose = Whose::Unclear;
            } else if matches!(whose, Whose::Desk)
                && answers
                && let [seat @ Address::Senator(_)] = here.to.as_slice()
                && let own = (b.committee.clone(), b.seq, seat.clone())
                && !self.has_any(&own.0, own.1, &[here.id.clone()]).await?
                && self.asks_unseen(event, b, &own, true).await?
            {
                whose = Whose::Unclear;
            }
            let unclear = matches!(whose, Whose::Unclear);
            if let Whose::Task(task, _) = whose {
                let (committee, seq, recipient) = &task;
                here.committee = committee.clone();
                here.thread = Some(*seq);
                here.to = vec![recipient.clone()];
                answered = (word.is_some() || decides).then_some((task, b));
            } else if unclear {
                // First: once the word is in its thread, it is not asked
                // again whose it is.
                self.ask_whose(event, word.as_ref(), b).await?;
                here.kind = Kind::Note;
                here.to = vec![Address::Committee];
                here.meta.remove(meta::ANSWERED_BY);
            }
            if here.on_behalf_of.is_some() {
                let thread = here.thread.unwrap_or(b.seq);
                let seen = match unclear {
                    true => b.seq,
                    false => self.seen_here(event, b, &here.committee, thread).await?,
                };
                here = here.with_meta(meta::SEEN, serde_json::json!(seen));
            }
        }
        let Some(stored) = self.store_here(here, event).await? else {
            if !matches!(event.kind, Kind::Question | Kind::Request) {
                return Ok(());
            }
            let body = format!(
                "The committee {committee} of {} could not take this: it was not delivered.",
                self.config.name
            );
            return self.refuse_above(event, &committee, thread, body).await;
        };
        if self.hub.office().is_some()
            && let Err(error) = self.hub.triage_deterministic_root(&stored).await
        {
            tracing::warn!(%error, "deterministic triage on uplinked event failed");
        }
        if let Some((task, b)) = answered {
            self.resume_below(parent, event, &task, b, word.as_ref())
                .await?;
        }
        if brought.is_none() {
            // Read again after a reset, it is stored already, and where it
            // was put then is where its thread stays.
            let (key, _) = self
                .brought_to(&event.committee, thread, &committee)
                .await?;
            let b = Brought::new(committee, stored.thread.unwrap_or(stored.seq));
            self.put(&key, &b).await?;
        }
        Ok(())
    }

    /// Ask the desk here to pass `event` above on, a word that stays in the
    /// thread of `b`: it is on its docket then, and its person is told. It
    /// is said to be of `person` only when it is their own word.
    async fn ask_whose(
        &self,
        event: &Event,
        person: Option<&Address>,
        b: &Brought,
    ) -> Result<(), Pass> {
        let mut tasks = Vec::new();
        for (committee, seq, _) in b.tasks() {
            if !self.private_here(committee).await? {
                tasks.push(format!("{committee} #{seq}"));
            }
        }
        let (tasks, seq, body) = (tasks.join(", "), b.seq, &event.body);
        let simulated = event.source.clone().filter(|source| source.simulated);
        let by = match (&simulated, person) {
            (Some(_), _) => self
                .config
                .locale
                .pick("模拟聊天", "a simulated chat")
                .into(),
            (None, person) => person.unwrap_or(&event.from).to_string(),
        };
        let ask = match self.config.locale {
            Locale::Zh => format!(
                "无法确定 {by} 在上级 Senate 说的这句话是给哪个任务的，它留在线程 #{seq}，\
                 请转给对应的任务。该线程曾交给：{tasks}\n\n{body}"
            ),
            Locale::En => format!(
                "It is not clear which task this word of {by} from the Senate above is for. \
                 It stays in thread #{seq}: please pass it on. That thread was handed to: \
                 {tasks}\n\n{body}"
            ),
        };
        let from = Address::Committee;
        let mut ask = NewEvent::new(b.committee.clone(), Kind::Note, from, ask)
            .to(Address::Speaker)
            .with_id(derived(event, "uplink:whose"));
        ask.source = simulated;
        self.store_here(ask, event).await.map(drop)
    }

    /// Whose `event` above is, a word to the committee of `b` here;
    /// `entries` are all that is kept of its thread. It is for the task
    /// that asked last of what its author can have seen. When the thread
    /// was handed on to another later, it is not clear whose an answer is;
    /// any other word is for that one, unless its author says what they
    /// saw. A yes is not given to who asked something else.
    async fn whose_word(
        &self,
        event: &Event,
        b: &Brought,
        entries: &[(String, Brought)],
    ) -> Result<Whose, Pass> {
        // Read again, it stays where it was put then.
        let ids = [derived(event, "uplink:down")];
        if self.has_any(&b.committee, b.seq, &ids).await? {
            return Ok(Whose::Desk);
        }
        for task in b.tasks() {
            if self.has_any(&task.0, task.1, &ids).await? {
                return Ok(Whose::Task(task.clone(), true));
            }
        }
        // Who asked last is not known.
        if entries.iter().any(|(_, entry)| entry.unplaced) {
            return Ok(Whose::Unclear);
        }
        // It may be about what another committee asked there later.
        let question = b.question(event);
        let last = question.and_then(|q| q.at);
        let later = |other: &Brought| other.question(event).and_then(|q| q.at) > last;
        if entries.iter().any(|(_, other)| later(other)) {
            return Ok(Whose::Unclear);
        }
        // Nor is it known whether an answer is for who asked, or for whom
        // the thread was handed to since.
        if event.kind == Kind::Answer
            && question.is_some_and(|question| b.handed_since(question, event))
        {
            return Ok(Whose::Unclear);
        }
        let on = b.handed(event).filter(|handed| match question {
            Some(question) => handed.at >= question.at && seen_by_author(event).is_none(),
            None => true,
        });
        let task = match on {
            Some(on)
                if !self
                    .asks_unseen(event, b, &on.task, question.is_some())
                    .await? =>
            {
                Some(on)
            }
            _ => question,
        };
        // Some task has the thread, and it is not known to be for that one.
        Ok(match task {
            Some(link) => Whose::Task(link.task.clone(), false),
            None if b.linked.is_empty() => Whose::Desk,
            None => Whose::Unclear,
        })
    }

    /// Whether the seat that has `task` asks a person something that the
    /// author of `event` above cannot have seen: it stands there later than
    /// that, or is not there though it waits here or is still to go up.
    /// With `else_asked`, somebody else's question that they can have seen,
    /// a plain question that did not get there counts too: nobody takes one
    /// back, so its seat may still take a yes for its answer.
    async fn asks_unseen(
        &self,
        event: &Event,
        b: &Brought,
        (committee, seq, seat): &Task,
        else_asked: bool,
    ) -> Result<bool, Pass> {
        let unseen = self.unseen(event, b, committee, *seq, else_asked).await?;
        Ok(unseen.iter().any(|asked| asked.from == *seat))
    }

    /// The questions of seats in the thread `thread` here of which
    /// [`Self::asks_unseen`] speaks.
    async fn unseen(
        &self,
        event: &Event,
        b: &Brought,
        committee: &CommitteeId,
        thread: Seq,
        else_asked: bool,
    ) -> Result<Vec<Event>, Pass> {
        let waits = self.waits_here(committee, thread, Seq(u64::MAX)).await?;
        let to_go = self.to_go(committee, thread).await?;
        let mut asked = self.thread_here(committee, thread).await?;
        // The office here can park the thread on a person itself.
        asked.retain(|e| e.from != Address::Speaker && self.asks(e).is_some());
        asked.retain(|asked| {
            let of = |l: &&Linked| l.task.0 == *committee && l.asks == Some(asked.seq);
            match b.linked.iter().find(of).and_then(|link| link.at) {
                Some(at) => !can_have_seen(event, at),
                None => {
                    waits == Some(asked.seq)
                        || to_go(asked.seq)
                        || (else_asked && asked.kind == Kind::Question)
                }
            }
        });
        Ok(asked)
    }

    /// How much of the thread `thread` here the person above can have seen
    /// whose word `event` is: as theirs, from a chat platform, it answers all
    /// that thread asks them, so not what a seat asks that they do not know.
    async fn seen_here(
        &self,
        event: &Event,
        b: &Brought,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<Seq, Pass> {
        // Read first: what is asked meanwhile is not in it.
        let events = self.thread_here(committee, thread).await?;
        let last = events.last().map_or(thread, |last| last.seq);
        let unseen = self.unseen(event, b, committee, thread, b.unplaced).await?;
        let first = unseen.first().map(|first| Seq(first.seq.0 - 1));
        Ok(first.map_or(last, |before| before.min(last)))
    }

    /// Which events of the thread `thread` here are still to go up.
    async fn to_go(
        &self,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<impl Fn(Seq) -> bool + use<>, Pass> {
        let read: Option<Seq> = self.get(&format!("{CHILD_CURSOR}{committee}")).await?;
        let late = format!("{LATE_HERE}{committee}:{thread}");
        let late: Option<Late> = self.get(&late).await?;
        Ok(move |seq| read < Some(seq) || late.is_some_and(|late| late.from <= seq))
    }

    /// Whether the thread `thread` here has an event with one of `ids`.
    async fn has_any(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        ids: &[EventId],
    ) -> Result<bool, Pass> {
        let events = self.thread_here(committee, thread).await?;
        Ok(events.iter().any(|event| ids.contains(&event.id)))
    }

    async fn thread_here(&self, committee: &CommitteeId, thread: Seq) -> Result<Vec<Event>, Pass> {
        let events = self.hub.thread(committee, thread).await;
        events.map_err(|e| Pass::Failed(format!("reading the thread {thread} here: {e}")))
    }

    /// The person that `event` here asks something, and what: a seat parks
    /// the thread on them, or puts a plain question to them.
    fn asks(&self, event: &Event) -> Option<(Name, Option<String>)> {
        if event.kind == Kind::Question {
            let [to] = event.to.as_slice() else {
                return None;
            };
            if !self.hub.roster_now().is_person_address(to) {
                return None;
            }
            return Some((to.as_senator()?.name().clone(), Some(event.body.clone())));
        }
        let status = StatusPayload::of(event)?;
        let parks = status.takeover.is_none() && status.state == StatusState::Suspended;
        let person = status.escalated_to.filter(|_| parks)?;
        Some((person, status.reason))
    }

    /// Append `here`, what `event` above becomes in this log, and what is
    /// stored. `None` when this log refuses it for what it is: that would
    /// be so each time, and what comes after it is not kept waiting.
    async fn store_here(&self, here: NewEvent, event: &Event) -> Result<Option<Event>, Pass> {
        let (committee, id) = (here.committee.clone(), here.id.clone());
        let why = match self.hub.append(here).await {
            Ok(stored) => return Ok(Some(stored.event)),
            Err(e @ (HubError::Rejected(_) | HubError::Unresolved(_) | HubError::NotFound(_))) => e,
            Err(e) => return Err(Pass::Failed(format!("bringing {} down: {e}", event.id))),
        };
        // It may be here from before, in other words (an earlier version's).
        if let Some(stored) = self
            .find_here(&committee, Seq::ZERO, |e| e.id == id)
            .await?
        {
            return Ok(Some(stored));
        }
        tracing::warn!(id = %event.id, %committee, "what came down is refused here and passed over: {why}");
        Ok(None)
    }

    /// The first event on `committee` here after `after` that is `wanted`.
    async fn find_here(
        &self,
        committee: &CommitteeId,
        mut after: Seq,
        mut wanted: impl FnMut(&Event) -> bool,
    ) -> Result<Option<Event>, Pass> {
        loop {
            let page = self
                .hub
                .read(committee, after, PAGE)
                .await
                .map_err(|e| Pass::Failed(format!("reading {committee}: {e}")))?;
            let Some(last) = page.last() else {
                return Ok(None);
            };
            after = last.seq;
            if let Some(found) = page.into_iter().find(&mut wanted) {
                return Ok(Some(found));
            }
        }
    }

    /// The status that parks the thread `thread` on `committee` here on a
    /// person, as of the event `upto`: an escalation is in force.
    async fn waits_here(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        upto: Seq,
    ) -> Result<Option<Seq>, Pass> {
        let events = self.thread_here(committee, thread).await?;
        let mut board = TaskBoard::new(self.hub.roster_now().people());
        for event in events.iter().filter(|e| e.seq <= upto) {
            board.observe(event);
        }
        Ok(board
            .get(thread)
            .and_then(|t| Some(t.escalation.as_ref()?.seq)))
    }

    /// Our own `event` above in the thread `thread` there: when it asks a
    /// person something, note where that stands. One that parks the thread
    /// on them is a wait in force there from then on, also when that Senate
    /// put it to its Speaker instead. Noted when it is read, so that a reply
    /// that was lost makes no difference; one that is over here meanwhile is
    /// still to be ended there.
    async fn note_question(&self, event: &Event, thread: Seq) -> Result<(), Pass> {
        let named = |status: StatusPayload| {
            let first = || Redirected::of(event)?.escalated_to;
            status.escalated_to.or_else(first)
        };
        let asked = StatusPayload::of(event).and_then(named);
        if asked.is_none() && !event.meta.contains_key(meta::RELAY_ASKED_PERSON) {
            return Ok(());
        }
        let Address::Child {
            committee: desk, ..
        } = &event.from
        else {
            return Ok(());
        };
        let (key, brought) = self.brought_to(&event.committee, thread, desk).await?;
        let Some(mut brought) = brought else {
            return Ok(());
        };
        // Mostly the first of those that were not read there yet.
        let mut asks: Vec<&Linked> = brought.linked.iter().collect();
        asks.sort_by_key(|link| link.at.is_some());
        let mut found = None;
        for link in asks {
            let asked = self.asked_as(link).await?;
            if let Some(wait) = asked.filter(|asked| is_sent_as(asked, event)) {
                found = Some((link.standing_as(event), wait));
                break;
            }
        }
        let Some((link, wait)) = found else {
            return Ok(());
        };
        brought.link(link);
        self.put(&key, &brought).await?;
        let Some(asked) = asked else {
            return Ok(());
        };
        let committee = wait.committee.clone();
        let pending = Escalated {
            above: event.committee.clone(),
            thread,
            desk: desk.clone(),
            seq: wait.seq,
            at: event.seq,
            asked,
            resolve: derived(&wait, "uplink:resolve"),
        };
        // Nothing on it may be read here again, so this is said right away.
        if self.takes_none_of(&committee, &pending).await? {
            return self.leave_wait(&pending).await;
        }
        let root = wait.thread.unwrap_or(wait.seq);
        let after = self
            .find_here(&committee, wait.seq, |e| e.thread == Some(root))
            .await?;
        if let Some(next) = after
            && self
                .waits_here(&committee, root, Seq(u64::MAX))
                .await?
                .is_none()
        {
            let key = format!("{LATE_HERE}{committee}:{root}");
            let late: Option<Late> = self.get(&key).await?;
            let from = late.map_or(next.seq, |late| late.from.min(next.seq));
            let since = late.map_or_else(chrono::Utc::now, |late| late.since);
            self.put(&key, &Late { from, since }).await?;
        }
        self.put(&format!("{ESCALATED}{committee}:{root}"), &pending)
            .await
    }

    /// `asked` of the Senate above about `committee` there; the inner error
    /// when that Senate itself says no ([`refused`]). Nothing is asked
    /// about a committee that could not be read in this pass.
    async fn ask<T>(
        &self,
        committee: &CommitteeId,
        asked: impl Future<Output = Result<T, ApiClientError>>,
    ) -> Result<Result<T, ApiClientError>, Pass> {
        if self.unread.contains(committee) {
            return Err(Pass::Unread(committee.clone()));
        }
        match tokio::time::timeout(TIMEOUT, asked).await {
            Err(_) => Err(Pass::Slow("timed out".into())),
            Ok(Err(e)) if !refused(&e) => match lost_or_failed(&e) {
                lost @ Pass::Lost(_) => Err(lost),
                _ => Err(Pass::Later(e.to_string())),
            },
            Ok(answer) => Ok(answer),
        }
    }

    /// Append `up` above; the inner error when it was refused.
    async fn send_up(&self, up: &NewEvent) -> Result<Result<(), Why>, Pass> {
        let answer = self.ask(&up.committee, self.above.append(up)).await?;
        self.clear.store(true, Ordering::Relaxed);
        let Err(e) = answer else {
            return Ok(Ok(()));
        };
        tracing::warn!(id = %up.id, committee = %up.committee, "the Senate above does not take this: {e}");
        let why = match e.status() {
            Some(413) => Why::TooLarge,
            _ => Why::Refused,
        };
        Ok(Err(why))
    }

    /// Say above that the thread no longer waits on a person: the child's
    /// own withdrawal of the escalation it passed up. Its id is the
    /// escalation's, so it is stored there once.
    async fn withdraw_above(
        &self,
        pending: &Escalated,
        by: &Locator,
        reason: Option<String>,
    ) -> Result<(), Pass> {
        let me = Address::child(self.config.name.clone(), pending.desk.clone());
        let (board, asked) = self
            .question_above(&pending.above, pending.thread, pending.at)
            .await?;
        if let Some(there) = board.get(pending.thread) {
            let over = match asked.stands {
                Some(_) => false,
                // It would end the wait of another task on that thread, asked
                // for in the name of the same desk since.
                None if there.escalation.is_some() || there.waiting.is_some() => true,
                // It was answered. That the work goes on is news only from a
                // desk whose task it is, and only until it is done.
                None => !there.to.contains(&me) || there.awaiting_acceptance,
            };
            if there.state == StatusState::Archived || over {
                return Ok(());
            }
        }
        let mut status = StatusPayload::new(StatusState::Processing);
        status.withdraw = true;
        status.reason = reason;
        let up = NewEvent::new(pending.above.clone(), Kind::Status, me, "")
            .in_thread(pending.thread)
            .with_id(pending.resolve.clone())
            .with_meta(meta::STATUS, status.value())
            .with_meta(meta::ANSWERED_BY, serde_json::Value::String(by.to_string()));
        if self.send_up(&up).await? == Err(Why::Refused) {
            // Not a status then (a child that changed its name may write
            // none in its old threads): whoever was asked can read it.
            let id = EventId::derived(0, &format!("uplink:resolve-note:{}", pending.resolve));
            let body = self
                .config
                .locale
                .pick("不再等待答复。", "No longer waiting for an answer.");
            let mut note = up.with_id(id);
            note.kind = Kind::Note;
            note.body = body.to_owned();
            note.meta.remove(meta::STATUS);
            self.send_up(&note).await?.ok();
        }
        Ok(())
    }

    /// The person asked above has spoken, or whoever their question was put
    /// to there (`event`, now delivered to the seat in its thread `seq` on
    /// `committee` here; `person`, when it is one's own word): the wait they
    /// were asked about is over. It is ended here when the word did not do
    /// that by itself (it carries no platform source, or the person asked
    /// above is not the one named here); that it is over is then said
    /// above like any other end. Somebody else's word, one said before the
    /// escalation got there, or one about an earlier wait than the thread
    /// is parked by now, is delivered and changes nothing; `b` says where
    /// the waits stand.
    async fn resume_below(
        &self,
        parent: &SenatePath,
        event: &Event,
        (committee, seq, _): &Task,
        b: &Brought,
        person: Option<&Address>,
    ) -> Result<(), Pass> {
        let waits = self.waits_here(committee, *seq, Seq(u64::MAX)).await?;
        let of = |l: &&Linked| l.task.0 == *committee && l.asks == waits;
        let mut waits = b.linked.iter().filter(|_| waits.is_some()).filter(of);
        let Some(wait) = waits.find(|wait| wait.is_question_seen_in(event)) else {
            return Ok(());
        };
        if !self.ends(event, person, wait).await? {
            return Ok(());
        }
        let mut status = StatusPayload::new(StatusState::Processing);
        status.withdraw = true;
        self.status_below(
            parent,
            event,
            committee,
            *seq,
            &status,
            "uplink:down-resume",
        )
        .await
    }

    /// A `status` here in the thread `seq` on `committee`, written for the
    /// event above it follows from: `from: committee`, which the task fold
    /// lets withdraw an escalation, and which carries where it started so
    /// it is never sent back up.
    async fn status_below(
        &self,
        parent: &SenatePath,
        event: &Event,
        committee: &CommitteeId,
        seq: Seq,
        status: &StatusPayload,
        what: &str,
    ) -> Result<(), Pass> {
        let origin = Origin {
            locator: Locator::at(
                parent.clone().absolute(),
                event.committee.clone(),
                event.from.clone(),
            ),
            thread: event.thread.unwrap_or(event.seq),
        };
        let here = NewEvent::new(
            committee.clone(),
            Kind::Status,
            Address::Committee,
            status.reason.as_deref().unwrap_or_default(),
        )
        .in_thread(seq)
        .with_id(derived(event, what))
        .with_meta(meta::STATUS, status.value())
        .with_meta(meta::ORIGIN, origin.value())
        .with_meta(
            meta::ANSWERED_BY,
            serde_json::Value::String(origin.locator.to_string()),
        );
        self.store_here(here, event).await?;
        Ok(())
    }

    /// A person's `status` above in a thread that was brought down and
    /// waits on a person here: archived there, it is archived here (their
    /// refusal, or their closing it); in progress again by the person who
    /// was asked, the escalation here is withdrawn. The same goes for
    /// whoever the question was put to there instead. Anything else a status
    /// above says (progress, a takeover, somebody presiding) stays above.
    async fn bring_status_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        thread: Seq,
        above: &Above,
    ) -> Result<(), Pass> {
        let Some(status) = StatusPayload::of(event) else {
            return Ok(());
        };
        if status.takeover.is_some()
            || status.escalated_to.is_some()
            || !matches!(
                status.state,
                StatusState::Processing | StatusState::Archived
            )
        {
            return Ok(());
        }
        let person = above.word_of(event);
        if person.is_none() {
            let entries = self.brought(&event.committee, thread).await?;
            if !self.decides(event, &entries).await? {
                return Ok(());
            }
        }
        let entries = self.placed(&event.committee, thread).await?;
        let mut here = StatusPayload::new(status.state);
        here.reason = status.reason;
        if status.state == StatusState::Archived {
            // Read again after a reset, it can have been opened since, and
            // handed to a task that was not there yet.
            match self.closed_above(&event.committee, thread).await {
                Ok(since) if since.is_none_or(|since| event.seq < since) => return Ok(()),
                Err(unread) if !self.gives_up(&unread) => return Err(unread),
                _ => {}
            }
            for task in entries.iter().flat_map(|(_, brought)| brought.tasks()) {
                self.close_below(parent, event, task, &here).await?;
            }
            return Ok(());
        }
        // It ends the last wait there, not what was asked in a note, and
        // whether or not it still waits: read again, it is about the same.
        let waits = entries.iter().flat_map(|(_, brought)| &brought.linked);
        let waits = waits.filter(|l| l.asked.is_none() && l.is_question_seen_in(event));
        let Some(question) = waits.max_by_key(|wait| wait.at) else {
            return Ok(());
        };
        let (committee, seq, _) = &question.task;
        if self.apart(committee).await?.is_some() {
            return Ok(());
        }
        let (_, in_force) = self.asked_in(question).await?;
        if !self.ends(event, person.as_ref(), question).await? {
            return Ok(());
        }
        // It ends the wait it was about, not a later one.
        let waits = self.waits_here(committee, *seq, Seq(u64::MAX)).await?;
        if waits.is_none() || waits == question.asks {
            here.withdraw = true;
            self.status_below(parent, event, committee, *seq, &here, "uplink:down")
                .await?;
        }
        if in_force {
            // Over above by the status itself: nothing to say back.
            self.drop_key(&format!("{ESCALATED}{committee}:{seq}"))
                .await?;
        }
        Ok(())
    }

    /// Whether `event` above answers `question`: it is the word of the
    /// person asked (`person`, when it is one's own), or it ended the wait
    /// there, by whoever that Senate had put it to.
    async fn ends(
        &self,
        event: &Event,
        person: Option<&Address>,
        question: &Linked,
    ) -> Result<bool, Pass> {
        let (Some(asked), in_force) = self.asked_in(question).await? else {
            return Ok(false);
        };
        if person.and_then(Address::as_senator).map(SenatorName::name) == Some(&asked) {
            return Ok(true);
        }
        let (Some(at), Some(thread), true) = (question.at, event.thread, in_force) else {
            return Ok(false);
        };
        let (_, asked) = self.question_above(&event.committee, thread, at).await?;
        Ok(asked.over == Some(event.seq))
    }

    /// Whether `event` above, which is nobody's own word, answers a question
    /// of this Senate in its thread: `entries` are all that is kept of that.
    /// Read again, it does when a task here has what became of it.
    async fn decides(&self, event: &Event, entries: &[(String, Brought)]) -> Result<bool, Pass> {
        for (committee, seq, _) in entries.iter().flat_map(|(_, entry)| entry.tasks()) {
            let what = ["uplink:down", &format!("uplink:down:{seq}")];
            let ids = what.map(|what| derived(event, what));
            if self.has_any(committee, *seq, &ids).await? {
                return Ok(true);
            }
        }
        for question in entries.iter().flat_map(|(_, entry)| &entry.linked) {
            if question.is_question_seen_in(event) && self.ends(event, None, question).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whom `question` asks, and whether that is a wait in force above. One
    /// that got there as a note is none.
    async fn asked_in(&self, question: &Linked) -> Result<(Option<Name>, bool), Pass> {
        let (committee, seq, _) = &question.task;
        let pending = self.get(&format!("{ESCALATED}{committee}:{seq}")).await?;
        let pending = pending.filter(|p: &Escalated| Some(p.at) == question.at);
        let in_force = pending.is_some();
        let asked = pending.map(|p| p.asked).or(question.asked.clone());
        Ok((asked, in_force))
    }

    /// `event`, a person's closing of its thread above, closes `task` here.
    async fn close_below(
        &self,
        parent: &SenatePath,
        event: &Event,
        (committee, seq, _): &Task,
        closed: &StatusPayload,
    ) -> Result<(), Pass> {
        if self.apart(committee).await?.is_some() {
            return Ok(());
        }
        // Several tasks can be on one committee, and an earlier version
        // closed the one it knew under an id of its own.
        let what = format!("uplink:down:{seq}");
        let ids = [derived(event, &what), derived(event, "uplink:down")];
        if !self.has_any(committee, *seq, &ids).await? {
            self.status_below(parent, event, committee, *seq, closed, &what)
                .await?;
        }
        let key = format!("{ESCALATED}{committee}:{seq}");
        let pending = self.get::<Escalated>(&key).await?;
        if pending.is_some_and(|pending| pending.is_answered_by(event)) {
            // Over above by the status itself: nothing to say back.
            self.drop_key(&key).await?;
        }
        Ok(())
    }

    /// The first event of the thread `thread` above that is `wanted`, read
    /// again from its root on, `limit` events a page. `None` only when all
    /// of it was read: what cannot be read proves nothing.
    async fn find_above(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        limit: usize,
        mut wanted: impl FnMut(&Event) -> bool,
    ) -> Result<Option<Event>, Pass> {
        let mut after = Seq(thread.0.saturating_sub(1));
        loop {
            let page = self.above.events(committee, after, Some(limit));
            let page = match self.ask(committee, page).await? {
                Ok(page) => page,
                // That log ends before it.
                Err(e) if e.is_cursor_ahead() => return Ok(None),
                Err(e) => return Err(Pass::Later(e.to_string())),
            };
            let (events, last) = decoded(page.events, after);
            let mut of_it = events
                .into_iter()
                .filter(|e| e.thread.unwrap_or(e.seq) == thread);
            if let Some(found) = of_it.find(&mut wanted) {
                return Ok(Some(found));
            }
            if limit == 1 || !page.has_more {
                return Ok(None);
            }
            if last <= after {
                return Err(Pass::Later("a page there does not go on".into()));
            }
            after = last;
        }
    }

    /// Since when the thread `thread` above is closed, if it is: a status of
    /// this Senate would open it again.
    async fn closed_above(
        &self,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<Option<Seq>, Pass> {
        let (board, _) = self.question_above(committee, thread, Seq::ZERO).await?;
        let closed = board.get(thread);
        let closed = closed.filter(|t| t.state == StatusState::Archived);
        Ok(closed.map(|t| t.since))
    }

    /// The thread `thread` above, as it is now, and what became of the
    /// question of this Senate that was asked there at `at`.
    async fn question_above(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        at: Seq,
    ) -> Result<(TaskBoard, Asked), Pass> {
        let people = self.known.as_ref().map(|above| above.people.clone());
        let mut board = TaskBoard::new(people.unwrap_or_default());
        let mut asked = Asked::default();
        let fold = |event: &Event| {
            board.observe(event);
            asked.follow(at, event, board.get(thread));
            false
        };
        self.find_above(committee, thread, PAGE, fold).await?;
        Ok((board, asked))
    }

    /// The root of the thread `thread` above, when `root` here came from
    /// that thread. After that log was reset or set back, another one can
    /// have its number.
    async fn asked_above(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        root: &Event,
    ) -> Result<Option<Event>, Pass> {
        let same = |event: &Event| derived(event, "uplink:down") == root.id;
        let there = self
            .find_above(committee, thread, 1, |e| e.seq == thread)
            .await?;
        if there.as_ref().is_some_and(same) {
            return Ok(there);
        }
        // One can come down from its middle.
        let found = self.find_above(committee, thread, PAGE, same).await?;
        Ok(found.map(|found| there.unwrap_or(found)))
    }

    /// Whom the Senate above may be asked for `person`, a person here, in
    /// the order tried: the same handle when it has that person; whoever
    /// asked the thread there, `root`; this Senate's owner there. Only people of
    /// the Senate above; none when it has none of them.
    fn people_to_ask(&self, root: &Event, origin: &Origin, person: &Name) -> Vec<Name> {
        let Some(above) = &self.known else {
            return Vec::new();
        };
        let mut found: Vec<Name> = Vec::new();
        let mut add = |name: &Name| {
            if above.is_person(name) && !found.contains(name) {
                found.push(name.clone());
            }
        };
        add(person);
        let askers = [root.on_behalf_of.as_ref(), Some(&root.from)]
            .into_iter()
            .flatten()
            .chain([origin.locator.address()]);
        for asker in askers {
            if let Some(senator) = asker.as_senator() {
                add(senator.name());
            }
        }
        add(self.config.speaker.name());
        add(&above.person);
        found
    }

    /// A seat here parked a thread from above on `person`: the structured
    /// `status` that says so there, for each person the Senate above may
    /// be asked for, in the order tried (it refuses one that is not theirs
    /// to be asked).
    fn escalations(
        &self,
        event: &Event,
        people: Vec<Name>,
        reason: Option<&str>,
        legacy: &NewEvent,
    ) -> Vec<NewEvent> {
        let text = reason
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| self.config.locale.pick("请回复。", "Please reply."));
        let status = |asked: Name| {
            let mut status = StatusPayload::new(StatusState::Suspended);
            status.escalated_to = Some(asked);
            status.reason = Some(text.to_owned());
            let mut up = NewEvent::new(
                legacy.committee.clone(),
                Kind::Status,
                legacy.from.clone(),
                text,
            )
            .with_id(derived(event, "uplink:escalate"))
            .with_meta(meta::STATUS, status.value());
            up.thread = legacy.thread;
            for key in [meta::ANSWERED_BY, meta::ACTED_BY] {
                if let Some(value) = legacy.meta.get(key) {
                    up = up.with_meta(key, value.clone());
                }
            }
            up
        };
        people.into_iter().map(status).collect()
    }

    /// Tell whoever wrote `event` here that it was not delivered above, in
    /// words of this Senate: its seat; for the desk, the worker that acted
    /// or the seat it spoke for; else the desk, as a new item.
    async fn not_delivered(&self, event: &Event, why: Why) -> Result<(), Pass> {
        let said = |key: &str| event.meta.get(key).and_then(|v| v.as_str());
        let author = match &event.from {
            Address::Senator(_) => Some(event.from.clone()),
            _ => said(meta::ACTED_BY)
                .and_then(|name| name.parse::<Name>().ok())
                .map(|name| Address::senior(&name))
                .or_else(|| {
                    let seat: Locator = said(meta::ANSWERED_BY)?.parse().ok()?;
                    let here = seat.senate() == Some(&self.here())
                        && seat.committee() == Some(&event.committee);
                    (here && seat.address().as_senator().is_some()).then(|| seat.address().clone())
                }),
        };
        let note = NewEvent::new(
            event.committee.clone(),
            Kind::Note,
            Address::Committee,
            why.told(event.seq, self.config.locale),
        )
        .with_id(derived(event, "uplink:not-delivered"));
        let thread = event.thread.unwrap_or(event.seq);
        if let Some(author) = author
            && let told = note.clone().to(author).in_thread(thread)
            && self.store_here(told, event).await?.is_some()
        {
            return Ok(());
        }
        self.store_here(note.to(Address::Speaker), event)
            .await
            .map(drop)
    }

    /// An event here in a thread whose escalation is in force above: when
    /// the thread no longer waits on a person here (they answered here,
    /// the seat took it back, it was closed), or it takes no part any more,
    /// say so above, once.
    async fn settle_escalation(&self, event: &Event, thread: Seq) -> Result<(), Pass> {
        let key = format!("{ESCALATED}{}:{thread}", event.committee);
        let Some(pending) = self.get::<Escalated>(&key).await? else {
            return Ok(());
        };
        if self.takes_none_of(&event.committee, &pending).await? {
            let left = self.leave_wait(&pending).await;
            if !matches!(&left, Err(unclear) if !self.gives_up(unclear)) {
                self.drop_key(&key).await?;
            }
            return left;
        }
        if event.seq <= pending.seq
            || self
                .waits_here(&event.committee, thread, event.seq)
                .await?
                .is_some()
        {
            return Ok(());
        }
        let mut by = self.author(event).await?;
        // The person's word above, brought to the seat that waited.
        if event.from == Address::Committee
            && let Some(wait) = self
                .hub
                .get(&event.committee, pending.seq)
                .await
                .map_err(|e| Pass::Failed(e.to_string()))?
        {
            by = Locator::at(self.here(), wait.committee, wait.from);
        }
        let closed = StatusPayload::of(event).is_some_and(|s| s.state == StatusState::Archived);
        // Closed by the Senate above itself (its person's `archived`,
        // brought down): it knows, and a withdrawal would open it again.
        let from_above = Origin::of(event)
            .and_then(|origin| origin.locator.senate().cloned())
            .is_some_and(|senate| !self.here().ends_with(&senate));
        if closed && from_above {
            return self.drop_key(&key).await;
        }
        let reason = closed.then(|| {
            self.config
                .locale
                .pick(
                    "该线程已在下级 Senate 关闭。",
                    "Closed in the child Senate.",
                )
                .to_owned()
        });
        self.withdraw_above(&pending, &by, reason).await?;
        self.drop_key(&key).await
    }

    async fn archived_here(&self, committee: &CommitteeId) -> Result<bool, Pass> {
        let (_, archived) = self
            .hub
            .committees_by_archive()
            .await
            .map_err(|e| Pass::Failed(format!("listing the committees here: {e}")))?;
        Ok(archived.contains(committee))
    }

    /// Why `committee` takes no part in what passes between the two Senates,
    /// when it takes none: it is private here, as a private one above takes
    /// none, or nobody named it.
    async fn apart(&self, committee: &CommitteeId) -> Result<Option<Why>, Pass> {
        if self.private_here(committee).await? {
            return Ok(Some(Why::Private));
        }
        let named = self.named_since(committee).await?;
        Ok(named.is_none().then_some(Why::NotShared))
    }

    /// The last seq on `committee` from before the person named it.
    async fn named_since(&self, committee: &CommitteeId) -> Result<Option<Seq>, Pass> {
        let named = self.sharing.since(committee).await;
        named.map_err(|e| Pass::Failed(format!("reading whether {committee} is shared: {e}")))
    }

    /// Why `event` stays here, though its committee takes part by now: it
    /// was written when that took none.
    async fn said_apart(&self, event: &Event) -> Result<Option<Why>, Pass> {
        if self.written_in_private(event).await? {
            return Ok(Some(Why::Private));
        }
        let named = self.named_since(&event.committee).await?;
        let before = named.is_none_or(|last| event.seq <= last);
        Ok(before.then_some(Why::NotShared))
    }

    async fn private_here(&self, committee: &CommitteeId) -> Result<bool, Pass> {
        self.hub
            .is_committee_private(committee)
            .await
            .map_err(|e| Pass::Failed(format!("reading who may read {committee}: {e}")))
    }

    /// Whether the committee of `event` was private when it was written,
    /// public as it may be now.
    async fn written_in_private(&self, event: &Event) -> Result<bool, Pass> {
        let mut all = self.privacy.lock().await;
        let known = all.entry(event.committee.clone()).or_default();
        if known.read < event.seq {
            let mut new = Vec::new();
            let until = |e: &Event| {
                if let Some(change) = CommitteeVisibility::of(e) {
                    new.push((e.seq, change.private));
                }
                e.seq >= event.seq
            };
            self.find_here(&event.committee, known.read, until).await?;
            known.changes.append(&mut new);
            known.read = event.seq;
        }
        let mut changes = known.changes.iter().rev();
        let before = changes.find(|(seq, _)| *seq < event.seq);
        Ok(before.is_some_and(|(_, private)| *private))
    }

    /// What waits on a person above for a committee that takes no part any
    /// more is to be taken back there ([`Self::settle_escalation`]): its
    /// thread here is late from the event on that asked.
    async fn leave(&self) -> Result<(), Pass> {
        let waits = self
            .hub
            .checkpoints(ESCALATED)
            .await
            .map_err(|e| Pass::Failed(format!("reading {ESCALATED}*: {e}")))?;
        for (key, wait) in waits {
            let late = key.replacen(ESCALATED, LATE_HERE, 1);
            let (Some((_, committee, _)), Ok(wait)) = (place(&late), serde_json::from_value(wait))
            else {
                continue;
            };
            if self.takes_none_of(&committee, &wait).await?
                && self.get::<Late>(&late).await?.is_none()
            {
                let (from, since) = (wait.seq, chrono::Utc::now());
                self.put(&late, &Late { from, since }).await?;
            }
        }
        Ok(())
    }

    /// Whether an answer above to `wait`, which `committee` here waits for,
    /// would reach nobody: that takes no part any more, or the desk that
    /// passed it up does not.
    async fn takes_none_of(&self, committee: &CommitteeId, wait: &Escalated) -> Result<bool, Pass> {
        let apart = match self.apart(committee).await? {
            None => self.apart(&wait.desk).await?,
            apart => apart,
        };
        Ok(apart.is_some())
    }

    /// Take `wait` back above. Said by the desk, as it was asked: not by who
    /// sits here, nor where.
    async fn leave_wait(&self, wait: &Escalated) -> Result<(), Pass> {
        let by = Locator::at(self.here(), wait.desk.clone(), Address::Speaker);
        self.withdraw_above(wait, &by, None).await
    }

    /// Tell the asker above that `committee` here is archived.
    async fn refuse_archived(
        &self,
        event: &Event,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<(), Pass> {
        let name = &self.config.name;
        let body = format!(
            "The committee {committee} of {name} is archived and takes no new threads: \
             this was not delivered. Its Speaker can unarchive it (`senate committees unarchive {committee}`)."
        );
        self.refuse_above(event, committee, thread, body).await
    }

    /// Say `body` to who wrote `event` above, in its thread, from
    /// `committee` here.
    async fn refuse_above(
        &self,
        event: &Event,
        committee: &CommitteeId,
        thread: Seq,
        body: String,
    ) -> Result<(), Pass> {
        let up = NewEvent::new(
            event.committee.clone(),
            Kind::Note,
            Address::child(self.config.name.clone(), committee.clone()),
            body,
        )
        .to(event.from.clone())
        .in_thread(thread)
        .with_id(derived(event, "uplink:archived"));
        // Refused: it will be refused again, and nobody waits for it here.
        self.send_up(&up).await.map(drop)
    }

    /// The seat of this Senate on `committee` that `intended` names, if it
    /// names one.
    fn seat_of(&self, intended: &Locator, committee: &CommitteeId) -> Option<SenatorName> {
        let here = intended.senate().is_some_and(|s| self.here().ends_with(s));
        match intended.address() {
            Address::Senator(seat) if here && intended.committee() == Some(committee) => {
                Some(seat.clone())
            }
            _ => None,
        }
    }

    /// The seat the root `seq` on `committee` here was brought to, when it
    /// was brought to one rather than to the desk.
    async fn seat_of_root(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<Option<SenatorName>, Pass> {
        let root = self
            .hub
            .get(committee, seq)
            .await
            .map_err(|e| Pass::Failed(format!("reading the root {seq} here: {e}")))?;
        Ok(root.and_then(|r| match r.to.as_slice() {
            [Address::Senator(seat)] => Some(seat.clone()),
            _ => None,
        }))
    }

    /// Whether `seat` is connected on `committee` here now.
    async fn online_here(&self, committee: &CommitteeId, seat: &SenatorName) -> Result<bool, Pass> {
        let page = self
            .hub
            .presence(committee)
            .await
            .map_err(|e| Pass::Failed(format!("reading the presence on {committee}: {e}")))?;
        Ok(page
            .agents
            .iter()
            .any(|p| &p.agent == seat && p.state == PresenceState::Online))
    }

    /// An answer above in a root the desk forwarded up: into the asker's
    /// thread here.
    async fn relay_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        origin: &Origin,
    ) -> Result<(), Pass> {
        let Some(committee) = origin.locator.committee().cloned() else {
            return Ok(());
        };
        let answered_by = Locator::at(
            parent.clone().absolute(),
            event.committee.clone(),
            event.from.clone(),
        );
        let mut here = NewEvent::new(committee, Kind::Answer, Address::Speaker, &event.body)
            .to(origin.locator.address().clone())
            .in_thread(origin.thread)
            .with_id(derived(event, "uplink:relay-down"))
            .with_meta(
                meta::ANSWERED_BY,
                serde_json::Value::String(answered_by.to_string()),
            );
        here.refs = event.refs.clone();
        self.store_here(here, event).await?;
        Ok(())
    }

    /// What is new here, to the end of every log. What a late thread says is
    /// covered by its entry, which is written before the cursor moves.
    async fn scan(&mut self) -> Result<(), Pass> {
        let late = self.late(LATE_HERE).await?;
        let mut late: HashSet<String> = late.into_iter().map(|l| l.0).collect();
        let committees = self
            .hub
            .committees()
            .await
            .map_err(|e| Pass::Failed(e.to_string()))?;
        for committee in committees {
            let key = format!("{CHILD_CURSOR}{committee}");
            let mut cursor: Seq = self.get(&key).await?.unwrap_or(Seq::ZERO);
            loop {
                let events = self
                    .hub
                    .read(&committee, cursor, PAGE)
                    .await
                    .map_err(|e| Pass::Failed(e.to_string()))?;
                let full = events.len() == PAGE;
                for event in events {
                    let thread = event.thread.unwrap_or(event.seq);
                    let at = format!("{LATE_HERE}{committee}:{thread}");
                    if !late.contains(&at) && !self.attempt(&at, None, &event, None).await? {
                        late.insert(at);
                    }
                    cursor = cursor.max(event.seq);
                    self.put(&key, &cursor).await?;
                    if self.unclear >= UNCLEAR {
                        return Ok(());
                    }
                }
                if !full {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Link the task `seq` on the committee of `event` here, which `seat`
    /// has, to the thread above that `incoming` came from. With `asks`,
    /// `event` asks a person there, and that thread was just read: it is
    /// linked also when nothing is kept about it. Otherwise only to a
    /// thread known to be the one that came down as `incoming`: old log
    /// epochs and unrelated roots cannot redirect a reply.
    async fn link(
        &self,
        incoming: &Event,
        event: &Event,
        seq: Seq,
        seat: &Address,
        asks: bool,
    ) -> Result<(), Pass> {
        let Some(origin) = Origin::of(incoming).filter(|_| incoming.from == Address::Committee)
        else {
            return Ok(());
        };
        let Some(above) = origin.locator.committee() else {
            return Ok(());
        };
        let (key, brought) = self
            .brought_to(above, origin.thread, &incoming.committee)
            .await?;
        let mut brought = match brought {
            Some(brought) if asks || brought.seq == incoming.seq => brought,
            None if asks => Brought::new(incoming.committee.clone(), incoming.seq),
            _ => return Ok(()),
        };
        let task = (event.committee.clone(), seq, seat.clone());
        let read = match asks {
            true => None,
            false => self.get(&format!("{CURSOR}{above}")).await?,
        };
        brought.link(Linked {
            task,
            asks: asks.then_some(event.seq),
            at: read,
            asked: None,
        });
        self.put(&key, &brought).await
    }

    /// One event here: an answer in a thread that came from above goes up,
    /// as does a seat parking that thread on a person, and the end of that.
    async fn on_here(&self, event: &Event) -> Result<(), Pass> {
        let ended = match event.thread {
            Some(thread) => self.settle_escalation(event, thread).await,
            None => Ok(()),
        };
        match ended {
            Err(unclear) if self.gives_up(&unclear) => {
                tracing::warn!(id = %event.id, "the end of a wait is given up above");
            }
            ended => ended?,
        }
        let archived = self.archived_notice(event).await?;
        let notice = archived.as_ref().unwrap_or(event);
        let roster = self.hub.roster_now();
        let approval = notice
            .meta
            .get(meta::APPROVAL_WAIT)
            .filter(|_| notice.is_hosted_approval(&roster.people()));
        match self.say(event, archived.as_ref(), approval).await {
            Err(unclear) if self.gives_up(&unclear) => match approval {
                // Nobody's message: it is answered here.
                Some(_) => Ok(()),
                None => self.not_delivered(event, Why::Unclear).await,
            },
            said => said,
        }
    }

    /// Whether what came to `pass` is given up: it was the last try, and
    /// the Senate above was asked.
    fn gives_up(&self, pass: &Pass) -> bool {
        self.last_try
            && match pass {
                Pass::Later(_) | Pass::Slow(_) | Pass::Lost(_) => true,
                Pass::Unread(committee) => self.failed_now(committee),
                Pass::Failed(_) => false,
            }
    }

    /// The notice of a hosted session's permission prompt that `event`
    /// archives.
    async fn archived_notice(&self, event: &Event) -> Result<Option<Event>, Pass> {
        // An archive names the notice by seq and stable ID. Follow the notice's
        // original link even if this worker has since started another task.
        if let Some(id) = event
            .meta
            .get(meta::HOSTED_APPROVAL)
            .and_then(|v| v.as_str())
            && let Some(seq) = event.thread
            && StatusPayload::of(event).is_some_and(|s| s.state == StatusState::Archived)
        {
            let notice = self.hub.get(&event.committee, seq).await;
            let notice = notice.map_err(|e| Pass::Failed(e.to_string()))?;
            return Ok(notice.filter(|notice| {
                notice.id.to_string() == id
                    && (notice.from == event.from || event.from == Address::Speaker)
            }));
        }
        Ok(None)
    }

    /// Say above what `event` here has to say there, if anything. With
    /// `approval` that is about a permission prompt, whose end is `event`
    /// when it archives the notice, `archived`.
    async fn say(
        &self,
        event: &Event,
        archived: Option<&Event>,
        approval: Option<&serde_json::Value>,
    ) -> Result<(), Pass> {
        let Some(parent) = self.parent() else {
            return Ok(());
        };
        let mut apart = self.apart(&event.committee).await?;
        if apart.is_none()
            && event.thread.is_none()
            && event.from == Address::Speaker
            && event.source.is_some()
            && let Some(local) = Origin::of(event)
            && local.locator.senate() == Some(&self.here())
            && let Some(committee) = local.locator.committee()
            && let [seat @ Address::Senator(_)] = event.to.as_slice()
            && let Some(incoming) = self
                .hub
                .get(committee, local.thread)
                .await
                .map_err(|e| Pass::Failed(e.to_string()))?
        {
            self.link(&incoming, event, event.seq, seat, false).await?;
        }
        let notice = archived.unwrap_or(event);
        // A hosted session's permission prompt is never passed up as a
        // question of its seat: it stays a note.
        let question = self
            .asks(event)
            .filter(|_| approval.is_none() || event.kind != Kind::Question);
        let escalated = question.is_some() && event.kind == Kind::Status && approval.is_none();
        let (root_seq, kind, body) = if let Some(wait) = approval {
            let (Some(root), Some(label)) = (wait["thread"].as_u64(), wait["label"].as_str())
            else {
                return Ok(());
            };
            let locale = self.config.locale;
            let outcome = event.meta.get(meta::APPROVAL_WAIT);
            let prefix = if archived.is_none() {
                locale.pick("等待授权：", "Waiting for approval: ")
            } else {
                match outcome.and_then(|v| v["decision"].as_str()) {
                    Some("allow" | "allow_for_session") => locale.pick("已授权：", "Approved: "),
                    Some("deny" | "cancel") => locale.pick("已拒绝：", "Denied: "),
                    _ if outcome.is_some_and(|v| v["dismissed"] == true) => {
                        locale.pick("提示已消失，未收到答复：", "Prompt went away unanswered: ")
                    }
                    _ => locale.pick("不再等待：", "No longer waiting: "),
                }
            };
            let mut body = format!("{prefix}{label}");
            if archived.is_some()
                && let Some(actor) = outcome.and_then(|v| v["actor"].as_str())
            {
                body.push_str(&match locale {
                    Locale::Zh => format!("（由 {actor} 决定）"),
                    Locale::En => format!(" (by {actor})"),
                });
            }
            (Seq(root), Kind::Note, body)
        } else if let Some((person, reason)) = &question {
            let Some(root) = event.thread else {
                return Ok(());
            };
            let text = reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| self.config.locale.pick("请回复。", "Please reply."));
            (
                root,
                Kind::Note,
                format!("{}: {text}", Address::senior(person).in_text()),
            )
        } else if event.kind == Kind::Answer && !is_provisional(event) {
            let Some(root) = event.thread else {
                return Ok(());
            };
            (root, Kind::Answer, event.body.clone())
        } else {
            return Ok(());
        };
        // What came down as an answer is not sent back up.
        let from_above = |key: &str| {
            event
                .meta
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Locator>().ok())
                .and_then(|l| l.senate().cloned())
                .is_some_and(|s| !self.here().ends_with(&s))
        };
        if from_above(meta::ANSWERED_BY) {
            return Ok(());
        }
        // Nor is anything the uplink itself brought down (from `committee`,
        // it carries where it started above): an answer given above in this
        // Senate's name while it was offline lands in the desk's thread as
        // an answer, and is not this Senate's to say again.
        if event.from == Address::Committee && event.meta.contains_key(meta::ORIGIN) {
            return Ok(());
        }
        let Some(mut root) = self
            .hub
            .get(&event.committee, root_seq)
            .await
            .map_err(|e| Pass::Failed(e.to_string()))?
        else {
            return Ok(());
        };
        if approval.is_some() || question.is_some() {
            // Accept a link only from the seat that received the task, or its desk worker.
            let at_desk = root.to.contains(&Address::Speaker)
                && self.hub.office().is_some_and(|o| {
                    o.agent_workers()
                        .any(|a| Some(a) == notice.from.as_senator())
                });
            if root.thread.is_some() || (!root.to.contains(&notice.from) && !at_desk) {
                return Ok(());
            }
            // A desk-forwarded task names the original incoming thread locally.
            let forwarded = Origin::of(&root)
                .filter(|origin| origin.locator.senate() == Some(&self.here()))
                .and_then(|origin| Some((origin.locator.committee()?.clone(), origin.thread)))
                .or_else(|| {
                    Some((
                        root.committee.clone(),
                        Seq(root.meta.get(meta::RELAYED_FROM)?.as_u64()?),
                    ))
                });
            if root.from == Address::Speaker
                && let Some((committee, seq)) = forwarded
            {
                let Some(incoming) = self
                    .hub
                    .get(&committee, seq)
                    .await
                    .map_err(|e| Pass::Failed(e.to_string()))?
                else {
                    return Ok(());
                };
                root = incoming;
            }
        }
        // A Speaker's chat relay can point at a chat event that also has
        // an origin. Only an incoming task can carry an approval wait up.
        if approval.is_some()
            && (root.thread.is_some() || !matches!(root.kind, Kind::Question | Kind::Request))
        {
            return Ok(());
        }
        let Some(origin) = Origin::of(&root) else {
            return Ok(());
        };
        let above = origin
            .locator
            .senate()
            .is_some_and(|s| parent.clone().absolute().ends_with(s) && !self.here().ends_with(s));
        if !above || root.from != Address::Committee {
            return Ok(());
        }
        let Some(asked_on) = origin.locator.committee().cloned() else {
            return Ok(());
        };
        // A wait that is over by now is not said to have begun.
        let thread = event.thread.unwrap_or(event.seq);
        if escalated
            && self
                .waits_here(&event.committee, thread, Seq(u64::MAX))
                .await?
                != Some(event.seq)
        {
            return Ok(());
        }
        // Its author was told already, before a stop.
        let told = derived(event, "uplink:not-delivered");
        if self
            .find_here(&event.committee, event.seq, |e| e.id == told)
            .await?
            .is_some()
        {
            return Ok(());
        }
        // What stands there from a try whose reply was lost was delivered.
        let ids = ["uplink:up", "uplink:escalate"].map(|what| derived(event, what));
        let stands = async || {
            let ours = |e: &Event| ids.contains(&e.id);
            let found = self.find_above(&asked_on, origin.thread, PAGE, ours);
            found.await.map(|found| found.is_some())
        };
        let undelivered = async |why| {
            if approval.is_some() || stands().await? {
                return Ok(());
            }
            self.not_delivered(event, why).await
        };
        // The desk of another committee, which speaks above for this one,
        // may take no part; and a prompt's notice is what its end quotes.
        if apart.is_none() {
            apart = self.apart(&root.committee).await?;
        }
        for said in [event, notice] {
            if apart.is_none() {
                apart = self.said_apart(said).await?;
            }
        }
        if let Some(why) = apart {
            return undelivered(why).await;
        }
        let Some(asked) = self.asked_above(&asked_on, origin.thread, &root).await? else {
            return undelivered(Why::Gone).await;
        };
        if escalated && self.closed_above(&asked_on, origin.thread).await?.is_some() {
            return undelivered(Why::Closed).await;
        }
        let answered_by = self.author(event).await?;
        let mut up = NewEvent::new(
            asked_on.clone(),
            kind,
            Address::child(self.config.name.clone(), root.committee.clone()),
            body,
        )
        .to(origin.locator.address().clone())
        .in_thread(origin.thread)
        .with_id(match archived {
            Some(notice) => derived(notice, "uplink:approval-ended"),
            None => derived(event, "uplink:up"),
        })
        .with_meta(
            meta::ANSWERED_BY,
            serde_json::Value::String(answered_by.to_string()),
        );
        if approval.is_some() {
            up = up.with_meta(meta::APPROVAL_WAIT, serde_json::Value::Bool(true));
        }
        if let Some(acted_by) = event.meta.get(meta::ACTED_BY) {
            up = up.with_meta(meta::ACTED_BY, acted_by.clone());
        }
        up.refs = event.refs.clone();
        let mut tries = Vec::new();
        if let Some((person, reason)) = question {
            self.link(&root, event, root_seq, &event.from, true).await?;
            up = up.with_meta(meta::RELAY_ASKED_PERSON, serde_json::json!(person));
            if escalated {
                let people = self.people_to_ask(&asked, &origin, &person);
                tries = self.escalations(event, people, reason.as_deref(), &up);
            }
        }
        // A Senate from before this takes no such status, nor does a thread
        // that is no task there: then the note it always was.
        tries.push(up);
        let mut why = Why::Refused;
        for up in &tries {
            match self.send_up(up).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(refused)) => why = refused,
                Err(unclear) if !self.last_try => return Err(unclear),
                Err(unclear) => {
                    return if stands().await? {
                        Ok(())
                    } else {
                        Err(unclear)
                    };
                }
            }
            // It may stand there from an earlier try whose reply was lost.
            if approval.is_none() && stands().await? {
                return Ok(());
            }
        }
        match approval {
            Some(_) => Ok(()),
            None => self.not_delivered(event, why).await,
        }
    }

    /// Who the Senate above is told `event` here is from: the seat that
    /// wrote it, or the desk that passes it on for one on a committee that
    /// takes no part.
    async fn author(&self, event: &Event) -> Result<Locator, Pass> {
        let (here, of) = (self.here(), &event.committee);
        let author = local_author(&here, of, &event.from, event.meta.get(meta::ANSWERED_BY));
        let apart = match author.committee().filter(|theirs| *theirs != of) {
            Some(theirs) => self.apart(theirs).await?,
            None => None,
        };
        Ok(match apart {
            Some(_) => Locator::at(here, of.clone(), event.from.clone()),
            None => author,
        })
    }
}

/// A desk-forwarded answer already carries the seat that wrote it.
fn local_author(
    here: &SenatePath,
    committee: &CommitteeId,
    sender: &Address,
    by: Option<&serde_json::Value>,
) -> Locator {
    if sender == &Address::Speaker
        && let Some(seat) = by
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Locator>().ok())
        && seat.senate() == Some(here)
        && seat.address().as_senator().is_some()
    {
        return seat;
    }
    Locator::at(here.clone(), committee.clone(), sender.clone())
}

/// A connection failure (register again), or a refusal.
fn lost_or_failed(e: &ApiClientError) -> Pass {
    match e {
        ApiClientError::Http(_) => Pass::Lost(e.to_string()),
        ApiClientError::Api { status: 401, .. } => Pass::Lost(e.to_string()),
        _ => Pass::Failed(e.to_string()),
    }
}

/// Whether the answer is no and would be no again: the Senate above says so
/// itself, or anyone that the body is too large. What a proxy before it
/// says (a 404 while that Senate is being replaced, say) ends nothing.
fn refused(e: &ApiClientError) -> bool {
    e.status() == Some(413) || (e.definitive_rejection() && e.status() != Some(401))
}

/// Why something said here was not delivered above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Private,
    NotShared,
    Gone,
    Closed,
    TooLarge,
    Refused,
    Unclear,
}

impl Why {
    /// What the author of the event `seq` here is told: never in the words
    /// of the Senate above, which would speak as this one.
    fn told(self, seq: Seq, locale: Locale) -> String {
        let why = match self {
            Self::Private => locale.pick(
                "私密委员会里说的话不外传",
                "what is said on a private committee stays there",
            ),
            Self::NotShared => locale.pick(
                "委员会没有和上级共享，或者说这句话时还没有",
                "the committee is not shared with it, or was not yet when this was said",
            ),
            Self::Gone => locale.pick(
                "上级已没有这个线程",
                "that Senate no longer has this thread",
            ),
            Self::Closed => locale.pick("该线程在上级已关闭", "the thread is closed there"),
            Self::TooLarge => locale.pick("内容过大", "it is too large"),
            Self::Refused => locale.pick("上级拒绝接收", "that Senate refused it"),
            // It may be there after all: not said otherwise.
            Self::Unclear => {
                return match locale {
                    Locale::Zh => format!(
                        "无法确认 seq {seq} 是否已送达上级 Senate：一天内没有得到明确答复。"
                    ),
                    Locale::En => format!(
                        "Whether seq {seq} got to the Senate above could not be confirmed: \
                         there was no clear answer for a day."
                    ),
                };
            }
        };
        match locale {
            Locale::Zh => format!("seq {seq} 未送达上级 Senate（not delivered）：{why}。"),
            Locale::En => format!("Seq {seq} was not delivered to the Senate above: {why}."),
        }
    }
}

/// `text` of the Senate above, or of a proxy, as it may be shown: the start
/// of its first line, without control characters.
fn one_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    line.chars().filter(|c| !c.is_control()).take(120).collect()
}

/// The side, committee and thread of a late thread's registry key; true for
/// one above.
fn place(key: &str) -> Option<(bool, CommitteeId, Seq)> {
    let (above, rest) = match key.strip_prefix(LATE_ABOVE) {
        Some(rest) => (true, rest),
        None => (false, key.strip_prefix(LATE_HERE)?),
    };
    let (committee, thread) = rest.rsplit_once(':')?;
    Some((
        above,
        CommitteeId::new(committee).ok()?,
        Seq(thread.parse().ok()?),
    ))
}

/// The events of a page read after `after` that this build can read, and
/// the last seq in it.
fn decoded(page: Vec<serde_json::Value>, after: Seq) -> (Vec<Event>, Seq) {
    let mut last = after;
    let mut events = Vec::new();
    for raw in page {
        let seq = match decode_event(raw) {
            Decoded::Event(event) => {
                let seq = event.seq;
                events.push(*event);
                seq
            }
            Decoded::Undecodable { seq, error } => {
                tracing::debug!("an event above this build cannot read: {error}");
                seq.unwrap_or(last)
            }
        };
        last = last.max(seq);
    }
    (events, last)
}

/// The id of what `event` becomes on the other side: derived, so crossing
/// it again stores nothing new.
fn derived(event: &Event, what: &str) -> EventId {
    EventId::derived(
        u64::try_from(event.ts.timestamp_millis()).unwrap_or_default(),
        &format!("{what}:{}", event.id),
    )
}

#[cfg(test)]
mod attribution_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn desk_forwarded_answer_keeps_the_original_local_seat() {
        let here = "/senate/child".parse().unwrap();
        let committee = CommitteeId::new("desk").unwrap();
        let by = serde_json::json!("/senate/child::work::senator::agy");
        assert_eq!(
            local_author(&here, &committee, &Address::Speaker, Some(&by)).to_string(),
            by.as_str().unwrap()
        );
    }

    /// Whose word an event above is: only what a person there wrote, what
    /// the Speaker's office relayed for one from a chat platform, and what
    /// its built-in session wrote for one.
    #[test]
    fn only_a_persons_own_word_above_counts_as_theirs() {
        let above = Above {
            people: People::new(["alice".parse().unwrap(), "bob".parse().unwrap()]),
            built_in: Some("clerk".parse().unwrap()),
            person: "alice".parse().unwrap(),
            archived: Vec::new(),
        };
        let committee = CommitteeId::new("desk").unwrap();
        let alice: Address = "senator::alice".parse().unwrap();
        let source = |simulated: bool| senate_core::Source {
            platform: "chat".into(),
            group_id: "team".into(),
            group_name: None,
            simulated,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        };
        let event = |from: &str| {
            NewEvent::new(
                committee.clone(),
                Kind::Answer,
                from.parse().unwrap(),
                "use main",
            )
        };
        let word = |new: NewEvent| above.word_of(&new.into_event(Seq(7), chrono::Utc::now()));
        let acted = |by: &str| serde_json::json!(by);

        // Written by them: an app, the CLI.
        assert_eq!(word(event("senator::alice")), Some(alice.clone()));
        // Relayed for them from a chat platform (the server sets `source`).
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_source(source(false))
            ),
            Some(alice.clone())
        );
        // Even a contradictory human attribution gives a bot no authority.
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_source(senate_core::Source {
                        sender_is_bot: true,
                        sender_bot_id: Some("ou_bot".into()),
                        ..source(false)
                    })
            ),
            None
        );
        // Written for them by the built-in session (a direct approval).
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_meta(meta::ACTED_BY, acted("clerk"))
            ),
            Some(alice.clone())
        );

        // A senator presiding as Speaker speaks for nobody.
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_meta(meta::ACTED_BY, acted("bob"))
            ),
            None
        );
        assert_eq!(word(event("speaker").on_behalf_of(alice.clone())), None);
        // Nor does the office speak for itself, or for somebody the Senate
        // above does not have.
        assert_eq!(word(event("speaker").with_source(source(false))), None);
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of("senator::zoe".parse().unwrap())
                    .with_source(source(false))
            ),
            None
        );
        // A simulated message is nobody's word, whoever it names.
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_source(source(true))
            ),
            None
        );
        // An agent's is its own, as is another Senate's desk's.
        assert_eq!(word(event("senator::claude")), None);
        assert_eq!(word(event("north-desk::desk::speaker")), None);
        assert_eq!(
            word(event("senator::claude").on_behalf_of(alice.clone())),
            None
        );
        // With no built-in session above, nothing is written "by" one.
        let presided = Above {
            built_in: None,
            ..above.clone()
        };
        assert_eq!(
            presided.word_of(
                &event("speaker")
                    .on_behalf_of(alice)
                    .with_meta(meta::ACTED_BY, acted("clerk"))
                    .into_event(Seq(7), chrono::Utc::now())
            ),
            None
        );
    }

    /// What crosses is stored under an id derived from what it came from,
    /// one per purpose: crossing again stores nothing new, and an
    /// escalation, its legacy note and its withdrawal never collide.
    #[test]
    fn what_crosses_is_keyed_to_what_it_came_from() {
        let committee = CommitteeId::new("desk").unwrap();
        let parked = NewEvent::new(
            committee,
            Kind::Status,
            "senator::claude".parse().unwrap(),
            "",
        )
        .into_event(Seq(3), chrono::Utc::now());
        let purposes = [
            "uplink:escalate",
            "uplink:up",
            "uplink:resolve",
            "uplink:down",
        ];
        let ids: Vec<EventId> = purposes.iter().map(|what| derived(&parked, what)).collect();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(*id, derived(&parked, purposes[i]));
            assert!(ids[i + 1..].iter().all(|other| other != id));
        }
    }
}

#[cfg(test)]
mod health_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use chrono::{TimeZone as _, Utc};

    /// Only what a Senate says itself ends a try, or anyone that the body
    /// is too large.
    #[test]
    fn a_refusal_is_the_senates_own_no_or_a_body_too_large() {
        let answer = |status: u16, code: &str| ApiClientError::Api {
            status,
            code: code.into(),
            message: String::new(),
            epoch: None,
            candidates: Vec::new(),
        };
        for status in [400, 403, 404, 409] {
            assert!(refused(&answer(status, "invalid")), "{status}");
            assert!(!refused(&answer(status, "http")), "{status}");
        }
        assert!(refused(&answer(413, "http")));
        for status in [401, 408, 421, 425, 429, 500, 502, 503, 504] {
            assert!(!refused(&answer(status, "unavailable")), "{status}");
        }
    }

    #[test]
    fn a_late_thread_is_read_back_from_its_key() {
        let desk = CommitteeId::new("desk").unwrap();
        for (side, above) in [(LATE_HERE, false), (LATE_ABOVE, true)] {
            let key = format!("{side}{desk}:12");
            assert_eq!(place(&key), Some((above, desk.clone(), Seq(12))));
        }
        assert_eq!(place("uplink:late:here:desk"), None);
    }

    fn status() -> UplinkStatus {
        UplinkStatus::now(
            "https://above.example",
            None,
            "studio".parse().unwrap(),
            SenatorId::here("alice".parse().unwrap()),
            Registration::Unreachable {
                error: "connection refused".into(),
            },
        )
    }

    /// Down from the first failure on, through every failure after it,
    /// until a pass goes through.
    #[test]
    fn the_link_is_down_from_its_first_failure_until_a_pass_goes_through() {
        let first = Utc.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap();
        let later = Utc.with_ymd_and_hms(2026, 12, 15, 9, 5, 0).unwrap();
        let mut health = UplinkHealth::default();
        health.failed(first);
        health.failed(later);
        assert_eq!(health.disconnected_since, Some(first));
        assert_eq!(health.consecutive_failures, 2);
        health.connected();
        assert_eq!(health, UplinkHealth::default());
        health.failed(later);
        assert_eq!(
            (health.disconnected_since, health.consecutive_failures),
            (Some(later), 1)
        );
    }

    /// The file a healthy link writes is the one it always wrote, and one
    /// with the new fields still reads as an [`UplinkStatus`].
    #[test]
    fn uplink_json_stays_readable_by_readers_from_before() {
        let dir = tempfile::tempdir().unwrap();
        let status = status();
        let healthy = UplinkHealth::default();
        UplinkRecord {
            status: &status,
            health: &healthy,
        }
        .write(dir.path());
        let plain = std::fs::read_to_string(dir.path().join(UplinkStatus::FILE)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&plain).unwrap(),
            serde_json::to_value(&status).unwrap()
        );

        let at = Utc.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap();
        let down = UplinkHealth {
            disconnected_since: Some(at),
            consecutive_failures: 3,
            pending_events: 7,
            oldest_pending_at: Some(at),
            late: vec![LateThread {
                thread: "desk:12".into(),
                above: false,
                since: at,
                reason: Some("not now".into()),
            }],
        };
        UplinkRecord {
            status: &status,
            health: &down,
        }
        .write(dir.path());
        assert_eq!(UplinkStatus::read(dir.path()), Some(status));
        let text = std::fs::read_to_string(dir.path().join(UplinkStatus::FILE)).unwrap();
        assert_eq!(serde_json::from_str::<UplinkHealth>(&text).unwrap(), down);
        // A file from before the new fields reads as a healthy link.
        assert_eq!(
            serde_json::from_str::<UplinkHealth>(&plain).unwrap(),
            UplinkHealth::default()
        );
    }

    /// What a Senate above gives no clear answer about for a day is given
    /// up, after enough tries since the link was up, and its author told
    /// once; what stands there after all is not. A restart does not start
    /// the day again.
    #[tokio::test]
    async fn what_gets_no_clear_answer_for_a_day_is_given_up() {
        use axum::http::StatusCode;
        use senate_core::{Principal, RosterConfig};
        use senate_server::{Server, ServerConfig, TokenConfig};
        let alice: Name = "alice".parse().unwrap();
        let roster = RosterConfig {
            speaker: None,
            secretaries: Default::default(),
            principals: vec![Principal::new(alice.clone())],
            agents: Vec::new(),
        };
        let mut config = ServerConfig::new(roster, vec![TokenConfig::with_token(alice, "t")]);
        config.name = Some("studio".parse().unwrap());
        config.parent = Some("/acme".parse().unwrap());
        let store: Arc<dyn LogStore> = Arc::new(senate_log::MemoryStore::new());
        let running = Server::builder(config, store)
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await
            .unwrap();
        let hub = running.admin().unwrap().clone();
        let desk = CommitteeId::new("desk").unwrap();
        let office = Address::child("studio".parse().unwrap(), desk.clone());

        // The thread above, and a Senate there that never says yes or no.
        let asked = NewEvent::new(
            desk.clone(),
            Kind::Question,
            "senator::bob".parse().unwrap(),
            "well?",
        )
        .to(office.clone())
        .into_event(Seq(1), Utc::now());
        let log = Arc::new(std::sync::Mutex::new(vec![asked.clone()]));
        let shown = log.clone();
        let tried = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let posted = tried.clone();
        let no = |status: StatusCode| {
            let no = serde_json::json!({"code": "not_found", "message": "no"});
            axum::routing::get(move || async move { (status, axum::Json(no)) })
        };
        let app =
            axum::Router::new()
                .route("/v1/committees/cut/events", no(StatusCode::UNAUTHORIZED))
                .route(
                    "/v1/committees/stuck/events",
                    no(StatusCode::SERVICE_UNAVAILABLE),
                )
                .route(
                    "/v1/committees/desk/events",
                    axum::routing::get(move || {
                        let events = shown.lock().unwrap().clone();
                        async move {
                            axum::Json(serde_json::json!({"events": events, "has_more": false}))
                        }
                    })
                    .post(move || {
                        posted.fetch_add(1, Ordering::Relaxed);
                        async { StatusCode::BAD_GATEWAY }
                    }),
                );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let started = || {
            Worker::new(
                hub.clone(),
                ApiClient::new(&url, "t").unwrap(),
                UplinkConfig {
                    url: url.clone(),
                    token: "t".into(),
                    name: "studio".parse().unwrap(),
                    speaker: "alice".parse().unwrap(),
                    parent: Some("/acme".parse().unwrap()),
                    dir: std::path::PathBuf::new(),
                    poll: Duration::ZERO,
                    locale: Locale::En,
                },
            )
        };

        let origin = Origin {
            locator: "/acme::desk::senator::bob".parse().unwrap(),
            thread: asked.seq,
        };
        let root = NewEvent::new(desk.clone(), Kind::Question, Address::Committee, "well?")
            .to(Address::Speaker)
            .with_id(derived(&asked, "uplink:down"))
            .with_meta(meta::ORIGIN, origin.value());
        let root = hub.append(root).await.unwrap().event;
        let answer = async |body: &str| {
            let claude = "senator::claude".parse().unwrap();
            let said = NewEvent::new(desk.clone(), Kind::Answer, claude, body);
            hub.append(said.in_thread(root.seq)).await.unwrap().event
        };
        let notes = async || {
            let thread = hub.thread(&desk, root.seq).await.unwrap().into_iter();
            // Not a word from above that is kept there.
            let told = |e: &Event| e.kind == Kind::Note && e.to != [Address::Committee];
            thread.filter(told).collect::<Vec<_>>()
        };
        let key = format!("{LATE_HERE}desk:{}", root.seq);
        let hours_ago = async |worker: &Worker, hours| {
            let late: Late = worker.get(&key).await.ok().flatten().unwrap();
            let since = Utc::now() - chrono::Duration::hours(hours);
            worker
                .put(&key, &Late { since, ..late })
                .await
                .ok()
                .unwrap();
        };
        let due = |worker: &mut Worker| {
            worker.unclear = 0;
            worker
                .tries
                .values_mut()
                .for_each(|t| t.wait = Duration::ZERO);
        };

        let mut worker = started();
        worker.sharing.share(&desk).await.unwrap();
        let first = answer("first").await;
        worker.scan().await.ok().unwrap();
        // Long tried, but not for a day.
        hours_ago(&worker, 23).await;
        for _ in 0..12 {
            due(&mut worker);
            worker.retry().await.ok().unwrap();
        }
        assert!(notes().await.is_empty());
        // For a day, but hardly tried since the start.
        hours_ago(&worker, 25).await;
        let mut worker = started();
        for _ in 0..ENOUGH {
            due(&mut worker);
            worker.retry().await.ok().unwrap();
            assert!(notes().await.is_empty());
        }
        // What stands there after all was delivered, whoever lost the reply.
        let second = answer("second").await;
        let stands = NewEvent::new(desk.clone(), Kind::Answer, office, "second")
            .in_thread(asked.seq)
            .with_id(derived(&second, "uplink:up"))
            .into_event(Seq(2), Utc::now());
        log.lock().unwrap().push(stands);
        worker.scan().await.ok().unwrap();
        due(&mut worker);
        worker.retry().await.ok().unwrap();
        let told = notes().await;
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].to, std::slice::from_ref(&first.from));
        let unsure = format!("Whether seq {} got to the Senate above", first.seq);
        assert!(told[0].body.starts_with(&unsure), "{}", told[0].body);
        assert!(worker.late(LATE).await.ok().unwrap().is_empty());
        // Stopped before the entry was gone, it tells nobody again.
        let (from, since) = (first.seq, Utc::now());
        worker.put(&key, &Late { from, since }).await.ok().unwrap();
        worker.retry().await.ok().unwrap();
        assert_eq!(notes().await.len(), 1);
        let late: Late = worker.get(&key).await.ok().flatten().unwrap();
        assert_eq!(late.from, second.seq);
        worker.drop_key(&key).await.ok().unwrap();

        // What waits above stays, however long it cannot be read; while the
        // Senate above shows no such committee, nothing is asked. One that
        // cannot be read holds up no other, though it looks like a lost link.
        let above = Above {
            people: hub.roster_now().people(),
            built_in: None,
            person: "alice".parse().unwrap(),
            archived: Vec::new(),
        };
        // A word is not lost when it cannot be read there, however long,
        // what its task had asked, of which an earlier version kept nothing.
        let claude: Address = "senator::claude".parse().unwrap();
        let task = NewEvent::new(desk.clone(), Kind::Request, Address::Speaker, "do it");
        let task = hub.append(task.to(claude.clone())).await.unwrap().event;
        let ask = NewEvent::new(desk.clone(), Kind::Question, claude.clone(), "how?");
        let ask = ask
            .in_thread(task.seq)
            .to("senator::alice".parse().unwrap());
        hub.append(ask).await.unwrap();
        worker.scan().await.ok().unwrap();
        let kept = serde_json::json!({
            "committee": desk, "seq": root.seq, "recipient": (&desk, task.seq, &claude),
        });
        let down = format!("{DOWN}stuck:1");
        worker.put(&down, &kept).await.ok().unwrap();
        let word = NewEvent::new(
            CommitteeId::new("stuck").unwrap(),
            Kind::Answer,
            "senator::alice".parse().unwrap(),
            "like this",
        );
        let office = Address::child("studio".parse().unwrap(), desk.clone());
        let word = word.in_thread(Seq(1)).to(office);
        let word = word.into_event(Seq(3), Utc::now());
        let with = Context::new("/acme".parse().unwrap(), above.clone());
        let late = Late {
            from: word.seq,
            since: Utc::now() - chrono::Duration::hours(25),
        };
        let key = format!("{LATE_ABOVE}stuck:1");
        for _ in 0..ENOUGH {
            let done = worker.attempt(&key, Some(late), &word, Some(&with)).await;
            assert!(!done.ok().unwrap());
        }
        let done = worker.attempt(&key, Some(late), &word, Some(&with)).await;
        assert!(done.ok().unwrap());
        // It is the desk's: what it is an answer to is not known.
        let thread = hub.thread(&desk, task.seq).await.unwrap();
        assert!(!thread.iter().any(|event| event.body == "like this"));
        let thread = hub.thread(&desk, root.seq).await.unwrap();
        let word = thread.iter().find(|event| event.body == "like this");
        assert_eq!(word.unwrap().to, [Address::Committee]);
        let asked = hub.docket(&desk).await.unwrap().items;
        let asked = asked.iter().filter(|i| i.event.body.ends_with("like this"));
        assert_eq!(asked.count(), 1);
        worker.tries.remove(&key);
        worker.drop_key(&down).await.ok().unwrap();

        worker.known = Some(above.clone());
        worker.listed = ["cut", "desk", "stuck"]
            .map(|id| CommitteeId::new(id).unwrap())
            .into();
        let since = Utc::now() - chrono::Duration::hours(25);
        let waiting = ["cut", "gone", "stuck"].map(|id| format!("{LATE_ABOVE}{id}:1"));
        for key in &waiting {
            let late = Late {
                from: Seq(1),
                since,
            };
            worker.put(key, &late).await.ok().unwrap();
        }
        for _ in 0..=2 * ENOUGH {
            due(&mut worker);
            worker.retry().await.ok().unwrap();
        }
        assert_eq!(worker.late(LATE).await.ok().unwrap().len(), 3);
        let asked = |key: &String| worker.tries.get(key).map_or(0, |t| t.failed);
        let asked = waiting.each_ref().map(asked);
        assert!(asked[0] >= ENOUGH && asked[2] >= ENOUGH, "{asked:?}");
        assert_eq!(asked[1], 0);
        for key in &waiting {
            worker.drop_key(key).await.ok().unwrap();
        }

        // A committee above that itself fails for a day ends it too; one
        // that is only not read yet does not.
        let third = answer("third").await;
        worker.unclear = 0;
        worker.scan().await.ok().unwrap();
        hours_ago(&worker, 25).await;
        worker.unread.insert(desk.clone());
        for _ in 0..=ENOUGH {
            due(&mut worker);
            worker.retry().await.ok().unwrap();
        }
        assert_eq!(notes().await.len(), 1);
        // Nor does one that failed in an earlier pass and was passed over.
        worker.failing.insert(desk.clone(), Instant::now());
        worker.began = Instant::now() + Duration::from_secs(60);
        for _ in 0..=ENOUGH {
            due(&mut worker);
            worker.retry().await.ok().unwrap();
        }
        assert_eq!(notes().await.len(), 1);
        worker.failing.insert(desk.clone(), worker.began);
        for _ in 0..=ENOUGH {
            due(&mut worker);
            worker.retry().await.ok().unwrap();
        }
        let told = notes().await;
        assert_eq!(told.len(), 2);
        let unsure = format!("Whether seq {} got to the Senate above", third.seq);
        assert!(told[1].body.starts_with(&unsure), "{}", told[1].body);
        worker.unread.clear();
        worker.failing.clear();
        assert!(worker.late(LATE).await.ok().unwrap().is_empty());

        // Three in a row with no clear answer are enough for one pass.
        for n in 0..5 {
            let asked = NewEvent::new(
                desk.clone(),
                Kind::Question,
                "senator::bob".parse().unwrap(),
                format!("{n}?"),
            )
            .into_event(Seq(3 + n), Utc::now());
            let origin = Origin {
                thread: asked.seq,
                ..origin.clone()
            };
            let root = NewEvent::new(desk.clone(), Kind::Question, Address::Committee, "?")
                .to(Address::Speaker)
                .with_id(derived(&asked, "uplink:down"))
                .with_meta(meta::ORIGIN, origin.value());
            log.lock().unwrap().push(asked);
            let root = hub.append(root).await.unwrap().event;
            let said = NewEvent::new(desk.clone(), Kind::Answer, Address::Speaker, "!");
            hub.append(said.in_thread(root.seq)).await.unwrap();
        }
        for _ in 0..2 {
            let before = tried.load(Ordering::Relaxed);
            worker.unclear = 0;
            worker.scan().await.ok().unwrap();
            assert!(tried.load(Ordering::Relaxed) - before <= 3);
        }
        assert_eq!(worker.late(LATE).await.ok().unwrap().len(), 5);
        due(&mut worker);
        let before = tried.load(Ordering::Relaxed);
        worker.retry().await.ok().unwrap();
        assert_eq!(tried.load(Ordering::Relaxed) - before, 3);

        // One that came down from its middle is still known when it is read
        // again from its root, though it was closed above meanwhile.
        let bob: Address = "senator::bob".parse().unwrap();
        let said = |seq, event: NewEvent| event.into_event(Seq(seq), Utc::now());
        let root = NewEvent::new(desk.clone(), Kind::Question, bob.clone(), "among us?");
        let middle = NewEvent::new(desk.clone(), Kind::Question, bob, "and you?")
            .to(Address::child("studio".parse().unwrap(), desk.clone()))
            .in_thread(Seq(20));
        *log.lock().unwrap() = vec![said(20, root), said(21, middle)];
        let parent: SenatePath = "/acme".parse().unwrap();
        let mut with = Context::new(parent, above);
        worker.unclear = 0;
        worker.read_above(&desk, &mut with).await.ok().unwrap();
        let link = format!("{DOWN}desk:20");
        let brought: Brought = worker.get(&link).await.ok().flatten().unwrap();
        let cursor = format!("{CURSOR}desk");
        assert_eq!(worker.get(&cursor).await.ok().flatten(), Some(Seq(21)));
        worker.put(&cursor, &Seq(19)).await.ok().unwrap();
        let person = "senator::alice".parse().unwrap();
        let closed = NewEvent::new(desk.clone(), Kind::Status, person, "")
            .in_thread(Seq(20))
            .with_meta(
                meta::STATUS,
                StatusPayload::new(StatusState::Archived).value(),
            );
        log.lock().unwrap().push(said(22, closed));
        worker.read_above(&desk, &mut with).await.ok().unwrap();
        let again: Option<Brought> = worker.get(&link).await.ok().flatten();
        assert_eq!(again.map(|b| b.seq), Some(brought.seq));
        // The end of a wait does not open a closed thread there.
        let asked = NewEvent::new(
            desk.clone(),
            Kind::Request,
            "senator::bob".parse().unwrap(),
            "review it",
        )
        .to(Address::child("studio".parse().unwrap(), desk.clone()));
        let closed = NewEvent::new(
            desk.clone(),
            Kind::Status,
            "senator::alice".parse().unwrap(),
            "",
        )
        .in_thread(Seq(30))
        .with_meta(
            meta::STATUS,
            StatusPayload::new(StatusState::Archived).value(),
        );
        *log.lock().unwrap() = vec![said(30, asked), said(31, closed)];
        let pending = Escalated {
            above: desk.clone(),
            thread: Seq(30),
            desk: desk.clone(),
            seq: Seq(1),
            at: Seq(30),
            asked: "alice".parse().unwrap(),
            resolve: EventId::derived(0, "resolve"),
        };
        let by = Locator::at(worker.here(), desk.clone(), Address::Speaker);
        let before = tried.load(Ordering::Relaxed);
        let ended = worker.withdraw_above(&pending, &by, None).await;
        assert!(ended.is_ok());
        assert_eq!(tried.load(Ordering::Relaxed), before);
        // Another thread of that number, in a log that was set back, is not.
        let other = "senator::bob".parse().unwrap();
        let other = NewEvent::new(desk.clone(), Kind::Question, other, "lunch?");
        *log.lock().unwrap() = vec![said(20, other)];
        worker.put(&cursor, &Seq(19)).await.ok().unwrap();
        worker.read_above(&desk, &mut with).await.ok().unwrap();
        let again: Option<Brought> = worker.get(&link).await.ok().flatten();
        assert!(again.is_none());

        // What was private when it was said is private, though a later one,
        // said in public, was asked about first.
        let alice: Name = "alice".parse().unwrap();
        let turns = async |private: bool, id: &str| {
            let change = CommitteeVisibility {
                private,
                owner: Some(alice.clone()),
                members: Vec::new(),
                by: alice.clone(),
            };
            let change = change.event(desk.clone(), EventId::derived(0, id), String::new());
            hub.append(change).await.unwrap();
        };
        let before = answer("before").await;
        turns(true, "private").await;
        let during = answer("during").await;
        turns(false, "public").await;
        let after = answer("after").await;
        for (said, private) in [(after, false), (during, true), (before, false)] {
            let was = worker.written_in_private(&said).await;
            assert_eq!(was.ok(), Some(private), "{}", said.body);
        }
        running.shutdown().await.unwrap();
    }

    /// What lies past `uplink:child-cursor:<committee>` is counted, up to
    /// the cap, with when the oldest of it was written.
    #[tokio::test]
    async fn events_past_the_child_cursor_are_counted_as_pending() {
        use senate_core::{Principal, RosterConfig};
        use senate_log::MemoryStore;
        use senate_server::{Server, ServerConfig, TokenConfig};
        let alice: Name = "alice".parse().unwrap();
        let roster = RosterConfig {
            speaker: None,
            secretaries: Default::default(),
            principals: vec![Principal::new(alice.clone())],
            agents: Vec::new(),
        };
        let store: Arc<dyn LogStore> = Arc::new(MemoryStore::new());
        let config = ServerConfig::new(roster, vec![TokenConfig::with_token(alice, "t")]);
        let running = Server::builder(config, store.clone())
            .with_administration(sins::Administration::ServicesAndGovernance)
            .start()
            .await
            .unwrap();
        let hub = running.admin().unwrap().clone();
        let committee = CommitteeId::new("work").unwrap();
        let from: Address = "senator::alice".parse().unwrap();
        let mut seqs = Vec::new();
        for n in 0..5 {
            let event = NewEvent::new(committee.clone(), Kind::Note, from.clone(), format!("n{n}"));
            seqs.push(hub.append(event).await.unwrap().event.seq);
        }
        let named = std::slice::from_ref(&committee);
        let all = pending_here(hub.as_ref(), named, 100).await.unwrap();
        assert_eq!(all.0, 5);
        // Nothing waits on a committee that takes no part.
        let none = pending_here(hub.as_ref(), &[], 100).await.unwrap();
        assert_eq!(none, (0, None));
        // The uplink read the first two.
        store
            .put_registry(
                &format!("{CHILD_CURSOR}{committee}"),
                Some(serde_json::to_value(seqs[1]).unwrap()),
            )
            .await
            .unwrap();
        let (count, oldest) = pending_here(hub.as_ref(), named, 100).await.unwrap();
        let third = hub.get(&committee, seqs[2]).await.unwrap().unwrap();
        assert_eq!((count, oldest), (3, Some(third.ts)));
        let capped = pending_here(hub.as_ref(), named, 2).await.unwrap();
        assert_eq!(capped.0, 2);
        // All read: nothing waits.
        store
            .put_registry(
                &format!("{CHILD_CURSOR}{committee}"),
                Some(serde_json::to_value(seqs[4]).unwrap()),
            )
            .await
            .unwrap();
        let none = pending_here(hub.as_ref(), named, 100).await.unwrap();
        assert_eq!(none, (0, None));
        running.shutdown().await.unwrap();
    }
}
