//! mutable-update (docs/release-engineering.md, section 6b): the settings across an
//! update of a mutable install, the twin of machine-state-update on A/B.
//!
//! Inputs: a mutable install (`--mode mutable`) and the newest local release build.
//!
//! The scenario installs nothing. It boots the install run of this build and serves the
//! made-up next release from the host, the one machine-state-update serves
//! (`machine_state_update::prepare_next`): its serial is one above the booted one, the base
//! gains the system account `msacct` and `usr/share/machine-state/owned` (owned by that
//! account), and two shipped `/etc` files get one more comment line. The first of them is
//! left alone on the running system, the second is edited there. The manifest is signed with
//! a throwaway key and the guest trusts only that key. That key is not a root key, so
//! `recupdate` has no online list of withdrawn keys to check and `apply` needs no
//! `--skip-revocation-check` (`trust::load`, `tools/recupdate/src/trust.rs`).
//!
//! 1. The settings of machine-state are made, a line is added to the second file, and the
//!    boot entry that is the default and the entries on the ESP are noted. `recupdate check
//!    --json` offers the next serial. `recupdate apply --json` exits 0 with a `done` event
//!    that needs a restart and names the next serial, and no `failed` event. A setting is
//!    saved after the update (`/etc/machine-state-late`). Restart.
//! 2. The booted release record and `recipe --system release-state --json` name the next
//!    serial and the release is complete, and `recipe --system installed` lists the system's
//!    own programs as packages, with the Updater app and not the Recab app. The settings and the late one are there. `msacct`
//!    is in `/etc/passwd` and owns `/usr/share/machine-state/owned`. The untouched file is
//!    the release's, the edited one is the user's with the release's version beside it as
//!    `<file>.recipe-new`. `loader.conf` and the firmware's `LoaderEntryDefault` name
//!    `<os_id>-<serial>.conf`, that entry and the one booted before it are on the ESP, and
//!    systemd-boot started it (`LoaderEntrySelected`). The recupdate-after-update job ran for
//!    this serial without error, the init system reports nothing failed, and `recupdate
//!    check --json` offers nothing more.
//! 3. `recupdate apply --json` again exits 0 with `done` and no restart, runs no step after
//!    the first, and the release record, `loader.conf`, the entry list and
//!    `LoaderEntryDefault` are as they were.

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::InitSystem;
use serde_json::{Value, json};
use std::path::Path;

use super::guest_shell::{json as parse_json, network};
use super::machine_state::{LOADER_VENDOR_GUID, Machine, Settings, Sys, require_mode};
use super::machine_state_update::{ACCOUNT, Channel, LATE, OWNED, json_lines, prepare_next};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::channel::MEDIUM_RELEASE_RECORD;
use recqemu::shell_quote;

/// recupdate's state folder.
const STATE_DIR: &str = "/var/lib/recupdate";

/// The serial in the booted release's record. The file ends without a newline when the
/// served base wrote it, and the console loses a last line without one.
fn record_serial(sys: &mut Sys) -> Result<u64> {
    let command = format!("cat {MEDIUM_RELEASE_RECORD} && echo");
    let record = parse_json(&command, &sys.sh(&command)?)?;
    record["serial"]
        .as_u64()
        .with_context(|| format!("ran `{command}`; the record has no serial: {record}"))
}

/// What the boot step writes on the ESP.
struct BootState {
    loader: String,
    entries: Vec<String>,
    /// `LoaderEntryDefault`, the variable that wins over `loader.conf`.
    firmware_default: Option<String>,
}

impl BootState {
    /// The entry `loader.conf` names as the default.
    fn default(&self) -> Option<String> {
        self.loader.lines().find_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            (words.len() == 2 && words[0] == "default").then(|| words[1].to_owned())
        })
    }

    fn has(&self, entry: &str) -> bool {
        self.entries.iter().any(|e| same_entry(e, entry))
    }
}

/// An entry name with or without `.conf`, compared the way systemd-boot does (no case).
fn same_entry(a: &str, b: &str) -> bool {
    let strip = |s: &str| s.strip_suffix(".conf").unwrap_or(s).to_ascii_lowercase();
    strip(a) == strip(b)
}

