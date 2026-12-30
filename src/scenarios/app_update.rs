//! app-update (docs/release-engineering.md, section 8, items 7 to 9): Firefox, one of our programs
//! that is a group and one of the system's own programs change between releases through the
//! signed list of program updates, on an A/B or a mutable install of release 1.4 or later.
//!
//! The list is local and signed with the run's throwaway key, whose public half stays in the
//! guest's `/var`, because Recipe checks the kept list again at every use. The update of Firefox is
//! the installed release's own recipe and pins with a higher version, so the package is the one the
//! release pins: `firefox --version` shows that Firefox runs after the change, and the receipt's
//! version that the update is what is installed. That a newer build fits the release is checked
//! where it is published (`cargo xtask release app-update`).
//!
//! 1. The system's own programs are packages: `recipe --system installed` lists each of them, and
//!    `remove` refuses one. Firefox and rec-apps are installed from the release when they are not
//!    there; on A/B `recab merge` then puts them into the other root too, because an update is
//!    offered for the root that changes go to.
//! 2. A list changed after it was signed is refused by `recipe refresh system`, and `recipe --system
//!    updates` stays without firefox.
//! 3. `recipe refresh system` keeps the good list. `recipe --system updates` lists firefox, and the
//!    release is still complete (`release-state`).
//! 4. `recipe --system update firefox`, a restart: the running system has the update's version,
//!    Firefox starts and the release is complete. `recipe --system updates` is empty on a mutable
//!    install; on A/B it is about the other root, which still has the older one.
//! 5. A lower number and a list for another system are refused and change nothing that is kept.
//! 6. The next list also has rec-apps (the release's own recipe with a higher version), recboot (the
//!    release's own archive with, on systemd, a changed service file) and web-console, which this
//!    computer does not have. The first two are offered and installed in one change, and the third
//!    is not offered and not installed. After a restart the service file is the update's and the
//!    release is complete.

use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::profile::InitSystem;
use ed25519_dalek::{Signer, SigningKey};
use levitate_recipe::own_programs;
use recqemu::shell_quote;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::guest_shell::{host_address, json as parse_json, network};
use super::machine_state::{Machine, Sys};
use super::machine_state_update::{Channel, host, read_build, throwaway_key};
use super::release_1_0::booted_serial;
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::channel::Served;

/// Where Recipe keeps the signed lists, by number.
const KEPT: &str = "/var/lib/recipe/signed";
/// The guest's folders for the run's public key and for the archive of the update of recboot, which
/// Recipe finds there by its SHA-256. Both roots of an A/B system share `/var`.
const KEYS: &str = "/var/lib/scenario-program-keys";
const CACHE: &str = "/var/lib/scenario-program-cache";

/// `recipe --system installed --json` must list each program of the root's list (`list`, the text of
/// `own-programs.json`) as a package, and of the apps that the list has for 1.3 the one of `mode`.
pub(super) fn own_programs_listed(list: &str, installed: &Value, mode: InstallMode) -> Result<()> {
    let list = own_programs::List::parse(list)?;
    let root = if installed["booted"].is_object() { &installed["booted"] } else { installed };
    let listed = |name: &str| root["packages"].as_array().into_iter().flatten().find(|package| package["name"] == name);
    let app = match mode {
        InstallMode::Ab => "recab-gui",
        InstallMode::Mutable => "updater-gui",
    };
    for program in &list.programs {
        let (name, package) = (&program.name, listed(&program.name));
        if program.part_of_system() {
            ensure!(
                package.is_some_and(|package| package["part_of_system"] == true),
                "`recipe --system installed` does not list {name} as a package that is part of the system: {package:?}"
            );
        } else {
            ensure!(
                package.is_some() == (name == app),
                "on this {mode} install {app} is the app for updates, and `recipe --system installed` says of {name}: {package:?}"
            );
        }
    }
    Ok(())
}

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

