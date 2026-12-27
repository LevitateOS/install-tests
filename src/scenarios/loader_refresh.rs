//! The loader refresh from a published 1.0 install (topic 12, Verification
//! 3-5), in the mode `--mode` names. Each installs the published 1.0 from its
//! ISO (systemd-boot at `EFI/systemd/`, no firmware entry of its own) and
//! updates it with the 1.0 tools to the newest local release build, served
//! through a signed channel on the host (serial 2 when the build says 1).
//!
//! - loader-refresh (3): the build's systemd-boot is newer than 1.0's (else
//!   skipped). Before the new root has started, the ESP's loader is 1.0's and
//!   no firmware entry names `EFI/<ID>/`. After it became the default: the
//!   build's loader in `EFI/<ID>/`, 1.0's as its `.previous`, the main and
//!   previous firmware entries first and in that order, `EFI/systemd/` gone,
//!   `EFI/BOOT/BOOTX64.EFI` the new loader. Then the older loader must not
//!   come back: on A/B by `recab boot-other --older` into the 1.0 root; on mutable
//!   (one root) by `recboot refresh` with 1.0's loader put into the root.
//! - loader-refresh-same-version (4): the served base carries 1.0's own
//!   systemd-boot. The loader is in `EFI/<ID>/`, every firmware entry names a
//!   file that exists, and with `EFI/BOOT/BOOTX64.EFI` deleted the VM still
//!   boots, through the firmware entry.
//! - loader-refresh-user-entry (5): before the update the scenario writes a
//!   hand-made `Boot0005` for `\EFI\systemd\systemd-bootx64.efi`, first in
//!   `BootOrder`. After the refresh `Boot0005` still names
//!   `\EFI\systemd\systemd-bootx64.efi` and that file is still on the ESP, one
//!   new entry names `\EFI\<ID>\systemd-bootx64.efi` and is first in
//!   `BootOrder`, and no entry on the ESP names a missing file.

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::path::Path;

use super::uefi::{
    Disk, EspFacts, FALLBACK, LEGACY_LOADER, ROOT_LOADER, Tools, base_loader, booted_serial, efi_path, esp,
    guest_boot_vars, guest_sha, guest_write_var, install_published, loader_rel, os_id_name, published_1_0,
    recab_status, recboot_status, served_build, update, wait_default, wait_refreshed,
};
use super::machine_state_update::read_build;
use super::{Harness, ScenarioId, Skipped};
use crate::budget::Budget;
use recboot::vars::GLOBAL_GUID;
use recpart::InstallMode;
use recqemu::shell_quote;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Variant {
    Newer,
    SameVersion,
    UserEntry,
}

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    refresh(h, iso, run_dir, Variant::Newer)
}

pub(super) fn run_same_version(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    refresh(h, iso, run_dir, Variant::SameVersion)
}

