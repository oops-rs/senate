//! Adapt the bridge's authenticated network or in-process client to the seat driver
//! (senate-a2a's [`SenateApi`]), here beside [`ApiClient`] itself.
use crate::client::ApiClient;
use async_trait::async_trait;
use senate_a2a::{SenateApi, SenateStream};
use senate_core::api::{Heartbeat, Me, PresencePage};
use senate_core::{CommitteeId, Event, NewEvent, SenatorName, Seq};

#[async_trait]
impl SenateApi for ApiClient {
    async fn me(&self) -> anyhow::Result<Me> {
        Ok(self.me().await?)
    }
    async fn append(&self, event: &NewEvent) -> anyhow::Result<Event> {
        Ok(self.append(event).await?.event)
    }
    async fn event(&self, committee: &CommitteeId, seq: Seq) -> anyhow::Result<Option<Event>> {
        let page = self
            .events(committee, Seq(seq.0.saturating_sub(1)), Some(1))
            .await?;
        Ok(page
            .events
            .into_iter()
            .filter_map(|e| serde_json::from_value::<Event>(e).ok())
            .find(|e| e.seq == seq))
    }
    async fn thread(&self, committee: &CommitteeId, root: Seq) -> anyhow::Result<Vec<Event>> {
        let mut after = Seq(root.0.saturating_sub(1));
        let mut events = Vec::new();
        loop {
            let page = self.events(committee, after, Some(500)).await?;
            let next = page.events.last().and_then(crate::client::seq_of);
            events.extend(
                page.events
                    .into_iter()
                    .filter_map(|e| serde_json::from_value::<Event>(e).ok())
                    .filter(|e| e.seq == root || e.thread == Some(root)),
            );
            let Some(next) = next.filter(|n| *n > after && page.has_more) else {
                break;
            };
            after = next;
        }
        Ok(events)
    }
    async fn delegation(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> anyhow::Result<Option<senate_core::DelegationPermit>> {
        Ok(self.delegation(committee, seq).await?)
    }
    async fn heartbeat(
        &self,
        committee: &CommitteeId,
        heartbeat: &Heartbeat,
    ) -> anyhow::Result<()> {
        Ok(self.heartbeat(committee, heartbeat).await?)
    }
    async fn presence(&self, committee: &CommitteeId) -> anyhow::Result<PresencePage> {
        Ok(self.presence(committee).await?)
    }
    async fn cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: &SenatorName,
    ) -> anyhow::Result<Seq> {
        Ok(self.cursor(committee, name, Some(senator)).await?)
    }
    async fn put_cursor(
        &self,
        committee: &CommitteeId,
        name: &str,
        senator: &SenatorName,
        seq: Seq,
    ) -> anyhow::Result<()> {
        self.put_cursor(committee, name, Some(senator), seq).await?;
        Ok(())
    }
    async fn stream(
        &self,
        committee: &CommitteeId,
        after: Seq,
        senator: &SenatorName,
    ) -> anyhow::Result<SenateStream> {
        Ok(senate_a2a::sse_stream(
            self.open_stream(committee, after, senator).await?,
        ))
    }
}
