//! What the A/B rollback scenarios share
//! (docs/production-readiness-designs/14-ab-rollback-robustness.md,
//! "Verification"): the startup verdict `recab-started` leaves and the clean
//! listing of a stock image, the trial option on the boot entries, writing
//! systemd-boot's default, `recab started` with no bootable default, a trial
//! that fails in the installed initramfs and restarts by itself, and files
//! written into the guest.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use recab::Slot;
use recqemu::shell_quote;
use serde_json::Value;
use std::fs;
use std::path::Path;

use super::guest_shell::{json, ok, run as run_code};
use super::machine_state::LOADER_VENDOR_GUID;
use crate::budget::Budget;
use crate::qemu::Console;
use crate::qemu::session;

/// The kernel option that makes the installed initramfs reboot on failure;
/// recab puts it on the entries of the root that is not the default.
pub(super) const TRIAL_OPTION: &str = recinit::live::FAIL_REBOOT_OPTION;
/// This boot's startup verdict, written by `recab started` and `recab keep`.
pub(super) const STARTED_FILE: &str = "/run/recab/started.json";
/// The failed services of the default root's last good start.
pub(super) const LAST_GOOD: &str = "/var/lib/recab/last-good.json";
/// What `recab started` prints when it does not restart a root that did not
/// finish starting, because nothing else is set to start by default (RAB-11).
pub(super) const REPAIR_TEXT: &str =
    "no other root or system is set to start by default, so the machine stays here for repair";

/// `recab --json status`.
pub(super) fn status(console: &mut Console) -> Result<Value> {
    let command = "recab --json status";
    json(command, &ok(console, command, Budget::Command)?)
}

/// `recab --json status` once `recab-started` has given this boot a verdict
/// (its `startup` is no longer `starting` or `unknown`).
pub(super) fn settled_startup(console: &mut Console) -> Result<Value> {
    let wait = "(i=0; while [ $i -lt 140 ]; do recab --json status 2>/dev/null | grep -Eq '\"startup\": *\"(starting|unknown)\"' || exit 0; i=$((i+1)); sleep 2; done; exit 1)";
    if run_code(console, wait, Budget::Started)?.0 != 0 {
        let now = status(console)?;
        bail!("recab-started gave this boot no startup verdict in time (startup is still {}): {now}", now["startup"]);
    }
    status(console)
}

/// The clean listing of a stock image: after `recab-started`, this boot
/// finished starting as (or became) the boot default, nothing new failed and
/// the failed-services list could be read. Returns the status.
///
/// Fail-before: recab before topic 14 has no `startup` field in its status
/// (and writes no `/run/recab/started.json`), so the first check fails.
pub(super) fn clean_listing(console: &mut Console, when: &str) -> Result<Value> {
    let status = settled_startup(console)?;
    let startup = status["startup"].as_str();
    ensure!(
        matches!(startup, Some("default" | "made_default")),
        "{when}: recab-started left startup {:?}; a stock image must finish starting as the boot default or become it. Status: {status}",
        status["startup"]
    );
    ensure!(
        status["new_failures"].as_array().is_some_and(Vec::is_empty),
        "{when}: a stock image lists new failures, which would hold every update back: {}",
        status["new_failures"]
    );
    let command = format!("cat {STARTED_FILE}");
    let started = json(&command, &ok(console, &command, Budget::Command)?)?;
    ensure!(
        started["failed_unlisted"].is_null(),
        "{when}: recab could not list the failed services of a stock image ({}); an unreadable list holds a trial back",
        started["failed_unlisted"]
    );
    Ok(status)
}

/// The slot a status field names.
pub(super) fn slot(value: &Value) -> Option<Slot> {
    match value.as_str() {
        Some("A" | "a") => Some(Slot::A),
        Some("B" | "b") => Some(Slot::B),
        _ => None,
    }
}

/// An entry file on the ESP.
pub(super) fn entry_path(name: &str) -> String {
    format!("{}/{}/{name}", recpart::policy::ESP_MOUNT, recab::ENTRIES_DIR)
}

/// Whether the entry `name` (which must exist) carries the trial option.
fn carries_trial(console: &mut Console, name: &str) -> Result<bool> {
    let path = entry_path(name);
    let text = ok(console, &format!("cat {path}"), Budget::Command)
        .with_context(|| format!("reading the boot entry {path}"))?;
    Ok(text
        .lines()
        .filter(|l| l.split_whitespace().next() == Some("options"))
        .flat_map(|l| l.split_whitespace().skip(1))
        .any(|word| word == TRIAL_OPTION))
}

