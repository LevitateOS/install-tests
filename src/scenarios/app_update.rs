//! app-update (docs/release-engineering.md, section 8, items 7 to 9): Firefox, one of our programs
//! that is a group and one of the base's tools change between releases through signed app
//! updates, on an A/B or a mutable install.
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
//! 6. In the channel's second list, `more`: rec-apps (the release's own recipe with a higher
//!    version), recboot with, on systemd, a changed service file, and web-console, which this
//!    computer does not have. The first two are offered and installed in one change, and the third
//!    is not offered and not installed. After a restart the service file is the update's, both
//!    belong to their packages, and the release is complete.

use std::path::Path;
use std::process::Command;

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

/// The version of `name` in the running root's receipt.
fn version_of(sys: &mut Sys, name: &str) -> Result<Option<String>> {
    let state = sys.json(&format!("recipe --system state {name} --json"))?;
    let version = if state["booted"].is_object() {
        &state["booted"]["version"]
    } else {
        &state["installed_version"]
    };
    Ok(version.as_str().map(str::to_owned))
}

fn installed_version(sys: &mut Sys) -> Result<Option<String>> {
    version_of(sys, "firefox")
}

/// The version a recipe without pins gives its package.
fn recipe_version(recipe: &str) -> Result<&str> {
    let package = recipe.split_once("const PACKAGE = ").context("the recipe has no PACKAGE")?.1;
    let version = package.split_once("version: \"").context("PACKAGE has no version")?.1;
    version.split('"').next().context("PACKAGE's version does not end")
}

/// The service file of recboot on a systemd system.
const SERVICE: &str = "/usr/lib/systemd/system/recboot-refresh.service";
const RECBOOT: &str = "1000.0.0";

/// The published archive of recboot for this tree's source: its address and SHA-256.
fn recboot_archive(h: &Harness) -> Result<(String, String)> {
    use distro_builder::prebuilt::{Family, Manifest, key_for, repository};
    let key = key_for(&h.variant.repo_root, Family::Tools, "recboot", None)?;
    let place = format!("https://github.com/{}/releases/download/tools-{}", repository()?, key.short());
    let out = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "--max-time", "120", &format!("{place}/prebuilt.json")])
        .output()
        .context("running curl")?;
    ensure!(
        out.status.success(),
        "{place}/prebuilt.json cannot be read; publish it with cargo xtask prebuilt publish tools recboot\n{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let manifest: Manifest = serde_json::from_slice(&out.stdout).context("reading prebuilt.json")?;
    let archive = manifest.archive.context("prebuilt.json names no archive")?;
    Ok((format!("{place}/{}", archive.name), archive.sha256))
}

