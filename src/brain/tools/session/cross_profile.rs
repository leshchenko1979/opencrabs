//! Cross-profile `session_notify` transport (#1301).
//!
//! A `oc://profile/<name>/session/<uuid>` target names a session living on
//! ANOTHER profile's database: this process cannot reach its queue, so the
//! only honest path is that profile's A2A `session/notify` JSON-RPC method —
//! the same one the CLI verb posts (#23) — over the endpoint the profile
//! directory derives ([`resolve_profile_endpoint`]).
//!
//! Kept in its own module so the routing decision in `notify.rs` stays
//! readable and the dialable surface is one function.
//!
//! WIRE SHAPE (#1301): the params are `session_id`, `message`, `notify_id`,
//! `from_addr`, `from_name?`, `reply?`, `delivery?`, `goal`, `goal_max_turns`
//! — the same names the A2A handler reads, and the same header vocabulary
//! `notify_header` owns (`reply=no|sender|owner`). The retry leg is the
//! CLI verb's own [`post_jsonrpc_with`] with its budget capped by the
//! caller's timeout, so a cross-profile push cannot outwait the turn budget
//! that frames it.

use crate::brain::agent::service::notify_header::Reply;
use crate::brain::agent::service::notify_policy::DeliveryMode;

/// Cross-profile delivery request, already validated by the caller.
pub(crate) struct RemoteNotify<'a> {
    pub profile: &'a str,
    pub session: uuid::Uuid,
    pub message: &'a str,
    /// The return-address URL stamped on the receiving header
    /// (`oc://profile/<own>/session/<uuid>` — the sender's own mailbox).
    pub from_addr: &'a str,
    /// The sender's display NAME (never rendered from the address).
    pub from_name: Option<&'a str>,
    pub reply: Reply,
    pub mode: &'a DeliveryMode,
    pub notify_id: uuid::Uuid,
    /// A goal to set on the target session, forwarded as-is.
    pub goal: Option<&'a str>,
    pub goal_max_turns: Option<u32>,
    /// The CALLER's turn budget in seconds (`ToolExecutionContext::timeout_secs`).
    /// The transport leg's retry budget is this capped by the CLI's own
    /// [`DEFAULT_RETRY_BUDGET`], so a cross-profile push cannot outwait the
    /// turn that frames it.
    pub timeout_secs: u64,
}

/// Send one `session/notify` JSON-RPC call to `req.profile`'s gateway.
///
/// `Ok(detail)` is the gateway's human detail on a successful outcome;
/// `Err(reason)` is a user-facing refusal (unknown/disabled profile, or a
/// transport failure). The outcome vocabulary is the gateway's own
/// (`no_route`, `delivered`, …) — surfaced as text, never re-invented here.
pub(crate) async fn send_remote(req: RemoteNotify<'_>) -> std::result::Result<String, String> {
    let (base_url, api_key) =
        crate::brain::tools::profile_list::resolve_profile_endpoint(req.profile)?;
    send_to_endpoint(&base_url, api_key.as_deref(), &req).await
}

/// The JSON-RPC request body for one `session/notify` call (#1301): the ONE
/// place the wire shape is assembled, so the tests can assert which keys are
/// ABSENT (a `Reply::No` sends no `reply`, no `from_name`, no `delivery`).
pub(crate) fn request_body(req: &RemoteNotify<'_>) -> serde_json::Value {
    let mut delivery = serde_json::json!({});
    match req.mode {
        DeliveryMode::TurnEnd => {}
        DeliveryMode::Interrupt => delivery["mode"] = serde_json::json!("interrupt"),
        DeliveryMode::Quiet {
            quiet_for,
            max_delay,
        } => {
            delivery["mode"] = serde_json::json!("quiet");
            delivery["quiet_for_secs"] = serde_json::json!(quiet_for.as_secs());
            delivery["max_delay_secs"] = serde_json::json!(max_delay.as_secs());
        }
    }
    let mut params = serde_json::json!({
        "session_id": req.session.to_string(),
        "message": req.message,
        "notify_id": req.notify_id.to_string(),
        "from_addr": req.from_addr,
    });
    if let Some(name) = req.from_name {
        params["from_name"] = serde_json::json!(name);
    }
    if let Some(token) = req.reply.token() {
        params["reply"] = serde_json::json!(token);
    }
    if let Some(goal) = req.goal {
        params["goal"] = serde_json::json!(goal);
    }
    if let Some(max_turns) = req.goal_max_turns {
        params["goal_max_turns"] = serde_json::json!(max_turns);
    }
    if !delivery.as_object().is_some_and(|o| o.is_empty()) {
        params["delivery"] = delivery;
    }
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/notify",
        "params": params,
    })
}

/// The transport half, split out with the endpoint passed in (#1301): the
/// profile directory decides WHERE to dial ([`send_remote`]), while the wire
/// shape — method, params, outcome vocabulary — is pinned by tests against a
/// mockito server without touching a live profile registry.
pub(crate) async fn send_to_endpoint(
    base_url: &str,
    api_key: Option<&str>,
    req: &RemoteNotify<'_>,
) -> std::result::Result<String, String> {
    let url = format!("{base_url}/a2a/v1");

    let body = request_body(req);

    let budget = std::time::Duration::from_secs(req.timeout_secs)
        .min(crate::cli::session_notify::DEFAULT_RETRY_BUDGET);
    let result = crate::cli::session_notify::post_jsonrpc_with(
        &url,
        api_key,
        &body,
        budget,
        crate::cli::session_notify::REQUEST_TIMEOUT,
    )
    .await?;
    let outcome = result
        .get("outcome")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let detail = result
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    if outcome == "delivered" || outcome == "deferred" || outcome == "parked" {
        Ok(detail)
    } else {
        Err(format!(
            "remote profile '{}' answered '{outcome}': {detail}",
            req.profile
        ))
    }
}
