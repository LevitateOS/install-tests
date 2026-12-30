//! other-root-guard (tools/recab/REQUIREMENTS.md, REQ-5, REQ-7 and REQ-11): recab
//! keeps the changes of the other root, made by hand or by Recipe, in every copy
//! and update, and drops them only with `--fresh`.
//!
//! Inputs: an A/B install and the newest local release build. The build is
//! served from the host with its serial set to the booted root's (so recab
//! finds nothing newer), signed with a throwaway key the guest alone trusts.
//! The Recipe installs reach the internet (jq from GitHub).
//!
//! On root A:
//!
//! 1. `recab merge` writes `/var/lib/recab/other.json` (`holds: copy`).
//! 2. A file written by hand into `/run/recab/other`: `recab merge` keeps it,
//!    `recab copy --fresh` drops it.
//! 3. A shipped file of the other root changed in place with the same size
//!    and its old mtime put back (`touch -r`): `recab merge` still finds and
//!    keeps it. `--fresh` drops it.
//! 4. A hand edit, then `recipe --system install jq`: `recab merge` keeps both.
//! 5. `recab --json update` with nothing newer: one `done` line with
//!    `up_to_date: true`, exit 0, and `other.json`'s fingerprint and time are
//!    unchanged. `--reinstall` applies the release (`other.json` holds
//!    `update`), and the updated root still has jq and the hand edit.
//! 6. A file where the mount-point folder `proc` should be, beside the hand
//!    edit: `recab merge` recreates the filesystem (`recreated: true`), `proc` is
//!    a folder again and the hand edit is there. `recab copy --fresh` recreates
//!    it too, without the hand edit and jq.
//! 7. A copy and an update killed with SIGKILL (the process group, children
//!    included) once the other root's entries are gone and writing has begun:
//!    afterwards `loader/entries` holds neither entry of the other root.
//!    `recab merge` then makes it whole, with both entries.
//! 8. A restart boots root A (the shutdown check runs at each boot).

use anyhow::{Context, Result, bail, ensure};
use recab::Slot;
use serde_json::{Value, json};
use std::path::Path;

use super::guest_shell::json as parse_json;
use super::machine_state::{Machine, OTHER_JSON, Sys, require_mode, shipped_entry};
use super::machine_state_update::{Channel, ServedRelease, build_files, json_lines, read_build};
use super::release_1_0::booted_serial;
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

/// The hand edit in the other root, as recab names it.
const HAND: &str = "file:/usr/share/ms-hand-edit";

