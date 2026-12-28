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
//! 2. `recab copy --fresh` started then (what Recipe installs is a
//!    change of the other root, which a copy without `--fresh` keeps) prints the waiting line naming
//!    `recipe --system install jq` and does not finish while Recipe runs.
//! 3. The change lock is let go: Recipe installs into the other root and
//!    ends, then copy runs. Both exit 0, and `recab compare --read-all` finds the other
//!    root equal to the booted root: the copy ran after Recipe's write (had it
//!    run first, jq would be in the other root).
//! 4. Afterwards no process keeps recab's lock open, and it is taken at once.
//! 5. A Recipe build must not hand recab's lock to a Ginux descendant. The
//!    scenario passes the lock itself, as `recab update` passes it to Recipe,
//!    because the update's `apply-release` runs no build; the descriptor-leak
//!    risk is on a Recipe system change (its build path). While the build
//!    runs, no process other than the wrapper and Recipe may hold the lock in
//!    the guest, and after Recipe ends no process holds it and `recab copy`
//!    takes it at once.
//!
//! The build's own program runs inside a Ginux domain, which has its own PID
//! namespace, so a `sleep` or a file it writes there is never a guest process:
//! the domain is deleted when Recipe ends, and the guest cannot observe the
//! descendant at all. The observation is therefore made while Recipe runs, on
//! the guest's `/proc`: it catches a ginux CLI, guard or helper process that
//! inherited descriptor 9, which is what a missing close-on-exec would leak.
//! The final lock check catches a descendant that survived the domain: it
//! still holds the same flock, so the guest's `flock -n` fails even though the
//! process is in another PID namespace.

use anyhow::{Context, Result, bail, ensure};
use recqemu::shell_quote;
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

/// The recipe whose build runs a program in Ginux, and its files.
const LINGER_RECIPE: &str = "/run/ab-lock-linger.rhai";
const LINGER_SCRIPT: &str = "/run/ab-lock-linger.sh";
const LINGER_WRAPPER_PID: &str = "/run/ab-lock-linger.wrapper.pid";
const LINGER_RECIPE_PID: &str = "/run/ab-lock-linger.recipe.pid";
const LINGER_LOG: &str = "/run/ab-lock-linger.log";
const LINGER_RC: &str = "/run/ab-lock-linger.rc";
const LINGER_HOLDERS: &str = "/run/ab-lock-linger.holders";
const LINGER_COPY_LOG: &str = "/run/ab-lock.lingering-copy.log";
const LINGER_COPY_RC: &str = "/run/ab-lock.lingering-copy.rc";
/// The recipe text: its build writes one file and then runs a program for long enough to scan
/// the guest while Recipe holds the lock. The program runs in Ginux's own PID namespace, so it is
/// not a guest process; only a guest process that inherited descriptor 9 can be observed there.
const LINGER_RECIPE_TEXT: &str = r#"const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ "package": "directory" }, network: [], timeout_secs: 120 };
const PACKAGE = #{ name: "ab-lock-linger", version: "1.0.0-1", description: "ab-lock: a build that keeps Recipe running" };

fn build(src, out) {
    write_file(join_path(out, "ab-lock-linger"), "the build ran a program in Ginux\n");
    shell("sleep 20");
}
"#;

/// Wait (at most `tries` half seconds) until `condition` holds in the guest.
fn wait_for(sys: &mut Sys, condition: &str, tries: u32, budget: Budget) -> Result<bool> {
    let (code, _) = sys.code(
        &format!("(i=0; while [ $i -lt {tries} ]; do if {condition}; then exit 0; fi; i=$((i+1)); sleep 0.5; done; exit 1)"),
        budget,
    )?;
    Ok(code == 0)
}

/// Every guest process that holds recab's lock, sampled until Recipe ends, with the PID and
/// command of each. The first build on a system imports the compiler image into /var before it
/// starts, which takes minutes, so this watches for as long as one command may run.
fn sampled_lock_holders(sys: &mut Sys) -> Result<String> {
    let seconds = Budget::Stage.get().as_secs() - 60;
    let command = format!(
        "rm -f {LINGER_HOLDERS}; : > {LINGER_HOLDERS}; end=$(($(date +%s) + {seconds})); while [ $(date +%s) -lt $end ] && [ ! -e {LINGER_RC} ]; do \
         for p in /proc/[0-9]*; do for f in $p/fd/*; do \
         if [ $f -ef {RECAB_LOCK} ]; then c=; IFS= read -r c 2>/dev/null < $p/comm; echo \"${{p##*/}} ${{c:-?}}\" >> {LINGER_HOLDERS}; break; fi; \
         done; done; done; sort -u {LINGER_HOLDERS} 2>/dev/null"
    );
    sys.ok(&command, Budget::Stage)
}

