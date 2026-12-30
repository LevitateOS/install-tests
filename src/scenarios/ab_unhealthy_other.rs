//! ab-unhealthy-other (docs/production-readiness-designs/14-ab-rollback-robustness.md,
//! "Verification", RAB-07): the other root's health decides whether
//! `recab boot-other` picks it.
//!
//! On the install run's disk (a disposable overlay), booted from the default
//! root A:
//!
//! 1. Root B is unmounted and its superblock area zeroed. Restart: the
//!    initramfs cannot mount B (`other_mount: null`), and after
//!    `recab-started` the status says `other_healthy: false` with a problem
//!    naming root B. `recab status` reads the cached checks: with an
//!    `e2fsck` stand-in first on PATH that records each call, status calls
//!    it never, while `recab boot-other` (which runs the checks again) does
//!    and refuses (exit 21) with the way forward.
//!    `recab boot-other --unchecked --older` picks B; the pick is cancelled.
//!    `recab copy --fresh` recreates B, after which `recab boot-other`
//!    picks it.
//! 2. `recab other-check --by "recipe --system install ab-unfinished"`
//!    records a write that never finishes (what an interrupted Recipe run
//!    leaves): `recab boot-other` refuses naming that command. `recab
//!    other-written` (what the finished run sends) clears it and boot-other
//!    works.

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::path::Path;

use super::ab_trial::{put_file, settled_startup, slot, status};
use super::guest_shell::{json as parse_json, run as run_code};
use super::machine_state::{Machine, Sys, require_mode};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::qemu::Console;

/// Where the e2fsck stand-in lives, and the file it appends its calls to.
const SPY_DIR: &str = "/run/ab-unhealthy-spy";
const SPY_CALLS: &str = "/run/ab-unhealthy-spy/calls";
/// The command the unfinished write names.
const UNFINISHED: &str = "recipe --system install ab-unfinished";

/// [`settled_startup`], once the other root's checks are in too
/// (`other_healthy` is no longer `null`): `recab started` writes the verdict
/// before it checks the other root.
fn checked_other(console: &mut Console) -> Result<Value> {
    settled_startup(console)?;
    let wait = "(i=0; while [ $i -lt 140 ]; do recab --json status 2>/dev/null | grep -Eq '\"other_healthy\": *(true|false)' && exit 0; i=$((i+1)); sleep 2; done; exit 1)";
    if run_code(console, wait, Budget::Started)?.0 != 0 {
        let now = status(console)?;
        bail!("recab-started did not record the other root's checks in time (other_healthy is still {}): {now}", now["other_healthy"]);
    }
    status(console)
}

/// `recab boot-other` (with `env`) must refuse with exit 21 and `text`.
fn expect_boot_other_refused(sys: &mut Sys, env: &str, text: &str, why: &str) -> Result<String> {
    let command = format!("{env}recab boot-other 2>&1");
    let (code, output) = sys.code(&command, Budget::Stage)?;
    ensure!(
        code == 21 && output.contains(text),
        "{why}: `{command}` must refuse with exit 21 and '{text}'; it exited {code}:\n{output}"
    );
    let now = status(sys.console()?)?;
    ensure!(now["next_boot_once"].is_null(), "{why}: the refused boot-other picked a root: {now}");
    Ok(output)
}

