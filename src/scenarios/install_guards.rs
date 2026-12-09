//! install-guards: the installer's guards against erasing the wrong partition
//! and against a boot step over an unfinished configuration
//! (`docs/production-readiness-designs/16-installer-flow-safety.md`).
//!
//! The live medium boots with two disks: `vda`, the install disk, and `vdb`,
//! which the scenario gives a partition of the Windows data type (NTFS when
//! the live system has `mkfs.ntfs`, else a written pattern) and an ext4
//! partition holding a known file.
//!
//! 1. recpart lays out an A/B install on `vda`; recstrap and recfstab fill it.
//! 2. A boot request naming either `vdb` partition as root B is refused with
//!    recpart's root B check (the refusal names the real root B), and both
//!    partitions are byte-identical afterwards. Fail-before: run the scenario
//!    on the 1.0 medium (`--flavour desktop --release-run <the 1.0 release
//!    run>`): its recab formats the first partition, and this step fails.
//! 3. `recpart list-disks --json` lists no loop device and marks the disk
//!    behind the live medium, when it lists it; `--all` lists the loops.
//! 4. A configuration apply is killed once its time-zone step finished; the
//!    boot request is then refused as unfinished, before anything runs.
//! 5. The configuration runs again with another hostname: it replaces the
//!    earlier request, with the warning that says so.
//! 6. The boot request with recpart's root B passes; `vdb` is still unchanged.
//! 7. The installed disk boots and has the second hostname.

use anyhow::{bail, ensure, Context, Result};
use distro_contract::profile::Flavour;
use recinit::live::{INITRAMFS_INSTALLED_ISO_PATH, KERNEL_ISO_PATH, LIVE_MEDIA_DIR};
use recpart::types::{ApplyResult, DiskListResult, CONFIRM_TOKEN};
use recqemu::{shell_quote, Guest, Outcome};
use recshuttle::Remote;
use std::path::Path;

use super::install::{SERIAL_CONSOLE, VGA_CONSOLE};
use super::{verify_live_boot_ssh_login, Harness, ScenarioId};
use crate::budget::Budget;
use crate::channel::Channel;
use crate::expect;
use crate::qemu::session::{self, Ssh, Vars, VmSpec};
use crate::qemu::serial::wait_installed_boot_as;
use crate::qemu::{login, wait_live_boot};

/// The run's disks and UEFI variables, in its run directory.
const DISK_FILENAME: &str = "disk.qcow2";
const SECOND_DISK_FILENAME: &str = "second-disk.qcow2";
const VARS_FILENAME: &str = "ovmf-vars.fd";
/// The second disk as the live system names it (the first extra disk).
const SECOND_DISK: &str = "/dev/vdb";
/// GPT type GUIDs of the second disk's partitions.
const WINDOWS_DATA_TYPE: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const LINUX_TYPE: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
/// The file the ext4 partition holds.
const KEPT_FILE: &str = "kept-by-install-guards.txt";
/// The hostnames of the interrupted and of the finished configuration.
const FIRST_HOSTNAME: &str = "guards-one";
const SECOND_HOSTNAME: &str = "guards-two";
/// What recsetup prints for each refusal and for the replace.
const NOT_ROOT_B: &str = "is not root B of this install";
const UNFINISHED: &str = "did not finish";
const REPLACED: &str = "the earlier, unfinished request was replaced";

