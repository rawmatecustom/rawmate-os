//! Pure domain logic for RawMate OS phases 4/8/9/10.
//!
//! The modules are provider/network independent and do not mutate the core
//! runtime. They are designed to be unit-tested with fixtures and simulators;
//! none of them is a production service or a claim of production readiness.

pub mod commercial;
pub mod common;
pub mod enrichment;
pub mod intelligence;
pub mod orders;

pub use common::*;
