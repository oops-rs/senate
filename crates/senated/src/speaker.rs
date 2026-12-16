//! The built-in Speaker as a [`Component`], and the surface it speaks
//! through when no chat platform is mounted.

#[cfg(feature = "builtin-speaker")]
use std::sync::PoisonError;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
#[cfg(feature = "builtin-speaker")]
use ractor::ActorRef;
#[cfg(feature = "builtin-speaker")]
use senate_core::CommitteeId;
use senate_core::{ChatSurface, PostTarget, Posted, SurfaceError};
#[cfg(feature = "builtin-speaker")]
use senate_speaker::{
    BasisBrain, ModelReport, ModelVerdict, SecretaryConfigs, Speaker, SpeakerArgs, SpeakerMsg,
};

#[cfg(feature = "builtin-speaker")]
use crate::component::{Component, ComponentContext};

/// The surface of a Senate with no chat platform: the platform `none`,
/// where every call is [`SurfaceError::Unsupported`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoChat;

/// The platform name [`NoChat`] reports.
pub const NO_CHAT_PLATFORM: &str = "none";

#[async_trait]
impl ChatSurface for NoChat {
    fn platform(&self) -> &str {
        NO_CHAT_PLATFORM
    }

    async fn post(
        &self,
        _target: PostTarget,
        _markdown: &str,
        _operation_id: &str,
    ) -> Result<Posted, SurfaceError> {
        Err(SurfaceError::Unsupported(
            "this Senate has no chat platform".into(),
        ))
    }
}

/// The running Speaker's mailbox, as long as one is running: replaced on
/// every restart.
#[cfg(feature = "builtin-speaker")]
#[derive(Clone, Default)]
pub(crate) struct SpeakerSlot(Arc<Mutex<Option<ActorRef<SpeakerMsg>>>>);

#[cfg(feature = "builtin-speaker")]
impl SpeakerSlot {
    fn set(&self, actor: Option<ActorRef<SpeakerMsg>>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = actor;
    }

    pub(crate) fn get(&self) -> Option<ActorRef<SpeakerMsg>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Zero-size placeholder when `senated` is built without `builtin-speaker`.
#[cfg(not(feature = "builtin-speaker"))]
#[derive(Clone, Default)]
pub(crate) struct SpeakerSlot(());

/// The Speakers of the Senates a machine hosts, for the developer-machine
/// side's restart onto an installed update.
pub(crate) type SpeakerSlots = Arc<Mutex<Vec<SpeakerSlot>>>;

/// Whether every Speaker in `slots` is idle: no model call, fallback or
/// work run in flight.
#[cfg(feature = "builtin-speaker")]
pub(crate) fn idle_probe(slots: SpeakerSlots) -> senate_machine::daemon::IdleProbe {
    Arc::new(move || {
        let actors: Vec<ActorRef<SpeakerMsg>> = slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(SpeakerSlot::get)
            .collect();
        Box::pin(async move {
            for actor in actors {
                let settled =
                    tokio::time::timeout(senate_machine::daemon::SPEAKER_PROBE, async move {
                        ractor::call!(actor, SpeakerMsg::Settle)
                    })
                    .await;
                if settled.is_err() {
                    return false;
                }
            }
            true
        })
    })
}

#[cfg(not(feature = "builtin-speaker"))]
pub(crate) fn idle_probe(_slots: SpeakerSlots) -> senate_machine::daemon::IdleProbe {
    Arc::new(|| Box::pin(async { true }))
}

/// The Speaker under the daemon's supervision.
#[cfg(feature = "builtin-speaker")]
pub(crate) struct SpeakerComponent {
    pub(crate) args: SpeakerArgs,
    pub(crate) slot: SpeakerSlot,
}

#[cfg(feature = "builtin-speaker")]
#[async_trait]
impl Component for SpeakerComponent {
    fn name(&self) -> &str {
        "speaker"
    }

