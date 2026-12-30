//! ab-older-root and ab-combine (tools/recab/REQUIREMENTS.md, REQ-5, REQ-9 to
//! REQ-11): both roots have changes of their own. The other root is open, a copy
//! keeps what it has, and only `--fresh` throws it away.
//!
//! Each runs on the install run's disk (a disposable overlay), booted from the
//! first root. The Recipe installs reach the internet.
//!
//! ab-older-root:
//!
//! 1. `recipe --system install jq` into the second root, which is started.
//! 2. `recipe --system install micro` goes into the first root as it is, without a
//!    question, although that root lacks jq. `recab boot-other` warns that the
//!    first root is older and names jq; `--older` starts it: micro, no jq.
//! 3. `recab merge` brings micro to the second root, which keeps its jq. It is
//!    started and has both.
//! 4. A bad change: ripgrep goes into the first root and its `/sbin/init` is
//!    removed, so it cannot start. `recab copy --fresh` drops all of it, and
//!    neither the next Recipe install nor the next copy brings it back.
//!
//! ab-combine:
//!
//! 1. A program of the scenario's own, `ab-program` 0.1, goes into both roots:
//!    installed, started, and copied to the root that is the first one from
//!    here on. jq goes into the second root, with a file by hand, and the
//!    program's file under `/usr` is changed by hand there; it is started. The
//!    first root gets micro, `ab-program` 0.2, a file made by hand, and other
//!    content for the second root's file.
//! 2. `recab merge` stops at the two clashes, one of them `package:ab-program`,
//!    writes nothing, and its JSON error carries the plan. `--take` keeps the
//!    first root's side of both. After the restart into the first root it has
//!    jq, micro, the program's 0.2 without the change by hand, and every file.
//! 3. The second root gets ripgrep and files by hand, one of them a clash.
//!    `recab merge`, taking the running root's side, is killed while
//!    `recipe replay` waits for Recipe's change lock. The half-made root
//!    cannot be started. `recab merge` again finishes it, and after a restart it
//!    has every change.
//!
//! A file is only written into a root while it is the other one: the running
//! root is locked.

use anyhow::{Context, Result, ensure};
use recab::Slot;
use recqemu::shell_quote;
use serde_json::{Value, json};
use std::path::Path;

use super::guest_shell::{json as parse_json, network};
use super::machine_state::{Machine, Sys, require_mode};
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
/// ab-combine's own program: a system output, so that its file is one of the
/// root's `/usr` and not of Recipe's profile.
const PROGRAM: &str = "ab-program";
const PROGRAM_FILE: &str = "/usr/share/ab-program/version";
const PROGRAM_RECIPE: &str = r#"const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ system: "directory" }, network: [], timeout_secs: 300 };
const PACKAGE = #{ name: "ab-program", version: "@VERSION@", description: "ab-combine: a program with one file under /usr" };

fn build(src, out) {
    mkdir(join_path(out, "usr/share/ab-program"));
    write_file(join_path(out, "usr/share/ab-program/version"), "@VERSION@\n");
}
"#;

/// Restart and wait until the root that came up is the boot default.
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

