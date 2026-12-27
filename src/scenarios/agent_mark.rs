//! agent-mark (docs/ai-accounts.md, section 12, step 1): does the mark, a
//! cgroup of root's plus a check in sudo's PAM step, work on this system, and
//! which of the holes of section 11 are real?
//!
//! On an A/B base install (a disposable overlay, one boot, no network), or with
//! `--from-release <os>-<serial>` on an A/B desktop install of that published
//! release from its own ISO, with an account in `wheel` and one outside it made
//! for the test, `test-scripts/agent-mark.sh` puts the check into sudo's PAM
//! step and probes it. With systemd the check is the real program, `recagent-check`
//! (`tools/recagent`), behind a wrapper that logs each call: the image's own,
//! or else this checkout's static musl build, copied into the guest. The sudoers
//! settings of marked processes are the image's too, or else the repository's
//! file. These marks are made by hand. The last probes go through the launcher,
//! `recagent run`, with nothing wrapped: the image's, or else this checkout's
//! programs and units, copied in the same way.
//!
//! 1. With systemd: `sudo` inside and outside a mark and in its other forms,
//!    the group, who can get into a mark, where a sudo from a mark lands and
//!    what `cgroup.kill` ends, what sudo-rs remembers, reaching a marked
//!    process, callers a launcher must refuse, marks that outlive the agent,
//!    polkit and the journal, with the design's fixes apart and together; a
//!    sudo inside the sudo of a mark, what the program answers when it is run
//!    outside sudo, a mark without its group, `ptrace_scope` 0, and the person's
//!    own sudo memory. Then the launcher (`lib/agent-mark/launcher.sh`): what it
//!    gives a program and what it keeps from others, the record, how a mark
//!    ends, whom it refuses, and clients that mean harm. Then seeing and
//!    stopping: `recagent list`, `stop` and `resume`, the ledger of what an AI
//!    left with systemd, and the notice at login. Last, agents that start by
//!    themselves (`lib/agent-mark/events.sh`): who makes a rule, what an event
//!    starts, the walls of `look` from both sides, the limits, the messages and
//!    every way to end it. A stand-in agent takes the place of a real one, and a
//!    stand-in for recmcp sends the events, but for one that really happens.
//! 2. With OpenRC (`lib/agent-mark/without-systemd.sh`) recagent makes the marks and the
//!    walls itself, so nothing is made by hand: the image's own programs, the launcher, the
//!    record, `list`, `stop` and its ledger, the notice, the rules, every way out of `look`,
//!    the real recmcp without rights, and the service. The `container` scenario runs the same
//!    script in AcornOCI.
//!
//! The script measures: each probe writes a verdict (`holds`, `broken`,
//! `hole N`, `unknown`) to its report, saved as `agent-mark-report.txt` in the
//! run folder. The published install is made once, kept in
//! `.artifacts/releases-cache/<os>-<serial>/installed-ab-desktop/` and only
//! booted through overlays. It is made again unless its file `complete`, written
//! when the install has finished, names the digest of the release's signed
//! manifest. The scenario fails when a probe the design stands on is
//! `broken`, `unknown` or missing, when the report has no end, or when it has a
//! probe that is not listed here or has one twice. Everything else is reported.
//!
//! Not covered: a stop over a real restart (one boot), desktop notices, the password
//! given in a window, desktop apps, Plasma and LXQt, container callers, recmcp runs, the
//! rules and their limits over a real restart, and real agent programs behind the
//! walls of `look`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::profile::{Flavour, InitSystem};
use recqemu::Guest;
use sha2::{Digest as _, Sha256};

use super::machine_state::{Machine, require_mode};
use super::mcp::{Person, code, masked, sh};
use super::uefi::install_published;
use super::{Harness, InstallMode, InstallRun, ScenarioId, overlay_disk};
use crate::budget::Budget;
use crate::guest::write_file;
use crate::release_cache::{self, Want};
use crate::story::mask;

const PASSWORD: &str = "agent-mark-test-only";
const SCRIPTS: [&str; 4] =
    ["agent-mark.sh", "lib/agent-mark/systemd.sh", "lib/agent-mark/launcher.sh", "lib/agent-mark/events.sh"];