/// `holders` without the processes named in `except`. A `recab` process is expected too: Recipe
/// passes the lock to `recab other-check` and `recab other-written` on purpose. Everything else
/// (the ginux CLI, the guard, a helper) is a leak.
fn holders_except(holders: &str, except: &[&str]) -> String {
    holders
        .lines()
        .filter(|line| {
            let mut fields = line.splitn(2, ' ');
            let pid = fields.next().unwrap_or_default();
            let command = fields.next().unwrap_or_default().trim();
            !except.contains(&pid) && command != "recab"
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AbLock)?;
    let mut machine = Machine::new(h, install, ScenarioId::AbLock, run_dir)?;
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();
    super::guest_shell::network(sys.console()?)?;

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
        "setsid sh -c \"recab copy --fresh > {COPY_LOG} 2>&1; echo \\$? > {COPY_RC}\" </dev/null >/dev/null 2>&1 &"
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
    // Every file is read: a plain compare takes what the copy wrote from its own record.
    let command = "recab --json compare --read-all";
    let compared = parse_json(command, &sys.ok(command, Budget::Stage)?)?;
    ensure!(
        compared["differences"].as_array().is_some_and(Vec::is_empty) && compared["more"].as_u64() == Some(0),
        "after Recipe and then recab copy, root {other} must equal the booted root (copy ran last): {compared}"
    );

    // 4. Nobody keeps the lock.
    let holders = sys.probe(&format!(
        "for p in /proc/[0-9]*; do for f in $p/fd/*; do if [ $f -ef {RECAB_LOCK} ]; then c=; IFS= read -r c 2>/dev/null < $p/comm; echo \"${{p##*/}} ${{c:-?}}\"; break; fi; done; done"
    ))?;
    ensure!(holders.is_empty(), "after Recipe and recab copy ended, processes still hold {RECAB_LOCK} open (a leaked descriptor):\n{holders}");
    sys.sh(&format!("flock -n {RECAB_LOCK} -c true"))
        .with_context(|| format!("{RECAB_LOCK} could not be taken at once after Recipe and recab copy ended"))?;

    // 5. A Recipe build must not pass the lock to a Ginux descendant: the lock is passed the
    //    way `recab update` passes it (descriptor 9 and RECAB_LOCK_FD), Recipe adopts it, and
    //    it is closed on exec again. While its build runs a program in Ginux, no guest process
    //    other than the wrapper and Recipe may hold descriptor 9.
    sys.sh(&format!(
        "rm -f {LINGER_WRAPPER_PID} {LINGER_RECIPE_PID} {LINGER_RC} {LINGER_LOG} {LINGER_HOLDERS} {LINGER_COPY_LOG} {LINGER_COPY_RC}"
    ))?;
    sys.sh(&format!(
        "printf '%s' {} > {LINGER_RECIPE}",
        shell_quote(LINGER_RECIPE_TEXT)
    ))?;
    let wrapper = format!(
        "#!/bin/sh\nexec 9<>{RECAB_LOCK}\nif ! flock -n 9; then\n    echo 90 > {LINGER_RC}\n    exit 90\nfi\nexport RECAB_LOCK_FD=9\necho $$ > {LINGER_WRAPPER_PID}\nrecipe --system install {LINGER_RECIPE} > {LINGER_LOG} 2>&1 &\nchild=$!\necho $child > {LINGER_RECIPE_PID}\nwait $child\necho $? > {LINGER_RC}\n"
    );
    sys.sh(&format!(
        "printf '%s' {} > {LINGER_SCRIPT}",
        shell_quote(&wrapper)
    ))?;
    sys.sh(&format!(
        "setsid sh {LINGER_SCRIPT} </dev/null >/dev/null 2>&1 &"
    ))?;
    if !wait_for(
        &mut sys,
        &format!("[ -s {LINGER_WRAPPER_PID} ] && [ -s {LINGER_RECIPE_PID} ] && [ ! -e {LINGER_RC} ]"),
        120,
        Budget::Started,
    )? {
        let log = sys.probe(&format!("cat {LINGER_LOG} {LINGER_RC}"))?;
        bail!("the lock-passing wrapper did not start Recipe, or Recipe ended before its build could be watched:\n{log}");
    }
    let wrapper_pid = sys.probe(&format!("cat {LINGER_WRAPPER_PID}"))?;
    let recipe_pid = sys.probe(&format!("cat {LINGER_RECIPE_PID}"))?;
    for (what, pid) in [("wrapper", &wrapper_pid), ("Recipe", &recipe_pid)] {
        ensure!(
            !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()),
            "the {what}'s PID is not a number: {pid:?}"
        );
    }
    // Sample the guest while Recipe runs: its build starts a program in Ginux, whose PID
    // namespace the guest cannot see. A ginux CLI, guard or helper process in the guest that
    // inherited descriptor 9 is exactly the leak this catches.
    let holders = sampled_lock_holders(&mut sys)?;
    let unexpected = holders_except(&holders, &[wrapper_pid.as_str(), recipe_pid.as_str()]);
    ensure!(
        unexpected.is_empty(),
        "while Recipe ran its build, a guest descendant other than the wrapper and Recipe held {RECAB_LOCK} open (descriptor 9 leaked across exec; `?` means its name could not be read):\n{unexpected}"
    );
    if !wait_for(&mut sys, &format!("[ -e {LINGER_RC} ]"), 1700, Budget::Stage)? {
        let log = sys.probe(&format!("cat {LINGER_LOG} {LINGER_RC}"))?;
        bail!(
            "`recipe --system install {LINGER_RECIPE}` with the lock passed as descriptor 9 did not end; the lock was not adopted, so Recipe waited on a lock its own parent holds:\n{log}"
        );
    }
    let linger_rc = sys.probe(&format!("cat {LINGER_RC}"))?;
    if linger_rc != "0" {
        let log = sys.probe(&format!("cat {LINGER_LOG}"))?;
        bail!("the Recipe install with the passed lock exited {linger_rc}, 0 was expected:\n{log}");
    }
    // The wrapper writes the record and then exits; it is the process that held the lock.
    if !wait_for(&mut sys, &format!("! kill -0 {wrapper_pid} 2>/dev/null"), 120, Budget::Command)? {
        bail!("the wrapper (pid {wrapper_pid}) still runs after Recipe ended");
    }
    let holders = sys.probe(&format!(
        "for p in /proc/[0-9]*; do for f in $p/fd/*; do if [ $f -ef {RECAB_LOCK} ]; then c=; IFS= read -r c 2>/dev/null < $p/comm; echo \"${{p##*/}} ${{c:-?}}\"; break; fi; done; done"
    ))?;
    ensure!(
        holders.is_empty(),
        "a descendant of the Recipe build still holds {RECAB_LOCK} open after Recipe ended (a passed descriptor leaked):\n{holders}"
    );
    sys.sh(&format!("timeout 5 flock -n {RECAB_LOCK} -c true"))
        .with_context(|| format!("{RECAB_LOCK} was not free at once after the Recipe build ended"))?;
    // The next copy takes the lock at once: no waiting line, and it finishes.
    sys.sh(&format!(
        "setsid sh -c \"recab copy --fresh > {LINGER_COPY_LOG} 2>&1; echo \\$? > {LINGER_COPY_RC}\" </dev/null >/dev/null 2>&1 &"
    ))?;
    sys.sh("sleep 5")?;
    if !wait_for(&mut sys, &format!("[ -e {LINGER_COPY_RC} ] || grep -q . {LINGER_COPY_LOG}"), 60, Budget::Command)? {
        bail!("recab copy printed nothing after five seconds");
    }
    let early = sys.probe(&format!("grep 'recab: waiting for' {LINGER_COPY_LOG}"))?;
    ensure!(
        early.is_empty(),
        "recab copy waited for a lock although the Recipe build had ended; it printed: {early}"
    );
    if !wait_for(&mut sys, &format!("[ -e {LINGER_COPY_RC} ]"), 1700, Budget::Stage)? {
        let log = sys.probe(&format!("cat {LINGER_COPY_LOG}"))?;
        bail!("recab copy did not finish after the Recipe build ended:\n{log}");
    }
    let copy_rc = sys.probe(&format!("cat {LINGER_COPY_RC}"))?;
    if copy_rc != "0" {
        let log = sys.probe(&format!("cat {LINGER_COPY_LOG}"))?;
        bail!("recab copy exited {copy_rc}, 0 was expected:\n{log}");
    }
    // Every file is read: a plain compare takes what the copy wrote from its own record.
    let command = "recab --json compare --read-all";
    let compared = parse_json(command, &sys.ok(command, Budget::Stage)?)?;
    ensure!(
        compared["differences"].as_array().is_some_and(Vec::is_empty) && compared["more"].as_u64() == Some(0),
        "after the lingering-build Recipe install and recab copy, root {other} must equal the booted root (copy ran last): {compared}"
    );
    sys.sh(&format!("timeout 5 flock -n {RECAB_LOCK} -c true"))
        .with_context(|| format!("{RECAB_LOCK} was still held after the lingering build's Recipe ended"))?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: while `{RECIPE_COMMAND}` held recab's lock, recab copy waited naming it, and copied root {first} over root {other} after Recipe ended; while a Recipe build ran in Ginux no guest descendant inherited its passed descriptor, and after Recipe ended {RECAB_LOCK} was free and recab copy took it at once",
        machine.boots
    ))
}
