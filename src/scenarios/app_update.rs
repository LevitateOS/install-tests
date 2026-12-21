//! app-update (docs/release-engineering.md, section 8, item 7): Firefox changes between
//! releases through a signed app update, on an A/B or a mutable install.
//!
//! The channel is local and signed with the run's throwaway key. It is the manifest of the
//! newest release build with the installed serial, so it offers no release, and `app_updates`
//! made from the installed release's own firefox recipe and pins with a higher version. The
//! package is therefore the one the release pins: `firefox --version` shows that Firefox runs
//! after the change, and the receipt's version that the update is what is installed. That a
//! newer build fits the release is checked where it is published (`cargo xtask release
//! app-update`).
//!
//! 1. Firefox is installed from the release when it is not there; on A/B `recab copy` then puts
//!    it into the other root too, because an update is offered for the root that changes go to.
//! 2. `recupdate check` offers the update and keeps nothing. A channel changed after it was
//!    signed is refused, and `recipe --system updates` stays without firefox.
//! 3. `recupdate app-updates` keeps the update. `recipe --system updates` lists it, and the
//!    release is still complete (`release-state`).
//! 4. `recipe --system update firefox`, a restart: the running system has the update's version,
//!    Firefox starts, the release is complete, and `recupdate check` offers nothing. `recipe
//!    --system updates` is empty on a mutable install; on A/B it is about the other root, which
//!    still has the older one.
//! 5. A lower number and another release's serial leave the kept record as it is, and of a
//!    channel with another program's update beside Firefox's only Firefox's is kept.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::guest_shell::{host_address, json as parse_json, network};
use super::machine_state::{Machine, Sys};
use super::machine_state_update::{Channel, ServedRelease, read_build};
use super::release_1_0::booted_serial;
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

/// Where recupdate keeps app updates, by serial.
const KEPT: &str = "/var/lib/recupdate/app-updates";

fn read_file(sys: &mut Sys, path: &str) -> Result<String> {
    let text: String = sys
        .sh(&format!("base64 {path}"))
        .with_context(|| format!("the installed release has no {path}"))?
        .split_whitespace()
        .collect();
    Ok(String::from_utf8(STANDARD.decode(text)?)?)
}

/// The version of firefox in the running root's receipt.
fn installed_version(sys: &mut Sys) -> Result<Option<String>> {
    let state = sys.json("recipe --system state firefox --json")?;
    let version = if state["booted"].is_object() {
        &state["booted"]["version"]
    } else {
        &state["installed_version"]
    };
    Ok(version.as_str().map(str::to_owned))
}

/// What `recipe --system updates` says about firefox, if it lists it.
fn listed(sys: &mut Sys) -> Result<Option<Value>> {
    let updates = sys.json("recipe --system updates --json")?;
    let rows = updates["updates"]
        .as_array()
        .with_context(|| format!("recipe --system updates --json has no updates list: {updates}"))?;
    Ok(rows.iter().find(|row| row["name"] == "firefox").cloned())
}

fn expect_complete(sys: &mut Sys, when: &str) -> Result<()> {
    let state = sys.json("recipe --system release-state --json")?;
    ensure!(
        state["complete"] == true && state["unfinished"].as_array().is_some_and(Vec::is_empty),
        "{when}: the installed release is not complete: {state}"
    );
    Ok(())
}

/// `firefox --version`: its version alone.
fn firefox_version(sys: &mut Sys) -> Result<String> {
    let output = sys.sh("firefox --version 2>/dev/null")?;
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Mozilla Firefox "))
        .map(str::to_owned)
        .with_context(|| format!("firefox --version printed no version:\n{output}"))
}

/// Run a system change. On an A/B install it is in the other root: start that one.
fn change(machine: &mut Machine, mut sys: Sys, mode: InstallMode, command: &str) -> Result<Sys> {
    network(sys.console()?)?;
    sys.ok(&format!("{command} 2>&1"), Budget::Setup)?;
    if mode == InstallMode::Ab {
        sys.sh("recab boot-other 2>&1")?;
    }
    sys.reboot()?;
    machine.boot()
}