/// The scripts where recagent makes the marks itself.
pub(super) const WITHOUT_SYSTEMD: [&str; 2] = ["agent-mark.sh", "lib/agent-mark/without-systemd.sh"];
/// The ways out of `look` that [`WITHOUT_SYSTEMD`] tries, one file for rustc.
const DOORS: &str = "testing/install-tests/test-scripts/lib/agent-mark/look-doors.rs";
/// Where they go in the guest. The script's own folder is /run/agent-mark, which it empties.
const GUEST_DIR: &str = "/run/scenario-tests";
/// The check as the images of the systems with systemd carry it, and what it is built for
/// where they do not.
const SHIPPED_CHECK: &str = "/usr/libexec/recagent/recagent-check";
/// The launcher as the images of those systems carry it, and what is copied in where they do
/// not: the other programs of recagent and the files of `tools/recagent/dist`.
const SHIPPED_LAUNCHER: &str = "/usr/libexec/recagent/recagent-launcher";
const LAUNCHER_PROGRAMS: [&str; 3] = ["recagent", "recagent-launcher", "recagent-start"];
const LAUNCHER_FILES: [&str; 10] = [
    "recagent.socket",
    "recagent@.service",
    "recagent-stop.socket",
    "recagent-stop@.service",
    "recagent-rules.socket",
    "recagent-watch.path",
    "recagent-watch.service",
    "recagent.conf",
    "recagent-notice.sh",
    "org.levitateos.recagent.policy",
];
/// The sudoers file of marked processes, as the images of those systems carry it.
pub(super) const SUDOERS: &str = "distro/builder/os-recipes/sudo-rs/agent-mark.sudoers";
const TARGET: &str = "x86_64-unknown-linux-musl";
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
    ("fixes-own-memory", Holds),
    ("check-group", Holds),
    ("check-ptrace-scope", Holds),
    ("root-nested", Told),
    ("fixes-nested-sudo", Holds),
    ("check-direct", Holds),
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
    ("launch-sudo", Holds),
    ("launch-mark", Holds),
    ("launch-session", Holds),
    ("launch-status", Holds),
    ("launch-streams", Holds),
    ("launch-exact", Holds),
    ("launch-size", Holds),
    ("launch-private", Holds),
    ("launch-record", Holds),
    ("launch-daemon", Holds),
    ("launch-client-killed", Holds),
    ("launch-parent", Holds),
    ("refuse-root", Holds),
    ("refuse-not-wheel", Holds),
    ("refuse-no-new-privs", Holds),
    ("refuse-userns", Holds),
    // Neither system ships bubblewrap.
    ("refuse-bubblewrap", Told),
    ("refuse-bounding-set", Holds),
    ("refuse-ptrace-scope", Holds),
    ("refuse-in-mark", Holds),
    ("ask-password", Holds),
    ("ask-remembered", Holds),
    ("ask-yes", Holds),
    ("open-start", Holds),
    ("open-direct", Holds),
    ("open-refused", Holds),
    ("open-window", Holds),
    ("open-second", Holds),
    ("launch-bad-clients", Holds),
    ("launch-changed-file", Holds),
    ("look-list", Holds),
    ("stop-marks", Holds),
    ("stop-su", Holds),
    ("stop-refuses", Holds),
    ("stop-race", Holds),
    ("stop-sudo", Holds),
    ("stop-ledger", Holds),
    ("stop-own-unit", Holds),
    // A slow host makes every program slower.
    ("ledger-time", Told),
    ("stop-anywhere", Holds),
    ("stop-others", Holds),
    ("resume-password", Holds),
    ("notice-once", Holds),
    ("record-full", Holds),
    // Only a recmcp that knows `events` can answer.
    ("events-real", Told),
    ("rules-root", Holds),
    ("rules-bad", Holds),
    ("watch-runs", Holds),
    ("event-look", Holds),
    ("event-bad", Holds),
    ("look-walls", Holds),
    ("event-fix", Holds),
    ("event-waits", Holds),
    ("event-limits", Holds),
    ("event-held", Holds),
    ("event-longest", Holds),
    ("event-untold", Holds),
    ("rules-stop", Holds),
    ("stop-watcher", Holds),
    ("rules-gone", Holds),
];

/// AcornOS and AcornOCI.
const SHARED: &[(&str, Need)] = &[
    ("run-root", Holds),
    ("run-exact", Holds),
    ("mark-closed", Holds),
    ("run-ends", Holds),
    ("run-refuses", Holds),
    ("open-start", Holds),
    ("list", Holds),
    ("stop", Holds),
    ("stop-others", Holds),
    ("notice", Holds),
    ("events-real", Holds),
    ("rules-root", Holds),
    ("rules-events", Holds),
    ("event-look", Holds),
    ("look-walls", Holds),
    ("event-fix", Holds),
    ("event-limits", Holds),
    ("rules-stop", Holds),
];

