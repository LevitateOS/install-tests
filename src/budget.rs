//! Every time budget of the harness, in one table. Waits end on structured
//! signals (a readiness marker, a login prompt, an SSH login, a command's
//! done marker, the domain ending); a budget only bounds a wait that is still
//! making progress. Without KVM, libvirt runs the VMs under TCG emulation, so
//! every budget is multiplied by [`TCG_FACTOR`] (and that is printed once).

use std::sync::Once;
use std::time::Duration;

/// How much longer everything takes under TCG.
pub const TCG_FACTOR: u32 = 4;

/// The budgets, in seconds, before the TCG factor.
#[derive(Debug, Clone, Copy)]
pub enum Budget {
    /// Console silence that counts as a stalled boot, on every variant (it
    /// only fires on silence, so a healthy boot never waits for it).
    BootSilence,
    /// For the serial socket to appear after the domain is created.
    SerialConnect,
    /// For SSH to accept a login once the live system is up.
    SshReady,
    /// For a getty login to reach a shell. Above a host NVMe stall (~30 s).
    Login,
    /// A short guest command (a probe, a tool's `--version`). Above the
    /// ~30 s host NVMe stalls seen under a guest's write bursts.
    Command,
    /// Copying and running an evidence script.
    Evidence,
    /// One install step (recpart, recstrap, recsetup) or a recab merge or compare.
    Stage,
    /// Unmounting a freshly installed target: the filesystem flushes its
    /// writes (a 20 GiB desktop tree on a slow disk can take longer than a
    /// short command probe, especially when the host disk stalls).
    Unmount,
    /// The recsetup step of an install: on the desktop flavour it installs
    /// the default software set (about 33 groups) and copies root A to root B.
    Setup,
    /// For the guest to end after `poweroff` or `reboot`.
    Shutdown,
    /// For recab-started to make a root that finished starting the boot default.
    Started,
}

impl Budget {
    fn seconds(self) -> u64 {
        match self {
            Self::BootSilence => 180,
            Self::SerialConnect => 20,
            Self::SshReady => 90,
            Self::Login => 90,
            Self::Command => 120,
            Self::Evidence => 120,
            // A release's recipe install (for example printing with its desktop-libs
            // dependencies fetching from the mirror) can run longer than fifteen minutes on
            // a loaded host.
            Self::Stage => 3600,
            Self::Unmount => 300,
            // A desktop install or an update applying the desktop set builds dozens of
            // groups from their RPMs; on this host that ran past an hour.
            Self::Setup => 10800,
            Self::Shutdown => 180,
            Self::Started => 300,
        }
    }

    /// The budget on this host.
    pub fn get(self) -> Duration {
        let factor = if recqemu::libvirt::kvm_available() {
            1
        } else {
            static WARNED: Once = Once::new();
            WARNED.call_once(|| {
                eprintln!("warning: no /dev/kvm; VMs run under TCG and every budget is {TCG_FACTOR}x longer")
            });
            TCG_FACTOR
        };
        Duration::from_secs(self.seconds() * u64::from(factor))
    }
}
