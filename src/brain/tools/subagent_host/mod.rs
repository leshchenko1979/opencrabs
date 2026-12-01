//! Sub-agent HOST adapters — the `Tool` trait impls and the tool-registry
//! wiring for the sub-agent runtime (#1111).
//!
//! # Why this module exists
//!
//! `brain::tools::subagent` is the sub-agent RUNTIME: the roster
//! ([`SubAgentManager`](crate::brain::tools::subagent::SubAgentManager)), the
//! durable work-status records, the progress ledger, reconciliation and the
//! spawn/resume task loops. None of that needs the tool framework, and it is
//! the part that becomes its own crate.
//!
//! Everything here is the opposite: it exists because the runtime is exposed to
//! a model through the `Tool` trait, and it therefore names `brain::tools` —
//! `Tool`, `ToolResult`, `ToolError`, `ToolExecutionContext`, `ToolRegistry`,
//! `catalog`, `plan_gate` and `tool_search`. Those names cannot cross into the
//! runtime crate, so they live on this side of the boundary, above it.
//!
//! `session_notify` used to live here and does not any more (Decision 4 of the
//! 2026-11-28 redesign): it pushes into ANY live session and carries no
//! sub-agent coupling, so it now lives at
//! [`brain::tools::session`](crate::brain::tools::session).
//!
//! The dependency arrow is one-way: **host → runtime**. Nothing under
//! `brain::tools::subagent` may name anything here, and
//! `grep -rn 'brain::tools' src/brain/tools/subagent/` returns nothing outside
//! `#[cfg(test)]` — that grep is the acceptance criterion for the split.
//!
//! # What stayed in the runtime, and why
//!
//! The spawn and resume TASK bodies stayed in
//! [`subagent::spawn`](crate::brain::tools::subagent::spawn) and
//! [`subagent::resume`](crate::brain::tools::subagent::resume). They are the
//! machinery — status files, roster registration, the child's run loop, the
//! panic guard, the settle block — and they need no tool-framework type. Only
//! the input parsing, the plan-gate decision, the child registry build and the
//! engine construction live here, and they hand the runtime a plain
//! [`ChildLaunch`](crate::brain::tools::subagent::spawn::ChildLaunch) /
//! [`ResumeRun`](crate::brain::tools::subagent::resume::ResumeRun). The engine
//! rides those structs behind the
//! [`ChildRunner`](crate::brain::tools::subagent::ChildRunner) trait
//! (#1118), which this module implements for `AgentService` in
//! [`runner`](crate::brain::tools::subagent_host::runner).

pub(crate) mod agent_type;
pub(crate) mod boot_revive;
pub(crate) mod brain;
pub(crate) mod cancel;
pub(crate) mod deliver;
pub(crate) mod host_impl;
pub(crate) mod progress;
pub(crate) mod resolve;
pub(crate) mod resume_run;
pub(crate) mod runner;
pub(crate) mod spawn;
pub(crate) mod status;
pub(crate) mod tell;

pub use agent_type::{build_child_registry, build_child_registry_gated};
pub use cancel::CancelTool;
pub use host_impl::install as install_host;
pub use progress::ReportProgressTool;
pub use spawn::SpawnAgentTool;
pub use status::StatusTool;
pub(crate) use status::wait_until_settled;
pub use tell::TellTool;
