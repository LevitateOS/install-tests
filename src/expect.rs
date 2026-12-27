//! What each scenario expects of a variant, derived from the scenario, the
//! variant's init system and its identity; no variant declares it. Both
//! variants are judged by the same oracle.

use distro_contract::profile::InitSystem;
use distro_contract::{ScenarioId, Variant};

/// Console lines that mean a boot failed, on every variant: firmware, boot
/// loader, kernel and the processes it starts.
const BOOT_FATAL: &[&str] = &[
    "No bootable device",
    "Boot Failed",
    "Default Boot Device Missing",
    "Shell>",
    "ASSERT_EFI_ERROR",
    "map: Cannot find",
    "systemd-boot: Failed",
    "loader: Failed",
    "vmlinuz: not found",
    "initramfs: not found",
    "Error loading",
    "File not found",
    "Kernel panic",
    "not syncing",
    "VFS: Cannot open root device",
    "No init found",
    "Attempted to kill init",
    "can't find /init",
    "No root device",
    "EROFS:",
    "fatal error",
    "Segmentation fault",
    "core dumped",
];

/// Console lines that mean a boot failed under one init system: its own
/// rescue or abort paths. Service failures are not judged on the console: the
/// installed system's init is asked for them after login
/// (`test-scripts/lib/init/*.sh`, `svc_failed`), the same on every variant.
fn init_fatal(init: InitSystem) -> &'static [&'static str] {
    match init {
        InitSystem::Systemd => &[
            "SQUASHFS error",
            "emergency shell",
            "Emergency shell",
            "emergency.target",
            "rescue.target",
            "Timed out waiting for device",
        ],
        // OpenRC has no rescue shell: these are what a failed fsck prints.
        InitSystem::Openrc => &["rc: Aborting!", "Filesystem errors left uncorrected, aborting", "Filesystems couldn't be fixed"],
    }
}

/// What a boot's console output means.
#[derive(Debug, Clone)]
pub struct BootExpect {
    pub success: Vec<String>,
    pub fatal: Vec<String>,
}

fn fatal(variant: &Variant) -> Vec<String> {
    BOOT_FATAL
        .iter()
        .chain(init_fatal(variant.contract.profile.init))
        .map(|s| s.to_string())
        .collect()
}

/// A live ISO's boot: done when the live shell prints the serial test
/// protocol's readiness marker (scenario boots never run the install screen
/// on the serial console); the live init's rootfs-missing message is fatal.
pub fn live_boot(variant: &Variant) -> BootExpect {
    let mut fatal = fatal(variant);
    fatal.push(recinit::live::ROOTFS_MISSING_MESSAGE.to_string());
    BootExpect {
        success: vec![recqemu::serial::protocol::SHELL_READY_MARKER.to_string()],
        fatal,
    }
}

/// The release ISO's boot: release media have no serial test profile, so it
/// is done when the live `/etc/issue` hint appears on the serial console
/// (getty prints it before the autologin).
pub fn release_live_boot(variant: &Variant) -> BootExpect {
    let mut expect = live_boot(variant);
    expect.success = vec![distro_builder::install_ux::LIVE_LOGIN_HINT.to_string()];
    expect
}

/// The installed system's boot: done at its getty's login prompt, which
/// names the hostname the install sets (`identity.default_hostname`).
pub fn installed_boot(variant: &Variant) -> BootExpect {
    BootExpect {
        success: vec![variant.contract.identity.login_prompt.clone()],
        fatal: fatal(variant),
    }
}

/// A scenario's guest-side script under `test-scripts/` and the marker it
/// prints when it passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub script: String,
    pub pass_marker: String,
}

impl Evidence {
    /// `<name>.sh`, which prints `<NAME IN CAPITALS> PASSED`.
    pub fn named(name: &str) -> Self {
        Self {
            script: format!("{name}.sh"),
            pass_marker: format!("{} PASSED", name.replace('-', " ").to_ascii_uppercase()),
        }
    }

    /// The scenario's own script, `<key>.sh`, for the scenarios that run one.
    pub fn of(scenario: ScenarioId) -> Option<Self> {
        match scenario {
            ScenarioId::BuildPreflight
            | ScenarioId::OtherRoot
            | ScenarioId::InstallGuards
            | ScenarioId::Encrypted
            | ScenarioId::GroupMirrorFallback
            | ScenarioId::Release10CacheWorkaround
            | ScenarioId::LateUpdateFrom10
            | ScenarioId::MachineState
            | ScenarioId::MachineStateUpdate
            | ScenarioId::MachineState10
            | ScenarioId::SettingsFallback
            | ScenarioId::OtherRootGuard
            | ScenarioId::MachineStateMutable
            | ScenarioId::MutableUpdate
            | ScenarioId::AppUpdate
            | ScenarioId::InterruptedChange
            | ScenarioId::ReleaseMedia
            | ScenarioId::BusyboxReproducible
            | ScenarioId::AbBadBootFiles
            | ScenarioId::AbHeldBack
            | ScenarioId::AbUnhealthyOther
            | ScenarioId::AbLock
            | ScenarioId::AbOlderRoot
            | ScenarioId::AbCombine
            | ScenarioId::FirmwareEntryPrepopulated
            | ScenarioId::SharedEspForeignFallback
            | ScenarioId::LoaderRefresh
            | ScenarioId::LoaderRefreshSameVersion
            | ScenarioId::LoaderRefreshUserEntry
            | ScenarioId::EspChecks
            | ScenarioId::BootOtherNoEfivars
            | ScenarioId::EspPrivate
            | ScenarioId::GuestSession
            | ScenarioId::RecmcpMorning
            | ScenarioId::RecmcpOneRoot
            | ScenarioId::RecmcpLimits
            | ScenarioId::RecmcpEvents
            | ScenarioId::RecmcpAgent
            | ScenarioId::Firewall
            | ScenarioId::FirewallUpdate
            | ScenarioId::FirewallContainers
            | ScenarioId::FirewallAgent
            | ScenarioId::AgentMark
            | ScenarioId::AgentLook
            | ScenarioId::ChannelTrust
            | ScenarioId::ChannelCompat10
            | ScenarioId::UpdateBridge
            | ScenarioId::ColdFetch
            | ScenarioId::Container
            | ScenarioId::Update => None,
            ScenarioId::TestLiveSsh
            | ScenarioId::TestInstallBase
            | ScenarioId::Install
            | ScenarioId::TestInstalledBoot
            | ScenarioId::AutomatedLogin
            | ScenarioId::Runtime
            | ScenarioId::DesktopBoot
            | ScenarioId::Session
            | ScenarioId::SuspendLock
            | ScenarioId::Login => Some(Self::named(scenario.key())),
        }
    }
}

/// The root password the install scenario sets and the installed-system
/// scenarios log in with: the same test password for every variant, long
/// enough that the install screen takes it without asking again.
pub fn root_password(_variant: &Variant) -> &'static str {
    "scenario-root-only"
}
