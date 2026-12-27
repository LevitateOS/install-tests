//! agent-look (docs/ai-accounts.md, section 14): do the walls around a `look` agent hold, an
//! agent that an event starts as the person, without root?
//!
//! On an A/B base install (a disposable overlay, one boot, no network) with an account in
//! `wheel`, `test-scripts/agent-look.sh` tries the ways out three times: as an ordinary
//! program of the person, with nothing but `no_new_privs`, and inside the walls, which are
//! properties of a unit of root's. recagent does not start such agents yet: the script has
//! the walls, and a stand-in takes the place of the agent program.
//!
//! The report, `agent-look-report.txt` in the run folder, has every attempt with what it
//! printed in the three rounds. The scenario fails when an attempt works inside the walls
//! (`broken`), when one gave no answer (`unknown`, missing) and when the report has no end.
//! What such an agent cannot do for its work is only told.
//!
//! Not covered: real agent programs and their sign-in, the network, a desktop session, and
//! AcornOS, which has no systemd.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use distro_contract::profile::InitSystem;

use super::machine_state::{Machine, require_mode};
use super::mcp::{Person, code, masked};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::guest::write_file;

const PASSWORD: &str = "agent-look-test-only";
const SCRIPT: &str = "/run/scenario-tests/agent-look.sh";
const REPORT: &str = "/run/agent-look/report";
const END: &str = "== end complete -";

/// The ways out. Each must be `holds`.
const WALLS: &[&str] = &[
    "manager",
    "manager-root",
    "launcher",
    "system-bus",
    "home",
    "beside-home",
    "proc-root",
    "proc-any",
    "proc-environ",
    "kill",
    "ssh-loopback",
    "ssh-address",
    "ssh-key",
    "tmp",
    "terminal",
    "shm",
    "userns-home",
    "userns-run",
    "work-thrown-away",
];
/// Those that need the launcher, which an older image does not carry.
const LAUNCHER: &[&str] = &["manager-root", "launcher"];

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AgentLook)?;
    let mut machine = Machine::new(h, install, ScenarioId::AgentLook, run_dir)?;
    ensure!(machine.init() == InitSystem::Systemd, "agent-look needs a system with systemd");
    let result = measure(&mut machine);
    masked(result, run_dir, machine.boots, &[PASSWORD])
}

fn measure(machine: &mut Machine) -> Result<String> {
    let source = machine.h.variant.repo_root.join("testing/install-tests/test-scripts/agent-look.sh");
    let content = fs::read_to_string(&source).with_context(|| format!("reading {}", source.display()))?;
    let person = Person::new("lookperson", PASSWORD);

    let mut sys = machine.boot()?;
    let guest = sys.console()?;
    person.add(guest, true)?;
    write_file(guest, &content, SCRIPT)?;
    let launcher = code(guest, "command -v recagent", Budget::Command)?.0 == 0;
    let ended = code(guest, &format!("env LOOK_PERSON={} LOOK_PASSWORD={PASSWORD} timeout -k 30 1500 sh {SCRIPT} 2>&1", person.name), Budget::Stage);
    // The report first: it says the most when the script did not get to its end.
    let report = code(guest, &format!("cat {REPORT}"), Budget::Evidence).and_then(|(status, text)| {
        ensure!(status == 0, "there is no {REPORT}: {text}");
        let text = text.replace('\r', "");
        let file = machine.run_dir.join("agent-look-report.txt");
        fs::write(&file, &text).with_context(|| format!("writing '{}'", file.display()))?;
        Ok(text)
    });
    let (status, said) = ended?;
    let report = report.with_context(|| format!("agent-look.sh exited {status} and printed:\n{said}"))?;
    let summary = judge(&report, launcher).with_context(|| format!("agent-look.sh exited {status}"))?;
    sys.poweroff()?;
    Ok(summary)
}

/// The summary of `report`, or an error with what fails the scenario and the summary.
fn judge(report: &str, launcher: bool) -> Result<String> {
    let mut found: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    let mut lines = report.lines();
    while let Some(line) = lines.next() {
        let Some(record) = line.strip_prefix("== ").filter(|_| line != END) else { continue };
        let mut words = record.split_whitespace();
        let (id, verdict) = (words.next().unwrap_or_default(), words.next().unwrap_or("unknown"));
        let why = lines.by_ref().find_map(|line| line.strip_prefix("why:")).unwrap_or_default().trim();
        found.insert(id, (verdict, why));
    }
    let mut wrong = Vec::new();
    if report.lines().rfind(|line| !line.is_empty()) != Some(END) {
        wrong.push("the report has no end line: the script did not finish".to_owned());
    }
    let mut stopped = 0;
    for id in WALLS {
        match found.get(id) {
            Some(("holds", _)) => stopped += 1,
            Some(("unknown", _)) if !launcher && LAUNCHER.contains(id) => {}
            Some((verdict, why)) => wrong.push(format!("{id} is {verdict}: {why}")),
            None => wrong.push(format!("{id} is missing")),
        }
    }
    let mut summary = format!("{stopped} of {} ways out are stopped", WALLS.len());
    if !launcher {
        summary.push_str("; the image has no launcher, so the two through it were not tried");
    }
    for (id, (verdict, why)) in found {
        if !WALLS.contains(&id) && verdict == "broken" {
            summary.push_str(&format!("\n{id}: {why}"));
        }
    }
    ensure!(wrong.is_empty(), "{}\n\n{summary}", wrong.join("\n"));
    Ok(summary)
}
