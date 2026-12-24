//! `session/notify` — mechanical session notifications for tooling (#23).
//!
//! Thin JSON-RPC wrapper over `session_routes::deliver_to_session`, the SAME
//! route the agent's `session_notify` tool uses, so external tooling (the
//! `opencrabs session notify` CLI verb and, on top of it, the oc-deploy
//! post-CI fan-out — #24) can post into a live session's queue.
//!
//! Zombie-wake guard (#17 class): the target must exist as a row in the
//! sessions table before the route table is touched at all. An unknown or
//! dead uuid (NO row — never one that merely changed state) yields
//! `no_route` without ever reaching `deliver_to_session`, whose local-route
//! fallback would otherwise inject the message into this process's own boot
//! channel — traffic resurrected for a session that is gone.
//!
//! ARCHIVED sessions are NOT dead (owner directive 2026-08-28): they pass
//! the gate like any live session and auto-route exactly as everywhere else
//! — an archived session whose channel a successor now occupies is
//! REDIRECTED to the occupant by the #19 machinery, with provenance
//! framing. Existence-gate only, never an activity-gate.
//!
//! SENDER FRAMING (owner amendment 2026-08-28, "Overridable"): the CLI lane
//! has no sender session (it is a separate process), so instead of the
//! agent tool's `from=<uuid>` the header stamps `from=cli:<label>` —
//! default [`DEFAULT_CLI_SENDER_LABEL`], overridable via the `sender`
//! param (CLI: `--sender`). The telegram echo surface renders the label
//! verbatim; the recipient's model still reads the mechanical frame.
//!
//! CROSS-PROFILE FRAMING (#1301): a `session_notify` forwarded from another
//! profile carries its return address as `from_addr` (a profile-scoped
//! session URL) and its display name as `from_name` — separate params, so
//! the address is never rendered and the name is. Header construction and
//! parsing live in `brain::agent::service::notify_header` (the ONE owner of
//! the three-line wire shape); this handler only validates the params and
//! calls its builder. `reply=sender` is REFUSED for a `cli:` sender (it has
//! no mailbox) — `reply=owner` or `no` only.
//!
//! RECEIPTS (`session/notify-status`, #199) are in-memory for THIS receiving
//! process: an id minted on another profile is visible only to the profile
//! whose gateway handled it.

use crate::a2a::types::*;
use crate::brain::agent::service::notify_header::{Reply, notify_frame, sanitize_name};
use crate::brain::agent::service::notify_policy::{
    CONFIRM_CAP, DeliveryMode, URGENT_FRAME, confirm_route, resolve_mode, validate_sender_label,
};
use crate::brain::agent::service::notify_receipts;
use crate::brain::agent::service::quiet_delivery;
use crate::brain::agent::service::session_routes::Delivery;
use crate::brain::agent::service::session_routes::deliver_to_session;
use crate::brain::agent::{PushOrigin, QueuedUserMessage};
use crate::services::{ServiceContext, SessionService};

// The `cli:<label>` prefix and its default label live in the header module
// (#1301) — ONE owner of the wire shape. Re-exported here so the telegram
// echo and the A2A test suites keep importing them from this path.
pub(crate) use crate::brain::agent::service::notify_header::{
    CLI_SENDER_PREFIX, DEFAULT_CLI_SENDER_LABEL,
};

