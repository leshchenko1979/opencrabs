//! session_notify tool — push a message into another live session's queue.
//!
//! Thin agent-facing wrapper over `session_routes::deliver_to_session`, so an
//! orchestrator (e.g. a compiling agent) can hand work back to the sessions
//! whose commits broke the build (issue adolfousier/opencrabs#1203).
//!
//! Sender identity is injected MECHANICALLY from `ToolExecutionContext`
//! — the calling model can neither forge nor omit the `[session-notify
//! from=<uuid>]` header prepended to every delivery.

use crate::brain::agent::service::notify_header::{Reply, notify_frame, sanitize_name};
use crate::brain::agent::service::notify_policy::{
    CONFIRM_CAP, DeliveryMode, URGENT_FRAME, confirm_route, resolve_mode,
};
use crate::brain::tools::error::{Result, ToolError};
use crate::brain::tools::r#trait::{
    Tool, ToolCapability, ToolExecutionContext, ToolHints, ToolResult,
};
use crate::db::{SessionBindingRepository, SessionRepository};
use async_trait::async_trait;
use serde_json::Value;

/// Tool that pushes a queued user message into another session.
pub struct SessionNotifyTool;

/// Short display form of a session UUID (first 8 hex chars).
fn short_id(id: uuid::Uuid) -> String {
    id.simple().to_string()[..8].to_string()
}

/// Redirect-acknowledgement text for a delivery steered to the channel's
/// current owner (fork #19). Pure so tests can pin the wording: the sender
/// must hear WHERE the message went without a second discovery round.
fn redirect_message(target: uuid::Uuid, occupant: uuid::Uuid) -> String {
    format!(
        "Redirected: session {target} no longer owns its channel — the chat/topic it was \
         bound to is now occupied by session {occupant} (a newer session replaced it, e.g. \
         an idle-timeout reset took over the topic). The message was delivered to {occupant} \
         instead, with provenance framing so the new owner can tell it apart from its own \
         work."
    )
}

/// Machine-readable send verdict (Notifications v2, fork #50): the external
/// `notify_state` mirrors the internal `Delivery` enum 1:1 — delivered /
/// queued / redirected / refused (+ `notify_reason`, `notify_occupant`, …) —
/// so callers never parse prose. The human text stays in `output` for the
/// calling model; the structured fields ride `metadata`.
pub(crate) fn verdict(
    success: bool,
    state: &str,
    detail: String,
    extra: &[(&str, String)],
) -> ToolResult {
    let mut result = if success {
        ToolResult::success(detail)
    } else {
        ToolResult::error(detail)
    };
    result = result.with_metadata("notify_state".into(), state.into());
    for (key, value) in extra {
        result = result.with_metadata((*key).to_string(), value.clone());
    }
    result
}

/// Depth-3 status check (fork #50): `action: "status"` polls the receipt a
/// send verdict carried. In-memory by design — receipts die with the
/// process, so an unknown id after a restart reports honestly instead of
/// guessing. DELIVERY ≠ QUEUE ACCEPTANCE becomes a query, not a hope: the
/// tool-loop drain point stamps receipts `injected` when the target's queue
/// is actually consumed.
pub(crate) fn status_verdict(input: &Value) -> Result<ToolResult> {
    use crate::brain::agent::service::notify_receipts::{self, ReceiptState};
    let raw = input
        .get("notify_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ToolError::InvalidInput("'notify_id' is required for action 'status'".into())
        })?;
    let id: uuid::Uuid = raw
        .parse()
        .map_err(|_| ToolError::InvalidInput(format!("'notify_id' is not a valid UUID: {raw}")))?;
    match notify_receipts::status(id) {
        None => Ok(verdict(
            false,
            "unknown_id",
            format!(
                "No notification {id} is tracked in this process — receipts are in-memory \
                 and do not survive restarts. A receipt stamped injected before a restart \
                 counted as consumed."
            ),
            &[("notify_id", id.to_string())],
        )),
        Some(receipt) => {
            let mut extra = vec![
                ("notify_id", id.to_string()),
                ("notify_target", receipt.target.to_string()),
                ("queued_at", receipt.queued_at.to_rfc3339()),
            ];
            let detail = match receipt.state {
                ReceiptState::Injected => {
                    let at = receipt
                        .injected_at
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_default();
                    extra.push(("injected_at", at.clone()));
                    format!(
                        "Notification {id} was INJECTED into session {}'s model context at \
                         {at} — the receiving machinery consumed it.",
                        receipt.target
                    )
                }
                ReceiptState::Queued => format!(
                    "Notification {id} is routed to session {} but NOT yet observed at a \
                     tool-loop drain point (queued {}). Delivery ≠ queue acceptance: it \
                     injects when that session's turn hits a boundary.",
                    receipt.target,
                    receipt.queued_at.to_rfc3339()
                ),
            };
            Ok(verdict(true, receipt.state.as_str(), detail, &extra))
        }
    }
}

