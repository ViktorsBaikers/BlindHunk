//! The only place a project process or container starts: typed plans, refusals before any spawn,
//! and the backends that execute what remains.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod audit;
pub mod cancel;
mod drain;
pub mod env;
pub mod exec;
pub mod journal;
pub mod local;
pub mod oci;
pub mod outcome;
pub mod plan;
pub mod scratch;

pub use exec::execute;
