//! suspend-lock: the logged-in session of a desktop install made through the
//! install screen (`install --driver ui`) locks across a suspend and wake.
//! Over the serial console, as root, `suspend-lock.sh` checks each phase; the
//! login and lock screens are typed through the VM's keyboard the way a
//! person does (`virsh send-key`); the suspend is `systemctl suspend` on
//! systemd (loginctl dropped the verb) or `loginctl suspend` on elogind, on
//! the serial console, the wake `virsh dompmwakeup`. The domain advertises S3
//! to the guest, with a screen that survives it (`suspend_to_mem`, this
//! scenario only; see `recqemu::libvirt`). The password is
//! masked in every log the run leaves. Design:
//! docs/production-readiness-designs/18-hardware-enablement.md, lines 285-300.

use super::install::{UI_PASSWORD, UI_USER};
use super::{Harness, InstallRun, overlay_install, scenario_evidence};
use crate::budget::Budget;
use crate::guest;
use crate::qemu::session::{self, Vars, Vm, VmSpec};
use crate::qemu::wait_installed_boot;
use crate::story::mask;
use anyhow::{Context, Result, bail};
use distro_contract::ScenarioId;
use distro_contract::Variant;
use distro_contract::profile::Flavour;
use recqemu::Guest;
use recqemu::libvirt::virsh;
use std::path::Path;
use std::time::{Duration, Instant};

/// The login screen's daemon; the scenario runs only where it exists.
const RECLOGIND: &str = "/usr/bin/reclogind";
/// How long a session may take to start after the password's Enter.
const SESSION_START: Duration = Duration::from_secs(120);
/// How long the domain may take to report `pmsuspended` after the suspend,
/// and to report `running` again after the wake.
const SUSPEND_WAKE: Duration = Duration::from_secs(180);
/// How long the serial console may take to answer again after the wake.
const CONSOLE_BACK: Duration = Duration::from_secs(180);
/// How long a lock or unlock may take to show after its cause.
const LOCK_CHANGE: Duration = Duration::from_secs(120);
/// How long a wrong password must leave the session locked.
const WRONG_HOLD: Duration = Duration::from_secs(30);

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let serial_log = run_dir.join("serial.log");
    let result = drive(h, install, run_dir, &serial_log);
    // The password went over the serial console (the unlock checks type it):
    // mask it in the transcript, on success and on failure alike.
    mask_file(&serial_log)?;
    result.map_err(|err| anyhow::anyhow!(mask(&format!("{err:#}"), &[UI_PASSWORD])))
}

fn drive(h: &Harness, install: &InstallRun, run_dir: &Path, serial_log: &Path) -> Result<String> {
    let variant = &h.variant;
    if install.flavour != Flavour::Desktop {
        bail!(
            "suspend-lock locks a desktop session; the install run is a {} install",
            install.flavour
        );
    }
    let (disk, vars) = overlay_install(install, run_dir)?;
    let mut vm = spawn_suspend_vm(variant, &disk, &vars, serial_log)?;
    let result = steps(h, install, run_dir, &mut vm);
    if result.is_err() {
        let shot = run_dir.join("error.png");
        if let Err(err) = vm.domain().screenshot(&shot) {
            eprintln!("[warn] no screenshot of the failure: {err:#}");
        }
        return result.context("the screen at the failure is error.png in the run folder");
    }
    result
}

fn spawn_suspend_vm(
    variant: &Variant,
    disk: &Path,
    vars: &Path,
    serial_log: &Path,
) -> Result<Vm> {
    session::spawn(VmSpec {
        flavour: Flavour::Desktop,
        disk: Some(disk),
        vars: Vars::Existing(vars),
        suspend_to_mem: true,
        serial_log: Some(serial_log),
        ..VmSpec::new(variant, ScenarioId::SuspendLock)
    })
}