/// A local channel that names the release `serial` and carries `app_updates`.
struct Publisher {
    manifest: Value,
}

impl Publisher {
    fn publish(&self, sys: &mut Sys, serial: u64, app_updates: &Value, change: Option<(&str, &str)>) -> Result<Channel> {
        let mut manifest = self.manifest.clone();
        manifest["serial"] = json!(serial);
        manifest["app_updates"] = app_updates.clone();
        network(sys.console()?)?;
        let gateway = host_address(sys.console()?)?;
        // recupdate reads only the channel file here, so the parts are not served.
        let release = ServedRelease { manifest, files: Vec::new() };
        let channel = Channel::start_changed(&release, &gateway, change)?;
        sys.sh(&channel.guest_setup())?;
        Ok(channel)
    }
}

/// `recupdate <command>` against `channel`: its exit code and output.
fn recupdate(sys: &mut Sys, channel: &Channel, command: &str) -> Result<(i32, String)> {
    sys.code(&format!("env {} recupdate {command} 2>&1", channel.env()), Budget::Stage)
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    let mode = install.mode;
    let mut machine = Machine::new(h, install, ScenarioId::AppUpdate, run_dir)?;
    let mut sys = machine.boot()?;
    let serial = booted_serial(sys.console()?)?;

    // 1. The release's firefox.
    let folder = format!("/{}", levitate_recipe::sources::RELEASE_RECIPES);
    let recipe = read_file(&mut sys, &format!("{folder}/firefox.rhai"))?;
    let pins = read_file(&mut sys, &format!("{folder}/firefox.pins"))?;
    let released = pins
        .lines()
        .find_map(|line| line.strip_prefix("version "))
        .context("the release's firefox.pins has no version line")?
        .trim()
        .to_owned();
    if installed_version(&mut sys)?.is_none() {
        sys = change(&mut machine, sys, mode, "recipe --system install firefox")?;
        if mode == InstallMode::Ab {
            sys.ok("recab copy 2>&1", Budget::Stage)?;
        }
    }
    let before = installed_version(&mut sys)?;
    ensure!(before.as_deref() == Some(&released), "firefox {released} of the release was expected, not {before:?}");
    let program = firefox_version(&mut sys)?;
    // AcornOS has Alpine's firefox-esr, which prints `153.9.0esr`.
    let pinned = match program.strip_suffix("esr") {
        Some(version) => format!("/firefox-esr-{version}-"),
        None => format!("/firefox-{program}-"),
    };
    ensure!(
        pins.contains(&pinned),
        "firefox --version says {program}, which the release's firefox.pins does not pin"
    );
    expect_complete(&mut sys, "before the update")?;
    ensure!(listed(&mut sys)?.is_none(), "recipe --system updates lists firefox before there is an update");

    // 2. Offered, and refused when it was changed after signing.
    let newer = format!("{released}.1");
    let app = |name: &str, version: &str| {
        json!({
            "name": name,
            "app_version": program,
            "date": "2026-01-01",
            "notes": "",
            "files": [
                {"path": format!("{name}.rhai"), "text": recipe},
                {"path": format!("{name}.pins"), "text": pins.replacen(&format!("version {released}"), &format!("version {version}"), 1)},
            ],
        })
    };
    let good = json!({"number": 2, "apps": [app("firefox", &newer)]});
    let publisher = Publisher { manifest: read_build(h, iso)?.1 };
    let record = format!("{KEPT}/{serial}/update.json");

    let changed = publisher.publish(&mut sys, serial, &good, Some(("RECIPE_API = 1", "RECIPE_API = 1 ")))?;
    let (code, output) = recupdate(&mut sys, &changed, "app-updates")?;
    ensure!(code != 0, "recupdate took a channel changed after it was signed:\n{output}");
    ensure!(
        sys.code(&format!("test -e {record}"), Budget::Command)?.0 != 0,
        "recupdate kept an update from a channel changed after it was signed:\n{output}"
    );
    ensure!(listed(&mut sys)?.is_none(), "Recipe lists an update from a channel changed after it was signed");

    let channel = publisher.publish(&mut sys, serial, &good, None)?;
    let command = format!("env {} recupdate check --json 2>/dev/null", channel.env());
    let report = parse_json(&command, &sys.ok(&command, Budget::Stage)?)?;
    ensure!(
        report["app_updates"][0]["name"] == "firefox" && report["available"].is_null(),
        "recupdate check must offer firefox and no release: {report}"
    );

    // 3. Kept, and listed by Recipe.
    let (code, output) = recupdate(&mut sys, &channel, "app-updates")?;
    ensure!(code == 0, "recupdate app-updates refused the signed update (exit {code}):\n{output}");
    let row = listed(&mut sys)?.context("recipe --system updates does not list the kept update of firefox")?;
    ensure!(row.to_string().contains(&newer), "recipe --system updates lists firefox without {newer}: {row}");
    expect_complete(&mut sys, "with the update kept and not installed")?;

    // 4. Installed, and there after the restart.
    let mut sys = change(&mut machine, sys, mode, "recipe --system update firefox")?;
    let after = installed_version(&mut sys)?;
    ensure!(after.as_deref() == Some(&newer), "after the update and a restart firefox is {after:?}, not {newer}");
    let runs = firefox_version(&mut sys)?;
    ensure!(runs == program, "firefox --version says {runs} after the update, which pins {program}");
    expect_complete(&mut sys, "with the update installed")?;
    ensure!(
        mode == InstallMode::Ab || listed(&mut sys)?.is_none(),
        "recipe --system updates still lists firefox after the update"
    );
    let channel = publisher.publish(&mut sys, serial, &good, None)?;
    let command = format!("env {} recupdate check --json 2>/dev/null", channel.env());
    let report = parse_json(&command, &sys.ok(&command, Budget::Stage)?)?;
    ensure!(
        report["app_updates"].as_array().is_some_and(Vec::is_empty),
        "recupdate check offers the installed update again: {report}"
    );

    // 5. What must change nothing.
    let kept = sys.sh(&format!("cat {record} && echo"))?;
    let latest = format!("{released}.2");
    let lower = json!({"number": 1, "apps": [app("firefox", &latest)]});
    let channel = publisher.publish(&mut sys, serial, &lower, None)?;
    let (code, output) = recupdate(&mut sys, &channel, "app-updates")?;
    ensure!(code != 0 && output.contains("is lower than"), "a lower number was not refused (exit {code}):\n{output}");
    let other = json!({"number": 3, "apps": [app("firefox", &latest)]});
    let channel = publisher.publish(&mut sys, serial + 1, &other, None)?;
    let (_, output) = recupdate(&mut sys, &channel, "app-updates")?;
    if sys.sh(&format!("cat {record} && echo"))? != kept
        || sys.code(&format!("test -e {KEPT}/{}", serial + 1), Budget::Command)?.0 == 0
    {
        bail!("a lower number, or the update of release {}, changed what is kept for release {serial}:\n{output}", serial + 1);
    }
    let foreign = json!({"number": 3, "apps": [app("firefox", &newer), app("printing", &latest)]});
    let channel = publisher.publish(&mut sys, serial, &foreign, None)?;
    let (code, output) = recupdate(&mut sys, &channel, "app-updates")?;
    ensure!(
        code == 0 && output.contains("ignored the app update of \"printing\""),
        "an update of printing was not reported as ignored (exit {code}):\n{output}"
    );
    ensure!(
        sys.code(&format!("ls {KEPT}/{serial} | grep printing"), Budget::Command)?.0 != 0,
        "recupdate kept an update of printing"
    );
    ensure!(
        listed(&mut sys)?.is_none_or(|row| !row.to_string().contains(&latest)),
        "recipe --system updates offers the refused firefox {latest}"
    );
    expect_complete(&mut sys, "after the refused updates")?;
    sys.poweroff()?;
    Ok(format!(
        "{mode}: a signed update of firefox ({released} to {newer}, Firefox {program}) was offered, kept, installed and there after a restart with release {serial} complete; one changed after signing, a lower number, another release's and another program's changed nothing"
    ))
}
