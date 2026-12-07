//! firmware-entry-prepopulated (topic 12, Verification 1): the VM's OVMF VARS
//! is the host's template pre-filled with a foreign `Boot0000`, first in
//! `BootOrder`, for a small EFI program on a second disk's ESP that powers
//! the VM off. Install from the test-install-base ISO, then boot the disk.
//!
//! Pass: the installed system reaches its login; our `Boot####` is first in
//! `BootOrder` (among the entries the firmware did not make itself),
//! `Boot0000` is still there, byte-identical and second; and our entry, read
//! back from the VARS file on the host with `virt-fw-vars`, is the load
//! option recboot encodes for this ESP (device path, file, description = the
//! os-release NAME).
//!
//! OVMF puts the entries of the disk libvirt gives `<boot order>` (vda) in
//! front of the others at every boot (QEMU's fw_cfg `bootorder`), so the
//! foreign entry on vdb never runs first in this domain whatever the install
//! wrote: the order check below reads the variables the install wrote, which
//! is where the gap shows.

use anyhow::{Context, Result, ensure};
use recboot::vars::GLOBAL_GUID;
use std::path::Path;

use super::uefi::{
    Disk, EspFacts, FwVar, efi_path, esp, foreign_esp_disk, guest_boot_vars, loader_rel, os_id_name, prepare, step,
    vars_file_boot_vars, write_vars_file,
};
use super::{Harness, ScenarioId};
use crate::budget::Budget;
use recpart::InstallMode;

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let mode = h.install_mode;
    let foreign_disk = run_dir.join("foreign-esp.img");
    let foreign = foreign_esp_disk(&foreign_disk, run_dir)?;
    let foreign_option = foreign.load_option("EFI/foreign/poweroff.efi", "Foreign system")?;
    let mut disk = Disk::new(
        h,
        ScenarioId::FirmwareEntryPrepopulated,
        run_dir,
        match mode {
            InstallMode::Ab => "48G",
            InstallMode::Mutable => "20G",
        },
        vec![foreign_disk],
    )?;
    eprintln!("    -> Pre-fill the UEFI variables: Boot0000 = the foreign poweroff program, first in BootOrder");
    write_vars_file(
        &disk.vars,
        &[
            FwVar { name: "Boot0000".into(), guid: GLOBAL_GUID.into(), attr: 7, data: foreign_option.clone() },
            FwVar { name: "BootOrder".into(), guid: GLOBAL_GUID.into(), attr: 7, data: 0u16.to_le_bytes().to_vec() },
        ],
        run_dir,
    )?;
    let filled = vars_file_boot_vars(&disk.vars, run_dir)?;
    ensure!(
        filled.entries.get(&0) == Some(&foreign_option) && filled.order.first() == Some(&0),
        "virt-fw-vars did not write the foreign Boot0000 first:\n{}",
        filled.describe()
    );

    let (mut vm, mut remote) = disk.live(iso)?;
    let prepared = prepare(&mut remote, mode)?;
    step(
        &mut remote,
        "Configure and boot the installed system (recsetup)",
        &prepared.recsetup(h, "apply", "")?,
        Budget::Setup,
    )?;
    prepared.finish(&mut remote, &mut vm)?;
    drop(vm);

    let mut vm = disk.boot().context(
        "the installed system did not reach its login prompt; if the VM powered off, the firmware ran the foreign Boot0000",
    )?;
    let console = vm.console()?;
    let facts = EspFacts::read(console, esp())?;
    let (id, name) = os_id_name(console, "/")?;
    let in_guest = guest_boot_vars(console)?;
    vm.shutdown_from_guest("poweroff")?;
    drop(vm);

    let vars = vars_file_boot_vars(&disk.vars, run_dir)?;
    let file = efi_path(&loader_rel(&id));
    let ours = vars.naming(&facts.partuuid, &file);
    ensure!(
        ours.len() == 1,
        "the VARS file holds {} entries for {file} on the ESP {} (one expected):\n{}",
        ours.len(),
        facts.partuuid,
        vars.describe()
    );
    let number = ours[0];
    let wanted = facts.load_option(&loader_rel(&id), &name)?;
    let written = vars.entries.get(&number).context("the entry vanished")?;
    let decoded = vars.decoded(number).context("our entry is not a load option")?;
    ensure!(
        decoded.description == name,
        "Boot{number:04X} is described '{}', not the os-release NAME '{name}'",
        decoded.description
    );
    ensure!(
        *written == wanted,
        "Boot{number:04X} is not the load option for this ESP (partition {} at {}+{}, {}):\nwritten {:?}\nwanted  {:?}",
        facts.number,
        facts.start,
        facts.size,
        facts.partuuid,
        decoded,
        recboot::firmware::decode(&wanted)
    );
    ensure!(
        vars.entries.get(&0) == Some(&foreign_option),
        "the foreign Boot0000 was removed or changed:\n{}",
        vars.describe()
    );
    // Fail-before: without the entry rule (ours first, foreign entries kept
    // after it) our entry is missing or behind Boot0000 here.
    let order = vars.order_without_firmware();
    ensure!(
        order.first() == Some(&number) && order.get(1) == Some(&0),
        "BootOrder (without the firmware's own entries) is {:04X?}; Boot{number:04X} first and Boot0000 second expected:\n{}",
        order,
        vars.describe()
    );
    ensure!(
        in_guest.entries.get(&number) == Some(written),
        "the guest's efivarfs and the VARS file disagree on Boot{number:04X}"
    );
    Ok(format!(
        "{mode} install booted past a foreign first entry; Boot{number:04X} '{name}' {file} on {} is first, Boot0000 kept second",
        facts.partuuid
    ))
}
