//! Cross-profile `session_notify` transport (#1301).
//!
//! `oc://profile/<name>/session/<uuid>` names a session that lives on ANOTHER
//! profile's database. This process cannot reach that queue, so the dialer
//! ([`crate::brain::tools::session::cross_profile::send_remote`]) posts the
//! A2A `session/notify` JSON-RPC method to that profile's gateway — the same
//! leg the CLI verb uses (#23, #857).
//!
//! The gateway's address comes from the profile registry (`profiles.toml`)
//! plus the profile's own `config.toml` `[a2a]` table, so these tests point
//! `$HOME` at a throwaway directory carrying one scripted profile whose
//! `advertise_url` is a mockito server. What matters here is the WIRE SHAPE —
//! method, `session_id`, `message`, `notify_id`, `from_addr`, `from_name`,
//! `reply`, the delivery frame, the goal forwarding — and the
//! outcome→verdict mapping, not the retry loop (pinned in
//! `cli_session_notify_retry_test.rs`).

use std::ffi::OsString;

use crate::brain::agent::service::notify_header::Reply;
use crate::brain::agent::service::notify_policy::DeliveryMode;
use crate::brain::tools::session::SessionNotifyTool;
use crate::brain::tools::session::cross_profile::{RemoteNotify, send_remote, send_to_endpoint};
use crate::brain::tools::r#trait::{Tool, ToolExecutionContext};

/// The A2A gateway path the dialer appends to the profile's base URL.
const GATEWAY_PATH: &str = "/a2a/v1";

/// A throwaway `$HOME` holding one profile registered in `profiles.toml` with
/// a scripted `[a2a]` table. Restores `$HOME` on drop.
struct TempHomeGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_home: Option<OsString>,
    prev_userprofile: Option<OsString>,
    _home: tempfile::TempDir,
}

impl Drop for TempHomeGuard {
    fn drop(&mut self) {
        // SAFETY: HOME_ENV_LOCK is still held (dropped last), so no other
        // test can be reading HOME while it is restored.
        unsafe {
            match self.prev_home.take() {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match self.prev_userprofile.take() {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }
}

/// Register `profile` in a fresh `$HOME/.opencrabs/profiles.toml` and write its
/// `config.toml` `[a2a]` table, then point `$HOME` at it.
fn temp_home_with_profile(profile: &str, a2a_toml: &str) -> TempHomeGuard {
    let home = tempfile::TempDir::new().expect("temp home");
    let base = home.path().join(".opencrabs");
    let profile_dir = base.join("profiles").join(profile);
    std::fs::create_dir_all(&profile_dir).expect("profile dir");
    let registry = format!(
        "[profiles.{profile}]\nname = \"{profile}\"\ncreated_at = \"2026-01-01T00:00:00+00:00\"\n"
    );
    std::fs::write(base.join("profiles.toml"), registry).expect("registry");
    std::fs::write(
        profile_dir.join("config.toml"),
        format!("[a2a]\n{a2a_toml}"),
    )
    .expect("profile config");

    let lock = crate::tests::HOME_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev_home = std::env::var_os("HOME");
    let prev_userprofile = std::env::var_os("USERPROFILE");
    // SAFETY: HOME_ENV_LOCK serializes HOME mutation for the guard's lifetime.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("USERPROFILE", home.path());
    }
    TempHomeGuard {
        _lock: lock,
        prev_home,
        prev_userprofile,
        _home: home,
    }
}

fn rpc_result(outcome: &str, detail: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": { "outcome": outcome, "detail": detail },
    })
    .to_string()
}