/// A systemd-boot variable (`LoaderEntryDefault`, `LoaderEntrySelected`): 4 bytes of
/// attributes and the NUL-terminated UTF-16LE text. `None` when the variable is not there.
fn loader_var(sys: &mut Sys, name: &str) -> Result<Option<String>> {
    let path = format!("/sys/firmware/efi/efivars/{name}-{LOADER_VENDOR_GUID}");
    let hex = sys.probe(&format!("od -An -tx1 -v {path} 2>/dev/null | tr -d ' \\n'; echo"))?;
    if hex.is_empty() {
        return Ok(None);
    }
    let bytes = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16))
        .collect::<std::result::Result<Vec<u8>, _>>()
        .with_context(|| format!("{path} read as '{hex}', not hex bytes"))?;
    ensure!(bytes.len() >= 4, "{path} holds {} bytes; it has 4 bytes of attributes first", bytes.len());
    let units: Vec<u16> = bytes[4..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|u| *u != 0)
        .collect();
    Ok(Some(String::from_utf16_lossy(&units)))
}

fn boot_state(sys: &mut Sys) -> Result<BootState> {
    let esp = recpart::policy::ESP_MOUNT;
    let loader = sys.sh(&format!("cat {esp}/loader/loader.conf"))?;
    let entries = sys
        .sh(&format!("ls -1 {esp}/loader/entries"))?
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| l.ends_with(".conf"))
        .collect();
    Ok(BootState { loader, entries, firmware_default: loader_var(sys, "LoaderEntryDefault")? })
}

/// The hashes of the release record and `loader.conf`, and the entry list: what an apply
/// that finds nothing newer must leave as it was.
fn snapshot(sys: &mut Sys) -> Result<String> {
    let esp = recpart::policy::ESP_MOUNT;
    let files = sys.sh(&format!(
        "sha256sum {MEDIUM_RELEASE_RECORD} {esp}/loader/loader.conf && ls -1 {esp}/loader/entries"
    ))?;
    let firmware = loader_var(sys, "LoaderEntryDefault")?;
    Ok(format!("{files}\nLoaderEntryDefault: {firmware:?}"))
}

