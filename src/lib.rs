//! E2E Installation Test Library for LevitateOS variants.
//!
//! This library provides the shared infrastructure for installation testing:
//! - QEMU sessions and the serial console (`qemu`)
//! - Named install-test scenarios (`scenarios`) and what each expects of a
//!   variant (`expect`)
//! - The signed local release channel the install scenario fetches the release's
//!   package parts from (`channel`)
//! - Published releases, downloaded once and checked against the production keys
//!   (`release_cache`), and a whole release served as a signed local channel for an
//!   installed system to update from (`release_channel`)
//! - Preflight checks of built artifacts against the variant (`preflight`)

pub mod boot_injection;
pub mod budget;
pub mod channel;
pub mod guest;
pub mod expect;
pub mod interactive;
pub mod preflight;
pub mod qemu;
pub mod release_cache;
pub mod release_channel;
pub mod scenarios;

