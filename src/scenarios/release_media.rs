//! release-media: the release ISO itself, the medium people download, carries
//! no test hooks (docs/production-readiness-designs/11-live-media-hardening.md).
//!
//! It boots the real `release` ISO with a `BOOT_INJECT` medium holding a
//! fresh key, as the harness gives every test boot, and an SSH forward. The
//! release medium has no serial test profile, so the boot is done at the
//! live issue hint and the scenario drives the plain autologin shell (echo
//! on) through recqemu's marker exec. It checks that:
//!
//! - SSH with the injected key never logs in, for 60 s after the network is up;
//! - the live root has no injected keys, no `/run/boot-injection`, no running
//!   sshd, no serial test profile and no `video=` on the kernel command line;
//! - the way `live-help` gives (put a public key in
//!   `/root/.ssh/authorized_keys`, start sshd) gives an SSH login.

use anyhow::{Context, Result, bail};
use distro_contract::ScenarioId;
use distro_contract::profile::InitSystem;
use recqemu::{Guest, shell_quote};
use std::path::Path;
use std::time::{Duration, Instant};

use super::Harness;
use crate::budget::Budget;
use crate::qemu::session::{self, Ssh, VmSpec};
use crate::qemu::wait_release_live_boot;

/// How long SSH with the injected key must keep failing once the network is up.
const NO_LOGIN_WINDOW: Duration = Duration::from_secs(60);

/// Run `command` on the serial shell, failing unless it exits 0.
fn check(console: &mut dyn Guest, what: &str, command: &str) -> Result<()> {
    crate::guest::run(console, what, command, Budget::Command).map(drop)
}

/// The init system's commands that test whether sshd runs, and start it.
pub(super) fn sshd_commands(init: InitSystem) -> (&'static str, &'static str) {
    match init {
        InitSystem::Systemd => ("systemctl is-active --quiet sshd.service", "systemctl start sshd"),
        InitSystem::Openrc => ("rc-service sshd status >/dev/null 2>&1", "rc-service sshd start"),
    }
}

/// Open SSH on a live session over its serial shell, the way `live-help`
/// says: the harness's public key into `/root/.ssh/authorized_keys`, then
/// sshd started unless it already runs (as on test media).
pub(super) fn open_ssh(h: &Harness, console: &mut dyn Guest) -> Result<()> {
    let key = recshuttle::public_key(&h.login()?.key)?;
    check(
        console,
        "writing the harness public key as live-help says",
        &format!(
            "mkdir -p /root/.ssh && chmod 700 /root/.ssh && printf '%s\\n' {} > /root/.ssh/authorized_keys \
             && chmod 600 /root/.ssh/authorized_keys",
            shell_quote(&key)
        ),
    )?;
    let (active, start) = sshd_commands(h.variant.contract.profile.init);
    check(console, "starting sshd as live-help says", &format!("{active} || {start}"))
}

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let injection = h.live_injection(&[])?;
    let serial_log = run_dir.join("serial.log");
    let mut vm = session::spawn(VmSpec {
        iso: Some(iso),
        ssh: Ssh::Free,
        injection: Some(&injection),
        serial_log: Some(&serial_log),
        ..VmSpec::new(variant, ScenarioId::ReleaseMedia)
    })?;
    let mut remote = h.remote(vm.ssh_port()?)?;
    wait_release_live_boot(vm.console()?, variant)?;

    // The network: the live session brings up every interface.
    let console = vm.console()?;
    let started = Instant::now();
    loop {
        let outcome = console.exec("ip route | grep -q '^default '", Budget::Command.get())?;
        if outcome.success() {
            break;
        }
        if started.elapsed() > Budget::SshReady.get() {
            bail!(
                "the release live session has no default route after {}s; the injected-key check needs the network up",
                Budget::SshReady.get().as_secs()
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    // The injected key must never log in.
    let started = Instant::now();
    let mut attempts = 0u32;
    while started.elapsed() < NO_LOGIN_WINDOW {
        attempts += 1;
        if let Ok(outcome) = remote.exec("true", Duration::from_secs(10)) {
            if outcome.success() {
                bail!(
                    "SSH logged in to the release medium with the key from the BOOT_INJECT medium: release media \
                     must not read boot injection or start sshd (attempt {attempts})"
                );
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }

    let console = vm.console()?;
    check(console, "no injected authorized_keys", "test ! -e /root/.ssh/authorized_keys")?;
    check(
        console,
        "no boot injection directory",
        &format!("test ! -e {}", recinit::live::BOOT_INJECTION_DIR),
    )?;
    let (sshd_active, start) = sshd_commands(variant.contract.profile.init);
    check(console, "sshd is not running", &format!("! {sshd_active}"))?;
    check(console, "no serial test profile", "test ! -e /etc/profile.d/99-serial-test.sh")?;
    check(console, "no forced video mode", "! grep -q 'video=' /proc/cmdline")?;

    // Follow live-help: it names the key step and the start command.
    let hint = distro_builder::install_ux::live_ssh_hint(variant.contract.profile.init);
    let help = crate::guest::run(console, "running live-help", "live-help", Budget::Command)?;
    if !help.contains(&hint) || !hint.contains(start) {
        bail!("live-help does not give the SSH way in ('{hint}'); it printed:\n{help}");
    }
    open_ssh(h, console)?;
    remote
        .wait_ready(Budget::SshReady.get())
        .context("SSH did not take the login after the live-help steps (key added, sshd started)")?;
    remote.run("running a command over SSH", "true", Budget::Command.get())?;

    Ok(format!(
        "the release ISO ignored the BOOT_INJECT medium ({attempts} SSH attempts over {}s refused); no injected keys, \
         no /run/boot-injection, no sshd, no serial test profile, no video=; the live-help steps gave an SSH login",
        NO_LOGIN_WINDOW.as_secs()
    ))
}
