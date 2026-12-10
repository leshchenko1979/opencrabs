//! Regression tests for #1215: the A2A gateway and the RSI engine build agents
//! with `headless = false`, so `suggest_options` stayed registered and the brain
//! kept advertising it. An A2A caller is a remote RPC client and an RSI cycle
//! runs unattended in the daemon, so on both surfaces the tool could only park a
//! verdict nobody would ever see.
//!
//! The fix cannot flip `ChannelFactory::set_headless` — that flag is ONE
//! `AtomicBool` shared by every channel the factory builds, so doing it from the
//! A2A spawn site would have taken Telegram, Discord, Slack and WhatsApp
//! headless with it. `create_agent_service_with_headless` therefore overrides
//! the flag for a single agent, and the third test here pins that the override
//! does NOT leak back into the shared factory state.

use crate::brain::provider::Provider;
use crate::channels::ChannelFactory;
use crate::config::Config;
use crate::db::Database;
use crate::services::ServiceContext;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, watch};

use super::agent_service_mocks::MockProvider;

async fn test_factory() -> ChannelFactory {
    let db = Database::connect_in_memory().await.unwrap();
    let context = ServiceContext::new(db.pool().clone());
    let (_, config_rx) = watch::channel(Config::default());
    ChannelFactory::new(
        Arc::new(MockProvider) as Arc<dyn Provider>,
        context,
        "test brain".to_string(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/oc_test_brain"),
        Arc::new(Mutex::new(None)),
        config_rx,
    )
}

/// Baseline: an interactive factory builds interactive agents, so the two
/// tests below cannot pass trivially.
#[tokio::test]
async fn default_factory_builds_interactive_agents() {
    let factory = test_factory().await;
    let service = factory.create_agent_service().await;
    assert!(
        !service.is_headless(),
        "a factory that never set headless must build an interactive agent (#1215)"
    );
}

/// The A2A spawn site's call shape: `Some(true)` forces headless for this one
/// agent without touching the factory's shared flag.
#[tokio::test]
async fn headless_override_forces_headless_for_one_agent() {
    let factory = test_factory().await;
    let service = factory
        .create_agent_service_with_headless(None, None, Some(true))
        .await;
    assert!(
        service.is_headless(),
        "Some(true) must build a headless agent — the A2A gateway has no live user (#1215)"
    );
}

/// The trap the fix exists to avoid: the override must be per-CALL. If it wrote
/// the factory's `AtomicBool`, every later channel agent would silently inherit
/// it and lose `suggest_options`.
#[tokio::test]
async fn headless_override_does_not_leak_into_shared_factory_state() {
    let factory = test_factory().await;
    let _headless = factory
        .create_agent_service_with_headless(None, None, Some(true))
        .await;
    let next = factory.create_agent_service().await;
    assert!(
        !next.is_headless(),
        "a per-call override must not mutate the factory's shared headless flag (#1215)"
    );
}

/// `None` keeps the factory default, so the wrapper `create_agent_service_full`
/// (which passes `None`) still honours `set_headless` for the cron daemon.
#[tokio::test]
async fn none_defers_to_the_factory_flag() {
    let factory = test_factory().await;
    factory.set_headless(true);
    let service = factory
        .create_agent_service_with_headless(None, None, None)
        .await;
    assert!(
        service.is_headless(),
        "None must defer to the factory's own headless flag (#1215)"
    );
}
