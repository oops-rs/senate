//! `[[schedules]]` and `[[webhooks]]`, which a standing order replaces.
use serde::{Deserialize, de::IgnoredAny};

use crate::Locale;

/// What a configuration file still has of them.
#[derive(Default, Deserialize)]
pub struct FormerTriggers {
    #[serde(default)]
    schedules: Vec<IgnoredAny>,
    #[serde(default)]
    webhooks: Vec<IgnoredAny>,
}

impl FormerTriggers {
    /// Nothing starts with one: it would stop without a word.
    pub fn check(&self, l: Locale) -> Result<(), String> {
        if self.schedules.is_empty() && self.webhooks.is_empty() {
            return Ok(());
        }
        Err(l
            .pick(
                "此版本不再支持 [[schedules]] 和 [[webhooks]]。改用常设令（`senate order propose`），它可以按计划运行，也可以接收外部系统的投递。然后从配置里删掉这些表。",
                "This version runs no [[schedules]] and receives no [[webhooks]]. Propose a standing order instead (`senate order propose`): it runs on a schedule, on what another system delivers, or on both. Then take the tables out of the configuration.",
            )
            .into())
    }
}
