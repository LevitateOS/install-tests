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
//! - Which scenario sources only one scenario runs (`private_sources`), for the
//!   fingerprint that says whether an earlier pass still holds
//! - Preflight checks of built artifacts against the variant (`preflight`)
//! - A program on a pseudo-terminal read through a vt100 screen (`pty`), and the
//!   install screen's stories replayed on it (`story`): `cargo xtask check tui`
//!   replays them against stand-ins, `install --driver ui` over SSH on a live system

pub mod boot_injection;
pub mod budget;
pub mod channel;
pub mod guest;
pub mod expect;
pub mod interactive;
pub mod preflight;
mod private_sources;
pub mod pty;
pub mod qemu;
pub mod release_cache;
pub mod release_channel;
pub mod scenarios;
pub mod story;

