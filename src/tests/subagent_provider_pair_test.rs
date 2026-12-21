//! Child-agent provider/model resolution (#1316, #1274): the pair comes from
//! `[agent] subagent_provider` / `subagent_model` only, and the winning value
//! is normalised the way the RSI key is (#1314).
//!
//! There is no per-call arm any more (#1274): `child_pair` takes `&Config` and
//! nothing else, so the compile itself is the assertion that a caller cannot
//! route a single child on its own pair.
//! Fixtures are synthetic; no keys or user identifiers.

use crate::brain::tools::subagent::provider_pair::{ChildPair, child_pair};
use crate::config::Config;

fn config(json: &str) -> Config {
    serde_json::from_str(json).expect("fixture config")
}

fn with_custom() -> Config {
    config(
        r#"{
            "agent": {
                "subagent_provider": "custom:myprovider",
                "subagent_model": "some-model"
            },
            "providers": {
                "custom": { "myprovider": { "base_url": "http://localhost:1/v1", "api_key": "k" } }
            }
        }"#,
    )
}

#[test]
fn a_custom_prefixed_config_value_resolves_to_the_section_name() {
    let pair = child_pair(&with_custom());
    assert_eq!(
        pair,
        ChildPair {
            provider: Some("myprovider".into()),
            model: Some("some-model".into()),
        }
    );
}

#[test]
fn a_provider_value_naming_a_pair_is_split_into_provider_and_model() {
    let cfg = config(
        r#"{
            "agent": { "subagent_provider": "zhipu/glm-5.3" },
            "providers": {
                "zhipu": { "enabled": true, "api_key": "k" }
            }
        }"#,
    );
    let pair = child_pair(&cfg);
    assert_eq!(pair.provider.as_deref(), Some("zhipu"));
    assert_eq!(pair.model.as_deref(), Some("glm-5.3"));
}

#[test]
fn the_configured_model_key_wins_over_a_model_found_in_the_provider_value() {
    let cfg = config(
        r#"{
            "agent": {
                "subagent_provider": "zhipu/glm-5.3",
                "subagent_model": "glm-5.3-air"
            },
            "providers": { "zhipu": { "enabled": true, "api_key": "k" } }
        }"#,
    );
    let pair = child_pair(&cfg);
    assert_eq!(pair.provider.as_deref(), Some("zhipu"));
    assert_eq!(pair.model.as_deref(), Some("glm-5.3-air"));
}

#[test]
fn nothing_configured_means_inherit_the_parent() {
    let cfg = config(r#"{ "agent": {}, "providers": {} }"#);
    let pair = child_pair(&cfg);
    assert_eq!(pair.provider, None);
    assert_eq!(pair.model, None);
}

#[test]
fn a_bare_name_passes_through_untouched() {
    let cfg = config(
        r#"{
            "agent": { "subagent_provider": "minimax", "subagent_model": "MiniMax-M2" },
            "providers": { "minimax": { "enabled": true, "api_key": "k" } }
        }"#,
    );
    let pair = child_pair(&cfg);
    assert_eq!(pair.provider.as_deref(), Some("minimax"));
    assert_eq!(pair.model.as_deref(), Some("MiniMax-M2"));
}

#[test]
fn a_configured_model_without_a_provider_is_still_carried() {
    // The model alone is kept so the child's provider default is overridden;
    // the provider itself stays inherited (None).
    let cfg = config(r#"{ "agent": { "subagent_model": "some-model" }, "providers": {} }"#);
    let pair = child_pair(&cfg);
    assert_eq!(pair.provider, None);
    assert_eq!(pair.model.as_deref(), Some("some-model"));
}

// ─── Fail, don't substitute (#1274) ───────────────────────────────────────

/// The config path is the ONLY path left, so a configured provider that cannot
/// be built must refuse the spawn. The old warn-and-substitute branch belonged
/// to the per-call override; with it gone, no such branch may reappear in
/// either the spawn or the resume host path.
#[test]
fn a_failed_config_provider_is_an_error_not_a_substitution() {
    const SPAWN: &str = include_str!("../brain/tools/subagent_host/spawn.rs");
    const RESUME: &str = include_str!("../brain/tools/subagent_host/resume_run.rs");

    for (name, src) in [("spawn.rs", SPAWN), ("resume_run.rs", RESUME)] {
        assert!(
            !src.contains("falling back to parent"),
            "{name}: a failed configured provider must NOT fall back to the parent's provider (#1274)"
        );
        assert!(
            src.contains("could not be created"),
            "{name}: a failed configured provider must surface as an Err naming the provider (#1274)"
        );
    }
}

/// The factory half: an unbuildable provider name is an `Err`, which is what
/// the spawn and resume paths now propagate instead of substituting the
/// parent's provider.
#[tokio::test]
async fn create_provider_by_name_errors_on_an_unconfigured_provider() {
    let cfg = config(r#"{ "agent": {}, "providers": {} }"#);
    let result =
        crate::brain::provider::create_provider_by_name(&cfg, "definitely-not-a-provider").await;
    assert!(
        result.is_err(),
        "create_provider_by_name must Err on an unconfigured provider"
    );
}