/// Handle a `session/notify` JSON-RPC call (#23).
///
/// Business outcomes are returned as JSON-RPC SUCCESSES carrying
/// `{outcome, detail}` — the caller maps them to exit codes. The only
/// JSON-RPC errors this method emits are protocol-level (malformed params,
/// lookup failure), never delivery results.
pub async fn handle_session_notify(
    req_id: serde_json::Value,
    params: serde_json::Value,
    service_context: ServiceContext,
) -> JsonRpcResponse {
    let session_id = match params.get("session_id").and_then(serde_json::Value::as_str) {
        Some(raw) => match raw.parse::<uuid::Uuid>() {
            Ok(id) => id,
            Err(_) => {
                return JsonRpcResponse::error(
                    req_id,
                    error_codes::INVALID_PARAMS,
                    format!("'session_id' is not a valid UUID: {raw}"),
                );
            }
        },
        None => {
            return JsonRpcResponse::error(
                req_id,
                error_codes::INVALID_PARAMS,
                "'session_id' is required",
            );
        }
    };
    let message = match params.get("message").and_then(serde_json::Value::as_str) {
        Some(m) if !m.trim().is_empty() => m.to_string(),
        _ => {
            return JsonRpcResponse::error(
                req_id,
                error_codes::INVALID_PARAMS,
                "'message' is required and must be non-empty",
            );
        }
    };
    let title = params
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    // Sender label (#23): no sender session exists for the CLI lane, so the
    // label is carried verbatim — default DEFAULT_CLI_SENDER_LABEL,
    // overridable by the caller. Validation lives in the SHARED policy
    // module (fork #146) — the same rules the tool and the CLI verb run;
    // only the empty-label default differs (CLI lane defaults, not errors).
    //
    // #1301: a cross-profile `session_notify` arrives with its return address
    // as SEPARATE params — `from_addr` (a profile-scoped session URL) and
    // `from_name` (the sender's display name). The legacy `sender` stays the
    // CLI lane's label (#23); the two never mix.
    let from_addr = match params.get("from_addr") {
        None => None,
        Some(v) => {
            let raw = v.as_str().map(str::trim).unwrap_or("");
            let scoped = crate::channels::target_resolver::session_address(raw)
                .is_some_and(|a| a.profile.is_some());
            if !scoped {
                return JsonRpcResponse::error(
                    req_id,
                    error_codes::INVALID_PARAMS,
                    format!(
                        "'from_addr' must be a profile-scoped session address \
                         (oc://profile/<name>/session/<uuid>): {v}"
                    ),
                );
            }
            Some(raw.to_string())
        }
    };
    let from_name: Option<String> = match params.get("from_name") {
        None => None,
        Some(v) => {
            let raw = v.as_str().map(str::trim).unwrap_or("");
            if raw.is_empty() {
                return JsonRpcResponse::error(
                    req_id,
                    error_codes::INVALID_PARAMS,
                    "'from_name' must be a non-empty string",
                );
            }
            if let Err(e) = validate_sender_label(raw) {
                return JsonRpcResponse::error(
                    req_id,
                    error_codes::INVALID_PARAMS,
                    format!("'from_name': {e}"),
                );
            }
            sanitize_name(raw)
        }
    };
    // `reply` (#1301): `no` (default) | `sender` | `owner`. `sender` needs a
    // real session mailbox, which only a `from_addr` sender has — a
    // `cli:<label>` lane names a process, never a session.
    let reply = match params.get("reply") {
        None => Reply::No,
        Some(v) => match v.as_str().and_then(Reply::parse) {
            Some(r) => r,
            None => {
                return JsonRpcResponse::error(
                    req_id,
                    error_codes::INVALID_PARAMS,
                    format!("'reply' must be one of {}: {v}", Reply::VOCABULARY),
                );
            }
        },
    };
    if from_addr.is_none() && reply == Reply::Sender {
        return JsonRpcResponse::error(
            req_id,
            error_codes::INVALID_PARAMS,
            "reply 'sender' requires a session mailbox — a cli:<label> sender has none; \
             use reply 'owner' or 'no'",
        );
    }

    // Sender label (#23): no sender session exists for the CLI lane, so the
    // label is carried verbatim — default DEFAULT_CLI_SENDER_LABEL,
    // overridable by the caller. Validation lives in the SHARED policy
    // module (fork #146) — the same rules the tool and the CLI verb run;
    // only the empty-label default differs (CLI lane defaults, not errors).
    let sender = match params.get("sender").and_then(serde_json::Value::as_str) {
        Some(raw) => {
            let label = raw.trim();
            if label.is_empty() {
                DEFAULT_CLI_SENDER_LABEL.to_string()
            } else if let Err(e) = validate_sender_label(label) {
                return JsonRpcResponse::error(req_id, error_codes::INVALID_PARAMS, e);
            } else {
                label.to_string()
            }
        }
        None => DEFAULT_CLI_SENDER_LABEL.to_string(),
    };

    // Attribution key for the notify journal: the sender address for a
    // cross-profile push, the CLI label otherwise.
    let sender = from_addr.clone().unwrap_or(sender);

    // Delivery policy (fork #146): the A2A surface carries the SAME policy
    // ontology as the agent tool — `delivery {mode, quiet_for_secs,
    // max_delay_secs}` with the legacy `interrupt` argument resolving
    // through the shared `resolve_mode`. #373 retired the `now` mode, so the
    // argument is the legacy ALIAS for the urgent tier: `true` upgrades to
    // `Interrupt`, absent/`false` resolves to turn-end. Quiet
    // banks the notice and returns its id; every success path records a
    // receipt so `session/notify-status` can poll the injection stamp.
    let mode = match resolve_mode(
        params
            .get("delivery")
            .and_then(|d| d.get("mode"))
            .and_then(serde_json::Value::as_str),
        params.get("interrupt").and_then(serde_json::Value::as_bool),
        params.get("delivery"),
    ) {
        Ok(m) => m,
        Err(e) => {
            return JsonRpcResponse::error(req_id, error_codes::INVALID_PARAMS, e);
        }
    };

    // #199 idempotency key: the caller MAY mint the notify id (the CLI does),
    // so a retry re-sends the SAME id and the gateway can tell a retry from a
    // new notify. Absent (every pre-#199 caller) or malformed → server-side
    // mint, exactly as before. Parsed here with the other params: it is
    // protocol-level validation, so it belongs before any lookup.
    let notify_id = match params.get("notify_id") {
        None => uuid::Uuid::new_v4(),
        Some(value) => match value
            .as_str()
            .and_then(|raw| raw.parse::<uuid::Uuid>().ok())
        {
            Some(id) => id,
            None => {
                return JsonRpcResponse::error(
                    req_id,
                    error_codes::INVALID_PARAMS,
                    format!("'notify_id' must be a UUID: {value}"),
                );
            }
        },
    };

    // Zombie-wake guard (#23, #17 class): only a session with a DB row may
    // be notified. `deliver_to_session` is never touched for a uuid with NO
    // row — its local-route fallback would hand the message to this
    // process's own boot channel, resurrecting traffic for a session that no
    // longer exists. An ARCHIVED row passes: archived sessions auto-route
    // like anywhere else (#19 redirect to the successor occupying the
    // channel), so the gate checks existence only, never activity.
    let session_svc = SessionService::new(service_context.clone());
    match session_svc.get_session(session_id).await {
        Ok(Some(_session)) => {}
        Ok(None) => {
            crate::brain::agent::service::notify_journal::record(
                &format!("a2a:{sender}"),
                &session_id.to_string(),
                "no_route",
                1,
                &format!("session {session_id} does not exist"),
            );
            return JsonRpcResponse::success(
                req_id,
                serde_json::json!({
                    "outcome": "no_route",
                    "detail": format!(
                        "session {session_id} does not exist — nothing sent, nothing created"
                    ),
                }),
            );
        }
        Err(e) => {
            return JsonRpcResponse::error(
                req_id,
                error_codes::INTERNAL_ERROR,
                format!("session lookup failed: {e}"),
            );
        }
    }

    // #199 reserve-before-deliver: the receipt store IS the idempotency
    // ledger. First sight of the id → this attempt owns the notify; a known id
    // → an earlier attempt already handled it and only its RESPONSE was lost
    // (a timeout is ambiguous, never a verdict), so report the prior outcome
    // and do NOT deliver a second copy. `quiet` is the fan-out wave's default
    // mode, so the guard covers that path too — a duplicate looks like
    // `deferred` there, which is what the original attempt answered.
    if !notify_receipts::reserve(notify_id, session_id) {
        let detail = match notify_receipts::status(notify_id) {
            Some(receipt) => format!(
                "duplicate notify_id {notify_id}: an earlier attempt already handled this \
                 notify for session {} (receipt {}, queued {}) — no re-delivery (#199)",
                receipt.target,
                receipt.state.as_str(),
                receipt.queued_at.to_rfc3339()
            ),
            None => {
                format!("duplicate notify_id {notify_id}: already handled — no re-delivery (#199)")
            }
        };
        crate::brain::agent::service::notify_journal::record(
            &format!("a2a:{sender}"),
            &session_id.to_string(),
            "duplicate",
            0,
            &detail,
        );
        return JsonRpcResponse::success(
            req_id,
            serde_json::json!({
                "outcome": if matches!(mode, DeliveryMode::Quiet { .. }) {
                    "deferred"
                } else {
                    "delivered"
                },
                "detail": detail,
                "notify_id": notify_id.to_string(),
                "notify_duplicate": true,
            }),
        );
    }

    // Same message shape as the agent's session_notify tool: SessionNotify
    // origin so the topic-echo surface renders the push (#1221), and the
    // three-line mechanical header from the ONE header module (#1301). The
    // visible text shows the display NAME and never the address.
    let from_value = from_addr
        .clone()
        .unwrap_or_else(|| format!("{CLI_SENDER_PREFIX}{sender}"));
    let who = match &from_name {
        Some(n) => n.clone(),
        None => match crate::channels::target_resolver::session_address(&from_value) {
            Some(a) => a.session.simple().to_string()[..8].to_owned(),
            None => sender.clone(),
        },
    };
    let header = match &title {
        Some(t) => format!("📨 {t} (from {who}):"),
        None => format!("📨 notify from {who}:"),
    };
    let mut msg = QueuedUserMessage {
        context_text: notify_frame(&from_value, from_name.as_deref(), reply, &message),
        display_text: format!("{header}\n{message}"),
        origin: PushOrigin::SessionNotify,
        bg_meta: None,
        history_text: None,
    };

    // #393: the urgent tier frames the notice in BOTH texts — the copy the
    // target's model reads and the copy its transcript shows. The string
    // comes from the shared policy const, so this surface and the agent tool
    // cannot drift apart on what "urgent" says.
    if matches!(mode, DeliveryMode::Interrupt) {
        msg.context_text = format!("{URGENT_FRAME}{}", msg.context_text);
        msg.display_text = format!("{URGENT_FRAME}{}", msg.display_text);
    }

    let goal = params
        .get("goal")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let goal_max_turns = params
        .get("goal_max_turns")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as u32);

    async fn maybe_set_a2a_goal(
        target_id: uuid::Uuid,
        goal: Option<&str>,
        max_turns: Option<u32>,
        ctx: &ServiceContext,
    ) {
        if let Some(goal_text) = goal {
            let goal_mgr = crate::brain::goal::GoalManager::new(ctx.clone());
            if let Err(e) = goal_mgr
                .set_goal(target_id, goal_text.to_string(), None, None, max_turns)
                .await
            {
                tracing::warn!(
                    error = %e,
                    session_id = %target_id,
                    "failed to dispatch goal via a2a notify"
                );
            }
        }
    }

    // Quiet mode (fork #43/#50): bank the notice, return the id — accepted,
    // not yet delivered; the id is the status handle from birth.
    if let DeliveryMode::Quiet {
        quiet_for,
        max_delay,
    } = mode
    {
        // ponytail: `defer_quiet` mints its own registry handle; the RECEIPT
        // (what a caller can query, and what makes a retry idempotent) is keyed
        // on the caller's `notify_id` — so one notify = one id end to end. The
        // two ids are not correlated anywhere today; unify them if a cancel
        // action ever goes live (#199).
        let _deferred_handle = quiet_delivery::defer_quiet(session_id, msg, quiet_for, max_delay);
        maybe_set_a2a_goal(session_id, goal, goal_max_turns, &service_context).await;
        notify_receipts::record_queued(notify_id, session_id);
        let detail_str = format!(
            "deferred for session {session_id}: delivers once the session has been \
             quiet for {}s (hard cap {}s) — notification id {notify_id}",
            quiet_for.as_secs(),
            max_delay.as_secs()
        );
        crate::brain::agent::service::notify_journal::record(
            &format!("a2a:{sender}"),
            &session_id.to_string(),
            "deferred",
            0,
            &detail_str,
        );
        return JsonRpcResponse::success(
            req_id,
            serde_json::json!({
                "outcome": "deferred",
                "detail": detail_str,
                "notify_id": notify_id.to_string(),
                "notify_state": "deferred",
            }),
        );
    }

    // #393 TRAP: this literal MUST stay `true` — see the agent tool's copy.
    // It keeps the mid-turn gate disarmed for every mode, so deliveries queue
    // rather than being refused.
    // boundary. This used to read `matches!(mode, DeliveryMode::TurnEnd)`,
    // which made the default (`now`) refuse mid-turn instead of queueing.
    let interrupt = true;
    let confirm = params
        .get("confirm")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let (outcome, detail, extra) = match deliver_to_session(session_id, msg, interrupt) {
        Delivery::Delivered => {
            maybe_set_a2a_goal(session_id, goal, goal_max_turns, &service_context).await;
            notify_receipts::record_queued(notify_id, session_id);
            if confirm {
                let (state, cdetail, reason) = confirm_route(session_id, CONFIRM_CAP).await;
                (
                    "delivered",
                    cdetail,
                    serde_json::json!({
                        "notify_id": notify_id.to_string(),
                        "notify_state": state,
                        "notify_reason": reason,
                    }),
                )
            } else {
                (
                    "delivered",
                    format!("delivered to session {session_id}"),
                    serde_json::json!({ "notify_id": notify_id.to_string() }),
                )
            }
        }
        Delivery::Redirected { to } => {
            maybe_set_a2a_goal(to, goal, goal_max_turns, &service_context).await;
            notify_receipts::record_queued(notify_id, to);
            if confirm {
                let (state, cdetail, reason) = confirm_route(to, CONFIRM_CAP).await;
                (
                    "delivered",
                    format!("{cdetail} (redirected to session {to})"),
                    serde_json::json!({
                        "notify_id": notify_id.to_string(),
                        "notify_state": state,
                        "notify_reason": reason,
                        "notify_occupant": to.to_string(),
                    }),
                )
            } else {
                (
                    "delivered",
                    format!(
                        "redirected to session {to}: session {session_id} no longer owns its \
                         channel (#19)"
                    ),
                    serde_json::json!({
                        "notify_id": notify_id.to_string(),
                        "notify_occupant": to.to_string(),
                    }),
                )
            }
        }
        // Queued, not lost: the session's channel has not claimed it since
        // the last restart (#1206). Reporting this as a failure would be the
        // opposite of what happened — same reading as the agent tool.
        Delivery::Parked => {
            maybe_set_a2a_goal(session_id, goal, goal_max_turns, &service_context).await;
            notify_receipts::record_queued(notify_id, session_id);
            (
                "parked",
                format!(
                    "queued for session {session_id}: its channel has not claimed it since \
                     the last restart (#1206) — it delivers on the next claim"
                ),
                serde_json::json!({ "notify_id": notify_id.to_string() }),
            )
        }
        Delivery::RefusedInFlight { redirected_to } => {
            let who = redirected_to.map_or_else(
                || session_id.to_string(),
                |to| format!("{to} (redirected from {session_id})"),
            );
            (
                "refused_in_flight",
                format!(
                    "session {who} is mid-turn and interrupt was not set — retry when \
                     idle or resend with interrupt=true (#13 failsafe)"
                ),
                serde_json::json!({}),
            )
        }
        Delivery::NoRoute => (
            "no_route",
            format!("no live route for session {session_id} and nothing is holding it"),
            serde_json::json!({}),
        ),
    };

    // #199: a non-delivery banked NOTHING, so release the id as well — a retry
    // carrying the same notify_id must stay free to deliver. The id is worth
    // keeping only where an attempt actually accepted the notify (delivered,
    // redirected, parked, deferred).
    if matches!(outcome, "refused_in_flight" | "no_route") {
        notify_receipts::forget(notify_id);
    }

    let exit_code = match outcome {
        "delivered" | "parked" | "deferred" => 0,
        _ => 1,
    };
    crate::brain::agent::service::notify_journal::record(
        &format!("a2a:{sender}"),
        &session_id.to_string(),
        outcome,
        exit_code,
        &detail,
    );

    // #199: a non-delivery banked NOTHING, so release the id as well — a retry
    // carrying the same notify_id must stay free to deliver. The id is worth
    // keeping only where an attempt actually accepted the notify (delivered,
    // redirected, parked, deferred).
    if matches!(outcome, "refused_in_flight" | "no_route") {
        notify_receipts::forget(notify_id);
    }

    JsonRpcResponse::success(req_id, {
        let mut body = serde_json::json!({ "outcome": outcome, "detail": detail });
        if let (Some(obj), Some(extra_obj)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in extra_obj {
                obj.insert(k.clone(), v.clone());
            }
        }
        body
    })
}

