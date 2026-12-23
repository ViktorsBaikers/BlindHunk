#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod cache;
pub mod classify;
pub mod git;
pub mod identity;
pub mod record;
pub mod snapshot;
pub mod store;
pub mod walk;
