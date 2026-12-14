//! ab-bad-boot-files (docs/production-readiness-designs/14-ab-rollback-robustness.md,
//! "Verification", RAB-02): a trial whose boot files fail in the installed
//! initramfs restarts by itself, and the trial option follows the default.
//!
//! On the install run's disk (a disposable overlay, kept for every boot):
//!
//! 1. Root A boots as the default: its entries are plain, root B's carry
//!    `rd.emergency=reboot`, and the start lists cleanly.
//! 2. Root B's initramfs on the ESP becomes one built for another kernel
//!    release: the release its `/init` checks is replaced in place by another
//!    of the same length. `recab boot-other`, restart: B's initramfs stops
//!    with "Kernel and initramfs releases differ" and restarts by itself (no
//!    power cut); the next boot is root A, the default, with nothing picked.
//! 3. `recab copy` gives B the booted root's boot files again; `recab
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

/// The guest script that patches the initramfs: steps over the uncompressed
/// early-microcode archive it starts with (an image without one starts with
/// the gzip stream), walks the gzip-compressed newc archive's headers to
/// `/init`, replaces the kernel release in it with another of the same length
/// (so no offset moves) and writes the microcode archive, unchanged, and the
/// compressed archive back over the file. Arguments: the initramfs, its
/// release, the other release.
const PATCH_SCRIPT: &str = r#"#!/bin/sh
INITRD=$1
RELEASE=$2
OTHER=$3
WORK=/run/ab-bad-initrd
rm -rf "$WORK" && mkdir -p "$WORK" || exit 1

# Read the newc header at offset $off of file $1: name, data, filesize, next.
entry() {
    head=$(dd if="$1" bs=1 skip="$off" count=110 2>/dev/null)
    case "$head" in
        070701*|070702*) ;;
        *) echo "no newc header at offset $off of $1"; exit 1 ;;
    esac
    filesize=$((0x$(printf '%s' "$head" | cut -c55-62)))
    namesize=$((0x$(printf '%s' "$head" | cut -c95-102)))
    name=$(dd if="$1" bs=1 skip=$((off + 110)) count=$((namesize - 1)) 2>/dev/null)
    data=$(( (off + 110 + namesize + 3) / 4 * 4 ))
    next=$(( (data + filesize + 3) / 4 * 4 ))
}

# The microcode archive ends with its trailer; the gzip stream follows at once.
off=0
if [ "$(dd if="$INITRD" bs=1 count=6 2>/dev/null | tr -d '\0')" = 070701 ]; then
    name=
    while [ "$name" != 'TRAILER!!!' ]; do
        entry "$INITRD"
        off=$next
    done
fi
head -c "$off" "$INITRD" > "$WORK/microcode" || exit 1
tail -c +$((off + 1)) "$INITRD" | gzip -dc > "$WORK/archive" || { echo "$INITRD has no gzip stream at offset $off"; exit 1; }

size=$(wc -c < "$WORK/archive")
off=0
while [ "$off" -lt "$size" ]; do
    entry "$WORK/archive"
    case "$name" in
        'TRAILER!!!') echo "the archive has no /init"; exit 1 ;;
        init|./init)
            dd if="$WORK/archive" bs=1 skip="$data" count="$filesize" of="$WORK/init" 2>/dev/null || exit 1
            grep -qF "\"$RELEASE\"" "$WORK/init" || { echo "/init does not check for release $RELEASE"; exit 1; }
            pattern=$(printf '%s' "$RELEASE" | sed 's/[].[*^$/\\]/\\&/g')
            sed "s/$pattern/$OTHER/g" "$WORK/init" > "$WORK/init.other" || exit 1
            grep -qF "\"$OTHER\"" "$WORK/init.other" || { echo "the release in /init was not replaced"; exit 1; }
            [ "$(wc -c < "$WORK/init.other")" -eq "$filesize" ] || { echo "the patched /init changed its size"; exit 1; }
            dd if="$WORK/init.other" of="$WORK/archive" bs=1 seek="$data" conv=notrunc 2>/dev/null || exit 1
            cp "$WORK/microcode" "$WORK/initramfs.img" || exit 1
            gzip -c "$WORK/archive" >> "$WORK/initramfs.img" || exit 1
            cat "$WORK/initramfs.img" > "$INITRD" && sync || exit 1
            rm -rf "$WORK"
            echo patched
            exit 0
            ;;
    esac
    off=$next
done
echo "the archive ended without a trailer"
exit 1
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
            &format!("sh /run/ab-bad-initrd.sh {} {} {} 2>&1", shell_quote(&initrd), shell_quote(&release), shell_quote(&wrong)),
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
    sys.ok("recab copy 2>&1", Budget::Stage)?;
    let booted_initrd = format!(
        "{}/{}/{}",
        recpart::policy::ESP_MOUNT,
        recab::layout_name(&os_id, Some(first)),
        "initramfs.img"
    );
    sys.sh(&format!("cmp {booted_initrd} {initrd}"))
        .context("after recab copy the other root's initramfs is not the booted root's")?;
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(other, "after recab copy and boot-other")?;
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