pub(super) fn run_user_entry(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    refresh(h, iso, run_dir, Variant::UserEntry)
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn refresh(h: &Harness, iso: &Path, run_dir: &Path, variant: Variant) -> Result<String> {
    let mode = h.install_mode;
    let scenario = match variant {
        Variant::Newer => ScenarioId::LoaderRefresh,
        Variant::SameVersion => ScenarioId::LoaderRefreshSameVersion,
        Variant::UserEntry => ScenarioId::LoaderRefreshUserEntry,
    };
    let id = h.variant.contract.identity.os_id.clone();
    let from = published_1_0(h)?;
    let old_loader = base_loader(&from.file("base")?, &run_dir.join("1.0-base"))?;
    let old_version = recboot::pe::loader_version(&old_loader)
        .with_context(|| format!("the published 1.0 base's {ROOT_LOADER} is not a systemd-boot"))?;
    let (build_dir, manifest) = read_build(h, iso)?;
    let new_loader = base_loader(&build_dir.join("base.tar.zst"), &run_dir.join("build-base"))?;
    let new_version = recboot::pe::loader_version(&new_loader)
        .with_context(|| format!("the release build's {ROOT_LOADER} is not a systemd-boot"))?;
    if variant == Variant::Newer
        && recboot::pe::compare_versions(&new_version, &old_version) != std::cmp::Ordering::Greater
    {
        return Err(Skipped(format!(
            "the release build's systemd-boot {new_version} is not newer than the published 1.0's {old_version}; build a release with a newer systemd"
        ))
        .into());
    }
    let build_serial = manifest["serial"].as_u64().context("the release build's release.json has no serial")?;
    let serial = build_serial.max(2);
    let replace = (variant == Variant::SameVersion).then_some(old_loader.as_slice());
    let served_loader = if replace.is_some() { &old_loader } else { &new_loader };
    let (release, serial) = served_build(
        h,
        iso,
        &run_dir.join("served"),
        (serial != build_serial).then_some(serial),
        replace,
    )?;

    let mut disk = install_published(h, scenario, &from, mode, &run_dir.join("disk"))?;
    let mut vm = disk.boot()?;
    let console = vm.console()?;
    let (_, name) = os_id_name(console, "/")?;
    let legacy = format!("{}/{LEGACY_LOADER}", esp());
    let loader = format!("{}/{}", esp(), loader_rel(&id));
    let fallback = format!("{}/{FALLBACK}", esp());
    let legacy_sha = guest_sha(console, &legacy)?;
    ensure!(!legacy_sha.is_empty(), "the 1.0 install has no {legacy}: it is not the 1.0 layout this scenario updates");
    let facts = EspFacts::read(console, esp())?;
    if variant == Variant::UserEntry {
        let option = facts.load_option(LEGACY_LOADER, "Hand-made entry")?;
        guest_write_var(console, "Boot0005", GLOBAL_GUID, &option)?;
        let vars = guest_boot_vars(console)?;
        let mut order = vec![5u16];
        order.extend(vars.order.iter().copied().filter(|n| *n != 5));
        let bytes: Vec<u8> = order.iter().flat_map(|n| n.to_le_bytes()).collect();
        guest_write_var(console, "BootOrder", GLOBAL_GUID, &bytes)?;
        let vars = guest_boot_vars(console)?;
        ensure!(vars.order.first() == Some(&5), "could not put the hand-made Boot0005 first:\n{}", vars.describe());
    }

    update(console, &release, serial, mode, Tools::Release10)?;
    // Before the new root has started nothing on the ESP or in the firmware
    // changes: the refresh waits for a proven boot.
    ensure!(guest_sha(console, &legacy)? == legacy_sha, "the update changed {legacy} before the new root started");
    ensure!(guest_sha(console, &loader)?.is_empty(), "the update put {loader} on the ESP before the new root started");
    let vars = guest_boot_vars(console)?;
    let early = vars.naming(&facts.partuuid, &efi_path(&loader_rel(&id)));
    ensure!(early.is_empty(), "a firmware entry names {} before the new root started:\n{}", loader_rel(&id), vars.describe());
    vm.shutdown_from_guest("reboot")?;
    drop(vm);

    let mut vm = disk.boot()?;
    let console = vm.console()?;
    ensure!(booted_serial(console)? == serial, "the update to serial {serial} did not boot");
    if mode == InstallMode::Ab {
        wait_default(console)?;
    }
    wait_refreshed(console, &id)?;
    let main_file = efi_path(&loader_rel(&id));
    let previous_file = format!("{main_file}.previous");
    let loader_sha = guest_sha(console, &loader)?;
    // Fail-before (4): with the "strictly newer" rule alone, a same-version
    // root loader never reaches EFI/<ID>/ and this is empty.
    ensure!(
        loader_sha == sha(served_loader),
        "{loader} is not the new root's systemd-boot (SHA-256 {loader_sha})"
    );

    let summary = match variant {
        Variant::Newer => {
            ensure!(
                guest_sha(console, &format!("{loader}.previous"))? == legacy_sha,
                "{loader}.previous is not the 1.0 loader"
            );
            ensure!(guest_sha(console, &fallback)? == loader_sha, "{fallback} is not the new loader");
            console_ok(console, &format!("test ! -e {}/EFI/systemd", esp())).context("EFI/systemd/ is still on the ESP")?;
            let vars = guest_boot_vars(console)?;
            let main = single(&vars, &facts.partuuid, &main_file)?;
            let previous = single(&vars, &facts.partuuid, &previous_file)?;
            let order = vars.order_without_firmware();
            ensure!(
                order.starts_with(&[main, previous]),
                "the main and previous loader entries are not first and in order ({order:04X?}):\n{}",
                vars.describe()
            );
            ensure!(vars.decoded(main).is_some_and(|o| o.description == name), "the main entry is not described '{name}'");
            not_downgraded(&mut disk, vm, mode, &loader, &loader_sha, &old_loader)?;
            format!("systemd-boot {old_version} -> {new_version} moved into EFI/{id}/ with its .previous and two entries; no downgrade")
        }
        Variant::SameVersion => {
            entries_name_files(console)?;
            ensure!(guest_sha(console, &format!("{loader}.previous"))? == legacy_sha, "{loader}.previous is not the 1.0 loader");
            let vars = guest_boot_vars(console)?;
            let main = single(&vars, &facts.partuuid, &main_file)?;
            console_ok(console, &format!("rm -f {} && sync", shell_quote(&fallback)))?;
            vm.shutdown_from_guest("reboot")?;
            drop(vm);
            let mut vm = disk.boot().context("with EFI/BOOT/BOOTX64.EFI deleted the system did not boot from its firmware entry")?;
            let console = vm.console()?;
            let vars = guest_boot_vars(console)?;
            ensure!(vars.current == Some(main), "the system did not start through Boot{main:04X}:\n{}", vars.describe());
            vm.shutdown_from_guest("poweroff")?;
            format!("the same systemd-boot {old_version} moved into EFI/{id}/; booted through Boot{main:04X} without a fallback")
        }
        Variant::UserEntry => {
            let vars = guest_boot_vars(console)?;
            let five = vars.decoded(5).context("the hand-made Boot0005 is gone")?;
            let legacy_file = efi_path(LEGACY_LOADER);
            ensure!(
                five.file.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(&legacy_file)),
                "Boot0005 names {:?}, not {legacy_file}:\n{}",
                five.file,
                vars.describe()
            );
            ensure!(guest_sha(console, &legacy)? == legacy_sha, "the refresh changed or removed {legacy}");
            let main = single(&vars, &facts.partuuid, &main_file)?;
            ensure!(
                vars.order_without_firmware().first() == Some(&main),
                "the new entry Boot{main:04X} is not first in BootOrder:\n{}",
                vars.describe()
            );
            entries_name_files(console)?;
            vm.shutdown_from_guest("poweroff")?;
            format!("the hand-made Boot0005 and its loader are unchanged; Boot{main:04X} names {main_file} and is first")
        }
    };
    Ok(format!("{mode}: {summary}"))
}

