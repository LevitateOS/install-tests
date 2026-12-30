//! ab-bad-boot-files (docs/production-readiness-designs/14-ab-rollback-robustness.md,
//! "Verification", RAB-02): a trial whose boot files fail in the installed
//! initramfs restarts by itself, and the trial option follows the default.
//!
//! On the install run's disk (a disposable overlay, kept for every boot):
//!
//! 1. Root A boots as the default: its entries are plain, root B's carry
//!    `rd.emergency=reboot`, and the start lists cleanly.
//! 2. Root B's initramfs on the ESP becomes one for another kernel release:
//!    an archive added to it brings an `/init` that names another one.
//!    `recab boot-other`, restart: B's initramfs stops
//!    with "Kernel and initramfs releases differ" and restarts by itself (no
//!    power cut); the next boot is root A, the default, with nothing picked.
//! 3. `recab merge` gives B the booted root's boot files again; `recab
//!    boot-other`, restart: B starts, lists cleanly and becomes the default.
//!    Now B's entries are plain and A's carry the option.
//! 4. loader.conf and `LoaderEntryDefault` name a missing entry. `recab
//!    started` (with a startup that did not finish) stays for repair and
//!    leaves both roots' entries plain: the entry systemd-boot falls back to
//!    must keep its shell. `recab keep` makes B the default again, and the
//!    option is back on A's entries only.

use anyhow::{Context, Result, ensure};
use recqemu::shell_quote;
use std::path::Path;

use super::ab_trial::{
    clean_listing, expect_entries_follow, expect_self_reboot, fail_text_on_serial, point_default_at, put_file, slot,
    started_stays_for_repair, status,
};
use super::machine_state::{Machine, require_mode};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

/// The guest script that makes the initramfs one for another kernel release:
/// it adds a second archive whose `/init` takes the place of the first one's
/// and starts the same recinit-boot, naming the other release. The kernel
/// reads archives one after another, so what the first is compressed with
/// does not matter; one that is not compressed starts at a multiple of 4.
/// Arguments: the initramfs, the other release.
const PATCH_SCRIPT: &str = r#"#!/bin/sh
INITRD=$1
OTHER=$2
WORK=/run/ab-bad-initrd
rm -rf "$WORK" && mkdir -p "$WORK" || exit 1

pad() { while [ $(( $(wc -c < "$1") % 4 )) -ne 0 ]; do printf '\0' >> "$1" || exit 1; done; }

