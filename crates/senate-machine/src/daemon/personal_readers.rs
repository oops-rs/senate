//! A snapshot immediately before each new personal write. This does not
//! lock out a reconnect while the server commits. Always check again on retry.
use super::*;

impl Shared {
    // Called by the issue and dispatch paths when integrated.
    #[allow(dead_code)]
    pub(crate) fn personal_readers_ready(&self) -> Result<(), IpcError> {
        let blocked = |reason: &str| {
            IpcError::new(
                codes::BAD_REQUEST,
                format!(
                    "Personal write blocked: {reason}. Upgrade and reconnect all paired readers or revoke unused pairings. Remove unverified external access before retrying."
                ),
            )
        };
        if !self.config.token.is_empty() {
            return Err(blocked("configured bearer token"));
        }
        let desk = self
            .personal
            .as_ref()
            .ok_or_else(|| blocked("no local control plane"))?;
        if let Some(reason) = desk.reader_blocker() {
            return Err(blocked(reason));
        }
        if self
            .observe
            .as_ref()
            .is_some_and(|registry| !registry.list().is_empty())
        {
            return Err(blocked("active observer grants"));
        }
        if self.uplink.is_some() || !lock(&self.children).is_empty() {
            return Err(blocked("uplink or child Senate"));
        }
        let people = lock(&self.senate);
        if !people
            .as_ref()
            .is_some_and(|(_, known)| known == &People::new([self.config.person.clone()]))
        {
            return Err(blocked("unverified roster or other principals"));
        }
        drop(people);
        if !self.config.a2a_secretaries.is_empty()
            || !self.config.managed.a2a_senators.is_empty()
            || !self.config.managed.acp_senators.is_empty()
            || !lock(&self.server_managed).is_empty()
        {
            return Err(blocked("configured A2A or ACP seats"));
        }
        let devices = match self.remote.get() {
            Some(service) => service
                .personal_devices()
                .map_err(|reason| blocked(&reason))?,
            None => {
                // Listener startup is asynchronous and it can be disabled
                // while the administrator still has paired devices on record.
                let profile = crate::remote::authority_for(&Paths::new(&self.home))
                    .and_then(|store| store.read())
                    .map_err(|_| blocked("cannot verify remote pairings"))?;
                if !profile
                    .live_devices(chrono::Utc::now().timestamp())
                    .is_empty()
                {
                    return Err(blocked("paired devices without an active listener"));
                }
                Vec::new()
            }
        };
        self.machines
            .check_personal_nodes(&devices)
            .map_err(|reason| blocked(&reason))
    }
}