#[tokio::test]
async fn cross_profile_posts_session_notify_with_from_addr_and_reply() {
    let mut server = mockito::Server::new_async().await;
    let session = uuid::Uuid::new_v4();
    let caller = uuid::Uuid::new_v4();
    let notify_id = uuid::Uuid::new_v4();
    let from_addr = format!("oc://profile/ops/session/{caller}");

    let mock = server
        .mock("POST", GATEWAY_PATH)
        .match_header("authorization", "Bearer peer-key")
        .match_body(mockito::Matcher::PartialJson(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/notify",
            "params": {
                "session_id": session.to_string(),
                "message": "ping",
                "from_addr": from_addr.as_str(),
                "from_name": "Ops Lane",
                "reply": "sender",
                "goal": "converge on #1301",
                "goal_max_turns": 7,
                "notify_id": notify_id.to_string(),
            }
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_result("delivered", "delivered to session on the peer"))
        .expect(1)
        .create_async()
        .await;

    let detail = send_to_endpoint(
        &server.url(),
        Some("peer-key"),
        &RemoteNotify {
            profile: "mockpeer",
            session,
            message: "ping",
            from_addr: &from_addr,
            from_name: Some("Ops Lane"),
            reply: Reply::Sender,
            mode: &DeliveryMode::TurnEnd,
            notify_id,
            goal: Some("converge on #1301"),
            goal_max_turns: Some(7),
            timeout_secs: 60,
        },
    )
    .await
    .expect("the peer's gateway answered delivered");

    assert_eq!(detail, "delivered to session on the peer");
    mock.assert_async().await;
}

#[test]
fn a_no_reply_sends_no_reply_key_and_no_from_name_when_unset() {
    // The ABSENCE is asserted on the assembled body itself: a `Reply::No`
    // frame with no name, goal or non-default delivery carries only the four
    // required params (the regex engine mockito uses has no lookahead, so a
    // matcher cannot prove an absence).
    let req = RemoteNotify {
        profile: "mockpeer",
        session: uuid::Uuid::new_v4(),
        message: "bare",
        from_addr: "oc://profile/ops/session/00000000-0000-0000-0000-000000000001",
        from_name: None,
        reply: Reply::No,
        mode: &DeliveryMode::TurnEnd,
        notify_id: uuid::Uuid::new_v4(),
        goal: None,
        goal_max_turns: None,
        timeout_secs: 5,
    };
    let body = crate::brain::tools::session::cross_profile::request_body(&req);
    assert_eq!(body["method"], "session/notify");
    assert_eq!(body["jsonrpc"], "2.0");
    let params = body["params"].as_object().expect("params object");
    let mut keys: Vec<&str> = params.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["from_addr", "message", "notify_id", "session_id"]
    );
}