/// An update of recboot: the release's own `recipe` with a version above every real one. On systemd
/// it has the archive of the release in `build` with `service` as its service file. Gives the
/// recipe, and the SHA-256 and bytes of its archive.
fn recboot_update(h: &Harness, build: &Path, work: &Path, recipe: &str, service: Option<&str>) -> Result<(String, String, Vec<u8>)> {
    let released = recipe_version(recipe)?;
    let text = recipe.replacen(&format!("version: \"{released}\""), &format!("version: \"{RECBOOT}\""), 1);
    let init = match h.variant.contract.profile.init {
        InitSystem::Systemd => "systemd",
        InitSystem::Openrc => "openrc",
    };
    let archive = build.join("programs").join(format!("recboot-{init}.tar.gz"));
    let bytes = fs::read(&archive)
        .with_context(|| format!("reading {}; the release build writes the archives of our programs there", archive.display()))?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    ensure!(recipe.contains(&digest), "the installed release's recboot.rhai does not name {} ({digest})", archive.display());
    let Some(service) = service else {
        return Ok((text, digest, bytes));
    };
    let tree = work.join("recboot-update");
    fs::create_dir_all(&tree)?;
    let (tree_dir, packed) = (tree.display().to_string(), work.join("recboot-update.tar.gz"));
    host("tar", &["-xzf", &archive.display().to_string(), "-C", &tree_dir], None)?;
    fs::write(tree.join(SERVICE.trim_start_matches('/')), service)?;
    host("tar", &["-czf", &packed.display().to_string(), "-C", &tree_dir, "."], None)?;
    let bytes = fs::read(&packed)?;
    let changed = format!("{:x}", Sha256::digest(&bytes));
    Ok((text.replace(&digest, &changed), changed, bytes))
}

/// What `recipe --system updates` says about `name`, if it lists it.
fn listed(sys: &mut Sys, name: &str) -> Result<Option<Value>> {
    let updates = sys.json(&format!("env RECUPDATE_KEYS_DIR={KEYS} recipe --system updates --json"))?;
    let rows = updates["updates"]
        .as_array()
        .with_context(|| format!("recipe --system updates --json has no updates list: {updates}"))?;
    Ok(rows.iter().find(|row| row["name"] == name).cloned())
}

fn expect_complete(sys: &mut Sys, when: &str) -> Result<()> {
    let state = sys.json(&format!("env RECUPDATE_KEYS_DIR={KEYS} recipe --system release-state --json"))?;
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

/// One program of a signed list: its version, what it needs of the release, and its files.
struct Entry<'a> {
    name: &'a str,
    version: &'a str,
    deps: &'a [&'a str],
    files: Vec<(String, String)>,
}

impl<'a> Entry<'a> {
    fn new(name: &'a str, version: &'a str, deps: &'a [&'a str], recipe: &str) -> Self {
        Entry { name, version, deps, files: vec![(format!("{name}.rhai"), recipe.to_owned())] }
    }
}

/// Makes the signed lists of a run and serves them.
struct Publisher {
    key: SigningKey,
    os: String,
    serial: u64,
    /// Served beside the lists, under `archive`.
    archive: Option<Vec<u8>>,
}

impl Publisher {
    /// Serve the list `number` for the system `os`, with the first text of `change` replaced by the
    /// second after it was signed.
    fn publish(&self, sys: &mut Sys, os: &str, number: u64, entries: &[Entry], change: Option<(&str, &str)>) -> Result<Channel> {
        let mut served: HashMap<String, Served> = self.archive.iter().map(|bytes| ("archive".into(), Served::Bytes(bytes.clone()))).collect();
        let mut recipes = Vec::new();
        for entry in entries {
            let mut files = Vec::new();
            for (path, text) in &entry.files {
                files.push(json!({"path": path, "sha256": format!("{:x}", Sha256::digest(text)), "bytes": text.len()}));
                served.insert(format!("programs/{path}"), Served::Bytes(text.clone().into_bytes()));
            }
            recipes.push(json!({
                "name": entry.name, "version": entry.version, "description": "A scenario's update", "deps": entry.deps,
                "files": files, "date": "2026-01-01", "notes": "", "min_serial": self.serial,
            }));
        }
        let list = serde_json::to_string_pretty(&json!({
            "schema_version": 1, "kind": "programs", "os": os, "number": number, "serial": self.serial,
            "issued": "2026-01-01T00:00:00Z", "expires": "2099-01-01T00:00:00Z",
            "source": {
                "name": "system", "title": "Scenario", "about": "Updates of a scenario",
                "address": "https://github.com/LevitateOS/releases", "keeper": "LevitateOS", "uses": [],
            },
            "commit": "0".repeat(40),
            "recipes": recipes,
        }))?;
        let signature = format!("{}\n", STANDARD.encode(self.key.sign(list.as_bytes()).to_bytes()));
        let list = match change {
            None => list,
            Some((from, to)) => {
                ensure!(list.contains(from), "the list does not contain the text to change: {from}");
                list.replacen(from, to, 1)
            }
        };
        served.insert("programs/index.json".into(), Served::Bytes(list.into_bytes()));
        served.insert("programs/index.json.sig".into(), Served::Bytes(signature.into_bytes()));

        network(sys.console()?)?;
        let gateway = host_address(sys.console()?)?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("binding the host's list of program updates")?;
        let base = format!("http://{}:{}/", gateway.trim(), listener.local_addr()?.port());
        let channel = Channel::serve(listener, base, served, &self.key)?;
        sys.sh(&channel.key_in(KEYS))?;
        Ok(channel)
    }
}

