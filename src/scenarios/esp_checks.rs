//! esp-checks (topic 12, Verification 6), a mutable layout from the
//! test-install-base ISO:
//!
//! 1. `recsetup plan` with the target's `/boot` not mounted, with an ext4
//!    filesystem at `/boot`, and with the ESP's partition type changed to
//!    Linux data: each is refused with the stated text; `--esp-type-any`
//!    passes the third.
//! 2. The install made with `--esp-type-any` (the partition stays Linux
//!    data) boots, updates through a signed channel to the newest local
//!    release build (served with the next serial) without a refusal, and
//!    `recboot refresh` on it ends well and only warns about the type.

use anyhow::{Context, Result, ensure};
use recqemu::shell_quote;
use recshuttle::Remote;
use serde_json::Value;
use std::path::Path;

use super::uefi::{Disk, Prepared, Tools, booted_serial, prepare, refused, served_build, step, update};
use super::{Harness, ScenarioId};
use crate::budget::Budget;
use distro_contract::registry::ProductId;
use recpart::InstallMode;

/// GPT type GUID of Linux filesystem data.
const LINUX_DATA: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

fn expect_refused(remote: &mut Remote, prepared: &Prepared, h: &Harness, what: &str, wanted: &[&str]) -> Result<()> {
    let text = refused(remote, what, &prepared.recsetup(h, "plan", "")?)?;
    for line in wanted {
        ensure!(text.contains(line), "{what}: the refusal lacks '{line}':\n{text}");
    }
    Ok(())
}

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let release = super::resolve_release(&variant.repo_root, &variant.id, ProductId::Release)
        .context("esp-checks updates the install to the newest local release build")?;
    let mode = InstallMode::Mutable;
    let mut disk = Disk::new(h, ScenarioId::EspChecks, run_dir, "20G", Vec::new())?;
    let (mut vm, mut remote) = disk.live(iso)?;
    let prepared = prepare(&mut remote, mode)?;
    let boot = shell_quote(&format!("{}/boot", prepared.target));
    let esp_dev = shell_quote(&prepared.esp_device);

    // Not mounted.
    step(&mut remote, "Unmount the target's /boot", &format!("umount {boot}"), Budget::Command)?;
    expect_refused(
        &mut remote,
        &prepared,
        h,
        "recsetup with /boot not mounted",
        &["is not a mount point; mount the EFI system partition there"],
    )?;

    // ext4 at /boot.
    step(
        &mut remote,
        "Mount an ext4 filesystem at the target's /boot",
        &format!("truncate -s 64M /tmp/scenario-ext4.img && mkfs.ext4 -q -F /tmp/scenario-ext4.img && mount -o loop /tmp/scenario-ext4.img {boot}"),
        Budget::Stage,
    )?;
    expect_refused(&mut remote, &prepared, h, "recsetup with /boot on ext4", &["is ext4 on", "not an EFI system partition"])?;
    step(
        &mut remote,
        "Mount the ESP back at the target's /boot",
        &format!("umount {boot} && rm -f /tmp/scenario-ext4.img && mount {esp_dev} {boot}"),
        Budget::Command,
    )?;

    // vfat of partition type Linux data.
    step(
        &mut remote,
        "Change the ESP's partition type to Linux data",
        &format!(
            "d=$(readlink -f {esp_dev}); n=$(cat /sys/class/block/${{d##*/}}/partition); \
             sfdisk --part-type /dev/vda \"$n\" {LINUX_DATA} && partx -u /dev/vda; udevadm settle 2>/dev/null; \
             [ \"$(blkid -p -s PART_ENTRY_TYPE -o value \"$d\" | tr a-z A-Z)\" = {LINUX_DATA} ]"
        ),
        Budget::Command,
    )?;
    // Fail-before: without the install-level type check this plan passed.
    expect_refused(
        &mut remote,
        &prepared,
        h,
        "recsetup with a vfat /boot of partition type Linux data",
        &["is vfat on", "not an EFI system partition", recboot::ESP_TYPE_ANY_FLAG],
    )?;
    step(
        &mut remote,
        "recsetup plan --esp-type-any passes the vfat /boot of type Linux data",
        &prepared.recsetup(h, "plan", recboot::ESP_TYPE_ANY_FLAG)?,
        Budget::Stage,
    )?;
    step(
        &mut remote,
        "Configure and boot the installed system (recsetup --esp-type-any)",
        &prepared.recsetup(h, "apply", recboot::ESP_TYPE_ANY_FLAG)?,
        Budget::Setup,
    )?;
    prepared.finish(&mut remote, &mut vm)?;
    drop(vm);

    let mut vm = disk.boot().context("the install made with --esp-type-any did not boot")?;
    let console = vm.console()?;
    let serial = booted_serial(console)? + 1;
    let (served, serial) = served_build(h, &release.iso, &run_dir.join("served"), Some(serial), None)?;
    update(console, &served, serial, mode, Tools::Current).context("the update of the --esp-type-any install was refused")?;
    vm.shutdown_from_guest("reboot")?;
    drop(vm);

    let mut vm = disk.boot()?;
    let console = vm.console()?;
    ensure!(booted_serial(console)? == serial, "the update to serial {serial} did not boot");
    let command = "recboot refresh --json";
    let (code, out) = super::guest_shell::run(console, command, Budget::Stage)?;
    ensure!(code == 0, "`{command}` on the --esp-type-any ESP ended with {code}:\n{out}");
    let refreshed: Value = super::guest_shell::json(command, &out)?;
    ensure!(
        !refreshed["loader"].as_str().unwrap_or_default().starts_with("failed"),
        "`{command}` failed: {refreshed}"
    );
    let notes = refreshed["notes"].as_array().cloned().unwrap_or_default();
    ensure!(
        notes.iter().any(|n| n.as_str().is_some_and(|n| n.contains("some firmware does not start from it"))),
        "`{command}` did not warn about the ESP's partition type: {refreshed}"
    );
    vm.shutdown_from_guest("poweroff")?;
    Ok(format!(
        "/boot not mounted, on ext4 and vfat of type Linux data were refused; --esp-type-any installed, updated to serial {serial}, and recboot refresh only warned"
    ))
}