/// The `done` event of a `recupdate apply --json` run, after the run was checked for a
/// `failed` event.
fn done_event(command: &str, output: &str) -> Result<Value> {
    let events = json_lines(output);
    ensure!(
        !events.iter().any(|e| e["event"] == "failed"),
        "ran `{command}`; it printed a failed event:\n{output}"
    );
    events
        .into_iter()
        .find(|e| e["event"] == "done")
        .with_context(|| format!("ran `{command}`; it printed no done event:\n{output}"))
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Mutable, ScenarioId::MutableUpdate)?;
    let mut machine = Machine::new(h, install, ScenarioId::MutableUpdate, run_dir)?;
    let init = machine.init();
    let os_id = machine.os_id().to_owned();
    let settings = Settings::new(&h.variant);
    let root_password = machine.root_password.clone();
    let user_edit = "# mutable-update: the user's edit";
    let esp = recpart::policy::ESP_MOUNT;

    // 1. Release N with the settings; the update.
    let mut sys = machine.boot()?;
    let installed = record_serial(&mut sys)?;
    let next = prepare_next(h, iso, installed + 1)?;
    let edited = format!("/{}", next.edited);
    let untouched = format!("/{}", next.untouched);
    let applied = settings.apply(&mut sys, init)?;
    sys.sh(&format!("printf '%s\\n' {} >> {edited}", shell_quote(user_edit)))
        .with_context(|| format!("editing {edited} on the running system"))?;
    let before = boot_state(&mut sys)?;
    let before_default = before
        .default()
        .with_context(|| format!("{esp}/loader/loader.conf has no default line:\n{}", before.loader))?;
    ensure!(
        before.has(&before_default),
        "{esp}/loader/loader.conf makes {before_default} the default, and {esp}/loader/entries holds only {:?}",
        before.entries
    );
    let selected_before = loader_var(&mut sys, "LoaderEntrySelected")?;
    let channel = Channel::start_for(&next.served, &mut sys)?;
    let env = channel.env();
    let check = format!("env {env} recupdate check --json 2>/dev/null");
    let report = parse_json(&check, &sys.ok(&check, Budget::Stage)?)?;
    ensure!(
        report["available"]["serial"].as_u64() == Some(next.serial),
        "ran `{check}` on serial {installed}; it was to offer serial {} in `available`: {report}",
        next.serial
    );
    let apply = format!("env {env} recupdate apply --json 2>&1");
    let (code, output) = sys.code(&apply, Budget::Setup)?;
    ensure!(code == 0, "ran `{apply}`; it exited {code}, 0 was expected. It printed:\n{output}");
    let done = done_event(&apply, &output)?;
    ensure!(
        done["restart_needed"] == json!(true) && done["serial"].as_u64() == Some(next.serial),
        "ran `{apply}`; its done event was to say restart_needed true and serial {}: {done}",
        next.serial
    );
    let intent = sys.probe(&format!("test -e {STATE_DIR}/applying.json && echo yes"))?;
    ensure!(
        intent.is_empty(),
        "after `{apply}` finished, {STATE_DIR}/applying.json, the record of an update in progress, is still there"
    );
    sys.sh(&format!("printf 'saved after the update\\n' > {LATE}"))
        .context("saving a setting between recupdate apply and the restart")?;
    sys.reboot()?;

    // 2. The updated system.
    let mut sys = machine.boot()?;
    let serial = record_serial(&mut sys)?;
    ensure!(
        serial == next.serial,
        "the updated system's {MEDIUM_RELEASE_RECORD} records serial {serial}, release {} was served",
        next.serial
    );
    let command = "recipe --system release-state --json";
    let state = sys.json(command)?;
    ensure!(
        state["serial"].as_u64() == Some(next.serial) && state["complete"] == json!(true),
        "ran `{command}`; it was to say serial {} and complete true: {state}",
        next.serial
    );
    let list = sys.sh(&format!("cat /{}", levitate_recipe::own_programs::LIST))?;
    super::app_update::own_programs_listed(&list, &sys.json("recipe --system installed --json")?, InstallMode::Mutable)?;
    settings.check(&mut sys, applied, &root_password, "after the update")?;
    let late = sys.probe(&format!("cat {LATE}"))?;
    ensure!(
        late == "saved after the update",
        "the setting saved between recupdate apply and the restart is gone ({LATE}: '{late}')"
    );
    let account = sys.probe(&format!("grep '^{ACCOUNT}:' /etc/passwd | cut -d: -f3"))?;
    ensure!(!account.is_empty(), "the new system account {ACCOUNT} is not in /etc/passwd after the update");
    let owner = sys.probe(&format!("stat -c %u /{OWNED}"))?;
    ensure!(
        owner == account,
        "/{OWNED} is owned by uid {owner}; {ACCOUNT} has id {account} (the base asked for {})",
        next.account_id
    );
    let text = sys.probe(&format!("cat {untouched}"))?;
    ensure!(
        text.contains(&next.marker),
        "{untouched}, which the user never touched, is not the file release {} ships",
        next.serial
    );
    let text = sys.probe(&format!("cat {edited}"))?;
    ensure!(
        text.contains(user_edit) && !text.contains(&next.marker),
        "{edited} is not the user's edited file after the update:\n{text}"
    );
    let text = sys.probe(&format!("cat {edited}.recipe-new"))?;
    ensure!(
        text.contains(&next.marker) && !text.contains(user_edit),
        "{edited}.recipe-new is not the version release {} ships, beside the user's file:\n{text}",
        next.serial
    );

    // The boot entry: the new one is the default and is the one that started.
    let entry = format!("{os_id}-{}.conf", next.serial);
    let after = boot_state(&mut sys)?;
    ensure!(
        after.default().is_some_and(|d| d == entry),
        "{esp}/loader/loader.conf does not make {entry} the default:\n{}",
        after.loader
    );
    ensure!(
        after.firmware_default.as_deref().is_some_and(|d| same_entry(d, &entry)),
        "LoaderEntryDefault is {:?}; it wins over loader.conf and was to name {entry}",
        after.firmware_default
    );
    ensure!(after.has(&entry), "{esp}/loader/entries must hold {entry}; it holds {:?}", after.entries);
    ensure!(
        after.has(&before_default),
        "{esp}/loader/entries must still hold {before_default}, the entry that booted before the update; it holds {:?}",
        after.entries
    );
    let dir = format!("{esp}/{os_id}-{}", next.serial);
    sys.sh(&format!("test -s {dir}/vmlinuz && test -s {dir}/initramfs.img"))
        .with_context(|| format!("the new entry {entry} loads its kernel and initramfs from {dir}; they are not both there"))?;
    let selected = loader_var(&mut sys, "LoaderEntrySelected")?;
    ensure!(
        selected.as_deref().is_some_and(|s| same_entry(s, &entry)),
        "systemd-boot started {selected:?} (LoaderEntrySelected); the system was to boot through {entry} (before the update it was {selected_before:?})"
    );

    // The base-move check ran for this serial at boot, without error.
    let report_path = format!("{STATE_DIR}/after-update.json");
    sys.ok(
        &format!(
            "(i=0; while [ $i -lt 60 ]; do grep -q '\"serial\": {}' {report_path} 2>/dev/null && exit 0; i=$((i+1)); sleep 2; done; exit 1)",
            next.serial
        ),
        Budget::Started,
    )
    .with_context(|| {
        format!("{report_path} does not name serial {} two minutes after boot: the recupdate-after-update job did not run", next.serial)
    })?;
    let report = parse_json(&report_path, &sys.sh(&format!("cat {report_path}"))?)?;
    if let Some(error) = report["error"].as_str() {
        bail!("the base-move check (recupdate after-update) could not run on serial {}: {error}", next.serial);
    }
    let checked = sys.sh(&format!("cat {STATE_DIR}/checked-serial"))?;
    super::update::expect_checked_serial(&checked, next.serial)?;

    // The init system reports nothing failed.
    match init {
        InitSystem::Openrc => {
            let failed = crate::guest::failed_services(sys.console()?, &h.variant)?;
            ensure!(failed.is_empty(), "OpenRC reports services that did not start on the updated system:\n{failed}");
        }
        InitSystem::Systemd => {
            let (_, state) = sys.code("systemctl is-system-running --wait 2>&1", Budget::Started)?;
            if state.trim() != "running" {
                let failed = sys.code("systemctl --failed --no-legend 2>&1", Budget::Command)?.1;
                bail!("systemd reports the updated system {}; failed units:\n{failed}", state.trim());
            }
        }
    }

    // Nothing newer: the channel still serves the installed release. The new boot has no
    // route and no key yet.
    network(sys.console()?)?;
    sys.sh(&channel.guest_setup())?;
    let check = format!("env {env} recupdate check --json 2>/dev/null");
    let report = parse_json(&check, &sys.ok(&check, Budget::Stage)?)?;
    ensure!(
        report["available"].is_null(),
        "ran `{check}` on the updated system with the channel still serving serial {}; it offers a release: {report}",
        next.serial
    );

    // 3. Applying again finds nothing to do and changes nothing.
    let held = snapshot(&mut sys)?;
    let apply = format!("env {env} recupdate apply --json 2>&1");
    let (code, output) = sys.code(&apply, Budget::Setup)?;
    ensure!(code == 0, "ran `{apply}` on the updated system; it exited {code}, 0 was expected. It printed:\n{output}");
    let done = done_event(&apply, &output)?;
    ensure!(
        done["restart_needed"] == json!(false) && done["serial"].as_u64() == Some(next.serial),
        "ran `{apply}` with nothing newer; its done event was to say restart_needed false and serial {}: {done}",
        next.serial
    );
    let later_step = json_lines(&output)
        .into_iter()
        .find(|e| e["event"] == "step" && e["n"].as_u64() != Some(1));
    ensure!(
        later_step.is_none(),
        "ran `{apply}` with nothing newer; it went on past step 1: {}",
        later_step.unwrap_or_default()
    );
    let now = snapshot(&mut sys)?;
    ensure!(
        held == now,
        "`{apply}` with nothing newer changed the release record or the boot files:\nbefore:\n{held}\nafter:\n{now}"
    );
    sys.poweroff()?;
    drop(channel);

    Ok(format!(
        "{} boots: recupdate check offered serial {} and recupdate apply (exit 0, done with restart_needed, no failed event) updated from serial {installed}; after the restart the release record and release-state say serial {} complete, {} kept across the update and one saved after it; {ACCOUNT} is in /etc/passwd with id {account} and owns /{OWNED}; untouched {untouched} is the release's, edited {edited} the user's with the release's version beside it as .recipe-new; loader.conf and LoaderEntryDefault name {entry}, systemd-boot started it, and {before_default} is still listed; the recupdate-after-update job ran for this serial without error; the init system reported nothing failed; recupdate check offered nothing more, and a second recupdate apply ended with done, no restart and no later step, leaving the release record, loader.conf, the entries and LoaderEntryDefault as they were",
        machine.boots,
        next.serial,
        next.serial,
        settings.describe(applied)
    ))
}
