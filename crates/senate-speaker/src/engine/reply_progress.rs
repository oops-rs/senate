//! Best-effort progress under a platform message while the Speaker works on
//! it in natural language: started when the Speaker begins to read it,
//! relabelled when it is routed to seats, and closed by the reply itself.
//! Only a turn that ends without a reply closes it explicitly.
//!
//! Each message's progress has one worker task that makes the surface calls
//! in order, off the actor. A reply to the message waits (bounded) for that
//! worker to drain first, so the surface never sees a start after the reply
//! that closed it.
//!
//! An external tool working in the turn may add steps of its own
//! ([`Engine::progress_reporter`]): they go through the same worker, so they
//! land in order and before the reply.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use senate_core::{ChatSurface, CommitteeId, Event, PostTarget, Seq, SurfaceError};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

use super::{Engine, POST_TIMEOUT};
use crate::external::ProgressReporter;
use crate::ids::operation_id;

/// Every operation id of a message's progress is keyed to the chat under
/// this target, which no reply or mirror uses.
const TARGET: &str = "#reply-progress";
const ROUTED: &str = "routed";

/// Progress open on platform messages, by `message_ref`.
#[derive(Default)]
pub(super) struct ReplyProgress {
    open: Mutex<HashMap<String, Open>>,
    /// Routed chats whose `start_reply_progress` succeeded and are now waiting
    /// for a senator's real answer to close the progress card.
    routed_active: Mutex<HashMap<(CommitteeId, Seq), String>>,
    /// The surface answered `unsupported`: no more progress this run.
    unsupported: Arc<AtomicBool>,
}

struct Open {
    committee: CommitteeId,
    seq: Seq,
    /// The group the chat came from, part of every operation id.
    group: String,
    /// True once `start_reply_progress` succeeded on the surface.
    started: Arc<AtomicBool>,
    /// The message went to seats; their answer closes the progress.
    routed: bool,
    worker: mpsc::UnboundedSender<Command>,
}

enum Command {
    Update {
        label: String,
        step_id: String,
        operation_id: String,
    },
    Finish {
        text: String,
        completed: bool,
        operation_id: String,
    },
    /// Answered once everything sent before it is done.
    Drain(oneshot::Sender<()>),
}

impl ReplyProgress {
    fn open(&self) -> MutexGuard<'_, HashMap<String, Open>> {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn routed_active(&self) -> MutexGuard<'_, HashMap<(CommitteeId, Seq), String>> {
        self.routed_active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The message ref of the progress open for chat `seq`.
    fn find(open: &HashMap<String, Open>, committee: &CommitteeId, seq: Seq) -> Option<String> {
        open.iter()
            .find(|(_, o)| o.committee == *committee && o.seq == seq)
            .map(|(message_ref, _)| message_ref.clone())
    }
}

/// How a turn closes its progress when no reply does.
pub(super) struct Finish {
    pub(super) text: String,
    pub(super) completed: bool,
}

impl Engine {
    /// Open progress under `chat`'s platform message: a person's message on
    /// this surface's platform, not a simulated one, and none open already.
    pub(super) fn start_reply_progress(&self, chat: &Event, label: &str) {
        if self.reply_progress.unsupported.load(Ordering::Relaxed) || chat.is_simulated() {
            return;
        }
        let simulated_root = chat.thread.is_some_and(|root| {
            self.committees
                .get(&chat.committee)
                .is_some_and(|state| state.simulated_roots.contains(&root))
        });
        if simulated_root {
            return;
        }
        let platform = self.surface.platform();
        let (Some(source), Some(mirror)) = (&chat.source, &chat.mirror) else {
            return;
        };
        if source.platform != platform || mirror.platform != platform {
            return;
        }
        let Ok(operation_id) =
            self.progress_op(&chat.committee, chat.seq, &source.group_id, "start")
        else {
            return;
        };
        let message_ref = mirror.message_ref.clone();
        let mut open = self.reply_progress.open();
        if open.contains_key(&message_ref) {
            return;
        }
        let (worker, commands) = mpsc::unbounded_channel();
        let started = Arc::new(AtomicBool::new(false));
        open.insert(
            message_ref.clone(),
            Open {
                committee: chat.committee.clone(),
                seq: chat.seq,
                group: source.group_id.clone(),
                started: Arc::clone(&started),
                routed: false,
                worker,
            },
        );
        drop(open);
        tokio::spawn(work(
            Arc::clone(&self.surface),
            message_ref,
            label.to_owned(),
            operation_id,
            started,
            Arc::clone(&self.reply_progress.unsupported),
            commands,
        ));
    }