/// An update of recboot as `release app-update` writes it, with a version above every real one.
/// `service` is the changed service file.
fn recboot_update(os: &str, (url, sha256): &(String, String), service: Option<&str>) -> String {
    let service = service.map_or(String::new(), |text| {
        format!("    put(out, \"{}\", {}, 0o644);\n", SERVICE.trim_start_matches('/'), Value::from(text))
    });
    format!(
        r#"const RECIPE_API = 1;
const NEEDS = #{{
    outputs: #{{ system: "directory" }},
    network: ["github.com:443", "release-assets.githubusercontent.com:443", "objects.githubusercontent.com:443"],
    network_max_bytes: 16777216,
    timeout_secs: 1800,
}};
const ABOUT = #{{
    kind: "system",
    category: "utilities",
    systems: ["{os}"],
    details: "recboot, a tool of the system itself, newer than the one this release came with.",
    homepage: "https://github.com/LevitateOS/recboot",
    license: "MIT OR Apache-2.0",
    steps: #{{
        download: "Downloads the archive the signed update names and checks its SHA-256.",
        build: "Unpacks it.",
        install: "Replaces the programs and changed files of recboot in the system.",
    }},
    keeps: [],
}};
const PACKAGE = #{{ name: "recboot", version: "{RECBOOT}", description: "recboot, a tool of the system" }};
let deps = [];
const SOURCES = #{{ archive: #{{ url: "{url}", sha256: "{sha256}", strip: false }} }};
fn build(src, out) {{
    mkdir(join_path(out, "usr/bin"));
    copy_file(join_path(src.archive, "recboot"), join_path(out, "usr/bin/recboot"));
    target_mode(out, "usr/bin/recboot", 0o755);
{service}}}
"#
    )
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
    let missing: Vec<&str> = ["firefox", "rec-apps"]
        .into_iter()
        .filter_map(|name| match version_of(&mut sys, name) {
            Ok(Some(_)) => None,
            Ok(None) => Some(Ok(name)),
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<_>>()?;
    if !missing.is_empty() {
        sys = change(&mut machine, sys, mode, &format!("recipe --system install {}", missing.join(" ")))?;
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

    // 6. A group and a tool with a changed service file.
    let apps_recipe = read_file(&mut sys, &format!("{folder}/rec-apps.rhai"))?;
    let apps_released = recipe_version(&apps_recipe)?.to_owned();
    let apps_newer = format!("{apps_released}.1");
    let os = publisher.manifest["os"].as_str().context("the release names no OS")?.to_owned();
    let service = match sys.code(&format!("test -f {SERVICE}"), Budget::Command)?.0 {
        0 => Some(format!("# changed by the scenario\n{}", read_file(&mut sys, SERVICE)?)),
        _ => None,
    };
    let ours = |name: &str, app_version: &str, version: Option<&str>, text: &str| {
        let mut app = json!({
            "name": name, "app_version": app_version, "date": "2026-01-01", "notes": "", "min_serial": serial,
            "files": [{"path": format!("{name}.rhai"), "text": text}],
        });
        if let Some(version) = version {
            app["version"] = json!(version);
        }
        app
    };
    let replaced = apps_recipe.replacen(&format!("version: \"{apps_released}\""), &format!("version: \"{apps_newer}\""), 1);
    let more = json!({
        "number": 4,
        "apps": [app("firefox", &newer)],
        "more": [
            ours("rec-apps", "2026.01.01.12.00", Some(&apps_newer), &replaced),
            ours("recboot", RECBOOT, None, &recboot_update(&os, &recboot_archive(h)?, service.as_deref())),
            ours("web-console", "1000.0.0", Some("2099.01.01"), &replaced),
        ],
    });
    let channel = publisher.publish(&mut sys, serial, &more, None)?;
    let (code, output) = recupdate(&mut sys, &channel, "app-updates")?;
    ensure!(code == 0, "recupdate app-updates refused the updates of our own programs (exit {code}):\n{output}");
    let command = format!("env {} recupdate check --json 2>/dev/null", channel.env());
    let report = parse_json(&command, &sys.ok(&command, Budget::Stage)?)?;
    let offered: Vec<&str> = report["app_updates"].as_array().into_iter().flatten().filter_map(|app| app["name"].as_str()).collect();
    ensure!(
        offered.contains(&"rec-apps") && offered.contains(&"recboot") && !offered.contains(&"web-console"),
        "rec-apps and recboot must be offered, and web-console, which is not installed, must not: {offered:?}"
    );
    let (code, output) = sys.code("recipe --system update web-console 2>&1", Budget::Stage)?;
    ensure!(code != 0 && version_of(&mut sys, "web-console")?.is_none(), "an update installed web-console:\n{output}");
    let mut sys = change(&mut machine, sys, mode, "recipe --system update rec-apps recboot")?;
    let after = version_of(&mut sys, "rec-apps")?;
    ensure!(after.as_deref() == Some(&apps_newer), "after the update and a restart rec-apps is {after:?}, not {apps_newer}");
    let after = version_of(&mut sys, "recboot")?;
    ensure!(after.as_deref() == Some(RECBOOT), "after the update and a restart recboot is {after:?}, not {RECBOOT}");
    sys.sh("recboot --version && test -x /usr/bin/recipe-gui && test -x /usr/bin/disk-gui")?;
    if let Some(service) = &service {
        ensure!(&read_file(&mut sys, SERVICE)? == service, "{SERVICE} is not the one the update of recboot brought");
        sys.sh(&format!("systemctl cat {} >/dev/null", SERVICE.rsplit('/').next().unwrap_or(SERVICE)))?;
    }
    expect_complete(&mut sys, "with the updates of rec-apps and recboot installed")?;
    sys.poweroff()?;
    Ok(format!(
        "{mode}: a signed update of firefox ({released} to {newer}, Firefox {program}) was offered, kept, installed and there after a restart with release {serial} complete; one changed after signing, a lower number, another release's and another program's changed nothing; rec-apps ({apps_released} to {apps_newer}) and recboot{} were updated the same way, and web-console, which is not installed, was not offered",
        if service.is_some() { " with a changed service file" } else { "" }
    ))
}