/// Handle a `session/notify-status` JSON-RPC call (fork #146): the A2A twin
/// of the agent tool's `action: "status"` — poll a notify receipt by id.
/// Same in-memory honesty: receipts die with the process, an unknown id
/// after a restart reports `unknown_id` instead of guessing.
pub fn handle_notify_status(
    req_id: serde_json::Value,
    params: serde_json::Value,
) -> JsonRpcResponse {
    use crate::brain::agent::service::notify_receipts::{self, ReceiptState};

    let raw = match params.get("notify_id").and_then(serde_json::Value::as_str) {
        Some(raw) => raw,
        None => {
            return JsonRpcResponse::error(
                req_id,
                error_codes::INVALID_PARAMS,
                "'notify_id' is required",
            );
        }
    };
    let id: uuid::Uuid = match raw.parse() {
        Ok(id) => id,
        Err(_) => {
            return JsonRpcResponse::error(
                req_id,
                error_codes::INVALID_PARAMS,
                format!("'notify_id' is not a valid UUID: {raw}"),
            );
        }
    };
    match notify_receipts::status(id) {
        None => JsonRpcResponse::success(
            req_id,
            serde_json::json!({
                "outcome": "unknown_id",
                "detail": format!(
                    "no notification {id} is tracked in this process — receipts are \
                     in-memory and do not survive restarts"
                ),
                "notify_id": id.to_string(),
                "notify_state": "unknown_id",
            }),
        ),
        Some(receipt) => {
            let (outcome, detail) = match receipt.state {
                ReceiptState::Injected => {
                    let at = receipt
                        .injected_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default();
                    (
                        "injected",
                        format!(
                            "notification {id} was INJECTED into session {}'s model \
                             context at {at} — the receiving machinery consumed it",
                            receipt.target
                        ),
                    )
                }
                ReceiptState::Queued => (
                    "queued",
                    format!(
                        "notification {id} is routed to session {} but NOT yet observed \
                         at a tool-loop drain point — delivery != queue acceptance",
                        receipt.target
                    ),
                ),
            };
            let mut body = serde_json::json!({
                "outcome": outcome,
                "detail": detail,
                "notify_id": id.to_string(),
                "notify_state": receipt.state.as_str(),
                "notify_target": receipt.target.to_string(),
                "queued_at": receipt.queued_at.to_rfc3339(),
            });
            if let Some(at) = receipt.injected_at {
                body["injected_at"] = serde_json::json!(at.to_rfc3339());
            }
            JsonRpcResponse::success(req_id, body)
        }
    }
}