    /// `chat` went to its seats: say so under it, until their answer (or
    /// the acknowledgement) closes the progress.
    pub(super) fn route_reply_progress(&self, chat: &Event, label: String) {
        let mut open = self.reply_progress.open();
        let Some(message_ref) = ReplyProgress::find(&open, &chat.committee, chat.seq) else {
            return;
        };
        let Some(entry) = open.get_mut(&message_ref) else {
            return;
        };
        let group = entry.group.clone();
        entry.routed = true;
        let worker = entry.worker.clone();
        drop(open);
        let Ok(operation_id) = self.progress_op(&chat.committee, chat.seq, &group, ROUTED) else {
            return;
        };
        let _ = worker.send(Command::Update {
            label,
            step_id: ROUTED.to_owned(),
            operation_id,
        });
    }

    /// Steps under chat `seq`'s progress from outside the engine (an
    /// external tool in its turn): each report is one update, after what was
    /// sent before. Reports stop once the progress is closed (the reply, the
    /// turn's end); with no progress open they go nowhere.
    pub(super) fn progress_reporter(&self, committee: &CommitteeId, seq: Seq) -> ProgressReporter {
        let Some(epoch) = self.epoch.clone() else {
            return ProgressReporter::none();
        };
        let open = self.reply_progress.open();
        let Some(entry) = ReplyProgress::find(&open, committee, seq).and_then(|r| open.get(&r))
        else {
            return ProgressReporter::none();
        };
        // Weak: a reporter kept past the turn neither keeps the worker
        // alive nor reaches a closed progress.
        let worker = entry.worker.downgrade();
        let target = format!("{}{TARGET}/tool", entry.group);
        let committee = committee.clone();
        let next = AtomicU64::new(0);
        ProgressReporter::from_fn(move |step_id: &str, label: String| {
            let Some(worker) = worker.upgrade() else {
                return;
            };
            let n = next.fetch_add(1, Ordering::Relaxed);
            let operation_id =
                operation_id(&epoch, &committee, seq, &format!("{target}/{step_id}/{n}"));
            let _ = worker.send(Command::Update {
                label,
                step_id: step_id.to_owned(),
                operation_id,
            });
        })
    }

    /// A reply is about to be posted to `target`: it closes the progress
    /// open there, so let the progress calls already made land first.
    pub(super) async fn before_reply(&self, target: &PostTarget) {
        let PostTarget::Reply { message_ref, .. } = target else {
            return;
        };
        let Some(worker) = self
            .reply_progress
            .open()
            .get(message_ref)
            .map(|open| open.worker.clone())
        else {
            return;
        };
        let (done, drained) = oneshot::channel();
        if worker.send(Command::Drain(done)).is_ok()
            && tokio::time::timeout(POST_TIMEOUT, drained).await.is_err()
        {
            debug!("reply progress still in flight; replying anyway");
        }
    }

    /// True when `chat_seq` has an active reply progress card open on the
    /// surface (either still in flight or already routed and awaiting an
    /// answer). Drains any in-flight `start_reply_progress` first so an
    /// `unsupported` surface is detected before skipping a relay ack.
    pub(super) async fn has_active_reply_progress(
        &self,
        committee: &CommitteeId,
        chat_seq: Seq,
    ) -> bool {
        if self.reply_progress.unsupported.load(Ordering::Relaxed) {
            return false;
        }
        let in_flight = {
            let open = self.reply_progress.open();
            ReplyProgress::find(&open, committee, chat_seq)
                .and_then(|message_ref| open.get(&message_ref))
                .map(|entry| (entry.worker.clone(), Arc::clone(&entry.started)))
        };
        if let Some((worker, started)) = in_flight {
            let (done, drained) = oneshot::channel();
            if worker.send(Command::Drain(done)).is_ok() {
                let _ = tokio::time::timeout(POST_TIMEOUT, drained).await;
            }
            return started.load(Ordering::Acquire)
                && !self.reply_progress.unsupported.load(Ordering::Relaxed);
        }
        self.reply_progress
            .routed_active()
            .contains_key(&(committee.clone(), chat_seq))
            && !self.reply_progress.unsupported.load(Ordering::Relaxed)
    }

    /// A reply landed on `target`: the surface closed the progress there.
    /// Until one lands (a refused or failed post), the turn still closes it.
    pub(super) fn replied(&self, target: &PostTarget) {
        if let PostTarget::Reply { message_ref, .. } = target {
            self.reply_progress.open().remove(message_ref);
            self.reply_progress
                .routed_active()
                .retain(|_, active_ref| active_ref != message_ref);
        }
    }

    /// The turn on chat `seq` is over. Progress no reply closed is closed
    /// here: left to the seats' answer when the chat was routed, else
    /// finished as done.
    pub(super) async fn settle_reply_progress(&self, committee: &CommitteeId, seq: Seq) {
        let text = super::render::progress_done(self.locale(committee));
        self.end_reply_progress(
            committee,
            seq,
            Some(Finish {
                text: text.to_owned(),
                completed: true,
            }),
        )
        .await;
    }

