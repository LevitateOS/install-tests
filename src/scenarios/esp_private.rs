//! esp-private (topic 12, Verification 9), in the install run's mode:
//!
//! 1. The install run (a new install) mounts the ESP at `/boot` with
//!    `fmask=0077,dmask=0077`.
//! 2. From the published 1.0, installed in the same mode and updated to the
//!    newest local release build (served through a signed channel):
//!    - mutable: after the proven boot recboot-refresh rewrites the `/boot`
//!      line of `/etc/fstab` once (`umask=0077`); another `recboot refresh`
//!      leaves it as it is; the next boot mounts the ESP private.
//!    - A/B: the first update (by 1.0's recab) keeps the 1.0 mount
//!      (`fmask=0022`); the second update, by the new recab, brings the
//!      private mount.

use anyhow::{Context, Result, ensure};
use std::path::Path;

use super::guest_shell::ok;
use super::uefi::{
    Disk, Tools, booted_serial, esp, install_published, published_1_0, served_build, update, wait_default,
    wait_refreshed,
};
use super::machine_state_update::read_build;
use super::{Harness, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::qemu::Console;
use recpart::InstallMode;

fn mount_options(console: &mut Console) -> Result<Vec<String>> {
    let out = ok(console, &format!("findmnt -n -o OPTIONS {}", esp()), Budget::Command)?;
    Ok(out.trim().split(',').map(str::to_owned).collect())
}

fn is_private(options: &[String]) -> bool {
    options.iter().any(|o| o == "fmask=0077") && options.iter().any(|o| o == "dmask=0077")
}

fn fstab_line(console: &mut Console) -> Result<String> {
    let out = ok(console, &format!("awk '$2 == \"{}\" {{ print }}' /etc/fstab", esp()), Budget::Command)?;
    Ok(out.trim().to_owned())
}

fn boot_new(disk: &mut Disk<'_>, mode: InstallMode, serial: u64) -> Result<crate::qemu::session::Vm> {
    let mut vm = disk.boot()?;
    let console = vm.console()?;
    ensure!(booted_serial(console)? == serial, "the update to serial {serial} did not boot");
    if mode == InstallMode::Ab {
        wait_default(console)?;
    }
    Ok(vm)
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    let scenario = ScenarioId::EspPrivate;
    let mode = install.mode;
    let id = h.variant.contract.identity.os_id.clone();

    // 1. A new install.
    let mut disk = Disk::overlay(h, scenario, install, &run_dir.join("new-install"))?;
    let mut vm = disk.boot()?;
    let options = mount_options(vm.console()?)?;
    // Fail-before: recfstab copied the live mount's fmask=0022,dmask=0022.
    ensure!(is_private(&options), "a new {mode} install mounts {} with {}", esp(), options.join(","));
    vm.shutdown_from_guest("poweroff")?;
    drop(vm);

    // 2. From the published 1.0.
    let from = published_1_0(h)?;
    let (_, manifest) = read_build(h, iso)?;
    let build_serial = manifest["serial"].as_u64().context("the release build's release.json has no serial")?;
    let first = build_serial.max(2);
    let (release, first) =
        served_build(h, iso, &run_dir.join("served-1"), (first != build_serial).then_some(first), None)?;
    let mut disk = install_published(h, scenario, &from, mode, &run_dir.join("from-1.0"))?;
    let mut vm = disk.boot()?;
    let console = vm.console()?;
    let options = mount_options(console)?;
    ensure!(!is_private(&options), "the 1.0 install already mounts {} private ({})", esp(), options.join(","));
    update(console, &release, first, mode, Tools::Release10)?;
    vm.shutdown_from_guest("reboot")?;
    drop(vm);

    let summary = match mode {
        InstallMode::Mutable => {
            let mut vm = boot_new(&mut disk, mode, first)?;
            let console = vm.console()?;
            wait_refreshed(console, &id)?;
            let line = fstab_line(console)?;
            // Fail-before: nothing changed the 1.0 line.
            ensure!(
                line.contains("umask=0077") && !line.contains("fmask=0022"),
                "recboot-refresh did not rewrite the {} line of /etc/fstab: {line}",
                esp()
            );
            let before = ok(console, "sha256sum /etc/fstab", Budget::Command)?;
            let command = "recboot refresh --json";
            let again = super::guest_shell::json(command, &ok(console, command, Budget::Stage)?)?;
            ensure!(
                !again.to_string().contains("/etc/fstab now mounts"),
                "the second recboot refresh rewrote /etc/fstab again: {again}"
            );
            ensure!(ok(console, "sha256sum /etc/fstab", Budget::Command)? == before, "the second recboot refresh changed /etc/fstab");
            vm.shutdown_from_guest("reboot")?;
            drop(vm);
            let mut vm = disk.boot()?;
            let options = mount_options(vm.console()?)?;
            ensure!(is_private(&options), "after the rewrite the next boot mounts {} with {}", esp(), options.join(","));
            vm.shutdown_from_guest("poweroff")?;
            "the 1.0 fstab line was rewritten once and the next boot mounts the ESP private".to_owned()
        }
        InstallMode::Ab => {
            let mut vm = boot_new(&mut disk, mode, first)?;
            let console = vm.console()?;
            let options = mount_options(console)?;
            ensure!(
                !is_private(&options),
                "after the update by 1.0's recab the ESP is already private ({}); 1.0's recab copies fstab as it is",
                options.join(",")
            );
            let second = first + 1;
            let (release, second) = served_build(h, iso, &run_dir.join("served-2"), Some(second), None)?;
            update(console, &release, second, mode, Tools::Current)?;
            vm.shutdown_from_guest("reboot")?;
            drop(vm);
            let mut vm = boot_new(&mut disk, mode, second)?;
            let options = mount_options(vm.console()?)?;
            // Fail-before: without the new recab's fstab rewrite (for_slot)
            // the 1.0 options stay.
            ensure!(is_private(&options), "after the second update the ESP is mounted with {}", options.join(","));
            vm.shutdown_from_guest("poweroff")?;
            "the first update kept fmask=0022, the second (by the new recab) mounts the ESP private".to_owned()
        }
    };
    Ok(format!("new {mode} install mounts the ESP private; {summary}"))
}
