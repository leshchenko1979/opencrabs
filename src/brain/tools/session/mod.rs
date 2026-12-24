//! Session-layer tools — cross-session messaging that has nothing to do with
//! sub-agents (Decision 4 of the 2026-11-28 redesign, #1119).
//!
//! `session_notify` used to live under `subagent_host/`, but it is not a
//! sub-agent tool: it pushes a message into ANY live session's queue, and the
//! route registry it delivers through is process-global. It carried zero
//! coupling to the sub-agent runtime — `git grep -c subagent` against its body
//! returned no matches — so the module was lying about its own dependencies.
//!
//! The delivery policy it consults ([`notify_policy`]) already lives in the
//! session layer at `brain::agent::service::notify_policy`; this module is the
//! tool adapter for that same layer.

pub(crate) mod cross_profile;
pub(crate) mod notify;

pub use notify::SessionNotifyTool;