fn console_ok(console: &mut crate::qemu::Console, command: &str) -> Result<String> {
    super::guest_shell::ok(console, command, Budget::Command)
}

/// The one entry on `partuuid` naming `file`.
fn single(vars: &super::uefi::BootVars, partuuid: &str, file: &str) -> Result<u16> {
    match vars.naming(partuuid, file).as_slice() {
        [n] => Ok(*n),
        found => bail!("{} firmware entries name {file} (one expected):\n{}", found.len(), vars.describe()),
    }
}

/// Every firmware entry on the ESP names a file that exists.
fn entries_name_files(console: &mut crate::qemu::Console) -> Result<()> {
    let status = recboot_status(console)?;
    let entries = status["firmware_entries"].as_array().context("recboot status lists no firmware_entries")?;
    ensure!(!entries.is_empty(), "recboot status lists no firmware entry for this ESP: {status}");
    for entry in entries {
        ensure!(entry["file_exists"] == true, "a firmware entry names a missing file: {entry}");
    }
    let facts = EspFacts::read(console, esp())?;
    let vars = guest_boot_vars(console)?;
    for (number, option) in vars.with_files() {
        if option.partuuid.as_deref() != Some(facts.partuuid.as_str()) {
            continue;
        }
        let file = option.file.unwrap_or_default();
        let path = format!("{}/{}", esp(), file.trim_start_matches('\\').replace('\\', "/"));
        console_ok(console, &format!("test -f {}", shell_quote(&path)))
            .with_context(|| format!("Boot{number:04X} names {file}, which is not on the ESP:\n{}", vars.describe()))?;
    }
    Ok(())
}

/// The older loader does not come back.
fn not_downgraded(
    disk: &mut Disk<'_>,
    mut vm: crate::qemu::session::Vm,
    mode: InstallMode,
    loader: &str,
    loader_sha: &str,
    old_loader: &[u8],
) -> Result<()> {
    match mode {
        InstallMode::Ab => {
            let console = vm.console()?;
            let other = recab_status(console)?["other"].clone();
            // The 1.0 root lacks what the update brought, so it is asked for.
            console_ok(console, "recab boot-other --older")?;
            vm.shutdown_from_guest("reboot")?;
            drop(vm);
            let mut vm = disk.boot()?;
            let console = vm.console()?;
            let now = recab_status(console)?;
            ensure!(now["booted"] == other, "recab boot-other did not start the 1.0 root {other}: {now}");
            ensure!(booted_serial(console)? == 1, "the other root is not the 1.0 root");
            ensure!(guest_sha(console, loader)? == loader_sha, "booting the 1.0 root downgraded {loader}");
            vm.shutdown_from_guest("poweroff")
        }
        InstallMode::Mutable => {
            let console = vm.console()?;
            let staged = "/root/scenario-1.0-loader.efi";
            console_ok(
                console,
                &format!("cp /{ROOT_LOADER} /root/scenario-root-loader.efi && printf '%s' {} | base64 -d > {staged}", shell_quote(&base64_of(old_loader))),
            )?;
            console_ok(console, &format!("cp {staged} /{ROOT_LOADER}"))?;
            let command = "recboot refresh --json";
            let out = super::guest_shell::json(command, &console_ok(console, command)?)?;
            console_ok(console, &format!("cp /root/scenario-root-loader.efi /{ROOT_LOADER}"))?;
            ensure!(out["loader"] == "current", "recboot refresh with the 1.0 loader in the root did not keep the newer one: {out}");
            ensure!(guest_sha(console, loader)? == loader_sha, "recboot refresh downgraded {loader}");
            vm.shutdown_from_guest("poweroff")
        }
    }
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}
