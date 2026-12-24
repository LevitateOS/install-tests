//! boot-other-no-efivars (topic 12, Verification 7), on an A/B install run:
//!
//! 1. The scenario records how the system mounted efivarfs (on AcornOS, which
//!    OpenRC service does it), then makes it read-only for this boot and,
//!    through a unit or OpenRC service of its own in `/etc`, for every later
//!    boot of both roots.
//! 2. `recab boot-other` ends with exit 20 and the boot-menu line: restart
//!    and choose the other root's title in the menu.
//! 3. `recab update` to the newest local release build (served with the next
//!    serial) finishes with `next_boot: choose-in-menu`.
//! 4. The scenario restarts, reads the menu on the serial console and picks
//!    that title with `virsh send-key`. The updated root boots. The install's
//!    `LoaderEntryDefault` (root A) cannot change and would win over
//!    `loader.conf`, so `recab started` changes neither (both keep naming
//!    root A), the start ends `inconclusive`, and `recab keep` ends with exit
//!    22 and the way forward. With efivarfs writable again, `recab keep`
//!    makes root B the default, in `loader.conf` too.

use anyhow::{Context, Result, bail, ensure};
use recqemu::serial::strip_ansi_codes;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use super::guest_shell::{ok, run as run_code};
use super::uefi::{Disk, EFIVARS, Tools, booted_serial, esp, recab_status, served_build, update};
use super::{Harness, InstallRun, ScenarioId, Skipped};
use crate::budget::Budget;
use crate::qemu::Console;
use recpart::InstallMode;

/// The scenario's own service that remounts efivarfs read-only early.
const UNIT: &str = "scenario-efivars-ro";

/// Exit code of a backend that cannot do it here (recab's `backend_unavailable`).
const BACKEND_UNAVAILABLE: i32 = 20;
/// recab's exit status for a partial result.
const PARTIAL_UPDATE: i32 = 22;

/// Remove the scenario's read-only service (the settings in /etc are shared
/// by both roots, so this is one removal).
fn remove_read_only_efivars(console: &mut Console, openrc: bool) -> Result<()> {
    let command = if openrc {
        format!("rc-update del {UNIT} sysinit; rm -f /etc/init.d/{UNIT}")
    } else {
        format!("rm -f /etc/systemd/system/sysinit.target.wants/{UNIT}.service /etc/systemd/system/{UNIT}.service && systemctl daemon-reload")
    };
    ok(console, &command, Budget::Command).map(|_| ())
}

fn install_read_only_efivars(console: &mut Console, openrc: bool) -> Result<()> {
    let remount = format!("if grep -q ' {EFIVARS} ' /proc/mounts; then mount -o remount,ro {EFIVARS}; fi");
    let command = if openrc {
        format!(
            "printf '%s\\n' '#!/sbin/openrc-run' 'description=\"efivarfs read-only (scenario)\"' \
             'depend() {{ after sysfs; before localmount; }}' \
             'start() {{ {remount}; return 0; }}' > /etc/init.d/{UNIT} && chmod 755 /etc/init.d/{UNIT} && rc-update add {UNIT} sysinit"
        )
    } else {
        format!(
            "printf '%s\\n' '[Unit]' 'Description=efivarfs read-only (scenario)' 'DefaultDependencies=no' \
             'After=sys-firmware-efi-efivars.mount' 'Before=sysinit.target' '[Service]' 'Type=oneshot' \
             \"ExecStart=/bin/sh -c '{remount}'\" '[Install]' 'WantedBy=sysinit.target' > /etc/systemd/system/{UNIT}.service \
             && mkdir -p /etc/systemd/system/sysinit.target.wants \
             && ln -sf ../{UNIT}.service /etc/systemd/system/sysinit.target.wants/{UNIT}.service"
        )
    };
    ok(console, &command, Budget::Command).context("installing the read-only efivarfs service")?;
    ok(console, &remount, Budget::Command)?;
    efivars_read_only(console)
}

fn efivars_read_only(console: &mut Console) -> Result<()> {
    let options = ok(console, &format!("findmnt -n -o OPTIONS {EFIVARS} || echo unmounted"), Budget::Command)?;
    let options = options.trim();
    ensure!(
        options == "unmounted" || options.split(',').any(|o| o == "ro"),
        "efivarfs is writable ({options}); the scenario's service did not make it read-only"
    );
    Ok(())
}