/// The recipe of ab-combine's program at `version`, written in the guest: its path.
fn program(sys: &mut Sys, version: &str) -> Result<String> {
    let path = format!("/run/{PROGRAM}.rhai");
    let recipe = PROGRAM_RECIPE.replace("@VERSION@", version);
    sys.sh(&format!("printf '%s' {} > {path}", shell_quote(&recipe)))?;
    Ok(path)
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
    sys.ok("recab merge 2>&1", Budget::Stage)?;
    install(&mut sys, "jq")?;
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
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

    // 2. micro, only in the first root, which is behind.
    install(&mut sys, "micro")?;
    ensure!(!has(&mut sys, mount, "jq")?, "root {first} has jq: something copied the booted root before the install");
    let changes = recab_json(&mut sys, "changes")?;
    ensure!(changes["relation"] == "both", "each root has a program of its own, but `recab changes` says: {changes}");
    refused(&mut sys, "recab boot-other", &["is older", "jq", "--older"])?;
    let status = sys.status()?;
    ensure!(status["next_boot_once"].is_null(), "the refused boot-other picked a root: {status}");
    sys.sh("recab boot-other --older 2>&1")?;
    let mut sys = restart(&mut machine, sys, first)?;
    ensure!(has(&mut sys, "", "micro")? && !has(&mut sys, "", "jq")?, "root {first} should have micro and not jq");

    // 3. The copy keeps what the second root has.
    let copied = recab_json(&mut sys, "merge")?;
    ensure!(copied["put_back"] == json!(["package:jq"]), "recab merge should put jq back into root {second}: {copied}");
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
    let mut sys = restart(&mut machine, sys, second)?;
    ensure!(has(&mut sys, "", "micro")? && has(&mut sys, "", "jq")?, "root {second} should have micro and jq");

    // 4. A bad change is thrown away.
    install(&mut sys, "ripgrep")?;
    let by_hand = format!("{mount}/usr/share/ab-bad");
    write(&mut sys, &by_hand, "by hand")?;
    sys.sh(&format!("rm {mount}/sbin/init && sync"))?;
    refused(&mut sys, "recab boot-other", &["cannot start"])?;
    sys.ok("recab copy --fresh 2>&1", Budget::Stage)?;
    install(&mut sys, "fd")?;
    let copied = recab_json(&mut sys, "merge")?;
    ensure!(copied["put_back"] == json!(["package:fd"]), "after recab copy --fresh only fd is root {first}'s own: {copied}");
    ensure!(has(&mut sys, mount, "fd")? && has(&mut sys, mount, "jq")?, "fd or jq is not in root {first}");
    ensure!(!has(&mut sys, mount, "rg")?, "the dropped ripgrep came back");
    sys.sh(&format!("test ! -e {by_hand} && test -e {mount}/sbin/init"))
        .context("recab copy --fresh left the hand-written file or no init")?;
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
    let sys = restart(&mut machine, sys, first)?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: micro went into the older root {first} without a question; boot-other warned that it lacks jq and --older started it; recab merge kept jq in root {second} and brought micro; a broken root {first} with ripgrep was made whole by recab copy --fresh, ripgrep did not come back with the next install and copy, and it started",
        machine.boots
    ))
}

/// `recab merge`, killed once `recipe replay` waits for the change lock the
/// scenario holds.
fn cut_off_copy(sys: &mut Sys, take: &str) -> Result<()> {
    sys.sh(&format!("rm -f {LOG} {PID} {RELEASE} && mkdir -p {CHANGE_DIR}"))?;
    sys.sh(&format!(
        "setsid flock {CHANGE_DIR}/change.lock -c \"while [ ! -e {RELEASE} ]; do sleep 0.2; done\" </dev/null >/dev/null 2>&1 &"
    ))?;
    let script = format!(
        "set -m; recab merge --take {take} > {LOG} 2>&1 < /dev/null & pid=$!; echo $pid > {PID}; \
         i=0; while ! grep -q 'Waiting for another system change' {LOG} && kill -0 $pid 2>/dev/null && [ $i -lt 1700 ]; do sleep 0.5; i=$((i+1)); done; \
         if grep -q 'Waiting for another system change' {LOG} && kill -9 -- -$pid; then echo killed; else echo ended; fi"
    );
    let out = sys.ok(&script, Budget::Stage)?;
    sys.sh(&format!("touch {RELEASE}"))?;
    if !out.lines().any(|line| line.trim() == "killed") {
        let log = sys.probe(&format!("cat {LOG}"))?;
        anyhow::bail!("`recab merge` was not cut off while recipe replay waited; it printed:\n{log}");
    }
    sys.ok(&format!("timeout 60 flock {RECAB_LOCK} -c true"), Budget::Stage)
        .context("recab's lock is still held after recab merge and its replay were killed")?;
    Ok(())
}