#[async_trait]
impl Tool for SessionNotifyTool {
    fn name(&self) -> &str {
        "session_notify"
    }

    fn description(&self) -> &str {
        // #1303: the served grammar comes from ONE const in
        // `channels::target_resolver` (the opaqueness wall), never a
        // hand-written subset here — a tool description is the only
        // instruction surface that ships in every request.
        static DESCRIPTION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
                "Push a message to another session's queue in this process. Against a mid-turn \
                 target it QUEUES instead of refusing, so a notify never derails the running turn \
                 (#373). When the target no longer owns its channel (a newer session replaced it on \
                 its chat/topic), the message is REDIRECTED to the occupying session with \
                 provenance framing, and delivery reports the redirect; interrupt does NOT \
                 override that gate. Every delivery carries a mechanical header \
                 [session-notify from=oc://profile/<name>/session/<uuid>]; to reply, pass that exact \
                 value back in target_session (it also takes a bare UUID or oc://session/<uuid>).\n\
                 The oc:// target grammar shared with every other target-taking tool — \
                 target_session accepts the SESSION forms only (see its schema): {}",
                crate::channels::target_resolver::TARGET_URL_GRAMMAR
            )
        });
        DESCRIPTION.as_str()
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["send", "status"],
                    "description": "Operation on the notification family. 'send' (default when omitted) delivers; 'status' polls a receipt by notify_id — reports 'injected' (the receiving machinery stamped it at a tool-loop drain point), 'queued' (routed but not yet consumed), or 'unknown_id' (not tracked; receipts are in-memory and do not survive restarts)."
                },
                "target_session": {
                    "type": "string",
                    "description": "The target session — the SESSION subset of the oc:// target grammar ONLY: a bare UUID, an 'oc://session/<uuid>' URL, or the profile-scoped 'oc://profile/<name>/session/<uuid>' URL stamped on a notify you received. A FULL uuid is required here (no 8-char prefix), and a bare 'oc://profile/<name>' with no session is REFUSED — it names an endpoint, not a mailbox; channel URLs and 'here' belong to a channel target, not this parameter. Same process: a UUID that lives on another instance returns the no_route refusal; a session on ANOTHER profile (the URL names one) is forwarded over that profile's A2A session/notify gateway, which must have [a2a] enabled. To reply to a cross-profile notify, pass the header's from= value straight back here — no UUID lookup, no guessing. Use a2a_send for a NEW task on another profile (accepts a local profile name or a url)."
                },
                "reply": {
                    "type": "string",
                    "enum": ["no", "sender", "owner"],
                    "description": "Who owes a reply to this notify (#1301). Default 'no' (no reply instruction). 'sender': the recipient answers the sending session — via session_notify to the from= address, not in its own channel. 'owner': the recipient answers the human owner in its own channel/topic. The header carries reply= and the instruction sentence under the strict [session-notify from=...] bracket."
                },
                "sender_name": {
                    "type": "string",
                    "description": "Optional display NAME of the sending session for the recipient's header (#1301). Separate from the address so a same-profile echo never leaks a bare uuid. Defaults to the calling session's title; sanitized (max 64 chars, no ']' or newlines)."
                },
                "message": {
                    "type": "string",
                    "description": "Text to deliver to the target session (action 'send' only)"
                },
                "notify_id": {
                    "type": "string",
                    "description": "action 'status' only: the notification id from a send/deferred verdict's metadata"
                },
                "delivery": {
                    "type": "object",
                    "description": "Delivery policy. Omit for the default (mode 'turn-end').",
                    "properties": {
                        "mode": {
                            "type": "string",
                            "enum": ["turn-end", "interrupt", "quiet"],
                            "description": "'turn-end' (default): queue the message for the target's next tool-loop boundary. Against an IDLE target this delivers immediately; against a BUSY one it queues instead of being dropped — which is why it is the default. 'interrupt': the urgent tier — the same delivery point, framed so the target yields its current plan and answers the notice in that turn; never deferred, and never a default (spell it explicitly). It is not pre-emption: no boundary exists inside a running tool call. 'quiet': defer until the target has been idle for quiet_for_secs (any turn activity restarts the clock; max_delay_secs forces delivery into a busy turn so the notice cannot be starved forever); returns a deferred verdict with a notification id."
                        },
                        "quiet_for_secs": {
                            "type": "integer",
                            "description": "quiet mode only: idle window before delivery (default 60)."
                        },
                        "max_delay_secs": {
                            "type": "integer",
                            "description": "quiet mode only: starvation cap — deliver at latest this long after acceptance, even mid-turn (default 1800)."
                        }
                    }
                },
                "confirm": {
                    "type": "boolean",
                    "description": "Verify end-to-end instead of reporting the route alone: after a successful route, spend up to ~10s watching the receiving machinery. The verdict then reports 'woke' (the idle target actually started a turn), 'queued_pending_drain' (the target was already mid-turn; the message injects at its next tool-loop boundary), or 'delivered' (routed, but no wake was observed within the cap). Applies to the 'delivered' and 'redirected' states only."
                },
                "goal": {
                    "type": "string",
                    "description": "Optional goal to set on the target session via GoalManager. When set, establishes the active goal for the target's autonomous convergence loop."
                },
                "goal_max_turns": {
                    "type": "integer",
                    "description": "Optional max turn budget for the goal (default: agent.goal_max_turns or 20)."
                },
                "interrupt": {
                    "type": "boolean",
                    "description": "Legacy alias for delivery.mode, DEPRECATED — prefer delivery.mode. `true` UPGRADES a non-quiet resolution to the urgent 'interrupt' tier (#393); absent or `false` selects nothing. Pairing `true` with delivery.mode 'quiet' is an error, because the two disagree. It does not arm a refusal gate: deliveries still queue for the target's next tool-loop boundary."
                }
            },
            "required": []
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        // A queue push MUTATES another session's state, so it must never be
        // filed as a pure read. `from_capabilities` derives `read_only` from
        // this set, and `plan_gate` trusts that flag as its SOLE signal — with
        // an empty vec it derived `read_only: true`, which exempted an
        // Editing lane from the mutator block while it pushed into a peer's
        // queue. Declaring SystemModification is the load-bearing fix; the
        // explicit `hints()` below pins the remaining axes.
        vec![ToolCapability::SystemModification, ToolCapability::Network]
    }

    fn hints(&self) -> ToolHints {
        ToolHints {
            // Writes: appends a message to another session's queue.
            read_only: false,
            // Additive, not destructive: a notify removes and overwrites
            // nothing. This is what keeps it out of the approval prompt.
            destructive: false,
            // Two sends with the same args deliver two messages.
            idempotent: false,
            // Same-process routing is the common path, but a profile-scoped
            // target dials ANOTHER profile's A2A gateway (#1301) — a tool that
            // can cross the process boundary is open-world.
            open_world: true,
        }
    }

    fn requires_approval(&self) -> bool {
        // Deliberate, and now consistent with `destructive: false` above: a
        // bound notify runs inside a `run_code` program that has no way to
        // answer an approval prompt, so an approval gate here would deadlock
        // the program rather than protect it.
        false
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<ToolResult> {
        // #129 belt-and-braces (owner ruling C): a headless session has no
        // turn-end relay to flush parked notifications — the send would die
        // with the one-shot process. Fail LOUDLY; the final message is the
        // sanctioned report channel.
        if context.headless {
            return Err(ToolError::Execution(
                "session_notify is not available headless — a one-shot process cannot \
                 deliver parked notifications. Put the substance in your final \
                 message; the harness relays it."
                    .into(),
            ));
        }
        // v2 surface (fork #50): `action` dispatches the verb family. v1
        // shipped "send" only; depth-3 receipts add "status" — a real
        // consumer for the notification ids the send verdicts carry.
        match input
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("send")
        {
            "send" => {}
            "status" => return status_verdict(&input),
            other => {
                return Err(ToolError::InvalidInput(format!(
                    "action '{other}' is not available yet — available: 'send', 'status'"
                )));
            }
        }

        let message = input
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'message' is required".into()))?;
        if message.trim().is_empty() {
            return Ok(ToolResult::error(
                "Refusing to send an empty message".to_string(),
            ));
        }

        // Target (#1301): `target_session` is a bare UUID, `oc://session/<uuid>`,
        // or `oc://profile/<name>/session/<uuid>`. A local session — or our OWN
        // profile's URL — takes the same-process fast path below; a session on
        // ANOTHER profile goes out over that profile's A2A `session/notify`
        // gateway.
        let spec = resolve_target_input(&input)?;
        let target: uuid::Uuid = match &spec {
            TargetSpec::Local(id) => *id,
            TargetSpec::Remote { session, .. } => *session,
        };

        // reply (#1301): `no | sender | owner`, default `no`. The tool always
        // has a real sender session, so `sender` is permitted here (the A2A
        // handler refuses it for a `cli:<label>` sender with no mailbox).
        let reply = match input.get("reply").and_then(Value::as_str) {
            None => Reply::No,
            Some(raw) => Reply::parse(raw).ok_or_else(|| {
                ToolError::InvalidInput(format!(
                    "'reply' must be one of {}: {raw}",
                    Reply::VOCABULARY
                ))
            })?,
        };

        // Mechanical sender signature — from execution context, not model text.
        // The return address is the profile-scoped URL (#1301) so a recipient
        // on another profile can reply against the exact string. The display
        // NAME is a separate axis: an explicit `sender_name`, else the calling
        // session's title — never rendered from the address.
        let from = context.session_id;
        let own_profile = crate::config::profile::current_profile_name();
        let from_addr =
            crate::channels::target_resolver::session_address_url(Some(&own_profile), from);
        let from_name: Option<String> = match input.get("sender_name").and_then(Value::as_str) {
            Some(raw) => {
                let cleaned = sanitize_name(raw);
                if cleaned.is_none() && !raw.trim().is_empty() {
                    return Err(ToolError::InvalidInput(
                        "'sender_name' is empty after sanitization".into(),
                    ));
                }
                cleaned
            }
            None => sender_display_name(context, from).await,
        };

        let goal = input
            .get("goal")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let goal_max_turns = input
            .get("goal_max_turns")
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        let confirm = input
            .get("confirm")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut msg = crate::brain::agent::QueuedUserMessage {
            context_text: notify_frame(&from_addr, from_name.as_deref(), reply, message),
            display_text: format!("📨 notify from {}:\n{message}", short_id(from)),
            origin: crate::brain::agent::PushOrigin::SessionNotify,
            bg_meta: None,
            history_text: None,
        };

        // Failsafe default (fork #13): an unset interrupt must not derail a
        // session that is mid-turn. v2 (fork #50) re-expressed the knob as
        // the delivery policy; #373 retired the mode that knob selected, and
        // #393 restored its intent as a first-class `interrupt` mode. The
        // boolean is now the legacy ALIAS for that tier: `true` upgrades to
        // `Interrupt`, absent/`false` resolves to the turn-end default, which
        // queues rather than refusing.
        let delivery_obj = input.get("delivery");
        let mode = resolve_mode(
            delivery_obj
                .and_then(|d| d.get("mode"))
                .and_then(Value::as_str),
            input.get("interrupt").and_then(Value::as_bool),
            delivery_obj,
        )
        .map_err(ToolError::InvalidInput)?;

        // #393: the urgent tier frames the notice in BOTH texts — the copy the
        // target's model reads (context_text) and the copy its transcript
        // shows (display_text). The frame is what makes the target yield its
        // current plan and answer this notice in the same turn; the delivery
        // point is unchanged (the next tool-loop boundary).
        if matches!(mode, DeliveryMode::Interrupt) {
            msg.context_text = format!("{URGENT_FRAME}{}", msg.context_text);
            msg.display_text = format!("{URGENT_FRAME}{}", msg.display_text);
        }

        // Cross-profile target (#1301): this process cannot reach that
        // session's queue — the message goes out over the profile's A2A
        // `session/notify` gateway instead of any local route.
        if let TargetSpec::Remote { profile, session } = &spec {
            // `confirm` watches THIS process's receiving machinery; on a
            // remote profile the answer comes from the peer's own handler, so
            // a local poll would report an absence it cannot observe.
            if confirm {
                return Err(ToolError::InvalidInput(format!(
                    "'confirm' cannot be honoured for a cross-profile target \
                     ({profile}:{session}) — the wake watch runs in the dialing process, \
                     not the peer's"
                )));
            }
            let notify_id = uuid::Uuid::new_v4();
            let request = crate::brain::tools::session::cross_profile::RemoteNotify {
                profile: profile.as_str(),
                session: *session,
                message,
                from_addr: from_addr.as_str(),
                from_name: from_name.as_deref(),
                reply,
                mode: &mode,
                notify_id,
                goal,
                goal_max_turns,
                timeout_secs: context.timeout_secs,
            };
            let detail = match crate::brain::tools::session::cross_profile::send_remote(request)
                .await
            {
                Ok(detail) => detail,
                Err(reason) => {
                    return Ok(verdict(
                        false,
                        "transport_error",
                        format!(
                            "Cannot deliver to session {session} on profile '{profile}': {reason}"
                        ),
                        &[
                            ("notify_target", format!("{profile}:{session}")),
                            ("notify_reason", "cross_profile_failed".into()),
                            ("notify_id", notify_id.to_string()),
                        ],
                    ));
                }
            };
            return Ok(verdict(
                true,
                "delivered",
                format!(
                    "Forwarded to profile '{profile}', session {session} via its A2A \
                     session/notify gateway. {detail}"
                ),
                &[
                    ("notify_target", format!("{profile}:{session}")),
                    ("notify_id", notify_id.to_string()),
                    ("notify_profile", profile.clone()),
                ],
            ));
        }

        use crate::brain::agent::service::notify_receipts;
        use crate::brain::agent::service::quiet_delivery;
        use crate::brain::agent::service::session_routes::{
            Delivery, deliver_to_session, session_route,
        };

        let caller_str = from.to_string();
        let target_str = target.to_string();
        use crate::brain::agent::service::notify_journal;

        // #498: a target absent from this daemon's session store can never
        // claim a route. Reject it before any delivery path can park durable
        // residue that the boot reaper must later discard. Contextless
        // surfaces deliberately fail open: without a pool they retain the
        // daemon's existing notifyability posture. Quiet delivery is checked
        // after this branch so it cannot bank an impossible target either.
        if let Some(service_context) = &context.service_context {
            let pool = service_context.pool().clone();
            let sessions = SessionRepository::new(pool.clone());
            match sessions.find_by_id(target).await {
                Ok(None) => {
                    notify_journal::record(
                        &caller_str,
                        &target_str,
                        "undeliverable",
                        1,
                        "no_such_session",
                    );
                    return Ok(verdict(
                        false,
                        "undeliverable",
                        format!(
                            "Cannot deliver to session {target}: this UUID is not a session in \
                             this daemon, so no local channel can ever claim it. For another \
                             profile or daemon, use a2a_send."
                        ),
                        &[
                            ("notify_target", target.to_string()),
                            ("notify_reason", "no_such_session".into()),
                        ],
                    ));
                }
                Ok(Some(_)) => {
                    // #574: the tool already computed whether the target has
                    // a durable binding, but used it only to pick message
                    // text — parking an unclaimable target and reporting
                    // success. Refuse that case here, BEFORE any delivery
                    // path, so no durable queue row is ever written for a
                    // target that cannot consume it. The bound-but-unclaimed
                    // park is untouched (see the `Delivery::Parked` arm).
                    match SessionBindingRepository::new(pool)
                        .by_session(&target_str)
                        .await
                    {
                        Ok(Some(_)) => {}
                        // #574: no durable binding means no channel can claim
                        // this session ACROSS A RESTART. A channel may still
                        // hold it right now through an in-memory route, and
                        // such a target is reachable, so delivery proceeds
                        // normally — refusing on the binding alone would
                        // reject a live, deliverable session. Only a target
                        // with NEITHER a binding nor a live route is genuinely
                        // undeliverable.
                        Ok(None) if session_route(target).is_none() => {
                            notify_journal::record(
                                &caller_str,
                                &target_str,
                                "undeliverable",
                                1,
                                "unclaimed_no_binding",
                            );
                            return Ok(verdict(
                                false,
                                "undeliverable",
                                format!(
                                    "Cannot deliver to session {target}: it exists in this \
                                     daemon but no channel has ever claimed it, so a headless \
                                     or cron session can never drain the queue. Address a \
                                     channel-bound session, or use a2a_send for another \
                                     profile or daemon."
                                ),
                                &[
                                    ("notify_target", target.to_string()),
                                    ("notify_reason", "unclaimed_no_binding".into()),
                                ],
                            ));
                        }
                        // Reachable right now: fall through to delivery.
                        Ok(None) => {}
                        Err(error) => tracing::warn!(
                            error = %error,
                            session_id = %target,
                            "session_notify could not verify target binding; failing open"
                        ),
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        session_id = %target,
                        "session_notify could not verify target existence; failing open"
                    );
                }
            }
        }

        let target_str = target.to_string();

        async fn maybe_set_goal(
            target_id: uuid::Uuid,
            goal: Option<&str>,
            max_turns: Option<u32>,
            context: &ToolExecutionContext,
        ) {
            if let (Some(goal_text), Some(svc)) = (goal, &context.service_context) {
                let goal_mgr = crate::brain::goal::GoalManager::new(svc.clone());
                if let Err(e) = goal_mgr
                    .set_goal(target_id, goal_text.to_string(), None, None, max_turns)
                    .await
                {
                    tracing::warn!(
                        error = %e,
                        session_id = %target_id,
                        "failed to dispatch goal via session_notify"
                    );
                }
            }
        }

        // #498: a target absent from this daemon's session store can never
        // claim a route. Reject it before any delivery path can park durable
        // residue that the boot reaper must later discard. Contextless
        // surfaces deliberately fail open: without a pool they retain the
        // daemon's existing notifyability posture. Quiet delivery is checked
        // after this branch so it cannot bank an impossible target either.
        if let Some(service_context) = &context.service_context {
            let pool = service_context.pool().clone();
            let sessions = SessionRepository::new(pool.clone());
            match sessions.find_by_id(target).await {
                Ok(None) => {
                    return Ok(verdict(
                        false,
                        "undeliverable",
                        format!(
                            "Cannot deliver to session {target}: this UUID is not a session in \
                             this daemon, so no local channel can ever claim it. For another \
                             profile or daemon, use a2a_send."
                        ),
                        &[
                            ("notify_target", target.to_string()),
                            ("notify_reason", "no_such_session".into()),
                        ],
                    ));
                }
                Ok(Some(_)) => {
                    // #574: the tool already computed whether the target has
                    // a durable binding, but used it only to pick message
                    // text — parking an unclaimable target and reporting
                    // success. Refuse that case here, BEFORE any delivery
                    // path, so no durable queue row is ever written for a
                    // target that cannot consume it. The bound-but-unclaimed
                    // park is untouched (see the `Delivery::Parked` arm).
                    match SessionBindingRepository::new(pool)
                        .by_session(&target_str)
                        .await
                    {
                        Ok(Some(_)) => {}
                        // #574: no durable binding means no channel can claim
                        // this session ACROSS A RESTART. A channel may still
                        // hold it right now through an in-memory route, and
                        // such a target is reachable, so delivery proceeds
                        // normally — refusing on the binding alone would
                        // reject a live, deliverable session. Only a target
                        // with NEITHER a binding nor a live route is genuinely
                        // undeliverable.
                        Ok(None) if session_route(target).is_none() => {
                            return Ok(verdict(
                                false,
                                "undeliverable",
                                format!(
                                    "Cannot deliver to session {target}: it exists in this \
                                     daemon but no channel has ever claimed it, so a headless \
                                     or cron session can never drain the queue. Address a \
                                     channel-bound session, or use a2a_send for another \
                                     profile or daemon."
                                ),
                                &[
                                    ("notify_target", target.to_string()),
                                    ("notify_reason", "unclaimed_no_binding".into()),
                                ],
                            ));
                        }
                        // Reachable right now: fall through to delivery.
                        Ok(None) => {}
                        Err(error) => tracing::warn!(
                            error = %error,
                            session_id = %target,
                            "session_notify could not verify target binding; failing open"
                        ),
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        session_id = %target,
                        "session_notify could not verify target existence; failing open"
                    );
                }
            }
        }

        // Quiet mode (fork #43/#50): bank the notice, return the id. The
        // deferred verdict is success-by-contract — accepted, not yet
        // delivered; the id is the cancel/list handle from birth.
        if let DeliveryMode::Quiet {
            quiet_for,
            max_delay,
        } = mode
        {
            let id = quiet_delivery::defer_quiet(target, msg, quiet_for, max_delay);
            maybe_set_goal(target, goal, goal_max_turns, context).await;
            // The deferred id is a first-class notification id: status-checkable
            // like any send receipt (stamped injected when the release drains).
            notify_receipts::record_queued(id, target);
            notify_journal::record(
                &caller_str,
                &target_str,
                "deferred",
                0,
                &format!(
                    "quiet_window quiet_for={}s max_delay={}s notify_id={id}",
                    quiet_for.as_secs(),
                    max_delay.as_secs()
                ),
            );
            return Ok(verdict(
                true,
                "deferred",
                format!(
                    "Deferred for session {target}: it will deliver once the session has been \
                     quiet for {}s (hard cap {}s). Notification id {id}.",
                    quiet_for.as_secs(),
                    max_delay.as_secs()
                ),
                &[
                    ("notify_target", target.to_string()),
                    ("notify_id", id.to_string()),
                    ("notify_reason", "quiet_window".into()),
                ],
            ));
        }

        // #373: every non-quiet delivery queues for the target's next
        // tool-loop boundary. This used to read
        // `matches!(mode, DeliveryMode::TurnEnd)`, which made the default
        // (`now`) refuse mid-turn instead of queueing.
        // #393 TRAP: this literal MUST stay `true`. It is what keeps the
        // mid-turn gate disarmed for EVERY mode — #373's queue-instead-of-
        // refuse posture. Feeding the resolved mode into this parameter would
        // set it `false` for `turn-end` and start REFUSING deliveries that
        // today queue. The urgent tier is expressed in the frame, not here.
        let interrupt = true;
        // Depth-3 receipt (fork #50): every success-path verdict carries an
        // id the sender can poll with action:"status" — the tool-loop drain
        // point stamps it injected when the target's queue is consumed.
        let notify_id = uuid::Uuid::new_v4();
        match deliver_to_session(target, msg, interrupt) {
            Delivery::Delivered => {
                maybe_set_goal(target, goal, goal_max_turns, context).await;
                notify_receipts::record_queued(notify_id, target);
                if confirm {
                    let (state, detail, reason) = confirm_route(target, CONFIRM_CAP).await;
                    // #490: tell the sender its payload was shortened. The tail
                    // is exactly where Disclosures / What-now/next live, so a
                    // bare "Delivered" hid the loss of the blocks written FOR
                    // the receiving lane. Empty when no leg would cut anything.
                    let detail = format!(
                        "{detail}{}",
                        crate::utils::echo_budget::sender_over_cap_signal(message)
                    );
                    notify_journal::record(
                        &caller_str,
                        &target_str,
                        state,
                        0,
                        &format!("{detail} reason={reason} notify_id={notify_id}"),
                    );
                    return Ok(verdict(
                        true,
                        state,
                        detail,
                        &[
                            ("notify_target", target.to_string()),
                            ("notify_id", notify_id.to_string()),
                            ("notify_reason", reason.into()),
                        ],
                    ));
                }
                notify_journal::record(
                    &caller_str,
                    &target_str,
                    "delivered",
                    0,
                    &format!("notify_id={notify_id}"),
                );
                Ok(verdict(
                    true,
                    "delivered",
                    format!(
                        "Delivered to session {target}. It will process the message on its next \
                         turn. Poll action:\"status\" with notify_id for the injection stamp.{}",
                        crate::utils::echo_budget::sender_over_cap_signal(message)
                    ),
                    &[
                        ("notify_target", target.to_string()),
                        ("notify_id", notify_id.to_string()),
                    ],
                ))
            }
            // Queued, not lost: an existing session WITH a binding may still
            // be waiting for its channel to claim it after a restart. The
            // unbound case never reaches this arm — #574 refuses it in the
            // resolution block above, before any delivery path can run.
            // Queued, not lost: an existing session WITH a binding may still be
            // waiting for its channel to claim it after a restart. The unbound
            // case never reaches this arm — #574 refuses it in the resolution
            // block above, before any delivery path can run.
            Delivery::Parked => {
                maybe_set_goal(target, goal, goal_max_turns, context).await;
                notify_receipts::record_queued(notify_id, target);
                notify_journal::record(
                    &caller_str,
                    &target_str,
                    "queued",
                    0,
                    &format!("awaiting_channel_claim notify_id={notify_id}"),
                );
                Ok(verdict(
                    true,
                    "queued",
                    format!(
                        "Queued for session {target}. Its channel has not claimed it since the \
                         last restart, so it will be delivered as soon as that channel next \
                         binds the session. Poll action:\"status\" with notify_id."
                    ),
                    &[
                        ("notify_target", target.to_string()),
                        ("notify_id", notify_id.to_string()),
                        ("notify_reason", "awaiting_channel_claim".into()),
                    ],
                ))
            }
            Delivery::RefusedInFlight { redirected_to } => {
                let who = match redirected_to {
                    Some(to) => format!(
                        "{to} (mid-turn — the message was redirected there because \
                         {target} no longer owns its channel)"
                    ),
                    None => target.to_string(),
                };
                let mut extra = vec![
                    ("notify_target", target.to_string()),
                    ("notify_reason", "mid_turn".to_string()),
                ];
                if let Some(to) = redirected_to {
                    extra.push(("notify_redirected_to", to.to_string()));
                }
                notify_journal::record(
                    &caller_str,
                    &target_str,
                    "refused_in_flight",
                    1,
                    &format!("mid_turn target={who}"),
                );
                Ok(verdict(
                    false,
                    "refused",
                    format!(
                        "Refused: session {who} is mid-turn (a turn is streaming) and interrupt \
                         was not set — delivering now would derail its current task. Retry when \
                         the session goes idle, or resend with interrupt=true to queue the \
                         message for its in-flight turn's next tool-loop boundary."
                    ),
                    &extra,
                ))
            }
            Delivery::NoRoute => {
                notify_journal::record(
                    &caller_str,
                    &target_str,
                    "no_route",
                    1,
                    "no live route in this process",
                );
                Ok(verdict(
                    false,
                    "refused",
                    format!(
                        "No live route for session {target} in this process — it has not messaged \
                         since boot, or belongs to another instance/profile. Use a2a_send for \
                         cross-instance targets."
                    ),
                    &[
                        ("notify_target", target.to_string()),
                        ("notify_reason", "no_route".to_string()),
                    ],
                ))
            }
            // The target no longer owns its channel (fork #17): the message
            // was redirected to the session that owns it NOW (fork #19) — a
            // success, not a refusal, and the reply names where it went.
            Delivery::Redirected { to } => {
                maybe_set_goal(to, goal, goal_max_turns, context).await;
                notify_receipts::record_queued(notify_id, to);
                if confirm {
                    let (state, detail, reason) = confirm_route(to, CONFIRM_CAP).await;
                    notify_journal::record(
                        &caller_str,
                        &target_str,
                        state,
                        0,
                        &format!(
                            "{detail} redirected_to={to} reason={reason} notify_id={notify_id}"
                        ),
                    );
                    return Ok(verdict(
                        true,
                        state,
                        format!("{detail} (redirected to {to} — see notify_occupant)"),
                        &[
                            ("notify_target", target.to_string()),
                            ("notify_id", notify_id.to_string()),
                            ("notify_occupant", to.to_string()),
                            ("notify_reason", reason.into()),
                        ],
                    ));
                }
                notify_journal::record(
                    &caller_str,
                    &target_str,
                    "redirected",
                    0,
                    &format!("redirected_to={to} notify_id={notify_id}"),
                );
                Ok(verdict(
                    true,
                    "redirected",
                    redirect_message(target, to),
                    &[
                        ("notify_target", target.to_string()),
                        ("notify_id", notify_id.to_string()),
                        ("notify_occupant", to.to_string()),
                    ],
                ))
            }
        }
    }
}

