//! The committees here that take part with the Senate above
//! ([`senate_machine::sharing`]), kept in the hosted Senate's store registry
//! beside the uplink's cursors:
//!
//! | Key | Value |
//! | --- | --- |
//! | `uplink:shared` | `{above, committees}`: the address of the Senate above the list is for, and each committee with the last seq on it from before it was named |
//!
//! The list is for one Senate above, by its address: when `server_url`
//! names another, none is shared until the person names it again.
//!
//! An earlier version kept no list: every committee both Senates had was
//! shared. The first time the list is looked for, those of them it had read
//! above are named, as they were shared until then. That is done once, so
//! what is there later under a name in common is not.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use senate_core::{CommitteeId, HubError, Seq};
use senate_machine::ipc::UplinkStatus;
use senate_machine::sharing::{Sharing, never};
use senate_server::Admin;
use serde::{Deserialize, Serialize};

use super::uplink::{CHILD_CURSOR, CURSOR, PAGE};

const SHARED: &str = "uplink:shared";

/// The list is read and written whole, by the uplink and by the daemon.
static CHANGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct List {
    above: String,
    committees: BTreeMap<CommitteeId, Seq>,
}

pub(super) struct Shared {
    hub: Arc<Admin>,
    /// The address of the Senate above.
    above: String,
    /// Where the uplink writes its [`UplinkStatus`].
    dir: PathBuf,
}

impl Shared {
    pub(super) fn new(hub: Arc<Admin>, above: String, dir: PathBuf) -> Self {
        Self { hub, above, dir }
    }

    /// The last seq on `committee` from before it was named, when it was.
    pub(super) async fn since(&self, committee: &CommitteeId) -> Result<Option<Seq>, HubError> {
        Ok(self.named().await?.get(committee).copied())
    }

    async fn named(&self) -> Result<BTreeMap<CommitteeId, Seq>, HubError> {
        let mut list = match self.kept().await? {
            Some(list) => self.of_this(list),
            None => {
                let _one = CHANGING.lock().await;
                self.first().await?
            }
        };
        list.committees.retain(|committee, _| !never(committee));
        Ok(list.committees)
    }

    async fn kept(&self) -> Result<Option<List>, HubError> {
        let kept = self.hub.checkpoint(SHARED).await?;
        kept.map(serde_json::from_value)
            .transpose()
            .map_err(|e| HubError::Unavailable(format!("reading {SHARED}: {e}")))
    }

    async fn keep(&self, list: &List) -> Result<(), HubError> {
        let list = serde_json::to_value(list)
            .map_err(|e| HubError::Unavailable(format!("writing {SHARED}: {e}")))?;
        self.hub.save_checkpoint(SHARED, Some(list)).await
    }

    /// `list`, when it is for the Senate at this address, else an empty one.
    fn of_this(&self, list: List) -> List {
        if list.above == self.above {
            return list;
        }
        List {
            above: self.above.clone(),
            committees: BTreeMap::new(),
        }
    }

    /// The list, made the first time from what an earlier version shared.
    /// To be asked with [`CHANGING`] held.
    async fn first(&self) -> Result<List, HubError> {
        if let Some(list) = self.kept().await? {
            return Ok(self.of_this(list));
        }
        let mut list = List {
            above: self.above.clone(),
            committees: BTreeMap::new(),
        };
        // Its cursors say nothing about a Senate it was not under.
        if UplinkStatus::read(&self.dir).is_some_and(|last| last.url == self.above) {
            let (here, _) = self.hub.committees_by_archive().await?;
            for committee in here {
                let read = self.hub.checkpoint(&format!("{CURSOR}{committee}")).await?;
                if read.is_some()
                    && !never(&committee)
                    && !self.hub.is_committee_private(&committee).await?
                {
                    list.committees.insert(committee, Seq::ZERO);
                }
            }
        }
        self.keep(&list).await?;
        if !list.committees.is_empty() {
            let names: Vec<&str> = list.committees.keys().map(CommitteeId::as_str).collect();
            tracing::info!(
                committees = names.join(", "),
                "still shared with the Senate above, as before; no other committee is unless the \
                 person names it (`senate committee share`)"
            );
        }
        Ok(list)
    }
}

#[async_trait]
impl Sharing for Shared {
    async fn shared(&self) -> Result<Vec<CommitteeId>, HubError> {
        let mut shared = Vec::new();
        for committee in self.named().await?.into_keys() {
            if !self.hub.is_committee_private(&committee).await? {
                shared.push(committee);
            }
        }
        Ok(shared)
    }

    async fn share(&self, committee: &CommitteeId) -> Result<(), HubError> {
        let _one = CHANGING.lock().await;
        let mut list = self.first().await?;
        if list.committees.contains_key(committee) {
            return Ok(());
        }
        let read = format!("{CHILD_CURSOR}{committee}");
        let read = self.hub.checkpoint(&read).await?;
        let read = read.and_then(|seq| serde_json::from_value(seq).ok());
        let mut last = read.unwrap_or(Seq::ZERO);
        while let Some(event) = self.hub.read(committee, last, PAGE).await?.last() {
            last = event.seq;
        }
        list.committees.insert(committee.clone(), last);
        self.keep(&list).await
    }

    async fn stop(&self, committee: &CommitteeId) -> Result<(), HubError> {
        let _one = CHANGING.lock().await;
        let mut list = self.first().await?;
        if list.committees.remove(committee).is_some() {
            self.keep(&list).await?;
        }
        Ok(())
    }
}