pub(super) fn run_combine(h: &Harness, run: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(run, InstallMode::Ab, ScenarioId::AbCombine)?;
    let mut machine = Machine::new(h, run, ScenarioId::AbCombine, run_dir)?;
    let mut sys = machine.boot()?;
    let second = sys.booted()?;
    let first = second.other();
    let mount = recab::OTHER_MOUNT;

    // 1. The program's 0.1 goes into the root that is not running, which is
    // started and is first from here on.
    network(sys.console()?)?;
    let path = program(&mut sys, "0.1")?;
    install(&mut sys, &path)?;
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
    let mut sys = restart(&mut machine, sys, first)?;

    // Booted: first. After the copy both are the base, each with the program.
    // Into second: jq (no copy before it, the roots are the same), a file by
    // hand and a change by hand to the program's file. First has nothing of its
    // own, so second may be started.
    sys.ok("recab merge 2>&1", Budget::Stage)?;
    install(&mut sys, "jq")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-clash"), "of the second root")?;
    write(&mut sys, &format!("{mount}{PROGRAM_FILE}"), "changed by hand")?;
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
    let mut sys = restart(&mut machine, sys, second)?;

    // Booted: second, which has jq, ab-clash and the program's file of its own.
    write(&mut sys, &format!("{mount}/usr/share/ab-hand"), "made by hand")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-clash"), "of the first root")?;
    install(&mut sys, "micro")?;
    let path = program(&mut sys, "0.2")?;
    install(&mut sys, &path)?;
    ensure!(!has(&mut sys, mount, "jq")?, "root {first} was copied over before the installs into it");

    // 2. Copy into first, with the clashes answered. The new base is second
    // as it is; first has micro, the program's 0.2, ab-hand and its ab-clash of
    // its own.
    let clash = "file:/usr/share/ab-clash";
    let package = format!("package:{PROGRAM}");
    refused(&mut sys, "recab merge", &[clash, &package, "--take"])?;
    let (code, output) = sys.code("recab --json merge 2>&1 >/dev/null", Budget::Stage)?;
    ensure!(code == 21, "`recab --json merge` with clashes exited {code}:\n{output}");
    let plan = parse_json("recab --json merge", &output)?["plan"].take();
    ensure!(
        !has(&mut sys, mount, "jq")? && has(&mut sys, mount, "micro")?,
        "the stopped copy wrote into root {first}"
    );
    let clashes = plan["clashes"].as_array().context("the error has no plan with clashes")?;
    let of_program = clashes.iter().find(|c| c["id"] == package.as_str());
    ensure!(
        clashes.len() == 2 && clashes.iter().any(|c| c["id"] == clash) && of_program.is_some(),
        "the plan should name the two clashes {clash} and {package}: {plan}"
    );
    let dry = recab_json(&mut sys, "merge --dry-run")?;
    ensure!(dry["clashes"] == plan["clashes"], "`recab merge --dry-run` gives other clashes than the error: {dry}");
    let side = |root: Slot| of_program.map(|c| c[root.to_string().as_str()].clone()).unwrap_or_default();
    let by_hand = format!("0.1, with {PROGRAM_FILE} changed by hand");
    ensure!(
        side(second)["description"] == by_hand.as_str() && side(first)["version"] == "0.2",
        "the clash {package} should read '{by_hand}' for root {second} and 0.2 for root {first}: {plan}"
    );
    sys.ok(&format!("recab merge --take {first} {clash} --take {first} {package} 2>&1"), Budget::Setup)?;
    // First is still the other root: what it is to have by hand once it runs.
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-first"), "of the first root")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-clash"), "of the first root")?;
    // Second, running, has nothing that first lacks.
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
    let mut sys = restart(&mut machine, sys, first)?;
    for program in ["jq", "micro"] {
        ensure!(has(&mut sys, "", program)?, "after the copy and a restart, {program} is missing");
    }
    reads(&mut sys, "/usr/share/ab-hand", "made by hand")?;
    reads(&mut sys, "/usr/share/ab-clash", "of the first root")?;
    reads(&mut sys, PROGRAM_FILE, "0.2")?;

    // 3. Booted: first, with micro and its files of its own. Second gets changes.
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-second"), "of the second root")?;
    write(&mut sys, &format!("{mount}/usr/share/ab-cut-clash"), "of the second root")?;
    install(&mut sys, "ripgrep")?;
    ensure!(!has(&mut sys, mount, "micro")?, "root {second} was copied over before the install of ripgrep");

    // Copy into second, cut off and run again. The new base is first as it
    // is; second has ripgrep and ab-cut-second of its own.
    cut_off_copy(&mut sys, &format!("{first} file:/usr/share/ab-cut-clash"))?;
    refused(&mut sys, "recab boot-other", &[])?;
    let finished = recab_json(&mut sys, "merge")?;
    ensure!(
        finished["put_back"].to_string().contains("package:ripgrep"),
        "the second `recab merge` should finish the first: {finished}"
    );
    sys.ok("recab boot-other 2>&1", Budget::Stage)?;
    let mut sys = restart(&mut machine, sys, second)?;
    for program in ["jq", "micro", "rg"] {
        ensure!(has(&mut sys, "", program)?, "after the finished copy and a restart, {program} is missing");
    }
    reads(&mut sys, "/usr/share/ab-hand", "made by hand")?;
    reads(&mut sys, "/usr/share/ab-clash", "of the first root")?;
    reads(&mut sys, "/usr/share/ab-cut-first", "of the first root")?;
    reads(&mut sys, "/usr/share/ab-cut-second", "of the second root")?;
    reads(&mut sys, "/usr/share/ab-cut-clash", "of the first root")?;
    reads(&mut sys, PROGRAM_FILE, "0.2")?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: recab merge stopped at a file clash and a program changed by hand in one root and updated in the other, wrote nothing until --take answered both, and root {first} then held jq, micro, the program's 0.2, the hand-made file and the chosen one; a copy killed during recipe replay left root {second} refused by boot-other, and the next copy finished it with every change of both roots",
        machine.boots
    ))
}
