//! Daemon mode tests: health endpoint, config, and channel resilience.

use crate::config::{Config, DaemonConfig};

// ── DaemonConfig ────────────────────────────────────────────────

#[test]
fn daemon_config_default_has_no_health_port() {
    let cfg = DaemonConfig::default();
    assert!(cfg.health_port.is_none());
    assert!(cfg.adopt_profiles);
}

/// The shutdown drain budget (#1086) must default without a config entry, and
/// take an explicit value when one is given — a daemon upgrading from an older
/// config has no `shutdown_drain_secs` key at all.
#[test]
fn daemon_config_shutdown_drain_defaults_and_overrides() {
    assert_eq!(
        DaemonConfig::default().shutdown_drain_secs,
        8,
        "an unconfigured daemon still needs a bounded drain budget"
    );

    let with_key: Config = toml::from_str(
        r#"
        [daemon]
        shutdown_drain_secs = 20
    "#,
    )
    .unwrap();
    assert_eq!(with_key.daemon.shutdown_drain_secs, 20);

    let without_key: Config = toml::from_str("[daemon]\nadopt_profiles = true\n").unwrap();
    assert_eq!(
        without_key.daemon.shutdown_drain_secs, 8,
        "a config written before #1086 must still deserialize"
    );
}

/// The shutdown kill's budget (#1173) defaults without a config entry, exactly
/// as the drain's does — a daemon upgrading from an older config has neither
/// key.
#[test]
fn daemon_config_shutdown_kill_defaults_and_overrides() {
    assert_eq!(
        DaemonConfig::default().shutdown_kill_secs,
        5,
        "an unconfigured daemon still needs a bounded kill budget"
    );

    let with_key: Config = toml::from_str(
        r#"
        [daemon]
        shutdown_kill_secs = 12
    "#,
    )
    .unwrap();
    assert_eq!(with_key.daemon.shutdown_kill_secs, 12);

    let without_key: Config = toml::from_str("[daemon]\nadopt_profiles = true\n").unwrap();
    assert_eq!(
        without_key.daemon.shutdown_kill_secs, 5,
        "a config written before #1173 must still deserialize"
    );
}

/// The kill defaults ON, and only an explicit `false` turns it off.
///
/// The default is the whole point of the issue: a run still in the roster is a
/// run this process owns, and leaving it behind orphans it. An operator who
/// wants a job to outlive a restart has to say so.
#[test]
fn daemon_config_kill_detached_defaults_on_and_can_be_disabled() {
    assert!(
        DaemonConfig::default().kill_detached_on_shutdown,
        "the kill must be the default — an orphaned run is the bug"
    );

    let off: Config = toml::from_str(
        r#"
        [daemon]
        kill_detached_on_shutdown = false
    "#,
    )
    .unwrap();
    assert!(
        !off.daemon.kill_detached_on_shutdown,
        "an explicit opt-out must be honoured"
    );

    let without_key: Config = toml::from_str("[daemon]\n").unwrap();
    assert!(
        without_key.daemon.kill_detached_on_shutdown,
        "a config written before #1173 must default to the safe answer"
    );
}

/// Both shutdown budgets must fit inside the unit's stop timeout (#1086/#1173).
///
/// `TimeoutStopUSec` on the installed unit is 1 min 30 s. A budget that spends
/// it all — or a raised default that quietly outlives it — means systemd sends
/// SIGKILL mid-shutdown, which is the very thing this drain exists to avoid:
/// no terminal record, no honest report, work killed by an accounting timeout
/// instead of by a decision.
///
/// The assertion is on the SUM, not on either key alone: the two are spent one
/// after the other inside the same window.
#[test]
fn shutdown_budget_fits_stop_timeout() {
    /// The installed unit's `TimeoutStopUSec=1min 30s`, in seconds.
    const UNIT_STOP_TIMEOUT_SECS: u64 = 90;

    let cfg = DaemonConfig::default();
    let budget = cfg.shutdown_drain_secs + cfg.shutdown_kill_secs;
    assert!(
        budget < UNIT_STOP_TIMEOUT_SECS,
        "the drain ({}) plus the kill ({}) must leave room inside the unit's {UNIT_STOP_TIMEOUT_SECS}s \
         stop timeout, got {budget}s",
        cfg.shutdown_drain_secs,
        cfg.shutdown_kill_secs
    );
}

#[test]
fn daemon_config_deserializes_health_port() {
    let toml_str = r#"
        [daemon]
        health_port = 8080
        adopt_profiles = false
    "#;
    let config: Config = toml::from_str(toml_str).unwrap();
    assert_eq!(config.daemon.health_port, Some(8080));
    assert!(!config.daemon.adopt_profiles);
}

#[test]
fn daemon_config_deserializes_empty() {
    let toml_str = r#"
        [daemon]
    "#;
    let config: Config = toml::from_str(toml_str).unwrap();
    assert!(config.daemon.health_port.is_none());
    assert!(config.daemon.adopt_profiles);
}

#[test]
fn daemon_config_missing_section_uses_default() {
    let toml_str = "";
    let config: Config = toml::from_str(toml_str).unwrap();
    assert!(config.daemon.health_port.is_none());
    assert!(config.daemon.adopt_profiles);
}

#[test]
fn config_default_includes_daemon() {
    let config = Config::default();
    assert!(config.daemon.health_port.is_none());
}

// ── Health endpoint ─────────────────────────────────────────────

#[tokio::test]
async fn health_endpoint_returns_ok() {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    // Build the same router as daemon_health::serve
    let app = Router::new().route(
        "/health",
        get(|| async {
            axum::Json(serde_json::json!({
                "status": "ok",
                "version": crate::VERSION,
                "mode": "daemon",
            }))
        }),
    );

    let req = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["mode"], "daemon");
    assert_eq!(json["version"], crate::VERSION);
}

#[tokio::test]
async fn health_endpoint_wrong_path_returns_404() {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    let app = Router::new().route(
        "/health",
        get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
    );

    let req = Request::builder()
        .uri("/wrong")
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── CLI provider listing (configured_providers) ─────────────────

#[test]
fn cli_providers_always_listed() {
    // CLI providers (claude-cli, opencode-cli) should appear in configured_providers
    // even without any config, since they don't need API keys.
    let providers = crate::config::ProviderConfigs::default();
    let configured = crate::utils::providers::configured_providers(&providers);
    let ids: Vec<&str> = configured.iter().map(|(id, _)| id.as_str()).collect();
    assert!(
        ids.contains(&"claude-cli"),
        "claude-cli should always be listed"
    );
    assert!(
        ids.contains(&"opencode-cli"),
        "opencode-cli should always be listed"
    );
}

#[test]
fn api_key_providers_not_listed_without_key() {
    // Providers that need API keys should NOT appear without one
    let providers = crate::config::ProviderConfigs::default();
    let configured = crate::utils::providers::configured_providers(&providers);
    let ids: Vec<&str> = configured.iter().map(|(id, _)| id.as_str()).collect();
    assert!(!ids.contains(&"anthropic"));
    assert!(!ids.contains(&"openai"));
    assert!(!ids.contains(&"gemini"));
}

#[test]
fn api_key_provider_listed_with_key() {
    use crate::config::{ProviderConfig, ProviderConfigs};
    let providers = ProviderConfigs {
        anthropic: Some(ProviderConfig {
            api_key: Some("sk-test-key".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let configured = crate::utils::providers::configured_providers(&providers);
    let ids: Vec<&str> = configured.iter().map(|(id, _)| id.as_str()).collect();
    assert!(ids.contains(&"anthropic"));
}