/// `slot`'s entry and shipped-settings entry carry the trial option (`trial`)
/// or do not.
pub(super) fn expect_trial(console: &mut Console, os_id: &str, slot: Slot, trial: bool, when: &str) -> Result<()> {
    for name in [recab::entry_name(os_id, slot), recab::shipped_entry_name(os_id, slot)] {
        let has = carries_trial(console, &name)?;
        let why = if trial {
            format!("carry it (root {slot} is not the boot default)")
        } else {
            "not (a root that is the default, or with no bootable A/B default, keeps its shell)".to_string()
        };
        ensure!(
            has == trial,
            "{when}: the entry {name} of root {slot} {} {TRIAL_OPTION}; it must {why}",
            if has { "carries" } else { "does not carry" },
        );
    }
    Ok(())
}

/// The entries follow the trial rule for `default`: the default root's are
/// plain and the other root's carry the option; with no bootable A/B default
/// (`None`) both are plain.
///
/// Fail-before: recab before topic 14 writes no trial option at all, so the
/// non-default root's check fails.
pub(super) fn expect_entries_follow(console: &mut Console, os_id: &str, default: Option<Slot>, when: &str) -> Result<()> {
    for slot in Slot::ALL {
        expect_trial(console, os_id, slot, default.is_some_and(|d| d != slot), when)?;
    }
    Ok(())
}

/// Write `content` to `path` in the guest (base64 in chunks, so no quote
/// grows the command), with `mode`.
pub(super) fn put_file(console: &mut Console, path: &str, content: &str, mode: u32) -> Result<()> {
    let encoded = STANDARD.encode(content.as_bytes());
    let staged = format!("{path}.b64");
    let p = shell_quote(path);
    let s = shell_quote(&staged);
    ok(console, &format!("mkdir -p \"$(dirname {p})\" && : > {s}"), Budget::Command)?;
    for chunk in encoded.as_bytes().chunks(1500) {
        let chunk = std::str::from_utf8(chunk).expect("base64 is ASCII");
        ok(console, &format!("printf '%s' {chunk} >> {s}"), Budget::Command)?;
    }
    ok(console, &format!("base64 -d {s} > {p} && rm -f {s} && chmod {mode:o} {p}"), Budget::Command)
        .with_context(|| format!("writing {path} in the guest"))?;
    Ok(())
}

/// Point systemd-boot's default at entry `id`: loader.conf's `default` line
/// and the firmware's `LoaderEntryDefault` (written as bootctl does: 4 bytes
/// of attributes and the NUL-terminated UTF-16LE id).
pub(super) fn point_default_at(console: &mut Console, id: &str) -> Result<()> {
    let conf = format!("{}/{}", recpart::policy::ESP_MOUNT, "loader/loader.conf");
    ok(
        console,
        &format!("grep -v '^default ' {conf} > /run/ab-loader.conf; printf 'default %s\\n' {} >> /run/ab-loader.conf && cat /run/ab-loader.conf > {conf} && sync", shell_quote(id)),
        Budget::Command,
    )
    .with_context(|| format!("making {id} the default in {conf}"))?;
    let mut bytes = 7u32.to_le_bytes().to_vec();
    for unit in id.encode_utf16().chain([0]) {
        bytes.extend(unit.to_le_bytes());
    }
    let var = format!("/sys/firmware/efi/efivars/LoaderEntryDefault-{LOADER_VENDOR_GUID}");
    ok(
        console,
        &format!(
            "f={var}; if [ -e \"$f\" ]; then chattr -i \"$f\" 2>/dev/null; rm -f \"$f\"; fi; printf '%s' {} | base64 -d > \"$f\"",
            STANDARD.encode(&bytes)
        ),
        Budget::Command,
    )
    .with_context(|| format!("writing LoaderEntryDefault = {id}"))?;
    Ok(())
}