/// The two shapes a `session_notify` target can take (#1301).
enum TargetSpec {
    /// A session in THIS process's database (bare `target_session`, an
    /// `oc://session/<id>` URL, or an `oc://profile/<own>/session/<uuid>` one).
    Local(uuid::Uuid),
    /// A session on ANOTHER profile: reachable only over that profile's A2A
    /// `session/notify` gateway.
    Remote {
        profile: String,
        session: uuid::Uuid,
    },
}

/// Resolve the tool's target input (#1301): `target_session` accepts a bare
/// UUID, an `oc://session/<uuid>` URL, or an `oc://profile/<name>/session/<uuid>`
/// URL. A profile-scoped URL naming OUR OWN profile stays local; any other
/// profile goes out over its A2A `session/notify` gateway. A bare
/// `oc://profile/<name>` (no session) is refused — it names an endpoint, not
/// a mailbox.
fn resolve_target_input(input: &Value) -> Result<TargetSpec> {
    let Some(raw) = input.get("target_session").and_then(Value::as_str) else {
        return Err(ToolError::InvalidInput(
            "'target_session' is required (a session UUID, or an oc:// session URL)".into(),
        ));
    };
    let raw = raw.trim();
    let own_profile = crate::config::profile::current_profile_name();

    if crate::channels::target_resolver::is_target_url(raw) {
        let Some(addr) = crate::channels::target_resolver::session_address(raw) else {
            return Err(ToolError::InvalidInput(format!(
                "'target_session' is not a session target: '{raw}' — expected \
                 oc://session/<uuid> or oc://profile/<name>/session/<uuid>"
            )));
        };
        return Ok(match addr.profile {
            Some(profile) if profile != own_profile => TargetSpec::Remote {
                profile,
                session: addr.session,
            },
            _ => TargetSpec::Local(addr.session),
        });
    }

    let id: uuid::Uuid = raw.parse().map_err(|_| {
        ToolError::InvalidInput(format!("'target_session' is not a valid UUID: {raw}"))
    })?;
    Ok(TargetSpec::Local(id))
}

/// The display NAME of the calling session (#1301): its title, sanitized.
/// `None` when the session has no title or no service context to read it
/// from — the header then omits `name=`, never a bare uuid.
async fn sender_display_name(context: &ToolExecutionContext, id: uuid::Uuid) -> Option<String> {
    let svc = context.service_context.as_ref()?;
    let repo = SessionRepository::new(svc.pool());
    let session = repo.find_by_id(id).await.ok()??;
    session.title.as_deref().and_then(sanitize_name)
}