/// The titles of the loader entries, by entry id.
fn entry_titles(console: &mut Console) -> Result<Vec<(String, String)>> {
    let out = ok(
        console,
        &format!("for f in {}/loader/entries/*.conf; do printf '%s\\t' \"$(basename \"$f\" .conf)\"; sed -n 's/^title[[:space:]]*//p' \"$f\" | head -n1; done", esp()),
        Budget::Command,
    )?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(id, title)| (id.trim().to_owned(), title.trim().to_owned()))
        .filter(|(_, title)| !title.is_empty())
        .collect())
}

/// Read systemd-boot's menu from the serial console and pick `wanted` with
/// key presses: the first key stops the menu's timeout; the entries' order
/// is the order their titles were drawn in.
fn pick_in_menu(vm: &mut crate::qemu::session::Vm, titles: &[String], wanted: &str, log: &Path) -> Result<()> {
    let uri = vm.domain().uri().to_owned();
    let name = vm.domain().name().to_owned();
    let key = |k: &str| recqemu::libvirt::virsh(&uri, &["send-key", &name, k]).map(|_| ());
    let console = vm.console()?;
    let mut screen = String::new();
    let start = Instant::now();
    let mut stopped: Option<Instant> = None;
    let mut last_space = Instant::now() - Duration::from_millis(250);
    loop {
        if stopped.is_none() && last_space.elapsed() >= Duration::from_millis(200) {
            let _ = key("KEY_SPACE");
            last_space = Instant::now();
        }
        if let Some(line) = console.recv_line(Duration::from_millis(200))? {
            screen.push_str(&strip_ansi_codes(&line));
            screen.push('\n');
        }
        if stopped.is_none() && titles.iter().any(|t| screen.contains(t.as_str())) {
            key("KEY_HOME")?;
            stopped = Some(Instant::now());
        }
        if stopped.is_some_and(|s| s.elapsed() > Duration::from_secs(3)) {
            break;
        }
        if start.elapsed() > Budget::BootSilence.get() {
            fs::write(log, &screen)?;
            bail!("systemd-boot's menu did not show on the serial console; what came is in {}", log.display());
        }
    }
    fs::write(log, &screen)?;
    let mut shown: Vec<(usize, &String)> = titles.iter().filter_map(|t| screen.find(t.as_str()).map(|at| (at, t))).collect();
    shown.sort();
    let index = shown
        .iter()
        .position(|(_, t)| t.as_str() == wanted)
        .with_context(|| format!("the menu did not show '{wanted}'; it is in {}", log.display()))?;
    eprintln!("    -> Pick '{wanted}' (entry {} of {}) in the boot menu", index + 1, shown.len());
    key("KEY_HOME")?;
    for _ in 0..index {
        key("KEY_DOWN")?;
    }
    key("KEY_ENTER")
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    if install.mode != InstallMode::Ab {
        return Err(Skipped(format!("boot-other-no-efivars needs an A/B install run; this one is {}", install.mode)).into());
    }
    let scenario = ScenarioId::BootOtherNoEfivars;
    let mut disk = Disk::overlay(h, scenario, install, run_dir)?;
    let mut vm = disk.boot()?;
    let console = vm.console()?;

    let openrc = run_code(console, "test -d /run/openrc", Budget::Command)?.0 == 0;
    let record = ok(
        console,
        &format!(
            "findmnt -n -o SOURCE,FSTYPE,OPTIONS {EFIVARS} || echo 'efivarfs is not mounted'; \
             if [ -d /run/openrc ]; then grep -ls efivarfs /etc/init.d/* /etc/fstab 2>/dev/null; rc-status sysinit 2>/dev/null; fi"
        ),
        Budget::Command,
    )?;
    fs::write(run_dir.join("efivarfs-mount.txt"), &record)?;
    install_read_only_efivars(console, openrc)?;

    let status = recab_status(console)?;
    let other = status["other"].as_str().context("recab status names no other root")?.to_owned();
    let (code, out) = run_code(console, "recab boot-other 2>&1", Budget::Command)?;
    // Fail-before: recab took a missing EFI variable write for success, or
    // failed without the way through the menu.
    ensure!(code == BACKEND_UNAVAILABLE, "recab boot-other with read-only variables ended with {code}, not {BACKEND_UNAVAILABLE}:\n{out}");
    ensure!(out.contains("the firmware variables cannot be changed here"), "recab boot-other did not say why:\n{out}");
    let title = out
        .split_once("choose '")
        .and_then(|(_, rest)| rest.split_once("' in the boot menu"))
        .map(|(t, _)| t.to_owned())
        .with_context(|| format!("recab boot-other printed no menu line:\n{out}"))?;

    let serial = booted_serial(console)? + 1;
    let (served, serial) = served_build(h, iso, &run_dir.join("served"), Some(serial), None)?;
    let done = update(console, &served, serial, InstallMode::Ab, Tools::Current)?;
    let next_boot = done
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find_map(|v| v["next_boot"].as_str().map(str::to_owned));
    ensure!(
        next_boot.as_deref() == Some("choose-in-menu"),
        "recab update with read-only variables did not finish with next_boot: choose-in-menu:\n{done}"
    );
    let entries = entry_titles(console)?;
    let wanted_id = entries
        .iter()
        .find(|(_, t)| *t == title)
        .map(|(id, _)| id.clone())
        .with_context(|| format!("no loader entry has the title '{title}' recab named: {entries:?}"))?;
    let titles: Vec<String> = entries.iter().map(|(_, t)| t.clone()).collect();
    vm.shutdown_from_guest("reboot")?;
    drop(vm);

    let mut vm = disk.start()?;
    pick_in_menu(&mut vm, &titles, &title, &run_dir.join(format!("boot-{:02}-menu.txt", disk.boots)))?;
    disk.login(&mut vm)?;
    let console = vm.console()?;
    efivars_read_only(console)?;
    let now = recab_status(console)?;
    ensure!(now["booted"] == other.as_str(), "picking '{title}' did not start root {other}: {now}");
    ensure!(booted_serial(console)? == serial, "root {other} is not the update to serial {serial}");
    // Wait until recab started has judged this start.
    let budget = Budget::Started.get();
    let start = Instant::now();
    let status = loop {
        let status = recab_status(console)?;
        if status["startup"] != "starting" {
            break status;
        }
        if start.elapsed() > budget {
            bail!("recab started did not end on root {other} within {budget:?}: {status}");
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    // The install set LoaderEntryDefault to root A's entry; with read-only
    // variables it cannot change, and it wins over loader.conf. recab must say
    // so (partial result) and leave loader.conf naming the same entry as the
    // variable, instead of reporting root B as the default.
    // Fail-before: recab wrote loader.conf alone and reported success while
    // systemd-boot kept starting root A.
    let loader_default = |console: &mut Console| -> Result<String> {
        let conf = ok(console, &format!("sed -n 's/^default[[:space:]]*//p' {}/loader/loader.conf", esp()), Budget::Command)?;
        Ok(conf.trim().trim_end_matches(".conf").to_owned())
    };
    let default = loader_default(console)?;
    ensure!(
        default != wanted_id,
        "recab started wrote root {other}'s entry {wanted_id} into loader.conf although LoaderEntryDefault names another entry and cannot change: {status}"
    );
    ensure!(
        status["boot_default"] != other.as_str() && status["startup"] == "inconclusive",
        "with LoaderEntryDefault naming root A and read-only variables, root {other} must not count as the default: {status}"
    );
    let (code, out) = run_code(console, "recab keep 2>&1", Budget::Command)?;
    ensure!(
        code == PARTIAL_UPDATE && out.contains("Make efivarfs writable"),
        "recab keep with read-only variables and LoaderEntryDefault naming root A ended with {code}, not {PARTIAL_UPDATE} with the way forward:\n{out}"
    );
    // The way forward: writable variables, then keep.
    remove_read_only_efivars(console, openrc)?;
    ok(console, &format!("mount -o remount,rw {EFIVARS}"), Budget::Command)?;
    ok(console, "recab keep", Budget::Command)?;
    let status = recab_status(console)?;
    let default = loader_default(console)?;
    ensure!(
        status["boot_default"] == other.as_str() && status["booted_is_default"] == true && default == wanted_id,
        "after making efivarfs writable, recab keep did not make root {other} the default (loader.conf '{default}', entry {wanted_id}): {status}"
    );
    vm.shutdown_from_guest("poweroff")?;
    Ok(format!(
        "{} efivarfs read-only: boot-other exit 20 with the menu line, update next_boot choose-in-menu; '{title}' picked by send-key booted root {other}; the stale LoaderEntryDefault reported as partial (keep exit 22), and keep made root {other} the default once efivarfs was writable",
        if openrc { "OpenRC" } else { "systemd" }
    ))
}