/// `recab merge` must put back exactly `ids`.
fn expect_kept(sys: &mut Sys, ids: &[&str], why: &str) -> Result<Value> {
    let copied = copy(sys, "")?;
    let mut kept: Vec<&str> = copied["put_back"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    kept.sort_unstable();
    ensure!(kept == ids, "{why}: `recab merge` must put back {ids:?}: {copied}");
    Ok(copied)
}

/// `recab --json merge`, or `copy` with `flags`, which must succeed: its result.
fn copy(sys: &mut Sys, flags: &str) -> Result<Value> {
    let command = if flags.is_empty() {
        "recab --json merge 2>/dev/null".to_string()
    } else {
        format!("recab --json copy {flags} 2>/dev/null")
    };
    let output = sys.ok(&command, Budget::Stage)?;
    parse_json(&command, &output)
}

fn other_json(sys: &mut Sys) -> Result<Value> {
    sys.json(&format!("cat {OTHER_JSON}"))
}

/// The other root's entries on the ESP, printed one path per line by the shell
/// (uutils `ls` prints several paths on one line).
fn other_entries(sys: &mut Sys, os_id: &str, other: Slot) -> Result<String> {
    let dir = format!("{}/{}", recpart::policy::ESP_MOUNT, recab::ENTRIES_DIR);
    sys.probe(&format!(
        "for f in {dir}/{} {dir}/{}; do if [ -e \"$f\" ]; then printf '%s\\n' \"$f\"; fi; done 2>/dev/null",
        recab::entry_name(os_id, other),
        shipped_entry(os_id, other)
    ))
}

/// Start `command` in its own process group, wait until the other root's
/// normal entry is gone and the command has written a few megabytes, then
/// kill the group. Fails when the command ended before it could be killed.
fn interrupt(sys: &mut Sys, os_id: &str, other: Slot, command: &str) -> Result<()> {
    let entry = format!(
        "{}/{}/{}",
        recpart::policy::ESP_MOUNT,
        recab::ENTRIES_DIR,
        recab::entry_name(os_id, other)
    );
    let script = format!(
        "set -m; {} > /run/ms-interrupted.log 2>&1 < /dev/null & pid=$!; \
         i=0; while [ -e {entry} ] && [ $i -lt 3000 ] && kill -0 $pid 2>/dev/null; do sleep 0.2; i=$((i+1)); done; \
         i=0; while kill -0 $pid 2>/dev/null; do \
           w=$(awk '/^wchar:/{{print $2}}' /proc/$pid/io 2>/dev/null); \
           [ -n \"$w\" ] && [ \"$w\" -ge 4194304 ] && break; \
           i=$((i+1)); [ $i -ge 600 ] && break; sleep 0.05; \
         done; \
         if kill -0 $pid 2>/dev/null; then kill -9 -- -$pid 2>/dev/null || kill -9 $pid; sleep 1; echo killed; else echo ended; fi",
        command
    );
    let out = sys.ok(&script, Budget::Setup)?;
    if !out.lines().any(|l| l.trim() == "killed") {
        let log = sys.probe("cat /run/ms-interrupted.log")?;
        bail!("`{command}` ended before it could be interrupted mid-write; it printed:\n{log}");
    }
    Ok(())
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::OtherRootGuard)?;
    let (dir, mut manifest) = read_build(h, iso)?;
    let files = build_files(&dir, &manifest)?;
    let mut machine = Machine::new(h, install, ScenarioId::OtherRootGuard, run_dir)?;
    let os_id = machine.os_id().to_owned();
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();
    let mount = recab::OTHER_MOUNT;
    super::guest_shell::network(sys.console()?)?;
    let hand = format!("{mount}/usr/share/ms-hand-edit");

    // 1. A record.
    copy(&mut sys, "")?;
    let record = other_json(&mut sys)?;
    ensure!(
        record["holds"] == "copy" && record["changed_by_hand"] == false,
        "after recab merge, {OTHER_JSON} does not record a copy: {record}"
    );

    // 2. A file written by hand.
    sys.sh(&format!("printf 'by hand\\n' > {hand} && sync"))?;
    expect_kept(&mut sys, &[HAND], "after a hand-written file in the other root")?;
    sys.sh(&format!("test -f {hand}")).context("recab merge lost the hand-written file")?;
    copy(&mut sys, "--fresh")?;
    sys.sh(&format!("test ! -e {hand}")).context("recab copy --fresh left the hand-written file")?;

    // 3. touch -r does not hide an edit.
    let shells = format!("{mount}/etc/shells");
    sys.sh(&format!(
        "cp -p {shells} /run/ms-ref && printf 'X' | dd of={shells} bs=1 count=1 conv=notrunc 2>/dev/null && touch -r /run/ms-ref {shells} && sync"
    ))?;
    let same = sys.probe(&format!("stat -c '%s %Y' /run/ms-ref {shells} | uniq | wc -l"))?;
    ensure!(same == "1", "the edit of {shells} changed its size or mtime; the check needs both kept");
    expect_kept(&mut sys, &["file:/etc/shells"], "after an edit whose mtime was put back with touch -r")?;
    copy(&mut sys, "--fresh")?;

    // 4. Recipe after a hand edit.
    sys.sh(&format!("printf 'by hand\\n' > {hand} && sync"))?;
    sys.ok("recipe --system install jq 2>&1", Budget::Stage)
        .context("recipe --system install after a hand edit of the other root")?;
    expect_kept(&mut sys, &[HAND, "package:jq"], "after a hand edit and then a Recipe system install")?;
    let own = format!("test -f {hand} && test -e {mount}/usr/lib/recipe/profile/bin/jq");
    sys.sh(&own).context("recab merge lost jq or the hand-written file")?;

    // 5. Nothing newer; --reinstall.
    manifest["serial"] = json!(booted_serial(sys.console()?)?);
    let release = ServedRelease { manifest, files };
    let channel = Channel::start_for(&release, &mut sys)?;
    let env = channel.env();
    let before = other_json(&mut sys)?;
    let command = format!("env {env} recab --json update 2>&1");
    let output = sys.ok(&command, Budget::Stage)?;
    let lines = json_lines(&output);
    ensure!(
        lines.iter().any(|l| l["event"] == "done" && l["up_to_date"] == true && l["restart_needed"] == false),
        "ran `{command}` with nothing newer; it printed no done line with up_to_date true:\n{output}"
    );
    let after = other_json(&mut sys)?;
    ensure!(
        before["fingerprint"] == after["fingerprint"] && before["written"] == after["written"],
        "`recab update` with nothing newer changed the other root's record:\nbefore: {before}\nafter: {after}"
    );
    sys.ok(&format!("env {env} recab update --reinstall 2>&1"), Budget::Setup)?;
    let record = other_json(&mut sys)?;
    ensure!(record["holds"] == "update", "after recab update --reinstall, {OTHER_JSON} does not hold an update: {record}");
    ensure!(
        sys.status()?["next_boot_once"].as_str() == Some(&other.to_string()),
        "after recab update --reinstall root {other} is not picked for the next boot"
    );

    sys.sh(&own).context("recab update lost jq or the hand-written file")?;

    // 6. A file where a mount-point folder should be.
    sys.sh(&format!("rmdir {mount}/proc && : > {mount}/proc && sync"))?;
    let copied = copy(&mut sys, "")?;
    ensure!(
        copied["recreated"] == true,
        "with a file in place of proc, recab merge did not recreate the other root: {copied}"
    );
    sys.sh(&format!("test -d {mount}/proc && {own}"))
        .context("after the recreated copy, proc is not a folder, or jq or the hand-written file is gone")?;
    let fresh = copy(&mut sys, "--fresh")?;
    ensure!(fresh["recreated"] == true, "recab copy --fresh did not make a new filesystem: {fresh}");

    sys.sh(&format!("! {{ {own}; }}")).context("recab copy --fresh kept the other root's own changes")?;

    // 7. Interrupted copy and update.
    interrupt(&mut sys, &os_id, other, "recab copy --fresh")?;
    let left = other_entries(&mut sys, &os_id, other)?;
    ensure!(left.is_empty(), "after recab merge was killed mid-write, the ESP still holds entries of root {other}:\n{left}");
    interrupt(&mut sys, &os_id, other, &format!("env {env} recab update --reinstall"))?;
    let left = other_entries(&mut sys, &os_id, other)?;
    ensure!(left.is_empty(), "after recab update was killed mid-write, the ESP still holds entries of root {other}:\n{left}");
    drop(channel);
    copy(&mut sys, "")
        .context("recab merge after the interrupted runs")?;
    let back = other_entries(&mut sys, &os_id, other)?;
    ensure!(back.lines().count() == 2, "after a full copy root {other} does not have both entries:\n{back}");

    // 8. A restart, for the shutdown check; whichever root the firmware
    // picks (update --reinstall picked root {other} once) must start.
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let booted = sys.booted()?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: recab merge kept a hand-written file, an edit hidden by touch -r and a Recipe install in root {other}, and --fresh dropped them; recab update with nothing newer exited 0 and left the record; --reinstall applied and kept jq and the hand-written file; a file in place of proc made copy recreate the filesystem and keep both; a killed copy and a killed update left no entry of root {other}, and the next copy restored both; root {booted} restarted with /var clean",
        machine.boots
    ))
}