/// The environment that points Recipe at the list of `channel` and the run's key.
fn env(channel: &Channel) -> String {
    let index = shell_quote(&format!("{}programs/index.json", channel.base)).to_string();
    format!("env RECIPE_PROGRAMS_URL={index} RECUPDATE_KEYS_DIR={KEYS} RECIPE_CACHE_DIR={CACHE}")
}

/// `recipe refresh system` against `channel`: its exit code and output.
fn refresh(sys: &mut Sys, channel: &Channel) -> Result<(i32, String)> {
    sys.code(&format!("{} recipe refresh system 2>&1", env(channel)), Budget::Stage)
}

/// The lists Recipe keeps and the highest number it has seen, as one text.
fn kept(sys: &mut Sys) -> Result<String> {
    sys.probe(&format!("find {KEPT} -type f -exec sha256sum {{}} + 2>/dev/null | sort"))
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
    let list = read_file(&mut sys, &format!("/{}", own_programs::LIST))?;
    own_programs_listed(&list, &sys.json("recipe --system installed --json")?, mode)?;
    let (code, output) = sys.code("recipe --system remove recboot 2>&1", Budget::Stage)?;
    ensure!(
        code != 0 && output.contains("is part of this system and cannot be removed"),
        "removing recboot, a part of the system, was not refused (exit {code}):\n{output}"
    );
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
            sys.ok("recab merge 2>&1", Budget::Stage)?;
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
    ensure!(listed(&mut sys, "firefox")?.is_none(), "recipe --system updates lists firefox before there is an update");

    // 2. Refused when it was changed after signing.
    let newer = format!("{released}.1");
    let update = |version: &str| {
        vec![
            ("firefox.rhai".to_owned(), recipe.clone()),
            ("firefox.pins".to_owned(), pins.replacen(&format!("version {released}"), &format!("version {version}"), 1)),
        ]
    };
    let needs = ["desktop-libs"];
    let (build, manifest) = read_build(h, iso)?;
    let mut publisher = Publisher {
        key: throwaway_key()?,
        os: manifest["os"].as_str().context("the release names no OS")?.to_owned(),
        serial,
        archive: None,
    };
    let os = publisher.os.clone();
    let good = || Entry { name: "firefox", version: &newer, deps: &needs, files: update(&newer) };

    let changed = publisher.publish(&mut sys, &os, 2, &[good()], Some(("A scenario's update", "A changed update")))?;
    let (code, output) = refresh(&mut sys, &changed)?;
    ensure!(code != 0, "Recipe took a list changed after it was signed:\n{output}");
    ensure!(kept(&mut sys)?.is_empty(), "Recipe kept a list changed after it was signed:\n{output}");
    ensure!(listed(&mut sys, "firefox")?.is_none(), "Recipe lists an update from a list changed after it was signed");

    // 3. Kept, and listed.
    let channel = publisher.publish(&mut sys, &os, 2, &[good()], None)?;
    let command = format!("{} recipe refresh system 2>/dev/null", env(&channel));
    let answer = parse_json(&command, &sys.ok(&command, Budget::Stage)?)?;
    ensure!(
        answer["number"] == 2 && answer["updates"][0]["name"] == "firefox" && answer["updates"][0]["to"] == json!(newer),
        "recipe refresh system must find the update of firefox to {newer}: {answer}"
    );
    let row = listed(&mut sys, "firefox")?.context("recipe --system updates does not list the update of firefox")?;
    ensure!(row.to_string().contains(&newer), "recipe --system updates lists firefox without {newer}: {row}");
    expect_complete(&mut sys, "with the update kept and not installed")?;

    // 4. Installed, and there after the restart.
    let mut sys = change(&mut machine, sys, mode, &format!("{} recipe --system update firefox", env(&channel)))?;
    let after = installed_version(&mut sys)?;
    ensure!(after.as_deref() == Some(&newer), "after the update and a restart firefox is {after:?}, not {newer}");
    let runs = firefox_version(&mut sys)?;
    ensure!(runs == program, "firefox --version says {runs} after the update, which pins {program}");
    expect_complete(&mut sys, "with the update installed")?;
    ensure!(
        mode == InstallMode::Ab || listed(&mut sys, "firefox")?.is_none(),
        "recipe --system updates still lists firefox after the update"
    );

    // 5. What must change nothing.
    let before = kept(&mut sys)?;
    let latest = format!("{released}.2");
    let later = || Entry { name: "firefox", version: &latest, deps: &needs, files: update(&latest) };
    for (system, number, said) in [(os.as_str(), 1, "lower than"), ("another-system", 3, "is for another-system")] {
        let channel = publisher.publish(&mut sys, system, number, &[later()], None)?;
        let (code, output) = refresh(&mut sys, &channel)?;
        ensure!(code != 0 && output.contains(said), "the list {number} for {system} was not refused (exit {code}):\n{output}");
        if kept(&mut sys)? != before {
            bail!("the refused list {number} for {system} changed what is kept in {KEPT}:\n{output}");
        }
    }
    ensure!(
        listed(&mut sys, "firefox")?.is_none_or(|row| !row.to_string().contains(&latest)),
        "recipe --system updates offers the refused firefox {latest}"
    );
    expect_complete(&mut sys, "after the refused lists")?;

    // 6. A group, and a program of the system with a changed service file.
    let apps_recipe = read_file(&mut sys, &format!("{folder}/rec-apps.rhai"))?;
    let apps_released = recipe_version(&apps_recipe)?.to_owned();
    let apps_newer = format!("{apps_released}.1");
    let apps = apps_recipe.replacen(&format!("version: \"{apps_released}\""), &format!("version: \"{apps_newer}\""), 1);
    let service = match sys.code(&format!("test -f {SERVICE}"), Budget::Command)?.0 {
        0 => Some(format!("# changed by the scenario\n{}", read_file(&mut sys, SERVICE)?)),
        _ => None,
    };
    let recboot = read_file(&mut sys, &format!("{folder}/recboot.rhai"))?;
    let (recboot, digest, archive) = recboot_update(h, &build, run_dir, &recboot, service.as_deref())?;
    let console = apps.replacen("name: \"rec-apps\"", "name: \"web-console\"", 1);
    let entries = [
        good(),
        Entry::new("rec-apps", &apps_newer, &needs, &apps),
        Entry::new("recboot", RECBOOT, &[], &recboot),
        Entry::new("web-console", &apps_newer, &needs, &console),
    ];
    publisher.archive = Some(archive);
    let channel = publisher.publish(&mut sys, &os, 4, &entries, None)?;
    // A published archive is on GitHub. This one is put into the cache Recipe looks in first.
    let file = format!("{CACHE}/sha256/{digest}");
    sys.ok(
        &format!("mkdir -p {CACHE}/sha256 && curl -fsS -o {file} {} && chmod -R a+rX {CACHE}", shell_quote(&format!("{}archive", channel.base))),
        Budget::Stage,
    )?;
    let command = format!("{} recipe refresh system 2>/dev/null", env(&channel));
    let answer = parse_json(&command, &sys.ok(&command, Budget::Stage)?)?;
    let offered: Vec<&str> = answer["updates"].as_array().into_iter().flatten().filter_map(|update| update["name"].as_str()).collect();
    ensure!(
        offered.contains(&"rec-apps") && offered.contains(&"recboot") && !offered.contains(&"web-console"),
        "rec-apps and recboot must be offered, and web-console, which is not installed, must not: {offered:?}"
    );
    let (code, output) = sys.code(&format!("{} recipe --system update web-console 2>&1", env(&channel)), Budget::Stage)?;
    ensure!(code != 0 && version_of(&mut sys, "web-console")?.is_none(), "an update installed web-console:\n{output}");
    let mut sys = change(&mut machine, sys, mode, &format!("{} recipe --system update rec-apps recboot", env(&channel)))?;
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
        "{mode}: a signed update of firefox ({released} to {newer}, Firefox {program}) was found, kept, installed and there after a restart with release {serial} complete; a list changed after signing, one with a lower number and one for another system changed nothing; rec-apps ({apps_released} to {apps_newer}) and recboot{} were updated the same way, and web-console, which is not installed, was not offered",
        if service.is_some() { " with a changed service file" } else { "" }
    ))
}
