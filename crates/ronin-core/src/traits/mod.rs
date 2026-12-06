//! Provider traits. Each integration family is one trait, so implementations are swappable and
//! the mock set in `ronin_core::mock` (feature `mock`) can stand in for all of them.

pub mod agent;
pub mod comm;
pub mod llm;
pub mod memory;
pub mod mode;
pub mod scm;
pub mod store;
pub mod tracker;
pub mod trigger;
pub mod workspace;
