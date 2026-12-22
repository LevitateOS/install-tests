//! ab-older-root and ab-combine (tools/recab/REQUIREMENTS.md, REQ-5, REQ-8,
//! REQ-10 and REQ-11): both roots have changes of their own, and nothing is
//! lost without being asked for.
//!
//! Each runs on the install run's disk (a disposable overlay), booted from the
//! first root. The Recipe installs reach the internet.
//!
//! ab-older-root:
//!
//! 1. `recipe --system install jq` into the second root, which is started.
//! 2. With `recab copy-when days 30` (Recipe copies nothing before a change),
//!    `recipe --system install micro` goes into the first root, so each root
//!    has a program the other lacks. `recab boot-other` refuses the older root
//!    and names jq; `recab copy` refuses and names micro. `recab boot-other
//!    --older` starts the first root: micro, no jq.
//! 3. `recab copy --discard-changes`, then the second root is started and the
//!    first is the previous system. A file written into it by hand stops
//!    `recab copy`.
//! 4. `recipe --system install jq` into the other root, dropped with `recab
//!    copy --discard-changes`: the next Recipe install does not bring jq back.
//!
//! ab-combine:
//!
//! 1. A file by hand into the second root, jq into it too, and it is started.
//!    The first root gets micro, a file made by hand, and other content for
//!    the second root's file.
//! 2. `recab combine` refuses the clash; `--take` keeps the first root's file.
//!    Before the restart into the first root it gets two files by hand. After
//!    it, it has jq, micro and every file.
//! 3. The second root gets ripgrep and files by hand, one of them a clash.
//!    `recab combine`, taking the running root's side, is killed while
//!    `recipe replay` waits for Recipe's change lock. The half-made root
//!    cannot be started or copied over. `recab combine` again finishes it, and
//!    after a restart it has every change.
//!
//! A file is only written into a root while it is the other one: the running
//! root is locked.

use anyhow::{Context, Result, ensure};
use recab::Slot;
use serde_json::Value;
use std::path::Path;

use super::guest_shell::{json as parse_json, network};
use super::machine_state::{Machine, OTHER_JSON, Sys, require_mode};
use super::uefi::wait_default;
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

const PROGRAMS: &str = "/usr/lib/recipe/profile/bin";
/// Recipe's change lock (root's package root).
const CHANGE_DIR: &str = "/var/lib/recipe/system-producer";
const RECAB_LOCK: &str = "/run/lock/recab.lock";
const LOG: &str = "/run/ab-combine.log";
const PID: &str = "/run/ab-combine.pid";
const RELEASE: &str = "/run/ab-combine.release";

/// Restart and wait until the root that came up is the boot default, which
/// recab needs before it writes the other one.
fn restart(machine: &mut Machine, sys: Sys, expected: Slot) -> Result<Sys> {
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(expected, "after the restart")?;
    wait_default(sys.console()?)?;
    network(sys.console()?)?;
    Ok(sys)
}

fn install(sys: &mut Sys, name: &str) -> Result<()> {
    sys.ok(&format!("recipe --system install {name} 2>&1"), Budget::Setup)?;
    Ok(())
}

/// Whether the root at `root` ("" for the running one) has the program.
fn has(sys: &mut Sys, root: &str, program: &str) -> Result<bool> {
    let path = format!("{root}{PROGRAMS}/{program}");
    Ok(sys.code(&format!("test -e {path} || test -L {path}"), Budget::Command)?.0 == 0)
}

fn write(sys: &mut Sys, path: &str, text: &str) -> Result<()> {
    sys.sh(&format!("printf '%s\\n' '{text}' > {path} && sync"))?;
    Ok(())
}

fn reads(sys: &mut Sys, path: &str, text: &str) -> Result<()> {
    let now = sys.probe(&format!("cat {path}"))?;
    ensure!(now == text, "{path} holds '{now}', '{text}' was expected");
    Ok(())
}

/// `command` must refuse (exit 21) and say each of `says`.
fn refused(sys: &mut Sys, command: &str, says: &[&str]) -> Result<()> {
    let (code, output) = sys.code(&format!("{command} 2>&1"), Budget::Stage)?;
    ensure!(
        code == 21 && says.iter().all(|text| output.contains(text)),
        "`{command}` must refuse with exit 21 and say {says:?}; it exited {code}:\n{output}"
    );
    Ok(())
}

fn recab_json(sys: &mut Sys, arguments: &str) -> Result<Value> {
    let command = format!("recab --json {arguments} 2>/dev/null");
    let output = sys.ok(&command, Budget::Stage)?;
    parse_json(&command, &output)
}