pub(super) fn run(h: &Harness, iso: &Path, flavour: Flavour, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let disk = run_dir.join(DISK_FILENAME);
    let second = run_dir.join(SECOND_DISK_FILENAME);
    let vars = run_dir.join(VARS_FILENAME);
    let desktop = flavour == Flavour::Desktop;
    recqemu::create_disk(&disk, if desktop { "96G" } else { "48G" })?;
    recqemu::create_disk(&second, "4G")?;

    let injection = h.live_injection(&[])?;
    let extra = [second.as_path()];
    let mut vm = session::spawn(VmSpec {
        iso: Some(iso),
        flavour,
        disk: Some(&disk),
        extra_disks: &extra,
        vars: Vars::FreshAt(&vars),
        ssh: Ssh::Free,
        injection: Some(&injection),
        ..VmSpec::new(variant, ScenarioId::InstallGuards)
    })?;
    let mut remote = h.remote(vm.ssh_port()?)?;
    wait_live_boot(vm.console()?, variant)?;
    verify_live_boot_ssh_login(h, &mut vm, &mut remote)?;
    let r = &mut remote;

    // The second disk: a Windows-type partition and an ext4 one with a file.
    let windows = format!("{SECOND_DISK}1");
    let linux = format!("{SECOND_DISK}2");
    let windows_fs = step(
        r,
        "Give the second disk a Windows-type and an ext4 partition",
        &format!(
            "set -e; printf 'label: gpt\\nsize=1GiB, type={WINDOWS_DATA_TYPE}\\nsize=1GiB, type={LINUX_TYPE}\\n' | sfdisk -q {SECOND_DISK}; \
             udevadm settle; \
             if command -v mkfs.ntfs >/dev/null 2>&1; then mkfs.ntfs -Q -F -L windows {windows} >/dev/null; echo ntfs; \
             else yes install-guards | head -c 16777216 | dd of={windows} bs=1M conv=fsync status=none; echo pattern; fi; \
             mkfs.ext4 -F -q -L old-linux {linux}; mkdir -p /tmp/guards-ext4; mount {linux} /tmp/guards-ext4; \
             echo 'this file must survive the install' > /tmp/guards-ext4/{KEPT_FILE}; umount /tmp/guards-ext4; sync"
        ),
        Budget::Stage,
    )?;
    let windows_fs = windows_fs.trim().to_string();
    let checksum_cmd = format!("sha256sum {windows} {linux}");
    let before = step(
        r,
        "Checksum the second disk's partitions",
        &checksum_cmd,
        Budget::Stage,
    )?;

    // An A/B install on the first disk.
    let applied: ApplyResult = serde_json::from_str(&step(
        r,
        "Partition, format and mount the first disk (recpart)",
        &format!("recpart apply --disk /dev/vda --mode ab --confirm {CONFIRM_TOKEN} --json"),
        Budget::Stage,
    )?)
    .context("parsing recpart apply JSON")?;
    let target = applied.handoff.install_target.clone();
    let t = shell_quote(&target);
    let slots = &applied.handoff.mode_context;
    let slot_a = slots
        .slot_a_device
        .clone()
        .context("recpart reported no root A device")?;
    let slot_b = slots
        .slot_b_device
        .clone()
        .context("recpart reported no root B device")?;
    step(
        r,
        "Extract rootfs (recstrap)",
        &format!("recstrap --force {t}"),
        Budget::Stage,
    )?;
    step(
        r,
        "Generate fstab (recfstab)",
        &format!(
            "recfstab {t} >> {}",
            shell_quote(&format!("{target}/etc/fstab"))
        ),
        Budget::Stage,
    )?;

    let boot_request = |slot_b: &str| {
        format!(
            "recsetup apply --root {t} --boot ab --slot-a {} --slot-b {} --kernel {} --initrd {} --options {}",
            shell_quote(&slot_a),
            shell_quote(slot_b),
            shell_quote(&format!("{LIVE_MEDIA_DIR}/{KERNEL_ISO_PATH}")),
            shell_quote(&format!("{LIVE_MEDIA_DIR}/{INITRAMFS_INSTALLED_ISO_PATH}")),
            shell_quote(&format!("{VGA_CONSOLE} {SERIAL_CONSOLE}")),
        )
    };

    // Root B on the second disk: refused, and nothing on it changes.
    for (what, partition) in [
        (windows_fs.as_str(), &windows),
        ("ext4 with a file", &linux),
    ] {
        let out = refused(
            r,
            &format!("A boot request with root B on {partition} ({what}) is refused"),
            &boot_request(partition),
        )?;
        ensure!(
            out.contains(NOT_ROOT_B) && out.contains(slot_b.as_str()),
            "recsetup refused root B {partition}, but not with the root B check naming recpart's root B {slot_b}:\n{out}"
        );
    }
    let after = step(
        r,
        "Checksum the second disk's partitions again",
        &checksum_cmd,
        Budget::Stage,
    )?;
    ensure!(
        before == after,
        "a refused boot request changed the second disk's partitions:\nbefore:\n{before}\nafter:\n{after}"
    );

    // list-disks: no loop device; the medium's disk marked when listed; --all lists loops.
    let disks: DiskListResult = serde_json::from_str(&step(
        r,
        "List disks (recpart)",
        "recpart list-disks --json",
        Budget::Command,
    )?)
    .context("parsing recpart list-disks JSON")?;
    let medium = step(
        r,
        "Find the disk behind the live medium",
        &format!(
            "src=$(findmnt -no SOURCE {m}); pk=$(lsblk -ndo PKNAME \"$src\" 2>/dev/null | head -n1); echo \"${{pk:-${{src##*/}}}}\"",
            m = shell_quote(LIVE_MEDIA_DIR)
        ),
        Budget::Command,
    )?;
    let medium = medium.trim();
    for d in &disks.disks {
        let path = d.target.path.display().to_string();
        ensure!(
            !path.starts_with("/dev/loop"),
            "recpart list-disks lists the loop device {path} without --all"
        );
        let is_medium = d
            .target
            .path
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == medium);
        ensure!(
            d.install_medium == is_medium,
            "recpart list-disks marks {path} as the installer medium: {}, but the live medium is on {medium}",
            d.install_medium
        );
    }
    let loops = step(
        r,
        "List the live system's loop devices",
        "losetup -n -O NAME",
        Budget::Command,
    )?;
    if let Some(first) = loops.split_whitespace().next() {
        let all: DiskListResult = serde_json::from_str(&step(
            r,
            "List every disk (recpart --all)",
            "recpart list-disks --all --json",
            Budget::Command,
        )?)
        .context("parsing recpart list-disks --all JSON")?;
        ensure!(
            all.disks.iter().any(|d| d.target.path == Path::new(first)),
            "recpart list-disks --all does not list the loop device {first}"
        );
    }

    // The desktop medium's software step fetches the release's parts from a channel.
    let mut env = String::new();
    let channel = if desktop {
        let gateway = step(
            r,
            "Find the host address the live session reaches (its default gateway)",
            "ip -4 route show default | awk '{print $3; exit}'",
            Budget::Command,
        )?;
        let release_dir = crate::preflight::update_release_dir(iso, &h.variant)?;
        let started = Channel::start(&release_dir, &gateway)?;
        step(
            r,
            "Trust the run's throwaway release key",
            &started.guest_setup(),
            Budget::Command,
        )?;
        env = format!("{} ", started.guest_env());
        Some(started)
    } else {
        None
    };
    let password = expect::root_password(variant);
    let configure = |hostname: &str| {
        format!(
            "{env}recsetup apply --root {t} --timezone UTC --hostname {hostname} --root-password --passwords-stdin --machine-id"
        )
    };

    // A configuration killed after its time-zone step.
    let progress = shell_quote(&format!("{target}/var/lib/recsetup/apply.json"));
    step(
        r,
        "Kill a configuration apply after its time-zone step",
        &format!(
            "printf '%s\\n' {pw} > /tmp/guards-pw; \
             setsid env {cmd} < /tmp/guards-pw > /tmp/guards-config.log 2>&1 & pid=$!; \
             while kill -0 $pid 2>/dev/null; do \
               if grep -Eq \"timezone '?UTC\" {progress} 2>/dev/null; then kill -KILL -- -$pid; break; fi; \
               sleep 0.05 2>/dev/null || :; \
             done; wait $pid 2>/dev/null; rm -f /tmp/guards-pw; \
             if ! grep -Eq \"timezone '?UTC\" {progress} 2>/dev/null; then \
               echo 'recsetup ended before it finished its time-zone step:'; cat /tmp/guards-config.log; exit 1; fi; \
             if grep -Eq '\"finished\": *true' {progress}; then \
               echo 'recsetup finished the whole configuration before it was killed'; exit 1; fi",
            pw = shell_quote(&format!("root:{password}")),
            cmd = configure(FIRST_HOSTNAME),
        ),
        Budget::Setup,
    )?;

    // The boot request over it: refused before anything runs.
    let out = refused(
        r,
        "The boot request over the unfinished configuration is refused",
        &boot_request(&slot_b),
    )?;
    ensure!(
        out.contains(UNFINISHED),
        "recsetup refused the boot request, but not as unfinished:\n{out}"
    );
    let record = shell_quote(&format!("{target}{}", recab::installation_file()));
    step(
        r,
        "The refused boot request left no recab record",
        &format!("test ! -e {record}"),
        Budget::Command,
    )?;

    // The configuration again with another hostname: replaced, with the warning.
    let out = step(
        r,
        "Configure again with another hostname",
        &format!(
            "printf '%s\\n' {} | {} 2>&1",
            shell_quote(&format!("root:{password}")),
            configure(SECOND_HOSTNAME)
        ),
        Budget::Setup,
    )?;
    ensure!(
        out.contains(REPLACED),
        "the second configuration ran without the replace warning:\n{out}"
    );
    drop(channel);

    // The boot step with recpart's root B.
    step(
        r,
        "Install the boot loader with the real root B",
        &boot_request(&slot_b),
        Budget::Setup,
    )?;
    let last = step(
        r,
        "Checksum the second disk's partitions at the end",
        &checksum_cmd,
        Budget::Stage,
    )?;
    ensure!(
        before == last,
        "the install changed the second disk's partitions:\nbefore:\n{before}\nafter:\n{last}"
    );
    step(
        r,
        "Flush installed filesystem writes",
        "sync",
        Budget::Stage,
    )?;
    step(
        r,
        "Unmount the install target",
        &format!("umount -R {t}"),
        Budget::Command,
    )?;
    vm.shutdown_from_guest("poweroff")?;
    drop(vm);

    // The installed system boots and has the second hostname.
    let mut vm = session::spawn(VmSpec {
        flavour,
        disk: Some(&disk),
        extra_disks: &extra,
        vars: Vars::Existing(&vars),
        ..VmSpec::new(variant, ScenarioId::InstallGuards)
    })?;
    let console = vm.console()?;
    wait_installed_boot_as(console, variant, SECOND_HOSTNAME)?;
    login(console, "root", password)?;
    let hostname = match console.exec("cat /etc/hostname", Budget::Command.get())? {
        Outcome::Exited {
            code: 0, output, ..
        } => output.trim().to_string(),
        other => bail!(
            "reading the installed system's hostname: {}: {}",
            other.describe(),
            other.output()
        ),
    };
    ensure!(
        hostname == SECOND_HOSTNAME,
        "the installed system's hostname is '{hostname}', not '{SECOND_HOSTNAME}' from the configuration that replaced the interrupted one"
    );
    Ok(format!(
        "root B on another disk refused twice ({windows_fs}, ext4), both partitions unchanged; \
         list-disks without loops; the boot request over a killed configuration refused; \
         the re-run with another hostname replaced it; the installed system boots as {hostname}"
    ))
}

/// Run a step that must succeed, and return its output.
fn step(remote: &mut Remote, what: &str, command: &str, budget: Budget) -> Result<String> {
    eprintln!("    -> {what}");
    remote.run(what, command, budget.get())
}

/// Run a step that must fail, and return everything it printed.
fn refused(remote: &mut Remote, what: &str, command: &str) -> Result<String> {
    eprintln!("    -> {what}");
    match remote.exec(&format!("{command} 2>&1"), Budget::Setup.get())? {
        Outcome::Exited { code, output, .. } if code != 0 => Ok(output),
        Outcome::Exited { output, .. } => bail!("{what}: it ran instead:\n{output}"),
        Outcome::TimedOut { partial } => bail!("{what}: it did not end:\n{partial}"),
    }
}
