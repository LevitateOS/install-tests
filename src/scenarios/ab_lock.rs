//! ab-lock (docs/production-readiness-designs/14-ab-rollback-robustness.md,
//! "Verification", RAB-08): recab and Recipe hold one lock,
//! `/run/lock/recab.lock`, always before Recipe's own change lock.
//!
//! On the install run's disk (a disposable overlay), booted from the default
//! root:
//!
//! 1. Recipe's change lock is held by a `flock` the scenario starts, so a
//!    `recipe --system install jq` started next takes recab's lock and then
//!    waits on its change lock: the run stays in the middle for as long as
//!    the scenario wants. The lock file's holder line names it.
//! 2. `recab copy` started then prints the waiting line naming
//!    `recipe --system install jq` and does not finish while Recipe runs.
//! 3. The change lock is let go: Recipe installs into the other root and
//!    ends, then copy runs. Both exit 0, and `recab compare` finds the other
//!    root equal to the booted root: the copy ran after Recipe's write (had it
//!    run first, jq would be in the other root).
//! 4. Afterwards no process keeps recab's lock open, and it is taken at once.

use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

use super::guest_shell::json as parse_json;
use super::machine_state::{Machine, Sys, require_mode};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

/// recab's lock and Recipe's change lock (`/var/lib/recipe/system-producer`,
/// root's package root).
const RECAB_LOCK: &str = "/run/lock/recab.lock";
const CHANGE_DIR: &str = "/var/lib/recipe/system-producer";
const RECIPE_COMMAND: &str = "recipe --system install jq";
/// The scenario's files in /run.
const HELD: &str = "/run/ab-lock.held";
const RELEASE: &str = "/run/ab-lock.release";
const RECIPE_LOG: &str = "/run/ab-lock.recipe.log";
const RECIPE_RC: &str = "/run/ab-lock.recipe.rc";
const COPY_LOG: &str = "/run/ab-lock.copy.log";
const COPY_RC: &str = "/run/ab-lock.copy.rc";

/// Wait (at most `tries` half seconds) until `condition` holds in the guest.
fn wait_for(sys: &mut Sys, condition: &str, tries: u32, budget: Budget) -> Result<bool> {
    let (code, _) = sys.code(
        &format!("(i=0; while [ $i -lt {tries} ]; do if {condition}; then exit 0; fi; i=$((i+1)); sleep 0.5; done; exit 1)"),
        budget,
    )?;
    Ok(code == 0)
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AbLock)?;
    let mut machine = Machine::new(h, install, ScenarioId::AbLock, run_dir)?;
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();

    // 1. Recipe in the middle of a run, holding recab's lock.
    sys.sh(&format!("rm -f /run/ab-lock.* && mkdir -p {CHANGE_DIR}"))?;
    sys.sh(&format!(
        "setsid flock {CHANGE_DIR}/change.lock -c \"touch {HELD}; while [ ! -e {RELEASE} ]; do sleep 0.2; done\" </dev/null >/dev/null 2>&1 &"
    ))?;
    ensure!(
        wait_for(&mut sys, &format!("[ -e {HELD} ]"), 60, Budget::Command)?,
        "flock did not take Recipe's change lock {CHANGE_DIR}/change.lock"
    );
    sys.sh(&format!(
        "setsid sh -c \"{RECIPE_COMMAND} > {RECIPE_LOG} 2>&1; echo \\$? > {RECIPE_RC}\" </dev/null >/dev/null 2>&1 &"
    ))?;
    if !wait_for(&mut sys, &format!("grep -q 'Waiting for another system change' {RECIPE_LOG}"), 120, Budget::Started)? {
        let log = sys.probe(&format!("cat {RECIPE_LOG}"))?;
        bail!("`{RECIPE_COMMAND}` did not wait on the held change lock; it printed:\n{log}");
    }
    let holder = sys.probe(&format!("cat {RECAB_LOCK}"))?;
    // Fail-before: Recipe before topic 14 never took recab's lock.
    ensure!(
        holder.contains(RECIPE_COMMAND),
        "while `{RECIPE_COMMAND}` waits on its change lock, {RECAB_LOCK} must name it as the holder; it holds: '{holder}'"
    );

    // 2. recab copy waits, naming Recipe.
    sys.sh(&format!(
        "setsid sh -c \"recab copy > {COPY_LOG} 2>&1; echo \\$? > {COPY_RC}\" </dev/null >/dev/null 2>&1 &"
    ))?;
    if !wait_for(&mut sys, &format!("grep -q 'recab: waiting for' {COPY_LOG}"), 60, Budget::Command)? {
        let log = sys.probe(&format!("cat {COPY_LOG} {COPY_RC}"))?;
        // Fail-before: recab before topic 14 waited silently, and Recipe took no recab lock.
        bail!("recab copy did not print a waiting line while Recipe held the lock; it printed:\n{log}");
    }
    let waiting = sys.probe(&format!("grep 'recab: waiting for' {COPY_LOG}"))?;
    ensure!(
        waiting.contains(RECIPE_COMMAND),
        "recab copy's waiting line does not name `{RECIPE_COMMAND}`: {waiting}"
    );
    sys.sh("sleep 3")?;
    sys.sh(&format!("test ! -e {COPY_RC}"))
        .context("recab copy finished while Recipe still held recab's lock")?;

    // 3. Recipe ends, then copy runs.
    sys.sh(&format!("touch {RELEASE}"))?;
    if !wait_for(&mut sys, &format!("[ -e {RECIPE_RC} ] && [ -e {COPY_RC} ]"), 1700, Budget::Stage)? {
        let log = sys.probe(&format!("cat {RECIPE_LOG} {COPY_LOG}"))?;
        bail!("Recipe and recab copy did not both end after the change lock was let go:\n{log}");
    }
    let (recipe_rc, copy_rc) = (sys.probe(&format!("cat {RECIPE_RC}"))?, sys.probe(&format!("cat {COPY_RC}"))?);
    if recipe_rc != "0" || copy_rc != "0" {
        let log = sys.probe(&format!("cat {RECIPE_LOG} {COPY_LOG}"))?;
        bail!("`{RECIPE_COMMAND}` exited {recipe_rc} and recab copy {copy_rc}; both must exit 0:\n{log}");
    }
    let command = "recab --json compare";
    let compared = parse_json(command, &sys.ok(command, Budget::Stage)?)?;
    ensure!(
        compared["differences"].as_array().is_some_and(Vec::is_empty) && compared["more"].as_u64() == Some(0),
        "after Recipe and then recab copy, root {other} must equal the booted root (copy ran last): {compared}"
    );

    // 4. Nobody keeps the lock.
    let holders = sys.probe(&format!(
        "for p in /proc/[0-9]*; do ls -l $p/fd 2>/dev/null | grep -q {RECAB_LOCK} && echo \"$p $(cat $p/comm 2>/dev/null)\"; done"
    ))?;
    ensure!(holders.is_empty(), "after Recipe and recab copy ended, processes still hold {RECAB_LOCK} open (a leaked descriptor):\n{holders}");
    sys.sh(&format!("flock -n {RECAB_LOCK} -c true"))
        .with_context(|| format!("{RECAB_LOCK} could not be taken at once after Recipe and recab copy ended"))?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: while `{RECIPE_COMMAND}` held recab's lock, recab copy waited naming it, and copied root {first} over root {other} after Recipe ended; no process kept the lock",
        machine.boots
    ))
}