# add NAME MODE FILE: one newc entry at the end of the archive.
add() {
    printf '070701%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%08x%s\0' \
        1 "$2" 0 0 1 0 "$(wc -c < "$3")" 0 0 0 0 $((${#1} + 1)) 0 "$1" >> "$WORK/archive" || exit 1
    pad "$WORK/archive"
    cat "$3" >> "$WORK/archive" || exit 1
    pad "$WORK/archive"
}

printf '#!/bin/busybox sh\nexport RECINIT_KERNEL_RELEASE="%s"\nexec /usr/sbin/recinit-boot\n' "$OTHER" > "$WORK/init"
: > "$WORK/empty"
add init $((0100755)) "$WORK/init"
add 'TRAILER!!!' 0 "$WORK/empty"
cat "$INITRD" > "$WORK/initramfs.img" || exit 1
pad "$WORK/initramfs.img"
cat "$WORK/archive" >> "$WORK/initramfs.img" || exit 1
cat "$WORK/initramfs.img" > "$INITRD" && sync || exit 1
rm -rf "$WORK"
echo patched
"#;

/// A release of the same length that differs in its last character.
fn other_release(release: &str) -> String {
    let mut other = release.to_string();
    let last = other.pop().unwrap_or('x');
    other.push(if last == 'x' { 'y' } else { 'x' });
    other
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AbBadBootFiles)?;
    let mut machine = Machine::new(h, install, ScenarioId::AbBadBootFiles, run_dir)?;
    let os_id = machine.os_id().to_owned();

    // 1. The default root.
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();
    let now = clean_listing(sys.console()?, &format!("root {first}, the default"))?;
    ensure!(slot(&now["boot_default"]) == Some(first), "root {first} booted but is not the boot default: {now}");
    expect_entries_follow(sys.console()?, &os_id, Some(first), "on a fresh install")?;

    // 2. An initramfs for another kernel release.
    let release = sys.sh("uname -r")?;
    let wrong = other_release(&release);
    let initrd = format!(
        "{}/{}/{}",
        recpart::policy::ESP_MOUNT,
        recab::layout_name(&os_id, Some(other)),
        "initramfs.img"
    );
    put_file(sys.console()?, "/run/ab-bad-initrd.sh", PATCH_SCRIPT, 0o755)?;
    let patched = sys
        .ok(
            &format!("sh /run/ab-bad-initrd.sh {} {} 2>&1", shell_quote(&initrd), shell_quote(&wrong)),
            Budget::Stage,
        )
        .with_context(|| format!("giving root {other}'s initramfs {initrd} the release {wrong}"))?;
    ensure!(patched.lines().any(|l| l.trim() == "patched"), "the initramfs patch printed no result:\n{patched}");
    sys.sh("recab boot-other 2>&1")
        .context("recab boot-other refused a root whose own files are whole (its initramfs is checked only by booting it)")?;
    let picked = status(sys.console()?)?;
    ensure!(slot(&picked["next_boot_once"]) == Some(other), "recab boot-other did not pick root {other}: {picked}");
    fail_text_on_serial(sys.console()?, &os_id, other)?;
    sys.reboot()?;
    let (mut vm, log) = machine.spawn()?;
    // Fail-before: recab before topic 14 wrote root B's entry without
    // rd.emergency=reboot, so this trial waits at the initramfs shell.
    expect_self_reboot(&mut vm, &log, &h.variant, "Kernel and initramfs releases differ")?;
    drop(vm);
    let mut sys = machine.boot()?;
    sys.expect_booted(first, "after the trial that failed in the initramfs")?;
    let now = status(sys.console()?)?;
    ensure!(
        slot(&now["boot_default"]) == Some(first) && now["next_boot_once"].is_null(),
        "after the failed trial root {first} must be the default with nothing picked: {now}"
    );

    // 3. Whole boot files again, and the role swap.
    sys.ok("recab merge 2>&1", Budget::Stage)?;
    let booted_initrd = format!(
        "{}/{}/{}",
        recpart::policy::ESP_MOUNT,
        recab::layout_name(&os_id, Some(first)),
        "initramfs.img"
    );
    sys.sh(&format!("cmp {booted_initrd} {initrd}"))
        .context("after recab merge the other root's initramfs is not the booted root's")?;
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(other, "after recab merge and boot-other")?;
    let now = clean_listing(sys.console()?, &format!("the trial of root {other}, a copy of root {first}"))?;
    ensure!(
        slot(&now["boot_default"]) == Some(other),
        "root {other} finished starting with nothing new failing but is not the boot default: {now}"
    );
    expect_entries_follow(sys.console()?, &os_id, Some(other), "after the role swap")?;

    // 4. No bootable default.
    let missing = format!("{os_id}-ab-missing.conf");
    point_default_at(sys.console()?, &missing)?;
    let now = status(sys.console()?)?;
    ensure!(now["boot_default"].is_null(), "with the default on the missing entry {missing}, recab still names a boot default: {now}");
    // Fail-before: recab before topic 14 never removed an entry's option, and
    // before RAB-11 restarted here.
    started_stays_for_repair(sys.console()?, "with the default on a missing entry")?;
    expect_entries_follow(sys.console()?, &os_id, None, "with no bootable default after recab started")?;
    sys.sh("recab keep 2>&1")?;
    let now = status(sys.console()?)?;
    ensure!(slot(&now["boot_default"]) == Some(other), "recab keep did not make root {other} the boot default: {now}");
    expect_entries_follow(sys.console()?, &os_id, Some(other), "after recab keep")?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: the trial of root {other} with an initramfs for release {wrong} (booted {release}) restarted by itself into root {first}; after copy and the role swap only root {first}'s entries carry {}; with the default on a missing entry recab started stayed for repair and left both plain; recab keep restored the rule",
        machine.boots,
        super::ab_trial::TRIAL_OPTION
    ))
}
