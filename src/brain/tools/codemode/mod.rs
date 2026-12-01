//! CodeMode: run one Python program that chains our structured tools (issue #1127).
//!
//! The problem CodeMode solves is the **sequential dependent tool call**: the
//! model calls `grep`, blocks, reads the result, then calls `read_file` on what
//! survived, blocks again. Each hop is a full provider round-trip. A twenty-line
//! Python program does the whole chain in one pass, because the loop and the
//! conditionals live in the sandbox instead of in the model's reasoning.
//!
//! Parallelism is NOT the point — `parallel_tools.rs` already batches calls
//! whose arguments are known. CodeMode is for the calls whose arguments depend
//! on the previous call's output.
//!
//! Layout:
//! - [`worker`] — find the `monty` worker binary, or fail closed.
//! - [`bindings`] — the tool whitelist exposed to the program (read-only tools
//!   plus, when the session holds them, the agent and task verbs).
//! - [`run`] — the `run_code` tool: pool, drive loop, approvals, caps.

pub mod bindings;
pub mod run;
pub mod worker;

pub use run::RunCodeTool;
