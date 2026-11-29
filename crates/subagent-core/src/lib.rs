//! The sub-agent runtime, extracted from the binary.
//!
//! This crate holds the half of the sub-agent system that is **not** the host:
//! the detached-work state machine, the progress ledger, the child-turn seam,
//! and the spawn/resume loop bodies. The other half — the `Tool` impls, the
//! plan gate, and the engine that actually runs a turn — stays in the binary
//! as `src/brain/tools/subagent_host/`, because it is made of the binary's own
//! types.
//!
//! ## The boundary
//!
//! Everything this crate needs from the binary arrives through one trait,
//! [`host::Host`]. There is no `crate::brain`, no `crate::config`, no
//! `crate::services` anywhere below — if one appears, the extraction has
//! regressed and the crate stops being extractable.
//!
//! The reverse direction is deliberate and one-way: the binary depends on this
//! crate, never the other way round. `src/brain/tools/subagent/` is now a thin
//! re-export shim over these modules so that the 59 existing test files and
//! every binary call site keep compiling unchanged.
//!
//! ## Why the state machine came first
//!
//! [`work_status`] was the module with the fewest binary dependencies —
//! std and serde only, with three injection sites — so it is the one whose
//! move proves the boundary can hold. The spawn/resume bodies follow the same
//! shape: their five binary reaches are exactly the five [`host::Host`]
//! methods.

pub mod host;
pub mod work_status;

pub use host::{Delivery, DeliveryOutcome, HomeDir, Host, host, install_host, is_installed};
pub use work_status::*;
