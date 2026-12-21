//! The provider/model a child agent runs on (#1316, #1274).
//!
//! `spawn_agent` and `tell` resolve the same way: `[agent] subagent_provider` /
//! `subagent_model` in config.toml name the child's pair, and whichever value
//! is configured is normalised so `"custom:myprovider"` or
//! `"myprovider/some-model"` resolves to the provider it names instead of
//! failing to build.
//!
//! There is no per-call override (#1274). The routing decision belongs to the
//! operator's config, never to a model choosing mid-turn from a tool schema.

use crate::brain::provider_spec::{ProviderKey, normalize_in};
use crate::config::Config;

/// The resolved pair: `provider` is `None` when the config named none, in
/// which case both call sites fall back to `create_provider(&config)` —
/// `[agent] default_provider`, not the parent session's live pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildPair {
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Resolve and normalise the child's pair from config. Logs one warning naming
/// the canonical spelling when a correction was applied.
pub fn child_pair(config: &Config) -> ChildPair {
    let provider = config.agent.subagent_provider.as_deref();
    let model = config.agent.subagent_model.as_deref();

    let Some(provider) = provider else {
        return ChildPair {
            provider: None,
            model: model.map(str::to_string),
        };
    };

    let pair = normalize_in(config, ProviderKey::SUBAGENT, provider, model);
    if let Some(note) = pair.note.as_deref() {
        tracing::warn!(
            "Sub-agent provider corrected to '{}': {note}",
            pair.provider
        );
    }
    ChildPair {
        provider: Some(pair.provider),
        model: pair.model,
    }
}
