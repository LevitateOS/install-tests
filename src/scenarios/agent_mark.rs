//! agent-mark (docs/ai-accounts.md, section 12, step 1): does the mark, a
//! cgroup of root's plus a check in sudo's PAM step, work on this system, and
//! which of the holes of section 11 are real?
//!
//! On an A/B base install (a disposable overlay, one boot, no network), with an
//! account in `wheel` and one outside it made for the test,
//! `test-scripts/agent-mark.sh` installs a stand-in (nothing of the design is
//! built) and probes it:
//!
//! 1. With systemd: `sudo` inside and outside a mark and in its other forms,
//!    the group, who can get into a mark, where a sudo from a mark lands and
//!    what `cgroup.kill` ends, what sudo-rs remembers, reaching a marked
//!    process, callers a launcher must refuse, marks that outlive the agent,
//!    polkit and the journal, with the design's fixes apart and together.
//! 2. With OpenRC: a mark made by hand, who can get into it, reaching a marked
//!    process, what doas does in it and what `cgroup.kill` ends. Facts only,
//!    but for the person not getting in.
//!
//! The script measures: each probe writes a verdict (`holds`, `broken`,
//! `hole N`, `unknown`) to its report, saved as `agent-mark-report.txt` in the
//! run folder. The scenario fails when a probe the design stands on is
//! `broken`, `unknown` or missing, when the report has no end, or when it has a
//! probe that is not listed here or has one twice. Everything else is reported.
//!
//! Not covered: the launcher and its ledger (not built), desktop notices,
//! desktop apps, Plasma and LXQt, bubblewrap and container callers, event units
//! over a restart and recmcp runs.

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
use crate::story::mask;

const PASSWORD: &str = "agent-mark-test-only";
const SCRIPTS: [&str; 3] = ["agent-mark.sh", "lib/agent-mark/systemd.sh", "lib/agent-mark/openrc.sh"];
/// Where they go in the guest. The script's own folder is /run/agent-mark, which it empties.
const GUEST_DIR: &str = "/run/scenario-tests";
const REPORT: &str = "/run/agent-mark/report";
const END: &str = "== end complete -";
/// Seconds for the whole script, under [`Budget::Stage`], so that a script that hangs
/// still leaves the console free to fetch its report. Every probe has limits of its own.
const LIMIT: u32 = 3300;

/// What a probe's verdict does to the scenario.
#[derive(Clone, Copy, PartialEq)]
enum Need {
    /// The design stands on it: `broken`, `unknown` and a missing probe fail.
    Holds,
    /// The answer is a fact either way: only no answer (`unknown`, missing) fails.
    Answer,
    /// Reported.
    Told,
}
use Need::{Answer, Holds, Told};

const SYSTEMD: &[(&str, Need)] = &[
    ("sudo-in-mark", Holds),
    ("sudo-outside", Holds),
    ("variant-i", Told),
    ("variant-s", Told),
    ("variant-other", Told),
    ("variant-no-terminal", Told),
    ("variant-edit", Told),
    ("variant-n", Told),
    ("variant-n-option", Told),
    ("not-in-wheel", Holds),
    ("wheel-removed", Holds),
    ("join-write", Holds),
    ("join-attach", Holds),
    ("join-delegated", Told),
    ("join-user-unit", Holds),
    ("other-uid", Holds),
    // Leaving the mark is hole 4, a fact the fix is measured against.
    ("root-lands", Answer),
    ("root-killed", Told),
    ("root-lands-fixed", Told),
    ("root-killed-fixed", Told),
    ("unit-from-mark", Told),
    ("remember-terminal", Told),
    ("remember-parent", Told),
    ("remember-timeout-0", Told),
    ("remember-own-session", Told),
    ("fixes-sudo-n", Holds),
    ("fixes-root-stays", Holds),
    ("fixes-root-killed", Holds),
    ("fixes-same-terminal", Holds),
    ("fixes-own-sudo", Holds),
    ("fixes-wheel-removed", Holds),
    ("ptrace-scope", Told),
    ("environ-outside", Told),
    ("mem-outside", Holds),
    ("mem-userns", Told),
    ("own-group", Told),
    ("own-group-userns", Told),
    ("own-group-sudo", Told),
    ("caller-no-new-privs", Told),
    ("caller-userns", Told),
    ("outlive-service", Told),
    ("outlive-process-mode", Told),
    ("outlive-scope", Told),
    ("polkit", Told),
    ("journal-names", Told),
    ("journal-names-fixed", Told),
    ("journal-sealed", Told),
    ("journal-delete", Told),
    ("journal-can-seal", Told),
];

