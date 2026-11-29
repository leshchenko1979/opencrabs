//! Re-export shim over `subagent-core` (#1119, crate step 4).
//!
//! The module body now lives in the `subagent-core` workspace crate. This file
//! exists so the 59 test files and every binary call site that spell
//! `crate::brain::agent::service::work_status::…` keep compiling unchanged —
//! the extraction moved the code, not the names.
//!
//! Nothing may be added here. A definition in this file means the crate
//! boundary was bypassed, and the next extraction step would have to unpick it.

pub use subagent_core::work_status::*;