    /// Close chat `seq`'s progress now with `finish` (unless it was routed
    /// and `finish` is a completion), and wait for it to land.
    pub(super) async fn end_reply_progress(
        &self,
        committee: &CommitteeId,
        seq: Seq,
        finish: Option<Finish>,
    ) {
        let open = {
            let mut open = self.reply_progress.open();
            let Some(message_ref) = ReplyProgress::find(&open, committee, seq) else {
                return;
            };
            open.remove(&message_ref).map(|entry| (message_ref, entry))
        };
        let Some((message_ref, open)) = open else {
            return;
        };
        let keep_routed = open.routed && finish.as_ref().is_some_and(|f| f.completed);
        let started = Arc::clone(&open.started);
        let finish = finish
            .filter(|f| !(open.routed && f.completed))
            .and_then(|f| {
                self.progress_op(committee, seq, &open.group, "finish")
                    .ok()
                    .map(|operation_id| (f, operation_id))
            });
        drain(open, finish).await;
        if keep_routed
            && started.load(Ordering::Acquire)
            && !self.reply_progress.unsupported.load(Ordering::Relaxed)
        {
            self.reply_progress
                .routed_active()
                .insert((committee.clone(), seq), message_ref);
        }
    }

    /// Close every progress of `committee` unfinished, showing `text`,
    /// without waiting: the committee stalled, or the Speaker is stopping.
    pub(super) fn abandon_reply_progress(&self, committee: &CommitteeId, text: &str) {
        let abandoned: Vec<Open> = {
            let mut open = self.reply_progress.open();
            let refs: Vec<String> = open
                .iter()
                .filter(|(_, o)| o.committee == *committee)
                .map(|(message_ref, _)| message_ref.clone())
                .collect();
            refs.iter().filter_map(|r| open.remove(r)).collect()
        };
        for open in abandoned {
            let Ok(operation_id) =
                self.progress_op(&open.committee, open.seq, &open.group, "finish")
            else {
                continue;
            };
            let _ = open.worker.send(Command::Finish {
                text: text.to_owned(),
                completed: false,
                operation_id,
            });
        }
    }

    fn progress_op(
        &self,
        committee: &CommitteeId,
        seq: Seq,
        group: &str,
        step: &str,
    ) -> Result<String, super::Stall> {
        self.op_id(committee, seq, &format!("{group}{TARGET}/{step}"))
    }
}

/// Send `finish` (with its operation id), then wait, bounded, until the
/// worker has made every call sent before.
async fn drain(open: Open, finish: Option<(Finish, String)>) {
    if let Some((finish, operation_id)) = finish {
        let _ = open.worker.send(Command::Finish {
            text: finish.text,
            completed: finish.completed,
            operation_id,
        });
    }
    let (done, drained) = oneshot::channel();
    if open.worker.send(Command::Drain(done)).is_err() {
        return;
    }
    if tokio::time::timeout(POST_TIMEOUT, drained).await.is_err() {
        debug!("reply progress still in flight; replying anyway");
    }
}

/// One message's progress calls, in order. Nothing here touches the turn:
/// a failed call is logged and passed.
async fn work(
    surface: Arc<dyn ChatSurface>,
    message_ref: String,
    label: String,
    start_id: String,
    started_flag: Arc<AtomicBool>,
    unsupported: Arc<AtomicBool>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let started = attempt(
        &unsupported,
        &start_id,
        surface.start_reply_progress(&message_ref, &label, &start_id),
    )
    .await;
    if started {
        started_flag.store(true, Ordering::Release);
    }
    while let Some(command) = commands.recv().await {
        match command {
            Command::Update {
                label,
                step_id,
                operation_id,
            } if started => {
                attempt(
                    &unsupported,
                    &operation_id,
                    surface.update_reply_progress(
                        &message_ref,
                        &label,
                        Some(&step_id),
                        &operation_id,
                    ),
                )
                .await;
            }
            Command::Finish {
                text,
                completed,
                operation_id,
            } if started => {
                attempt(
                    &unsupported,
                    &operation_id,
                    surface.finish_reply_progress(&message_ref, &text, completed, &operation_id),
                )
                .await;
            }
            Command::Update { .. } | Command::Finish { .. } => {}
            Command::Drain(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// One progress call, bounded by [`POST_TIMEOUT`]. True when it landed.
async fn attempt(
    unsupported: &AtomicBool,
    operation_id: &str,
    call: impl Future<Output = Result<(), SurfaceError>>,
) -> bool {
    match tokio::time::timeout(POST_TIMEOUT, call).await {
        Ok(Ok(())) => true,
        Ok(Err(SurfaceError::Unsupported(reason))) => {
            if !unsupported.swap(true, Ordering::Relaxed) {
                debug!(%reason, "the chat surface shows no reply progress");
            }
            false
        }
        Ok(Err(error)) => {
            debug!(operation_id, %error, "reply progress call failed; passing it");
            false
        }
        Err(_) => {
            debug!(operation_id, "reply progress call timed out; passing it");
            false
        }
    }
}