/// jq into the other root, which is then the running one.
fn start_with_jq(machine: &mut Machine, mut sys: Sys, other: Slot) -> Result<Sys> {
    network(sys.console()?)?;
    sys.ok("recab copy 2>&1", Budget::Stage)?;
    install(&mut sys, "jq")?;
    sys.sh("recab boot-other 2>&1")?;
    restart(machine, sys, other)
}

pub(super) fn run_older_root(h: &Harness, run: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(run, InstallMode::Ab, ScenarioId::AbOlderRoot)?;
    let mut machine = Machine::new(h, run, ScenarioId::AbOlderRoot, run_dir)?;
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let second = first.other();
    let mount = recab::OTHER_MOUNT;

    // 1. jq, in the second root.
    let mut sys = start_with_jq(&mut machine, sys, second)?;

    // 2. micro, only in the first root.
    sys.sh("recab copy-when days 30 2>&1")?;
    install(&mut sys, "micro")?;
    ensure!(!has(&mut sys, mount, "jq")?, "root {first} has jq: it was copied over although `copy-when days 30` was set");
    let changes = recab_json(&mut sys, "changes")?;
    ensure!(changes["relation"] == "both", "each root has a program of its own, but `recab changes` says: {changes}");
    refused(&mut sys, "recab boot-other", &["is older", "jq"])?;
    let status = sys.status()?;
    ensure!(status["next_boot_once"].is_null(), "the refused boot-other picked a root: {status}");
    refused(&mut sys, "recab copy", &["has changes", "micro"])?;
    ensure!(has(&mut sys, mount, "micro")?, "the refused copy removed micro from root {first}");
    sys.sh("recab boot-other --older 2>&1")?;
    let mut sys = restart(&mut machine, sys, first)?;
    ensure!(has(&mut sys, "", "micro")? && !has(&mut sys, "", "jq")?, "root {first} should have micro and not jq");

    // 3. A hand change in the previous system.
    sys.sh("recab copy --discard-changes 2>&1")?;
    sys.sh("recab boot-other 2>&1")?;
    let mut sys = restart(&mut machine, sys, second)?;
    let record = sys.json(&format!("cat {OTHER_JSON}"))?;
    ensure!(record["holds"] == "previous", "root {first} should be recorded as the previous system: {record}");
    let by_hand = format!("{mount}/usr/share/ab-previous");
    write(&mut sys, &by_hand, "by hand")?;
    refused(&mut sys, "recab copy", &["has changes", "/usr/share/ab-previous"])?;
    reads(&mut sys, &by_hand, "by hand")?;
    sys.ok("recab copy --discard-changes 2>&1", Budget::Stage)?;
    sys.sh(&format!("test ! -e {by_hand}"))
        .context("recab copy --discard-changes left the hand-written file")?;

    // 4. A dropped change stays dropped.
    install(&mut sys, "jq")?;
    refused(&mut sys, "recab copy", &["jq"])?;
    sys.ok("recab copy --discard-changes 2>&1", Budget::Stage)?;
    install(&mut sys, "ripgrep")?;
    ensure!(has(&mut sys, mount, "rg")?, "ripgrep is not in root {first}");
    ensure!(!has(&mut sys, mount, "jq")?, "the dropped jq came back with the next Recipe install");
    sys.poweroff()?;

    Ok(format!(
        "{} boots: with a program of its own in each root, boot-other refused the older root {first} and copy refused to drop micro; --older started it; a hand change in the previous system stopped a copy; jq, dropped with --discard-changes, did not come back with the next Recipe install",
        machine.boots
    ))
}

/// `recab combine`, killed once `recipe replay` waits for the change lock the
/// scenario holds.
fn cut_off_combine(sys: &mut Sys, take: &str) -> Result<()> {
    sys.sh(&format!("rm -f {LOG} {PID} {RELEASE} && mkdir -p {CHANGE_DIR}"))?;
    sys.sh(&format!(
        "setsid flock {CHANGE_DIR}/change.lock -c \"while [ ! -e {RELEASE} ]; do sleep 0.2; done\" </dev/null >/dev/null 2>&1 &"
    ))?;
    let script = format!(
        "set -m; recab combine --take {take} > {LOG} 2>&1 < /dev/null & pid=$!; echo $pid > {PID}; \
         i=0; while ! grep -q 'Waiting for another system change' {LOG} && kill -0 $pid 2>/dev/null && [ $i -lt 1700 ]; do sleep 0.5; i=$((i+1)); done; \
         if grep -q 'Waiting for another system change' {LOG} && kill -9 -- -$pid; then echo killed; else echo ended; fi"
    );
    let out = sys.ok(&script, Budget::Stage)?;
    sys.sh(&format!("touch {RELEASE}"))?;
    if !out.lines().any(|line| line.trim() == "killed") {
        let log = sys.probe(&format!("cat {LOG}"))?;
        anyhow::bail!("`recab combine` was not cut off while recipe replay waited; it printed:\n{log}");
    }
    sys.ok(&format!("timeout 60 flock {RECAB_LOCK} -c true"), Budget::Stage)
        .context("recab's lock is still held after combine and its replay were killed")?;
    Ok(())
}