/// AcornOS alone.
const OPENRC: &[(&str, Need)] = &[
    ("ask-password", Holds),
    ("ask-remembered", Holds),
    ("open-direct", Holds),
    ("environ-outside", Told),
    ("mem-outside", Holds),
    ("ptrace-scope", Holds),
    ("own-sudo", Holds),
    ("stop-ledger", Holds),
    ("recmcp-in-mark", Holds),
    ("service", Holds),
];

/// The probes of a system with this init, or of the container.
fn expected(init: Option<InitSystem>) -> Vec<(&'static str, Need)> {
    match init {
        Some(InitSystem::Systemd) => SYSTEMD.to_vec(),
        Some(InitSystem::Openrc) => [SHARED, OPENRC].concat(),
        None => SHARED.to_vec(),
    }
}

/// This checkout's static musl build of recagent's `program`.
fn binary(repo: &Path, program: &str) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join("target"))
        .join(TARGET)
        .join("release")
        .join(program)
}

/// All of them, as [`build_programs`] makes them.
pub(super) fn binaries(repo: &Path) -> Vec<PathBuf> {
    ["recagent-check"].iter().chain(&LAUNCHER_PROGRAMS).map(|program| binary(repo, program)).collect()
}

/// Builds [`binaries`].
pub(super) fn build_programs(repo: &Path) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let build = Command::new(&cargo)
        .args(["build", "--release", "-p", "recagent", "--target", TARGET])
        .current_dir(repo)
        .output()
        .context("running `cargo build -p recagent` (the agent-mark scenario needs the programs this checkout builds)")?;
    ensure!(
        build.status.success(),
        "`cargo build --release -p recagent --target {TARGET}` failed ({}); the target comes from `rustup target add {TARGET}`:\n{}",
        build.status,
        String::from_utf8_lossy(&build.stderr)
    );
    Ok(())
}

/// Compiles [`DOORS`] into `folder`.
pub(super) fn build_doors(repo: &Path, folder: &Path) -> Result<PathBuf> {
    let program = folder.join("look-doors");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let build = Command::new(&rustc)
        .args(["--edition", "2021", "-O", "-C", "strip=symbols", "--target", TARGET, "-o"])
        .arg(&program)
        .arg(repo.join(DOORS))
        .output()
        .context("running rustc for look-doors")?;
    ensure!(build.status.success(), "rustc failed on {DOORS}:\n{}", String::from_utf8_lossy(&build.stderr));
    Ok(program)
}

/// Copies this checkout's `program` to `path` in the guest.
fn copy_program(guest: &mut dyn Guest, repo: &Path, program: &str, path: &str) -> Result<()> {
    copy_file(guest, &binary(repo, program), path)
}

fn copy_file(guest: &mut dyn Guest, binary: &Path, path: &str) -> Result<()> {
    let content = fs::read(binary).with_context(|| format!("reading {}", binary.display()))?;
    write_file(guest, &STANDARD.encode(&content), &format!("{path}.b64"))?;
    let copied = sh(guest, &format!("base64 -d {path}.b64 > {path} && rm {path}.b64 && chmod 755 {path} && sha256sum {path}"))?;
    let wanted = format!("{:x}", Sha256::digest(&content));
    ensure!(
        copied.split_whitespace().next() == Some(wanted.as_str()),
        "the copy at {path} in the guest differs from {}: {copied}",
        binary.display()
    );
    Ok(())
}

/// The folder with the launcher in the guest, or nothing when the image has its own.
fn guest_launcher(guest: &mut dyn Guest, repo: &Path) -> Result<String> {
    if code(guest, &format!("test -x {SHIPPED_LAUNCHER}"), Budget::Command)?.0 == 0 {
        return Ok(String::new());
    }
    let folder = format!("{GUEST_DIR}/launcher");
    for name in LAUNCHER_FILES {
        let source = repo.join("tools/recagent/dist").join(name);
        let content = fs::read_to_string(&source).with_context(|| format!("reading {}", source.display()))?;
        write_file(guest, &content, &format!("{folder}/{name}"))?;
    }
    for program in LAUNCHER_PROGRAMS {
        copy_program(guest, repo, program, &format!("{folder}/{program}"))?;
    }
    sh(guest, &format!("chmod 755 {GUEST_DIR} {folder}"))?;
    Ok(folder)
}

/// The path of the check in the guest: the image's own, else this checkout's copied in.
fn guest_check(guest: &mut dyn Guest, repo: &Path) -> Result<String> {
    if code(guest, &format!("test -x {SHIPPED_CHECK}"), Budget::Command)?.0 == 0 {
        return Ok(SHIPPED_CHECK.to_owned());
    }
    let path = format!("{GUEST_DIR}/recagent-check");
    copy_program(guest, repo, "recagent-check", &path)?;
    sh(guest, &format!("chmod 755 {GUEST_DIR}"))?;
    Ok(path)
}