#[tokio::test]
async fn cross_profile_forwards_the_quiet_delivery_frame() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", GATEWAY_PATH)
        .match_body(mockito::Matcher::PartialJson(serde_json::json!({
            "method": "session/notify",
            "params": {
                "delivery": {
                    "mode": "quiet",
                    "quiet_for_secs": 90,
                    "max_delay_secs": 600,
                }
            }
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_result("deferred", "deferred on the peer"))
        .expect(1)
        .create_async()
        .await;

    let mode = DeliveryMode::Quiet {
        quiet_for: std::time::Duration::from_secs(90),
        max_delay: std::time::Duration::from_secs(600),
    };
    let detail = send_to_endpoint(
        &server.url(),
        None,
        &RemoteNotify {
            profile: "mockpeer",
            session: uuid::Uuid::new_v4(),
            message: "later",
            from_addr: "oc://profile/ops/session/00000000-0000-0000-0000-000000000001",
            from_name: None,
            reply: Reply::No,
            mode: &mode,
            notify_id: uuid::Uuid::new_v4(),
            goal: None,
            goal_max_turns: None,
            timeout_secs: 30,
        },
    )
    .await
    .expect("deferred is an accepted outcome");

    assert_eq!(detail, "deferred on the peer");
    mock.assert_async().await;
}

#[tokio::test]
async fn a_non_delivery_outcome_from_the_peer_is_an_error() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", GATEWAY_PATH)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_result("no_route", "no live route for session"))
        .expect(1)
        .create_async()
        .await;

    let err = send_to_endpoint(
        &server.url(),
        None,
        &RemoteNotify {
            profile: "mockpeer",
            session: uuid::Uuid::new_v4(),
            message: "ping",
            from_addr: "oc://profile/ops/session/00000000-0000-0000-0000-000000000001",
            from_name: None,
            reply: Reply::No,
            mode: &DeliveryMode::TurnEnd,
            notify_id: uuid::Uuid::new_v4(),
            goal: None,
            goal_max_turns: None,
            timeout_secs: 30,
        },
    )
    .await
    .expect_err("no_route is not a delivery");

    assert!(
        err.contains("remote profile 'mockpeer' answered 'no_route'"),
        "got: {err:?}"
    );
    assert!(err.contains("no live route for session"), "got: {err:?}");
    mock.assert_async().await;
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn an_a2a_disabled_profile_is_refused_before_any_dial() {
    let mut server = mockito::Server::new_async().await;
    let never = server
        .mock("POST", GATEWAY_PATH)
        .expect(0)
        .create_async()
        .await;

    let _home = temp_home_with_profile(
        "offpeer",
        &format!("enabled = false\nadvertise_url = \"{}\"\n", server.url()),
    );

    let err = send_remote(RemoteNotify {
        profile: "offpeer",
        session: uuid::Uuid::new_v4(),
        message: "ping",
        from_addr: "oc://profile/ops/session/00000000-0000-0000-0000-000000000001",
        from_name: None,
        reply: Reply::No,
        mode: &DeliveryMode::TurnEnd,
        notify_id: uuid::Uuid::new_v4(),
        goal: None,
        goal_max_turns: None,
        timeout_secs: 30,
    })
    .await
    .expect_err("a disabled gateway cannot be dialed");

    assert!(err.contains("a2a disabled"), "got: {err:?}");
    never.assert_async().await;
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn an_unknown_profile_lists_the_valid_roster() {
    let _home = temp_home_with_profile("mockpeer", "enabled = true\n");

    let err = send_remote(RemoteNotify {
        profile: "ghost",
        session: uuid::Uuid::new_v4(),
        message: "ping",
        from_addr: "oc://profile/ops/session/00000000-0000-0000-0000-000000000001",
        from_name: None,
        reply: Reply::No,
        mode: &DeliveryMode::TurnEnd,
        notify_id: uuid::Uuid::new_v4(),
        goal: None,
        goal_max_turns: None,
        timeout_secs: 30,
    })
    .await
    .expect_err("an unknown profile is refused");

    assert!(err.contains("Unknown profile 'ghost'"), "got: {err:?}");
    assert!(
        err.contains("mockpeer"),
        "roster must list the peer: {err:?}"
    );
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn session_notify_tool_routes_a_foreign_profile_target_over_the_gateway() {
    let mut server = mockito::Server::new_async().await;
    let peer_session = uuid::Uuid::new_v4();
    let caller = uuid::Uuid::new_v4();
    let own_profile = crate::config::profile::current_profile_name();
    let expected_from = format!("oc://profile/{own_profile}/session/{caller}");

    let mock = server
        .mock("POST", GATEWAY_PATH)
        .match_body(mockito::Matcher::PartialJson(serde_json::json!({
            "method": "session/notify",
            "params": {
                "session_id": peer_session.to_string(),
                "message": "cross-profile ping",
                "from_addr": expected_from.as_str(),
                "reply": "owner",
            }
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(rpc_result("delivered", "delivered"))
        .expect(1)
        .create_async()
        .await;

    let _home = temp_home_with_profile(
        "mockpeer",
        &format!("enabled = true\nadvertise_url = \"{}\"\n", server.url()),
    );

    let context = ToolExecutionContext::new(caller);
    let outcome = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": format!("oc://profile/mockpeer/session/{peer_session}"),
                "message": "cross-profile ping",
                "reply": "owner"
            }),
            &context,
        )
        .await
        .expect("the tool returns a verdict");

    assert!(outcome.success, "cross-profile delivery: {outcome:?}");
    assert_eq!(
        outcome.metadata.get("notify_state").map(String::as_str),
        Some("delivered")
    );
    assert_eq!(
        outcome.metadata.get("notify_profile").map(String::as_str),
        Some("mockpeer")
    );
    let expected_target = format!("mockpeer:{peer_session}");
    assert_eq!(
        outcome.metadata.get("notify_target").map(String::as_str),
        Some(expected_target.as_str())
    );
    mock.assert_async().await;
}

#[tokio::test]
#[expect(clippy::await_holding_lock)]
async fn confirm_is_refused_for_a_cross_profile_target() {
    let session = uuid::Uuid::new_v4();
    let context = ToolExecutionContext::new(uuid::Uuid::new_v4());
    let err = SessionNotifyTool
        .execute(
            serde_json::json!({
                "target_session": format!("oc://profile/mockpeer/session/{session}"),
                "message": "ping",
                "confirm": true
            }),
            &context,
        )
        .await
        .expect_err("confirm cannot be honoured across profiles");
    assert!(err.to_string().contains("confirm"), "{err}");
    assert!(err.to_string().contains("cross-profile"), "{err}");
}
