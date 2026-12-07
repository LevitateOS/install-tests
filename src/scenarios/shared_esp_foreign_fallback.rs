//! shared-esp-foreign-fallback (topic 12, Verification 2), two installs from
//! the test-install-base ISO:
//!
//! 1. Before recsetup the ESP gets `EFI/BOOT/BOOTX64.EFI` = a marker file and
//!    an `EFI/other/` directory, as another system leaves them. Pass: the
//!    marker is byte-identical after the install and after the first boot,
//!    `EFI/other/` is kept, and the system boots through its own firmware
//!    entry (`BootCurrent`).
//! 2. The same ESP, with efivarfs remounted read-only before `recab init`:
//!    recsetup is refused with the text of section 3 (nothing would start
//!    the system). The run again with `--take-fallback` moves the marker to
//!    `EFI/BOOT/BOOTX64.EFI.<ID>-saved`, puts the loader there, and the
//!    system boots from the fallback.

use anyhow::{Context, Result, ensure};
use recqemu::shell_quote;
use recshuttle::Remote;
use std::path::Path;

use super::uefi::{
    Disk, EspFacts, FALLBACK, EFIVARS, Prepared, efi_path, esp, guest_boot_vars, guest_sha, loader_rel, prepare,
    refused, step,
};
use super::{Harness, ScenarioId};
use crate::budget::Budget;
use recpart::InstallMode;

const MARKER: &str = "not a boot loader: the fallback of another system on this ESP\n";

/// Put the other system's files on the target's ESP; the marker's SHA-256.
fn plant(remote: &mut Remote, prepared: &Prepared) -> Result<String> {
    let boot = format!("{}/boot", prepared.target);
    step(
        remote,
        "Put another system's fallback and EFI/other/ on the ESP",
        &format!(
            "mkdir -p {b}/EFI/BOOT {b}/EFI/other && printf '%s' {m} > {b}/{FALLBACK} && printf 'other\\n' > {b}/EFI/other/grubx64.efi && sync",
            b = shell_quote(&boot),
            m = shell_quote(MARKER)
        ),
        Budget::Command,
    )?;
    sha(remote, &format!("{boot}/{FALLBACK}"))
}

fn sha(remote: &mut Remote, path: &str) -> Result<String> {
    let p = shell_quote(path);
    Ok(step(remote, &format!("SHA-256 of {path}"), &format!("if [ -f {p} ]; then sha256sum {p} | cut -d' ' -f1; fi"), Budget::Command)?
        .trim()
        .to_owned())
}

fn size(mode: InstallMode) -> &'static str {
    match mode {
        InstallMode::Ab => "48G",
        InstallMode::Mutable => "20G",
    }
}

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let mode = h.install_mode;
    let scenario = ScenarioId::SharedEspForeignFallback;
    let id = h.variant.contract.identity.os_id.clone();

    // 1. Install beside the foreign fallback.
    let mut disk = Disk::new(h, scenario, &run_dir.join("keep"), size(mode), Vec::new())?;
    let (mut vm, mut remote) = disk.live(iso)?;
    let prepared = prepare(&mut remote, mode)?;
    let marker = plant(&mut remote, &prepared)?;
    let out = step(
        &mut remote,
        "Configure and boot the installed system (recsetup)",
        &format!("{} 2>&1", prepared.recsetup(h, "apply", "")?),
        Budget::Setup,
    )?;
    let boot = format!("{}/boot", prepared.target);
    // Fail-before: recab 1.0 wrote its loader over EFI/BOOT/BOOTX64.EFI.
    let after = sha(&mut remote, &format!("{boot}/{FALLBACK}"))?;
    ensure!(
        after == marker,
        "the install replaced the other system's {FALLBACK} (SHA-256 {marker} before, {after} after); recsetup printed:\n{out}"
    );
    step(&mut remote, "EFI/other/ is kept", &format!("test -f {}/EFI/other/grubx64.efi", shell_quote(&boot)), Budget::Command)?;
    prepared.finish(&mut remote, &mut vm)?;
    drop(vm);

    let mut vm = disk.boot().context("the install beside a foreign fallback did not boot")?;
    let console = vm.console()?;
    ensure!(
        guest_sha(console, &format!("{}/{FALLBACK}", esp()))? == marker,
        "the first boot replaced the other system's {FALLBACK}"
    );
    let facts = EspFacts::read(console, esp())?;
    let vars = guest_boot_vars(console)?;
    let ours = vars.naming(&facts.partuuid, &efi_path(&loader_rel(&id)));
    ensure!(ours.len() == 1, "no single firmware entry names {} on this ESP:\n{}", loader_rel(&id), vars.describe());
    ensure!(
        vars.current == Some(ours[0]),
        "the system did not start through its entry Boot{:04X}:\n{}",
        ours[0],
        vars.describe()
    );
    vm.shutdown_from_guest("poweroff")?;
    drop(vm);

    // 2. The same with the firmware variables unwritable.
    let mut disk = Disk::new(h, scenario, &run_dir.join("take-fallback"), size(mode), Vec::new())?;
    let (mut vm, mut remote) = disk.live(iso)?;
    let prepared = prepare(&mut remote, mode)?;
    let marker = plant(&mut remote, &prepared)?;
    step(
        &mut remote,
        "Make the firmware variables unwritable (efivarfs read-only)",
        &format!("mount -o remount,ro {EFIVARS} && ! touch {EFIVARS}/scenario-probe 2>/dev/null"),
        Budget::Command,
    )?;
    let text = refused(&mut remote, "recsetup is refused: no entry can be written and the fallback is not ours", &prepared.recsetup(h, "apply", "")?)?;
    // Fail-before: the install went on and left a system nothing starts.
    for wanted in [
        "the firmware entry cannot be written (",
        &format!("and {FALLBACK} belongs to another system, so nothing would start"),
        "--take-fallback",
    ] {
        ensure!(text.contains(wanted), "recsetup's refusal lacks '{wanted}':\n{text}");
    }
    let boot = format!("{}/boot", prepared.target);
    ensure!(
        sha(&mut remote, &format!("{boot}/{FALLBACK}"))? == marker,
        "the refused recsetup changed {FALLBACK}"
    );
    step(
        &mut remote,
        "recsetup --take-fallback moves the other system's fallback aside",
        &prepared.recsetup(h, "apply", recboot::TAKE_FALLBACK_FLAG)?,
        Budget::Setup,
    )?;
    let saved = format!("{boot}/{FALLBACK}.{id}-saved");
    ensure!(
        sha(&mut remote, &saved)? == marker,
        "--take-fallback did not keep the other system's fallback as {saved}"
    );
    let loader = sha(&mut remote, &format!("{boot}/{}", loader_rel(&id)))?;
    let fallback = sha(&mut remote, &format!("{boot}/{FALLBACK}"))?;
    ensure!(
        !loader.is_empty() && fallback == loader,
        "after --take-fallback {FALLBACK} is not this system's loader {}",
        loader_rel(&id)
    );
    prepared.finish(&mut remote, &mut vm)?;
    drop(vm);
    let mut vm = disk.boot().context("the install that took the fallback did not boot from it")?;
    vm.shutdown_from_guest("poweroff")?;

    Ok(format!(
        "{mode}: the foreign {FALLBACK} stayed byte-identical and the system started through its own entry; with efivarfs read-only recsetup refused, and --take-fallback kept it as {FALLBACK}.{id}-saved and booted"
    ))
}