fn steps(
    h: &Harness,
    install: &InstallRun,
    run_dir: &Path,
    vm: &mut Vm,
) -> Result<String> {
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
    let phase = |vm: &mut Vm, phase: &str| -> Result<String> {
        guest::run_evidence(
            vm.console()?,
            variant,
            &scenario_evidence(ScenarioId::SuspendLock)?,
            &[
                ("SCENARIO_SUSPENDLOCK_PHASE", phase),
                ("SCENARIO_USER", UI_USER),
                ("SCENARIO_DESKTOP", desktop.as_str()),
            ],
        )
        .with_context(|| format!("the {phase} phase"))
    };

    // The login, through the keyboard: Enter on the user in the list, the
    // password, Enter (the greeter's focus order, tools/reclogin/docs/how-it-works.md).
    vm.domain().screenshot(&run_dir.join("1-greeter.png"))?;
    log_in(vm, UI_PASSWORD)?;
    wait_for_session(vm, true)?;
    // Fail-before: logged in, the desktop runs, and the session is not locked.
    phase(vm, "unlocked")?;
    vm.domain().screenshot(&run_dir.join("2-session.png"))?;
    let before_id = session_id(vm)?;
    let before_pids = desktop_pids(vm, &desktop)?;

    // The suspend, asked for on the serial console as root.
    suspend(vm)?;
    wait_domstate(vm, "pmsuspended", SUSPEND_WAKE)?;

    // The wake. The serial shell froze with the guest; wait for it to answer
    // again before anything is asked of it.
    wake(vm)?;
    wait_domstate(vm, "running", SUSPEND_WAKE)?;
    wait_console_back(vm)?;
    // Right after the wake, before any key: the lock screen, with no
    // desktop content visible.
    vm.domain().screenshot(&run_dir.join("3-after-wake.png"))?;
    // A harmless key first: the display may show only the fade or the
    // wallpaper until a key wakes it.
    shot(vm, run_dir, "4-locked.png")?;
    // The session is locked: logind says so on LevitateOS with
    // kscreenlocker_greet running as the user; xscreensaver-command says
    // "screen locked since" on AcornOS.
    wait_locked(vm, &desktop, true)?;
    phase(vm, "locked")?;
    let resume_id = session_id(vm)?;
    if resume_id != before_id {
        bail!("the suspend changed the session id (was {before_id}, now {resume_id})");
    }

    // A wrong password typed through the keyboard leaves it locked.
    unlock(vm, "wrong-password")?;
    hold_locked(vm, &desktop)?;
    shot(vm, run_dir, "5-wrong-still-locked.png")?;
    phase(vm, "locked")?;

    // The right password unlocks it: not locked, the same session id, the
    // desktop's processes the same pids as before the sleep, PipeWire still
    // running (the phase's sound checks).
    unlock(vm, UI_PASSWORD)?;
    wait_locked(vm, &desktop, false)?;
    shot(vm, run_dir, "6-unlocked.png")?;
    phase(vm, "unlocked")?;
    let after_id = session_id(vm)?;
    if after_id != before_id {
        bail!("the unlock started a new session (was {before_id}, now {after_id})");
    }
    let after_pids = desktop_pids(vm, &desktop)?;
    if after_pids != before_pids {
        bail!(
            "the desktop's processes changed across the sleep (before: {}; after: {})",
            before_pids.join(", "),
            after_pids.join(", ")
        );
    }

    // A lock asked for by the person locks, and the right password unlocks.
    lock_by_person(vm, &desktop)?;
    wait_locked(vm, &desktop, true)?;
    shot(vm, run_dir, "7-relocked.png")?;
    phase(vm, "locked")?;
    unlock(vm, UI_PASSWORD)?;
    wait_locked(vm, &desktop, false)?;
    shot(vm, run_dir, "8-unlocked-again.png")?;
    phase(vm, "unlocked")?;

    Ok(format!(
        "{UI_USER} logged in at the login screen of a {} {} desktop install; the session locked across suspend and wake, \
         a wrong password left it locked, the right one unlocked the same session with the same desktop processes, \
         and a lock asked for by the person unlocked the same way; \
         screenshots 1-greeter.png to 8-unlocked-again.png",
        install.mode, desktop,
    ))
}

fn log_in(vm: &Vm, password: &str) -> Result<()> {
    let domain = vm.domain();
    domain.send_keys(&["KEY_ENTER"])?;
    std::thread::sleep(Duration::from_secs(2));
    domain.type_text(password)?;
    domain.send_keys(&["KEY_ENTER"])
}