/// `recab started` on a booted root that is not the default and whose startup
/// does not finish (`--timeout 0`: recab's own verdict for a startup that did
/// not finish within its time), while nothing can boot by default: recab must
/// print the repair text, write the `inconclusive` verdict and not restart.
/// Returns what it printed.
///
/// Fail-before: recab before RAB-11 restarted whenever the booted root was not
/// the default, so the boot id check after the pause fails (the console
/// stops answering), and it printed no repair text.
pub(super) fn started_stays_for_repair(console: &mut Console, when: &str) -> Result<String> {
    let before = ok(console, "cat /proc/sys/kernel/random/boot_id", Budget::Command)?;
    let command = "recab started --timeout 0 2>&1";
    let (code, output) = run_code(console, command, Budget::Command)?;
    ensure!(
        code == 0 && output.contains(REPAIR_TEXT),
        "{when}: `{command}` must exit 0 and print '{REPAIR_TEXT}'; it exited {code}:\n{output}"
    );
    let after = ok(console, "sleep 15; cat /proc/sys/kernel/random/boot_id", Budget::Command)
        .with_context(|| format!("{when}: the machine stopped answering after `{command}`: it restarted"))?;
    ensure!(before == after, "{when}: the machine restarted after `{command}` (boot id {before} became {after})");
    let now = status(console)?;
    ensure!(
        now["startup"].as_str() == Some("inconclusive"),
        "{when}: after `{command}` the startup verdict is {}, 'inconclusive' was expected: {now}",
        now["startup"]
    );
    Ok(output)
}

/// Make the trial of `slot` (just picked) print the initramfs's fail() text on
/// the serial port, where [`expect_self_reboot`] reads it. fail() writes to
/// /dev/console, the last `console=` of the entry, and to the kernel log, which
/// the entry's `loglevel=3` keeps off the consoles. An install made through the
/// install screen names the screen last; there the serial console, which the
/// entry must already have, moves to the end. Nothing else of the entry changes.
pub(super) fn fail_text_on_serial(console: &mut Console, os_id: &str, slot: Slot) -> Result<()> {
    let path = entry_path(&recab::entry_name(os_id, slot));
    let text = ok(console, &format!("cat {path}"), Budget::Command)
        .with_context(|| format!("reading the boot entry {path}"))?;
    let options = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("options"))
        .with_context(|| format!("the boot entry {path} has no options line:\n{text}"))?;
    let words: Vec<&str> = options.split_whitespace().collect();
    let consoles: Vec<&str> = words.iter().copied().filter(|w| w.starts_with("console=")).collect();
    if consoles.last().is_some_and(|last| last.starts_with("console=ttyS")) {
        return Ok(());
    }
    let serial = consoles
        .iter()
        .copied()
        .find(|w| w.starts_with("console=ttyS"))
        .with_context(|| format!("the boot entry {path} names no serial console: {options}"))?;
    let moved: Vec<&str> = words.iter().copied().filter(|w| *w != serial).chain([serial]).collect();
    ok(
        console,
        &format!(
            "sed 's|^options.*|options {}|' {path} > /run/ab-trial-entry.conf && cat /run/ab-trial-entry.conf > {path} && sync",
            moved.join(" ")
        ),
        Budget::Command,
    )
    .with_context(|| format!("moving {serial} to the end of {path}"))?;
    ensure!(
        carries_trial(console, &recab::entry_name(os_id, slot))? == words.contains(&TRIAL_OPTION),
        "moving {serial} in {path} changed whether it carries {TRIAL_OPTION}"
    );
    eprintln!("note: {path} named the screen as /dev/console; {serial} is now its last console, so the initramfs's fail() text reaches the serial log");
    Ok(())
}

/// A trial boot (the VM just spawned, its transcript at `log`) must stop in
/// the installed initramfs with `error` (on the serial port, see
/// [`fail_text_on_serial`]) and restart by itself: the domain
/// ends without anyone cutting the power, and the transcript says the trial
/// option made it reboot.
///
/// Fail-before: without the trial option on the picked entry, the initramfs
/// waits at its emergency shell and the domain never ends.
pub(super) fn expect_self_reboot(vm: &mut session::Vm, log: &Path, variant: &distro_contract::Variant, error: &str) -> Result<()> {
    let stopped = vec![error.to_string()];
    let login = crate::expect::installed_boot(variant).success;
    vm.console()?
        .wait_for_boot(
            Budget::BootSilence.get(),
            &recqemu::serial::BootPatterns { success: &stopped, fatal: &login },
        )
        .with_context(|| format!("the trial was expected to stop in the initramfs with '{error}'"))?;
    vm.wait_for_exit(Budget::Shutdown.get()).with_context(|| {
        format!("the trial stopped in the initramfs ('{error}') but did not restart by itself: its entry lacks {TRIAL_OPTION}, or fail() ignored it")
    })?;
    let rebooting = format!("{TRIAL_OPTION} is set: rebooting");
    let mut text = String::new();
    for _ in 0..20 {
        text = fs::read_to_string(log).unwrap_or_default();
        if text.contains(&rebooting) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let tail: Vec<&str> = text.lines().rev().take(20).collect();
    bail!(
        "the trial restarted, but its transcript {} has no '{rebooting}' line; its last lines:\n{}",
        log.display(),
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    )
}
