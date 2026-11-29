//! The binary's implementation of `subagent_core::Host` (#1119, crate step 4).
//!
//! This is the **only** place the sub-agent runtime's needs are answered from
//! the binary's own globals. Every method here corresponds to a site class
//! that used to be a direct `crate::` reach inside `src/brain/tools/subagent/`:
//!
//! | Method | Replaces |
//! |---|---|
//! | `home` | `crate::config::opencrabs_home()` / `resolve_profile_home()` |
//! | `command_retention_days` | `Config::current().agent.command_run_retention_days()` |
//! | `agent_retention_days` | `Config::current().agent.tool_output_retention_days()` |
//! | `max_live_children` | `Config::current().agent.max_live_subagents` |
//! | `is_shutting_down` | `service::shutdown::is_shutting_down()` |
//! | `deliver` | `session_routes::deliver_to_session(..)` |
//!
//! Keeping them together is the point: the boundary is now one file that can be
//! read in a minute, instead of six reaches scattered across 4,000 lines.

use std::path::PathBuf;
use std::sync::Arc;

use subagent_core::{Delivery, DeliveryOutcome, HomeDir, Host};

use crate::brain::agent::service::session_routes::{Delivery as RouteDelivery, deliver_to_session};
use crate::brain::agent::service::shutdown;
use crate::config::Config;
use crate::config::profile::resolve_profile_home;

/// Answers the runtime's host questions from the binary's live globals.
pub struct BinaryHost;

impl Host for BinaryHost {
    fn home(&self) -> HomeDir {
        // `resolve_profile_home` does NOT create the directory; the runtime's
        // own `ensure_dir` / `ensure_runs_dir` do, and they must, because a
        // read path should never have a side effect. So this stays the plain
        // resolution.
        PathBuf::from(resolve_profile_home())
    }

    fn command_retention_days(&self) -> u32 {
        Config::current().agent.command_run_retention_days()
    }

    fn agent_retention_days(&self) -> u32 {
        Config::current().agent.tool_output_retention_days()
    }

    fn max_live_children(&self) -> usize {
        (Config::current().agent.max_live_subagents as usize).max(1)
    }

    fn is_shutting_down(&self) -> bool {
        shutdown::is_shutting_down()
    }

    fn deliver(&self, delivery: Delivery) -> DeliveryOutcome {
        let session_id = match uuid::Uuid::parse_str(&delivery.session_id) {
            Ok(id) => id,
            Err(e) => {
                // A malformed session id is a caller defect, not a routing
                // outcome — say so, and report the honest verdict.
                tracing::warn!(
                    "Sub-agent result addressed to unparseable session '{}': {e}",
                    delivery.session_id
                );
                return DeliveryOutcome::NoRoute;
            }
        };

        let msg = crate::brain::agent::QueuedUserMessage {
            context_text: delivery.context_text,
            display_text: delivery.display_text,
            origin: crate::brain::agent::PushOrigin::SubAgent,
            bg_meta: None,
            history_text: delivery.history_text,
        };

        match deliver_to_session(session_id, msg, delivery.interrupt) {
            RouteDelivery::Delivered => DeliveryOutcome::Delivered,
            RouteDelivery::Parked => DeliveryOutcome::Parked,
            RouteDelivery::NoRoute => DeliveryOutcome::NoRoute,
            RouteDelivery::RefusedInFlight { redirected_to } => DeliveryOutcome::RefusedInFlight {
                redirected_to: redirected_to.map(|id| id.to_string()),
            },
            RouteDelivery::Redirected { to } => DeliveryOutcome::Redirected { to: to.to_string() },
        }
    }
}

/// Install the binary host. Idempotent in effect: a second call is a boot
/// ordering bug, logged rather than fatal, because the first host is the one
/// that took effect and continuing with it is always correct.
pub fn install() {
    if let Err(already) = subagent_core::install_host(Arc::new(BinaryHost)) {
        let _ = already;
        tracing::warn!(
            "subagent_core::install_host called twice — the first host stays in effect. \
             This is a boot-ordering bug, not a runtime error."
        );
    }
}