/// A password typed at a lock screen (kscreenlocker, xscreensaver): no
/// leading Enter, which at a locker submits an empty password first and its
/// refusal delay can swallow the real one. A harmless key wakes the display.
fn unlock(vm: &Vm, password: &str) -> Result<()> {
    let domain = vm.domain();
    domain.send_keys(&["KEY_LEFTSHIFT"])?;
    std::thread::sleep(Duration::from_secs(2));
    domain.type_text(password)?;
    domain.send_keys(&["KEY_ENTER"])
}

/// A screenshot with the display woken first: a harmless key, then the shot.
fn shot(vm: &Vm, run_dir: &Path, name: &str) -> Result<()> {
    vm.domain().send_keys(&["KEY_LEFTSHIFT"])?;
    std::thread::sleep(Duration::from_secs(2));
    vm.domain().screenshot(&run_dir.join(name))
}

/// The domain's libvirt state (`running`, `pmsuspended`, ...).
fn domstate(vm: &Vm) -> Result<String> {
    let uri = vm.domain().uri().to_owned();
    let name = vm.domain().name().to_owned();
    Ok(virsh(&uri, &["domstate", &name])?
        .trim()
        .to_string())
}

/// Wait until the domain reports `want`, polling with a time limit.
fn wait_domstate(vm: &mut Vm, want: &str, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        let state = domstate(vm)?;
        if state == want {
            return Ok(());
        }
        if started.elapsed() >= timeout {
            bail!(
                "the domain is {state:?}, not {want:?}, {}s after the request; see the screenshots in the run folder",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Ask the guest to suspend in the background, so `exec` returns cleanly:
/// a foreground suspend freezes the shell before the command's done marker
/// comes back, and the marker protocol gets out of step. The `pmsuspended`
/// poll after it is the check.
fn suspend(vm: &mut Vm) -> Result<()> {
    let outcome = vm.console()?.exec(
        "(sleep 3; if command -v systemctl >/dev/null 2>&1; then systemctl suspend; else loginctl suspend; fi) >/dev/null 2>&1 &",
        Budget::Command.get(),
    )?;
    if !outcome.success() {
        bail!(
            "could not ask the guest to suspend:\n{}",
            outcome.output().trim()
        );
    }
    Ok(())
}

/// Wake the suspended domain.
fn wake(vm: &Vm) -> Result<()> {
    let uri = vm.domain().uri().to_owned();
    let name = vm.domain().name().to_owned();
    virsh(&uri, &["dompmwakeup", &name])
        .with_context(|| format!("waking the suspended domain {name}"))?;
    Ok(())
}

/// Wait until the serial console answers again after the wake. The shell
/// froze with the guest, so this waits with a probe rather than `exec`: a
/// timed-out `exec` would leave its done marker pending for the next command.
fn wait_console_back(vm: &mut Vm) -> Result<()> {
    let started = Instant::now();
    let mut last = None;
    while started.elapsed() < CONSOLE_BACK {
        let attempt = CONSOLE_BACK
            .saturating_sub(started.elapsed())
            .min(Duration::from_secs(10));
        let console = vm.console()?;
        // The guest may lose the first bytes of input while resuming from S3; a
        // partial probe can leave the shell inside a quote. Cancel any half line
        // before each short attempt.
        console.send("\x03\n")?;
        match console.wait_shell(attempt) {
            Ok(()) => return Ok(()),
            Err(err) => last = Some(err),
        }
    }
    bail!(
        "the serial console did not answer within {}s after the wake; see the screenshots in the run folder{}",
        CONSOLE_BACK.as_secs(),
        last.map(|err| format!(": {err:#}")).unwrap_or_default()
    )
}

/// Whether the session is locked now, by the desktop's own account:
/// LevitateOS logind's LockedHint with kscreenlocker_greet running as the
/// user; AcornOS xscreensaver-command's "screen locked since" with the
/// DISPLAY and XAUTHORITY of the user's lxqt-session (the authority file is
/// per session, tools/reclogin/src/bin/reclogind/xserver.rs). Mirrors the
/// `locked` phase of `suspend-lock.sh`, which stays the oracle.
fn locked_now(vm: &mut Vm, desktop: &str) -> Result<bool> {
    let user = recqemu::shell_quote(UI_USER);
    let check = match desktop {
        // Wrapped in a subshell: `exit` reports the lock state without
        // ending the root login shell the serial console runs.
        "plasma" => format!(
            "( sid=$(loginctl list-sessions --no-legend 2>/dev/null | awk -v user={user} '$3 == user {{ print $1; exit }}'); \
             [ -n \"$sid\" ] && loginctl show-session \"$sid\" -p LockedHint 2>/dev/null | grep -qx LockedHint=yes && \
             for d in /proc/[0-9]*; do [ \"$(readlink $d/exe 2>/dev/null)\" = /usr/libexec/kscreenlocker_greet ] || continue; \
             [ \"$(awk '/^Uid:/ {{ print $2 }}' $d/status 2>/dev/null)\" = \"$(id -u {user})\" ] && exit 0; done; exit 1 )"
        ),
        "lxqt" => {
            let (display, xauthority) = acorn_display(vm)?;
            let display = recqemu::shell_quote(&display);
            let xauthority = recqemu::shell_quote(&xauthority);
            format!(
                "su - {user} -c \"DISPLAY={display} XAUTHORITY={xauthority} xscreensaver-command -time\" 2>&1 | grep -q \"screen locked since\""
            )
        }
        _ => bail!("unknown desktop {desktop}"),
    };
    Ok(vm.console()?.exec(&check, Budget::Command.get())?.success())
}

/// DISPLAY and XAUTHORITY from the environment of the user's lxqt-session.
fn acorn_display(vm: &mut Vm) -> Result<(String, String)> {
    let user = recqemu::shell_quote(UI_USER);
    let probe = format!(
        "uid=$(id -u {user}) && pid='' && \
         for d in /proc/[0-9]*; do [ \"$(awk '/^Uid:/ {{ print $2 }}' $d/status 2>/dev/null)\" = \"$uid\" ] || continue; \
         [ \"$(readlink $d/exe 2>/dev/null)\" = /usr/bin/lxqt-session ] || continue; pid=${{d#/proc/}}; break; done && \
         [ -n \"$pid\" ] && tr '\\0' '\\n' < /proc/$pid/environ | sed -n 's/^DISPLAY=/DISPLAY=/p; s/^XAUTHORITY=/XAUTHORITY=/p'"
    );
    let outcome = vm.console()?.exec(&probe, Budget::Command.get())?;
    if !outcome.success() {
        bail!(
            "no lxqt-session of {UI_USER} names DISPLAY and XAUTHORITY:\n{}",
            outcome.output().trim()
        );
    }
    let mut display = None;
    let mut xauthority = None;
    for line in outcome.output().lines() {
        if let Some(value) = line.strip_prefix("DISPLAY=") {
            display = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("XAUTHORITY=") {
            xauthority = Some(value.to_string());
        }
    }
    match (display, xauthority) {
        (Some(display), Some(xauthority)) if !display.is_empty() && !xauthority.is_empty() => {
            Ok((display, xauthority))
        }
        _ => bail!("lxqt-session of {UI_USER} names no DISPLAY or XAUTHORITY"),
    }
}

/// Wait until the lock state is `locked` (or not), polling with a limit.
fn wait_locked(vm: &mut Vm, desktop: &str, locked: bool) -> Result<()> {
    let started = Instant::now();
    loop {
        if locked_now(vm, desktop)? == locked {
            return Ok(());
        }
        if started.elapsed() >= LOCK_CHANGE {
            bail!(
                "the session is {} {}s after it should have {}locked; see the screenshots in the run folder",
                if locked { "not locked" } else { "still locked" },
                LOCK_CHANGE.as_secs(),
                if locked { "" } else { "un" },
            );
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// A wrong password must leave the session locked for a while, not just at
/// one instant: poll that it stays locked, and fail as soon as it does not.
fn hold_locked(vm: &mut Vm, desktop: &str) -> Result<()> {
    let started = Instant::now();
    while started.elapsed() < WRONG_HOLD {
        if !locked_now(vm, desktop)? {
            bail!("a wrong password unlocked the session");
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Ok(())
}

/// The user's logind session id.
fn session_id(vm: &mut Vm) -> Result<String> {
    let user = recqemu::shell_quote(UI_USER);
    let outcome = vm.console()?.exec(
        &format!("loginctl list-sessions --no-legend 2>/dev/null | awk -v user={user} '$3 == user {{ print $1; exit }}'"),
        Budget::Command.get(),
    )?;
    let id = outcome.output().trim().to_string();
    if id.is_empty() {
        bail!("no logind session for {UI_USER}");
    }
    Ok(id)
}

/// The desktop's processes as the user (`name pid`, sorted): the same pids
/// must run after the sleep as before it.
fn desktop_pids(vm: &mut Vm, desktop: &str) -> Result<Vec<String>> {
    let names = match desktop {
        "plasma" => "kwin_wayland kwin_x11 plasmashell pipewire wireplumber",
        "lxqt" => "X Xorg Xlibre lxqt-session lxqt-panel pipewire wireplumber",
        _ => bail!("unknown desktop {desktop}"),
    };
    let user = recqemu::shell_quote(UI_USER);
    let outcome = vm.console()?.exec(
        &format!(
            "uid=$(id -u {user}) && for d in /proc/[0-9]*; do [ \"$(awk '/^Uid:/ {{ print $2 }}' $d/status 2>/dev/null)\" = \"$uid\" ] || continue; \
             exe=$(readlink $d/exe 2>/dev/null); n=${{exe##*/}}; case ' {names} ' in *\" $n \"*) echo \"$n ${{d#/proc/}}\";; esac; done | sort"
        ),
        Budget::Command.get(),
    )?;
    if !outcome.success() {
        bail!(
            "could not list the desktop's processes:\n{}",
            outcome.output().trim()
        );
    }
    Ok(outcome.output().lines().map(str::to_string).collect())
}

/// A lock asked for by the person: `loginctl lock-session` on LevitateOS; on
/// AcornOS the lock command the session is configured with, run as the user
/// with its DISPLAY and XAUTHORITY (liblxqt's default is `xdg-screensaver
/// lock`, which is `xscreensaver-command -lock` with XScreenSaver running;
/// `lxqt.rhai` configures that command in place).
fn lock_by_person(vm: &mut Vm, desktop: &str) -> Result<()> {
    match desktop {
        "plasma" => {
            // Named by session id: without one `loginctl` locks the
            // caller's own session (root on the serial console).
            let id = session_id(vm)?;
            vm.console()?.exec(
                &format!("loginctl lock-session {}", recqemu::shell_quote(&id)),
                Budget::Command.get(),
            )?;
            Ok(())
        }
        "lxqt" => {
            let user = recqemu::shell_quote(UI_USER);
            let (display, xauthority) = acorn_display(vm)?;
            let display = recqemu::shell_quote(&display);
            let xauthority = recqemu::shell_quote(&xauthority);
            let outcome = vm.console()?.exec(
                &format!(
                    "cmd=$(su - {user} -c \"sed -n 's/^lock_command=//p' ~/.config/lxqt/lxqt.conf /etc/xdg/lxqt/lxqt.conf 2>/dev/null | head -n 1\"); \
                     [ -n \"$cmd\" ] || cmd='xscreensaver-command -lock'; \
                     su - {user} -c \"DISPLAY={display} XAUTHORITY={xauthority} $cmd\""
                ),
                Budget::Command.get(),
            )?;
            if !outcome.success() {
                bail!(
                    "the configured lock command failed:\n{}",
                    outcome.output().trim()
                );
            }
            Ok(())
        }
        _ => bail!("unknown desktop {desktop}"),
    }
}

/// Wait until a session of the user exists (`present`) or none does, polling
/// `loginctl` over the serial console.
fn wait_for_session(vm: &mut Vm, present: bool) -> Result<()> {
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

/// Replace the user's password with `***` in a log file the run wrote.
fn mask_file(path: &Path) -> Result<()> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&bytes);
    if text.contains(UI_PASSWORD) {
        std::fs::write(path, mask(&text, &[UI_PASSWORD]))
            .with_context(|| format!("masking the password in {}", path.display()))?;
    }
    Ok(())
}