/// The A/B desktop install of the published release `serial`, kept beside its download, as an
/// overlay and a copy of its UEFI variables in `run_dir`. It is installed first unless a
/// finished install of the same signed manifest is there.
fn published_overlay(h: &Harness, serial: u64, run_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let repo = &h.variant.repo_root;
    let os_id = &h.variant.contract.identity.os_id;
    let release = release_cache::fetch(repo, os_id, serial, Want::default())?;
    let digest = release_cache::sha256_file(&release.dir.join(release_cache::MANIFEST))?;
    let kept = release.dir.join("installed-ab-desktop");
    let disk = kept.join(super::INSTALL_DISK_FILENAME);
    let vars = kept.join(super::INSTALL_OVMF_VARS_FILENAME);
    let complete = kept.join("complete");
    if fs::read_to_string(&complete).is_ok_and(|of| of == digest) && disk.is_file() && vars.is_file() {
        eprintln!("    -> Boot the kept install of {os_id}-{serial} ({})", kept.display());
    } else {
        if kept.exists() {
            fs::remove_dir_all(&kept).with_context(|| format!("removing '{}'", kept.display()))?;
        }
        let release = release_cache::fetch(repo, os_id, serial, Want { install: true, base: false })?;
        install_published(h, ScenarioId::AgentMark, &release, InstallMode::Ab, &kept)?;
        fs::write(&complete, &digest).with_context(|| format!("writing '{}'", complete.display()))?;
    }
    overlay_disk(&disk, &vars, run_dir)
}

/// `install` is the install run; without it the published release `from_release` is installed.
pub(super) fn run(h: &Harness, install: Option<&InstallRun>, from_release: Option<u64>, run_dir: &Path) -> Result<String> {
    let scenario = ScenarioId::AgentMark;
    let mut machine = match install {
        Some(install) => {
            require_mode(install, InstallMode::Ab, scenario)?;
            Machine::new(h, install, scenario, run_dir)?
        }
        None => {
            let serial = from_release.context("agent-mark has neither an install run nor --from-release")?;
            let (disk, vars) = published_overlay(h, serial, run_dir)?;
            Machine::on_disk(h, scenario, Flavour::Desktop, disk, vars, run_dir)
        }
    };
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
    let names: &[&str] = match init {
        InitSystem::Systemd => &SCRIPTS,
        InitSystem::Openrc => &WITHOUT_SYSTEMD,
    };
    for name in names {
        let source = scripts.join(name);
        let content = fs::read_to_string(&source).with_context(|| format!("reading {}", source.display()))?;
        write_file(guest, &content, &format!("{GUEST_DIR}/{name}"))?;
    }

    let repo = &machine.h.variant.repo_root;
    let own = match init {
        InitSystem::Systemd => {
            let source = repo.join(SUDOERS);
            let content = fs::read_to_string(&source).with_context(|| format!("reading {}", source.display()))?;
            let sudoers = format!("{GUEST_DIR}/agent-mark.sudoers");
            write_file(guest, &content, &sudoers)?;
            format!("MARK_CHECK={} MARK_SUDOERS={sudoers} MARK_LAUNCHER={}", guest_check(guest, repo)?, guest_launcher(guest, repo)?)
        }
        InitSystem::Openrc => {
            ensure!(
                code(guest, &format!("test -x {SHIPPED_LAUNCHER} && test -u /usr/bin/sudo && test -x /etc/init.d/recagent"), Budget::Command)?.0 == 0,
                "this image was built before recagent and sudo came to AcornOS: build a new one"
            );
            let doors = format!("{GUEST_DIR}/look-doors");
            copy_file(guest, &build_doors(repo, machine.run_dir)?, &doors)?;
            format!("MARK_DOORS={doors}")
        }
    };

    let command = format!(
        "env SCENARIO_INIT={} {own} MARK_PERSON={} MARK_OTHER={} MARK_PASSWORD={PASSWORD} timeout -k 30 {LIMIT} sh {GUEST_DIR}/{} 2>&1",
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
    let summary = judge(Some(init), &report).with_context(|| format!("agent-mark.sh exited {status}"))?;
    sys.poweroff()?;
    Ok(summary)
}

/// The summary of `report`, or an error with what fails the scenario and the summary.
pub(super) fn judge(init: Option<InitSystem>, report: &str) -> Result<String> {
    let expected = expected(init);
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
    for &(id, need) in &expected {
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
