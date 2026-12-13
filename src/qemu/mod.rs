//! The scenario VMs: `session` is the one launcher (libvirt domains through
//! `recqemu::libvirt`), and `serial` holds the boot waits.

pub mod serial;
pub mod session;

pub use serial::{
    login, wait_installed_boot, wait_live_boot, wait_release_live_boot, wait_unlocked_boot, Console,
};
