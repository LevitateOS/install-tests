//! session: the user `scenario` of a desktop install made through the install screen
//! (`install --driver ui`) logs in at the login screen, typed through the VM's keyboard the
//! way a person does (`recqemu::libvirt::Domain::send_keys`). Over the serial console, as
//! root, `session.sh` checks each phase: before any key the session checks must fail (a
//! check that passes before the login is a broken check); after the login a session for the
//! user runs with its desktop, PipeWire and WirePlumber, and the privilege tool asks for the
//! password and takes it; after a wrong password no session starts and the login screen is
//! still up. Screenshots of each phase go into the run folder; the user's password is
//! masked in every log the run leaves. Design:
//! docs/production-readiness-designs/21-testing-and-ci.md, part 3c.

use super::install::{UI_PASSWORD, UI_USER};
use super::{Harness, InstallRun, overlay_install, scenario_evidence};
use crate::budget::Budget;
use crate::guest;
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::wait_installed_boot;
use crate::story::mask;
use anyhow::{Context, Result, bail};
use distro_contract::ScenarioId;
use distro_contract::profile::Flavour;
use recqemu::Guest;
use std::path::Path;
use std::time::{Duration, Instant};

/// The login screen's daemon; the scenario runs only where it exists.
const RECLOGIND: &str = "/usr/bin/reclogind";
/// How long a session may take to start after the password's Enter.
const SESSION_START: Duration = Duration::from_secs(120);

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let serial_log = run_dir.join("serial.log");
    let result = drive(h, install, run_dir, &serial_log);
    // The password went over the serial console (the sudo check): mask it in the transcript.
    // libvirt writes the serial log itself, so it cannot be masked as it is written; it is
    // masked here, after the run, on success and on failure alike.
    mask_file(&serial_log, &[UI_PASSWORD])?;
    result.map_err(|err| anyhow::anyhow!(mask(&format!("{err:#}"), &[UI_PASSWORD])))
}

fn drive(h: &Harness, install: &InstallRun, run_dir: &Path, serial_log: &Path) -> Result<String> {
    let variant = &h.variant;
    if install.flavour != Flavour::Desktop {
        bail!(
            "session logs in to a desktop; the install run is a {} install",
            install.flavour
        );
    }
    let (disk, vars) = overlay_install(install, run_dir)?;
    let mut vm = session::spawn(VmSpec {
        disk: Some(&disk),
        flavour: install.flavour,
        vars: Vars::Existing(&vars),
        serial_log: Some(serial_log),
        ..VmSpec::new(variant, ScenarioId::Session)
    })?;
    let result = steps(h, install, run_dir, &mut vm);
    if result.is_err() {
        // What the screen showed when it went wrong, beside the numbered screenshots.
        let shot = run_dir.join("error.png");
        if let Err(err) = vm.domain().screenshot(&shot) {
            eprintln!("[warn] no screenshot of the failure: {err:#}");
        }
        return result.context("the screen at the failure is error.png in the run folder");
    }
    result
}

