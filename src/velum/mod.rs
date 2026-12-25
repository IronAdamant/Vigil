//! Embedded verbatim subset of Velum 0.3.4 (`velum_core`) for prompt-injection
//! fencing and canonical project-root / Windows device-path validation.
//!
//! Verified via `velum embed-check src/velum`.
#![allow(dead_code)]

pub mod crypto;
pub mod fence;
pub mod root;
pub mod unicode;
pub mod unicode_nfkc;
pub mod unicode_tables;