/// AcornOS comes later (section 12, step 7).
const OPENRC: &[(&str, Need)] = &[
    ("cgroup-v2", Told),
    ("join-write", Holds),
    ("ptrace-scope", Told),
    ("environ-outside", Told),
    ("mem-outside", Told),
    ("mem-userns", Told),
    ("doas-pam", Told),
    ("doas-in-mark", Told),
    ("doas-child-lands", Told),
    ("doas-child-killed", Told),
];

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AgentMark)?;
    let mut machine = Machine::new(h, install, ScenarioId::AgentMark, run_dir)?;
    let result = measure(&mut machine);
    masked(result, run_dir, machine.boots, &[PASSWORD])
}

fn measure(machine: &mut Machine) -> Result<String> {
    let init = machine.init();
    let scripts = machine.h.variant.repo_root.join("testing/install-tests/test-scripts");
    let me = Person::new("markperson", PASSWORD);
    let other = Person::new("markother", PASSWORD);

    let mut sys = machine.boot()?;
    let guest = sys.console()?;
    me.add(guest, true)?;
    other.add(guest, false)?;
    for name in SCRIPTS {
        let source = scripts.join(name);
        let content = fs::read_to_string(&source).with_context(|| format!("reading {}", source.display()))?;
        write_file(guest, &content, &format!("{GUEST_DIR}/{name}"))?;
    }

    let command = format!(
        "env SCENARIO_INIT={} MARK_PERSON={} MARK_OTHER={} MARK_PASSWORD={PASSWORD} timeout -k 30 {LIMIT} sh {GUEST_DIR}/{} 2>&1",
        init.as_str(),
        me.name,
        other.name,
        SCRIPTS[0]
    );
    let ended = code(guest, &command, Budget::Stage);
    // The report first: it says the most when the script did not get to its end.
    let report = code(guest, &format!("cat {REPORT}"), Budget::Evidence).and_then(|(status, text)| {
        ensure!(status == 0, "there is no {REPORT}: {text}");
        let text = mask(&text.replace('\r', ""), &[PASSWORD]);
        let file = machine.run_dir.join("agent-mark-report.txt");
        fs::write(&file, &text).with_context(|| format!("writing '{}'", file.display()))?;
        Ok(text)
    });
    let (status, said) = ended?;
    let report = report.with_context(|| format!("agent-mark.sh exited {status} and printed:\n{said}"))?;
    let summary = judge(init, &report).with_context(|| format!("agent-mark.sh exited {status}"))?;
    sys.poweroff()?;
    Ok(summary)
}

/// The summary of `report`, or an error with what fails the scenario and the summary.
fn judge(init: InitSystem, report: &str) -> Result<String> {
    let expected = match init {
        InitSystem::Systemd => SYSTEMD,
        InitSystem::Openrc => OPENRC,
    };
    // `== ID VERDICT HOLE`, then `why:`. What a probe observed is indented.
    let mut found: BTreeMap<&str, (String, &str)> = BTreeMap::new();
    let mut wrong = Vec::new();
    let mut lines = report.lines();
    while let Some(line) = lines.next() {
        let Some(record) = line.strip_prefix("== ").filter(|_| line != END) else { continue };
        let mut words = record.split_whitespace();
        let id = words.next().unwrap_or_default();
        let verdict = match (words.next(), words.next()) {
            (Some("hole"), Some(number)) => format!("hole {number}"),
            (Some(word), _) => word.to_owned(),
            _ => "unknown".to_owned(),
        };
        let why = lines.by_ref().find_map(|line| line.strip_prefix("why:")).unwrap_or_default().trim();
        if !expected.iter().any(|(name, _)| *name == id) {
            wrong.push(format!("the report has the probe {id}, which the scenario does not know"));
        }
        if found.insert(id, (verdict, why)).is_some() {
            wrong.push(format!("the report has the probe {id} twice"));
        }
    }
    if report.lines().rfind(|line| !line.is_empty()) != Some(END) {
        wrong.push("the report has no end line: the script did not finish".to_owned());
    }

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut told = String::new();
    for &(id, need) in expected {
        let (verdict, why) = found.get(id).map_or(("missing", "the report does not have it"), |(v, w)| (v.as_str(), w));
        let kind = if verdict.starts_with("hole ") { "hole" } else { verdict };
        *counts.entry(kind).or_default() += 1;
        if verdict != "holds" {
            told.push_str(&format!("\n{id}: {verdict}: {why}"));
        }
        let fails = match need {
            Holds => !(verdict == "holds" || kind == "hole"),
            Answer => !(verdict == "holds" || verdict == "broken" || kind == "hole"),
            Told => false,
        };
        if fails {
            wrong.push(format!("{id} is {verdict}"));
        }
    }
    let counts: Vec<String> = counts.iter().map(|(verdict, count)| format!("{count} {verdict}")).collect();
    let summary = format!("{} probes: {}{told}", expected.len(), counts.join(", "));
    ensure!(wrong.is_empty(), "{}\n\n{summary}", wrong.join("\n"));
    Ok(summary)
}