pub(super) fn run_combine(h: &Harness, run: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(run, InstallMode::Ab, ScenarioId::AbCombine)?;
    let mut machine = Machine::new(h, run, ScenarioId::AbCombine, run_dir)?;
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let second = first.other();
    let mount = recab::OTHER_MOUNT;

    // 1. Booted: first. After the copy both are the base. Into second: jq (no
    // copy before it, the roots are the same) and a file by hand. First has
    // nothing of its own, so second may be started.
    network(sys.console()?)?;
    sys.ok("recab copy 2>&1", Budget::Stage)?;
    install(&mut sys, "jq")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-clash"), "of the second root")?;
    sys.sh("recab boot-other 2>&1")?;
    let mut sys = restart(&mut machine, sys, second)?;

    // Booted: second, which has jq and ab-clash of its own. First is only
    // behind, and a root that is only behind is copied over before an install:
    // the files by hand go in first. Then each root has changes and micro goes
    // into first as it is.
    write(&mut sys, &format!("{mount}/usr/share/ab-hand"), "made by hand")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-clash"), "of the first root")?;
    install(&mut sys, "micro")?;
    ensure!(!has(&mut sys, mount, "jq")?, "root {first} was copied over before the install of micro");

    // 2. Combine into first, with the clash answered. The new base is second
    // as it is; first has micro, ab-hand and its ab-clash of its own.
    let clash = "file:/usr/share/ab-clash";
    refused(&mut sys, "recab combine", &[clash])?;
    let plan = recab_json(&mut sys, "combine --dry-run")?;
    ensure!(
        plan["clashes"].as_array().is_some_and(|c| c.len() == 1 && c[0]["id"] == clash),
        "`recab combine --dry-run` should name the one clash {clash}: {plan}"
    );
    sys.ok(&format!("recab combine --take {first} {clash} 2>&1"), Budget::Setup)?;
    // First is still the other root: what it is to have by hand once it runs.
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-first"), "of the first root")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-clash"), "of the first root")?;
    // Second, running, has nothing that first lacks.
    sys.sh("recab boot-other 2>&1")?;
    let mut sys = restart(&mut machine, sys, first)?;
    for program in ["jq", "micro"] {
        ensure!(has(&mut sys, "", program)?, "after combine and a restart, {program} is missing");
    }
    reads(&mut sys, "/usr/share/ab-hand", "made by hand")?;
    reads(&mut sys, "/usr/share/ab-clash", "of the first root")?;

    // 3. Booted: first, with micro and its files of its own. Second has
    // nothing of its own, so it is only behind: the files by hand go in first,
    // then ripgrep goes into it as it is.
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-second"), "of the second root")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-clash"), "of the second root")?;
    install(&mut sys, "ripgrep")?;
    ensure!(!has(&mut sys, mount, "micro")?, "root {second} was copied over before the install of ripgrep");

    // Combine into second, cut off and run again. The new base is first as it
    // is; second has ripgrep and ab-cut-second of its own.
    cut_off_combine(&mut sys, &format!("{first} file:/usr/share/ab-cut-clash"))?;
    refused(&mut sys, "recab boot-other", &[])?;
    refused(&mut sys, "recab copy", &["'recab combine' did not finish"])?;
    let finished = recab_json(&mut sys, "combine")?;
    ensure!(
        finished["changed"] == true && finished["notes"].to_string().contains("did not finish"),
        "the second `recab combine` should finish the first: {finished}"
    );
    sys.sh("recab boot-other 2>&1")?;
    let mut sys = restart(&mut machine, sys, second)?;
    for program in ["jq", "micro", "rg"] {
        ensure!(has(&mut sys, "", program)?, "after the finished combine and a restart, {program} is missing");
    }
    reads(&mut sys, "/usr/share/ab-hand", "made by hand")?;
    reads(&mut sys, "/usr/share/ab-clash", "of the first root")?;
    reads(&mut sys, "/usr/share/ab-cut-first", "of the first root")?;
    reads(&mut sys, "/usr/share/ab-cut-second", "of the second root")?;
    reads(&mut sys, "/usr/share/ab-cut-clash", "of the first root")?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: recab combine refused the clash until --take answered it, and root {first} then held jq, micro, the hand-made file and the chosen one; a combine killed during recipe replay left root {second} refused by boot-other and copy, and the next combine finished it with every change of both roots",
        machine.boots
    ))
}