/// `recab boot-other` picks the other root; the pick is then cancelled.
fn expect_boot_other_works(sys: &mut Sys, other: recab::Slot, why: &str) -> Result<()> {
    sys.ok("recab boot-other 2>&1", Budget::Stage).with_context(|| format!("{why}: recab boot-other"))?;
    let now = status(sys.console()?)?;
    ensure!(slot(&now["next_boot_once"]) == Some(other), "{why}: recab boot-other did not pick root {other}: {now}");
    sys.sh("recab boot-other --cancel 2>&1")?;
    Ok(())
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AbUnhealthyOther)?;
    let mut machine = Machine::new(h, install, ScenarioId::AbUnhealthyOther, run_dir)?;
    let mount = recab::OTHER_MOUNT;

    // 1. A broken filesystem.
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();
    let device = sys.sh(&format!("findmnt -n -o SOURCE {mount}"))?;
    ensure!(device.starts_with('/'), "root {other} is not mounted at {mount} after a normal boot: '{device}'");
    sys.sh(&format!(
        "umount {mount} && dd if=/dev/zero of={device} bs=4096 count=256 conv=notrunc 2>/dev/null && sync"
    ))
    .with_context(|| format!("zeroing root {other}'s superblock area on {device}"))?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(first, "after root B's filesystem was broken")?;
    let now = checked_other(sys.console()?)?;
    ensure!(now["other_mount"].is_null(), "root {other}'s broken filesystem was mounted: {now}");
    // Fail-before: recab before topic 14 has no other_healthy in its status.
    ensure!(
        now["other_healthy"] == false
            && now["other_problems"].as_array().is_some_and(|p| p.iter().any(|v| v.as_str().is_some_and(|s| s.contains(&format!("root {other}"))))),
        "after recab-started, the status must say root {other} is unhealthy with a problem naming it: {now}"
    );
    let real = sys.sh("command -v e2fsck")?;
    put_file(
        sys.console()?,
        &format!("{SPY_DIR}/e2fsck"),
        &format!("#!/bin/sh\necho \"$*\" >> {SPY_CALLS}\nexec {real} \"$@\"\n"),
        0o755,
    )?;
    let spy = format!("env PATH={SPY_DIR}:$PATH ");
    sys.sh(&format!("rm -f {SPY_CALLS}"))?;
    let command = format!("{spy}recab --json status");
    let cached = parse_json(&command, &sys.sh(&command)?)?;
    ensure!(cached["other_healthy"] == false, "recab status lost the cached checks: {cached}");
    sys.sh(&format!("test ! -e {SPY_CALLS}"))
        .context("recab status ran e2fsck; it must only read the cached checks")?;
    // Fail-before: recab before topic 14 picked the other root without checks.
    expect_boot_other_refused(
        &mut sys,
        &spy,
        "'recab boot-other --unchecked' picks it anyway",
        &format!("with root {other}'s filesystem broken"),
    )?;
    sys.sh(&format!("test -s {SPY_CALLS}"))
        .context("recab boot-other did not run e2fsck on the unmounted other root, so the stand-in proves nothing about status")?;
    // --unchecked skips the checks only. A root that cannot be read cannot
    // be compared either, and --older is what starts it all the same.
    let command = "recab --json boot-other --unchecked --older";
    let picked = parse_json(command, &sys.sh(command)?)?;
    ensure!(
        slot(&picked["next_boot_once"]) == Some(other)
            && picked["notes"].as_array().is_some_and(|n| n.iter().any(|v| v.as_str().is_some_and(|s| s.contains("--unchecked")))),
        "recab boot-other --unchecked --older must pick root {other} and say what it skipped: {picked}"
    );
    sys.sh("recab boot-other --cancel 2>&1")?;
    let command = "recab --json copy --fresh 2>/dev/null";
    let copied = parse_json(command, &sys.ok(command, Budget::Stage)?)?;
    ensure!(copied["recreated"] == true, "recab copy --fresh did not create root {other}'s broken filesystem anew: {copied}");
    let now = status(sys.console()?)?;
    ensure!(now["other_mount"].as_str() == Some(mount), "after recab merge root {other} is not mounted at {mount}: {now}");
    expect_boot_other_works(&mut sys, other, "after recab merge recreated the other root")?;

    // 2. An unfinished Recipe write.
    let command = format!("recab --json other-check --by '{UNFINISHED}'");
    sys.sh(&command).context("recording a write that never finishes")?;
    let now = status(sys.console()?)?;
    ensure!(
        now["other_writing"]["by"].as_str() == Some(UNFINISHED),
        "recab other-check --by did not record the writing command: {now}"
    );
    // Fail-before: recab before topic 14 picked a root with an unfinished write.
    expect_boot_other_refused(&mut sys, "", UNFINISHED, "with an unfinished Recipe write into the other root")?;
    sys.sh("recab other-written 2>&1").context("recording the write as finished")?;
    let now = status(sys.console()?)?;
    ensure!(now["other_writing"].is_null(), "recab other-written left the write recorded: {now}");
    expect_boot_other_works(&mut sys, other, "after the write was finished")?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: with root {other}'s superblock zeroed it was not mounted, recab-started cached it as unhealthy, status read the cache without e2fsck, boot-other refused and --unchecked picked it; copy recreated it; an unfinished write naming '{UNFINISHED}' refused boot-other until other-written",
        machine.boots
    ))
}