    async fn run(&self, ctx: ComponentContext) -> anyhow::Result<()> {
        let (actor, mut join) = Speaker::spawn(self.args.clone()).await?;
        self.slot.set(Some(actor.clone()));
        let outcome = tokio::select! {
            () = ctx.shutdown.cancelled() => {
                actor.stop(Some("shutdown".into()));
                let _ = (&mut join).await;
                Ok(())
            }
            ended = &mut join => {
                Err(anyhow::anyhow!("the Speaker stopped on its own: {ended:?}"))
            }
        };
        self.slot.set(None);
        outcome
    }
}

/// What `senated secretary show` prints.
#[cfg(feature = "builtin-speaker")]
pub fn secretary_show(secretary: &SecretaryConfigs, committee: Option<&CommitteeId>) -> String {
    secretary.explain(committee).render(secretary.locale())
}

/// What `senated check-model` (and `senated doctor`) reads.
#[cfg(feature = "builtin-speaker")]
pub async fn check_model(
    secretary: Arc<SecretaryConfigs>,
    committee: Option<&CommitteeId>,
) -> ModelReport {
    BasisBrain::for_probe(secretary, crate::empty_hub::empty())
        .check_model(committee)
        .await
}

/// Log the self-check of a running built-in session's model, once.
#[cfg(feature = "builtin-speaker")]
pub(crate) async fn log_model_check(brain: BasisBrain) {
    let report = brain.check_model(None).await;
    for warning in report.warnings() {
        tracing::warn!(%warning, "the Speaker's model is slower than its triage deadline allows");
    }
    if let Some(problem) = &report.problem {
        tracing::warn!(%problem, "the Speaker's model was not self-checked");
        return;
    }
    match report.verdict() {
        ModelVerdict::Passed => tracing::info!(
            models = report.tiers.len(),
            "the Speaker's model passed its self-check"
        ),
        ModelVerdict::Degraded { serving } => {
            for failure in report.failures() {
                tracing::warn!(%failure, %serving, "a model tier failed its self-check; the {serving} model serves");
            }
        }
        ModelVerdict::Down => {
            for failure in report.failures() {
                tracing::error!(%failure, "the Speaker's model failed its self-check");
            }
            tracing::error!(
                "the Speaker's model failed its self-check; people get the fixed syntax until it \
             works. Run `senated check-model` for the report:\n{}",
                report.render()
            );
        }
    }
}

#[cfg(all(test, feature = "builtin-speaker"))]
mod tests {
    use std::sync::Arc;

    use senate_core::Locale;
    use senate_speaker::{BaseLayer, ModelSettings, SecretaryConfigs};

    #[tokio::test]
    async fn without_a_model_the_check_fails_with_the_reason() {
        let dir = tempfile::tempdir().expect("dir");
        let secretary = Arc::new(SecretaryConfigs::new(
            None,
            BaseLayer::new(dir.path(), Locale::En),
        ));
        let report = super::check_model(secretary, None).await;
        assert!(!report.passed());
        assert!(report.tiers.is_empty());
        assert!(
            report.render().contains("no usable model"),
            "{}",
            report.render()
        );
    }

    #[tokio::test]
    async fn an_unreachable_endpoint_fails_every_check_with_its_reason() {
        let dir = tempfile::tempdir().expect("dir");
        let unreachable = |model: &str| ModelSettings {
            base_url: Some("http://127.0.0.1:9/v1".into()),
            model: Some(model.into()),
            deadline_secs: Some(5),
            triage_deadline_secs: Some(5),
            ..ModelSettings::default()
        };
        let model = ModelSettings {
            fallback: Some(Box::new(unreachable("backup"))),
            ..unreachable("primary")
        };
        let secretary = Arc::new(SecretaryConfigs::new(
            None,
            BaseLayer::new(dir.path(), Locale::En).with_model(model),
        ));
        let report = super::check_model(secretary, None).await;
        assert!(!report.passed());
        let tiers: Vec<&str> = report.tiers.iter().map(|t| t.tier.as_str()).collect();
        assert_eq!(tiers, ["primary", "fallback"]);
        for tier in &report.tiers {
            assert_eq!(tier.checks.len(), 5);
            for check in &tier.checks {
                assert!(!check.passed, "{}", report.render());
                assert!(!check.reason.is_empty());
            }
        }
        assert_eq!(report.failures().len(), 10);
    }
}
