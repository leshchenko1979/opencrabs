//! Prompt-cache stability of the system brain (#657, #681, #693, #153).
//!
//! The cached prefix must stay byte-stable across turns so the provider prompt
//! cache hits. #657 first achieved this by making Runtime Info date-only. #658
//! then split the volatile Runtime Info block out into a second, uncached system
//! block — and #693 removed that split, because an array-shaped 2-part system
//! message makes the [OI]-compatible endpoints stop emitting tool calls. The
//! whole system prompt now goes out as ONE string on every provider.
//!
//! So the invariant these tests lock is narrower than the old split tests': the
//! system prompt is byte-stable across builds within the same UTC day, and a
//! request carries exactly one system payload — never a pair of blocks.
//!
//! Under #153, Runtime Info carries `Current date: YYYY-MM-DD (UTC)` (date-only),
//! while live wall-clock awareness is injected into message-tail markers. That is
//! what keeps the system prompt byte-stable for 24h while preserving temporal
//! grounding, now that there is no uncached suffix to absorb a volatile value.

use crate::brain::prompt_builder::{BrainLoader, RuntimeInfo};
use crate::brain::provider::LLMRequest;
use crate::brain::provider::custom_openai_compatible::OpenAIProvider;
use tempfile::TempDir;

fn loader() -> (TempDir, BrainLoader) {
    let dir = TempDir::new().expect("tempdir");
    let loader = BrainLoader::new(dir.path().to_path_buf());
    (dir, loader)
}

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        model: Some("test-model".to_string()),
        provider: Some("test-provider".to_string()),
        working_directory: Some("~/srv/rs/opencrabs".to_string()),
    }
}

/// A rough `HH:MM:SS` detector — three colon-separated 2-digit runs.
fn contains_seconds_time(s: &str) -> bool {
    s.split_whitespace().any(|tok| {
        let parts: Vec<&str> = tok.split(':').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_digit()))
    })
}

#[test]
fn runtime_info_carries_date_only() {
    // #153: system prompt carries date-only. The block must render a YYYY-MM-DD
    // line without volatile time-of-day (seconds absent).
    for brain in [
        loader().1.build_system_brain(Some(&runtime_info()), true),
        loader().1.build_core_brain(Some(&runtime_info()), true),
    ] {
        assert!(
            brain.contains("Current date:"),
            "expected date-only line, got:\n{}",
            brain
                .lines()
                .filter(|l| l.contains("date") || l.contains("Runtime"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            !brain.contains("Current date & time:"),
            "system prompt should not contain volatile time-of-day"
        );
        assert!(
            !contains_seconds_time(&brain),
            "system prompt must not include HH:MM:SS"
        );
    }
}

#[test]
fn the_system_prompt_is_byte_stable_across_builds() {
    // The guard the removed split used to provide, restated for the single-string
    // shape: two builds from identical inputs must produce identical bytes, so
    // the provider's cached prefix survives the turn. A volatile value anywhere
    // in the prompt shows up here as a diff rather than as a silent cache miss.
    let (_dir, loader) = loader();
    let a = loader.build_system_brain(Some(&runtime_info()), true);
    let b = loader.build_system_brain(Some(&runtime_info()), true);
    assert_eq!(
        a, b,
        "the system prompt must be byte-stable across builds on the same UTC day"
    );
    assert!(
        !contains_seconds_time(&a),
        "a seconds-granular timestamp would break the cache on every turn"
    );
}

#[test]
fn with_system_produces_exactly_one_system_payload() {
    // #693, restated as an invariant: whatever the caller hands `with_system`
    // arrives as ONE string. There is no second block, no suffix field, and no
    // provider-side concatenation — a 2-part array-shaped system message is what
    // made the [OI]-compatible endpoints stop calling tools, so the shape is
    // asserted at the request boundary rather than trusted per provider.
    let brain = "--- SOUL.md ---\nbe kind\n\n--- Runtime Info ---\nModel: m\n";
    let req = LLMRequest::new("m", vec![]).with_system(brain);

    assert_eq!(req.system.as_deref(), Some(brain), "stored verbatim");
    assert_eq!(
        req.system_full().as_deref(),
        Some(brain),
        "system_full is the same single payload — it adds nothing"
    );
    assert!(
        req.system.as_deref().unwrap().contains("Runtime Info"),
        "the runtime block rides INSIDE the one payload, not beside it"
    );
    assert!(
        LLMRequest::new("m", vec![]).system_full().is_none(),
        "no system set -> no system payload at all"
    );

    // …and the encoder honours it: the wire body carries a STRING, not the
    // 2-part array that broke tool-calling. Asserted on the qwen path because
    // that is the target the array shape was introduced for and the one that
    // broke, so it is the path where a regression would land first.
    let provider = OpenAIProvider::with_base_url(
        "k".to_string(),
        "https://ws-x.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1/chat/completions"
            .to_string(),
    )
    .with_name("modelstudio");
    let encoded = provider
        .to_openai_request(LLMRequest::new("qwen3.8-max-preview", vec![]).with_system(brain));
    let val = serde_json::to_value(&encoded).expect("serializes");
    let sys = val["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .find(|m| m["role"] == "system")
        .expect("a system message is present");
    assert!(
        sys["content"].is_string(),
        "the system content must be one string, not an array: {}",
        sys["content"]
    );
    assert!(
        sys["content"].as_str().unwrap().contains("Runtime Info"),
        "and it still carries the runtime block"
    );
}