fn steps(h: &Harness, install: &InstallRun, run_dir: &Path, vm: &mut session::Vm) -> Result<String> {
    let variant = &h.variant;
    {
        let console = vm.console()?;
        wait_installed_boot(console, variant)?;
        crate::qemu::login(console, "root", crate::expect::root_password(variant))?;
        if !console
            .exec(&format!("test -x {RECLOGIND}"), Budget::Command.get())?
            .success()
        {
            bail!(
                "this desktop install has no {RECLOGIND}: the login-screen group of the default set is not installed"
            );
        }
    }
    let desktop = variant.contract.profile.desktop.as_str().to_string();
    let phase = |vm: &mut session::Vm, phase: &str| -> Result<String> {
        guest::run_evidence(
            vm.console()?,
            variant,
            &scenario_evidence(ScenarioId::Session)?,
            &[
                ("SCENARIO_SESSION_PHASE", phase),
                ("SCENARIO_USER", UI_USER),
                ("SCENARIO_USER_PASSWORD", UI_PASSWORD),
                ("SCENARIO_DESKTOP", desktop.as_str()),
            ],
        )
        .with_context(|| format!("the {phase} phase"))
    };

    // Fail-before: with the login screen up and no key typed, the session checks fail.
    phase(vm, "greeter")?;
    vm.domain().screenshot(&run_dir.join("1-greeter.png"))?;

    // The login, through the keyboard: Enter on the user in the list, the password, Enter
    // (the greeter's focus order, tools/reclogin/docs/how-it-works.md).
    log_in(vm, UI_PASSWORD)?;
    wait_for_session(vm, true)?;
    let logged_in = phase(vm, "session")?;
    vm.domain().screenshot(&run_dir.join("2-session.png"))?;

    // A wrong password starts nothing, and the login screen stays.
    vm.console()?.exec(
        &format!("loginctl terminate-user {UI_USER}"),
        Budget::Command.get(),
    )?;
    wait_for_session(vm, false)?;
    std::thread::sleep(Duration::from_secs(10));
    vm.domain()
        .screenshot(&run_dir.join("3-greeter-again.png"))?;
    log_in(vm, "wrong-password")?;
    std::thread::sleep(Duration::from_secs(15));
    phase(vm, "refused")?;
    vm.domain().screenshot(&run_dir.join("4-refused.png"))?;

    Ok(format!(
        "{UI_USER} logged in at the login screen of a {} {} desktop install; {logged_in}; a wrong password was refused; \
         screenshots 1-greeter.png to 4-refused.png{}",
        install.mode,
        desktop,
        if variant.contract.profile.privilege.as_str() == "doas" {
            "; doas asking for and taking the password is shown by its rule (permit persist :wheel, read as root), not by a live prompt"
        } else {
            ""
        }
    ))
}

/// The user logs in at the login screen of a system that has just started, and
/// the session starts. Root is logged in on the serial console.
pub(super) fn logs_in_at_the_screen(h: &Harness, vm: &mut session::Vm) -> Result<()> {
    guest::run_evidence(
        vm.console()?,
        &h.variant,
        &scenario_evidence(ScenarioId::Session)?,
        &[
            ("SCENARIO_SESSION_PHASE", "greeter"),
            ("SCENARIO_USER", UI_USER),
            ("SCENARIO_DESKTOP", h.variant.contract.profile.desktop.as_str()),
        ],
    )
    .context("the login screen")?;
    log_in(vm, UI_PASSWORD)?;
    wait_for_session(vm, true)
}

fn log_in(vm: &session::Vm, password: &str) -> Result<()> {
    let domain = vm.domain();
    domain.send_keys(&["KEY_ENTER"])?;
    std::thread::sleep(Duration::from_secs(2));
    domain.type_text(password)?;
    domain.send_keys(&["KEY_ENTER"])
}

/// Wait until a session of the user exists (`present`) or none does, polling `loginctl`
/// over the serial console.
fn wait_for_session(vm: &mut session::Vm, present: bool) -> Result<()> {
    let started = Instant::now();
    let check = format!(
        "loginctl list-sessions --no-legend 2>/dev/null | awk '{{print $3}}' | grep -qx {UI_USER}"
    );
    while started.elapsed() < SESSION_START {
        if vm.console()?.exec(&check, Budget::Command.get())?.success() == present {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    bail!(
        "{} {}s after {}; see the screenshots in the run folder",
        if present {
            format!("no session for {UI_USER}")
        } else {
            format!("the session of {UI_USER} is still there")
        },
        SESSION_START.as_secs(),
        if present {
            "the password's Enter"
        } else {
            "loginctl terminate-user"
        }
    )
}

/// Replace the passwords with `***` in a log file the run wrote.
pub(super) fn mask_file(path: &Path, secrets: &[&str]) -> Result<()> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&bytes);
    if secrets.iter().any(|secret| text.contains(secret)) {
        std::fs::write(path, mask(&text, secrets))
            .with_context(|| format!("masking the password in {}", path.display()))?;
    }
    Ok(())
}
