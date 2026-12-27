//! suspend-lock: the logged-in session of a desktop install made through the
//! install screen (`install --driver ui`) locks across a suspend and wake.
//! Over the serial console, as root, `suspend-lock.sh` checks each phase; the
//! login and lock screens are typed through the VM's keyboard the way a
//! person does (`virsh send-key`); the suspend is `systemctl suspend` on
//! systemd (loginctl dropped the verb) or `loginctl suspend` on elogind, on
//! the serial console, the wake `virsh dompmwakeup`. The domain advertises S3
//! to the guest (`<pm><suspend-to-mem enabled='yes'/>`, this scenario only)
//! and uses a PCIe virtio-gpu-pci with QEMU's `x-pcie-pm-no-soft-reset=on`,
//! because QEMU's default conventional-PCI virtio-vga is soft-reset on S3 and
//! leaves Xorg waiting in the virtio-gpu queue after wake. The password is
//! masked in every log the run leaves. Design:
//! docs/production-readiness-designs/18-hardware-enablement.md, lines 285-300.

use super::install::{UI_PASSWORD, UI_USER};
use super::{Harness, InstallRun, overlay_install, scenario_evidence};
use crate::budget::Budget;
use crate::guest;
use crate::qemu::Console;
use crate::qemu::wait_installed_boot;
use crate::story::mask;
use anyhow::{Context, Result, bail, ensure};
use distro_contract::ScenarioId;
use distro_contract::Variant;
use distro_contract::profile::Flavour;
use recqemu::Guest;
use recqemu::libvirt::{DiskCache, DomainSpec, SerialTarget, URI, UefiVars, runtime_dir, virsh};
use std::fs;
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

struct SuspendVm {
    name: String,
    console: Option<Console>,
}

impl SuspendVm {
    fn console(&mut self) -> Result<&mut Console> {
        self.console
            .as_mut()
            .context("this VM's serial port goes to a terminal, not the harness")
    }

    fn domain(&self) -> SuspendDomain<'_> {
        SuspendDomain(self)
    }
}

struct SuspendDomain<'a>(&'a SuspendVm);

impl SuspendDomain<'_> {
    fn name(&self) -> &str {
        &self.0.name
    }

    fn uri(&self) -> &str {
        URI
    }

    fn send_keys(&self, keys: &[&str]) -> Result<()> {
        ensure!(!keys.is_empty(), "send_keys needs at least one key");
        let mut args = vec!["send-key", self.name(), "--codeset", "linux"];
        args.extend_from_slice(keys);
        virsh(URI, &args)
            .map(|_| ())
            .with_context(|| format!("send-key {} (a key)", self.name()))
    }

    fn type_text(&self, text: &str) -> Result<()> {
        for (i, c) in text.chars().enumerate() {
            let chord = key_chord(c).with_context(|| {
                format!(
                    "no key of the US layout types a character of the text (character {})",
                    i + 1
                )
            })?;
            let keys: Vec<&str> = chord.iter().map(String::as_str).collect();
            self.send_keys(&keys)?;
        }
        Ok(())
    }

    fn screenshot(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
        }
        let file = path.to_string_lossy();
        virsh(URI, &["screenshot", self.name(), &file, "--screen", "0"]).map(|_| ())
    }
}

impl Drop for SuspendVm {
    fn drop(&mut self) {
        let Ok(state) = virsh(URI, &["domstate", &self.name]) else {
            return;
        };
        if state.trim().is_empty() {
            return;
        }
        if let Err(err) = virsh(URI, &["destroy", &self.name]) {
            eprintln!(
                "warning: could not stop libvirt domain '{}' ({err:#}); stop it with: virsh -c {URI} destroy {}",
                self.name, self.name
            );
        }
    }
}

fn spawn_suspend_vm(
    variant: &Variant,
    disk: &Path,
    vars: &Path,
    serial_log: &Path,
) -> Result<SuspendVm> {
    let name = format!("{}-{}", variant.id, ScenarioId::SuspendLock.key());
    let dir = runtime_dir();
    let socket = dir.join(format!("{name}.serial"));
    ensure!(
        !serial_log.try_exists()?,
        "boot transcript already exists: {}",
        serial_log.display()
    );
    let absolute = |path: &Path| -> Result<std::path::PathBuf> {
        fs::canonicalize(path).with_context(|| format!("resolving '{}'", path.display()))
    };
    let spec = DomainSpec {
        name: name.clone(),
        title: format!("Scenario VM {name}"),
        memory_mib: DomainSpec::DESKTOP_MEMORY_MIB,
        vcpus: DomainSpec::DEFAULT_VCPUS,
        uefi_code: recqemu::find_ovmf()?,
        uefi_vars: UefiVars::Existing(absolute(vars)?),
        disk: Some(absolute(disk)?),
        extra_disks: Vec::new(),
        disk_cache: DiskCache::Throwaway,
        boot_iso: None,
        extra_cdroms: Vec::new(),
        ssh_forward: None,
        serial: SerialTarget::Socket(socket.clone()),
        serial_log: serial_log.to_path_buf(),
        suspend_to_mem: true,
    };
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
    }
    match fs::remove_file(&socket) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(err).with_context(|| format!("removing '{}'", socket.display()));
        }
        _ => {}
    }
    if let Some(parent) = serial_log.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
    }
    let xml = suspend_domain_xml(&spec.xml()?)?;
    let xml_file = tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .suffix(".xml")
        .tempfile()
        .context("writing the domain XML")?;
    fs::write(xml_file.path(), xml)?;
    virsh(URI, &["create", "--paused", &xml_file.path().to_string_lossy()])
        .with_context(|| format!("starting libvirt domain '{name}' on {URI}"))?;
    let console = match Console::connect(&socket, Budget::SerialConnect.get()) {
        Ok(console) => console,
        Err(err) => {
            let _ = virsh(URI, &["destroy", &name]);
            return Err(err).context("connecting to the serial console");
        }
    };
    if let Err(err) = virsh(URI, &["resume", &name]) {
        let _ = virsh(URI, &["destroy", &name]);
        return Err(err).with_context(|| format!("resuming domain '{name}'"));
    }
    Ok(SuspendVm {
        name,
        console: Some(console),
    })
}

/// The scenario's libvirt domain XML with S3-safe virtio-gpu-pci: QEMU's
/// default virtio-vga is conventional PCI, so `x-pcie-pm-no-soft-reset` has
/// no effect and S3 soft-resets the GPU, hanging Xorg's first dirtyfb after
/// wake. A PCIe root port at a free slot carries virtio-gpu-pci with the
/// option enabled.
fn suspend_domain_xml(xml: &str) -> Result<String> {
    let tag_end = xml.find('>').context("domain XML has no root tag")?;
    let mut head = xml[..tag_end].to_owned();
    if !head.contains("xmlns:qemu=") {
        head.push_str(" xmlns:qemu='http://libvirt.org/schemas/domain/qemu/1.0'");
    }
    let mut xml = format!("{head}{}", &xml[tag_end..]);
    let video = "<video><model type='virtio'><resolution x='1920' y='1080'/></model></video>";
    ensure!(
        xml.contains(video),
        "the scenario's domain XML has no virtio video to replace"
    );
    xml = xml.replacen(video, "<video><model type='none'/></video>", 1);
    let commandline = r#"  <qemu:commandline>
    <qemu:arg value='-vga'/>
    <qemu:arg value='none'/>
    <qemu:arg value='-device'/>
    <qemu:arg value='pcie-root-port,id=pci.7,bus=pcie.0,addr=0x10,port=31,chassis=7'/>
    <qemu:arg value='-device'/>
    <qemu:arg value='virtio-gpu-pci,bus=pci.7,id=video0,xres=1920,yres=1080,x-pcie-pm-no-soft-reset=on'/>
  </qemu:commandline>
</domain>"#;
    let body = xml
        .trim_end()
        .strip_suffix("</domain>")
        .context("domain XML has no closing </domain>")?;
    Ok(format!("{body}{commandline}\n"))
}

fn key_chord(c: char) -> Option<Vec<String>> {
    const PLAIN: &[(char, &str)] = &[
        (' ', "KEY_SPACE"),
        ('\n', "KEY_ENTER"),
        ('\t', "KEY_TAB"),
        ('-', "KEY_MINUS"),
        ('=', "KEY_EQUAL"),
        ('[', "KEY_LEFTBRACE"),
        (']', "KEY_RIGHTBRACE"),
        (';', "KEY_SEMICOLON"),
        ('\'', "KEY_APOSTROPHE"),
        ('`', "KEY_GRAVE"),
        ('\\', "KEY_BACKSLASH"),
        (',', "KEY_COMMA"),
        ('.', "KEY_DOT"),
        ('/', "KEY_SLASH"),
    ];
    const SHIFTED: &[(char, &str)] = &[
        ('_', "KEY_MINUS"),
        ('+', "KEY_EQUAL"),
        ('{', "KEY_LEFTBRACE"),
        ('}', "KEY_RIGHTBRACE"),
        (':', "KEY_SEMICOLON"),
        ('"', "KEY_APOSTROPHE"),
        ('~', "KEY_GRAVE"),
        ('|', "KEY_BACKSLASH"),
        ('<', "KEY_COMMA"),
        ('>', "KEY_DOT"),
        ('?', "KEY_SLASH"),
        ('!', "KEY_1"),
        ('@', "KEY_2"),
        ('#', "KEY_3"),
        ('$', "KEY_4"),
        ('%', "KEY_5"),
        ('^', "KEY_6"),
        ('&', "KEY_7"),
        ('*', "KEY_8"),
        ('(', "KEY_9"),
        (')', "KEY_0"),
    ];
    let shift = || "KEY_LEFTSHIFT".to_string();
    if c.is_ascii_lowercase() || c.is_ascii_digit() {
        return Some(vec![format!("KEY_{}", c.to_ascii_uppercase())]);
    }
    if c.is_ascii_uppercase() {
        return Some(vec![shift(), format!("KEY_{c}")]);
    }
    if let Some((_, key)) = PLAIN.iter().find(|(k, _)| *k == c) {
        return Some(vec![key.to_string()]);
    }
    SHIFTED
        .iter()
        .find(|(k, _)| *k == c)
        .map(|(_, key)| vec![shift(), key.to_string()])
}

fn steps(
    h: &Harness,
    install: &InstallRun,
    run_dir: &Path,
    vm: &mut SuspendVm,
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
    let phase = |vm: &mut SuspendVm, phase: &str| -> Result<String> {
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

fn log_in(vm: &SuspendVm, password: &str) -> Result<()> {
    let domain = vm.domain();
    domain.send_keys(&["KEY_ENTER"])?;
    std::thread::sleep(Duration::from_secs(2));
    domain.type_text(password)?;
    domain.send_keys(&["KEY_ENTER"])
}

/// A password typed at a lock screen (kscreenlocker, xscreensaver): no
/// leading Enter, which at a locker submits an empty password first and its
/// refusal delay can swallow the real one. A harmless key wakes the display.
fn unlock(vm: &SuspendVm, password: &str) -> Result<()> {
    let domain = vm.domain();
    domain.send_keys(&["KEY_LEFTSHIFT"])?;
    std::thread::sleep(Duration::from_secs(2));
    domain.type_text(password)?;
    domain.send_keys(&["KEY_ENTER"])
}

/// A screenshot with the display woken first: a harmless key, then the shot.
fn shot(vm: &SuspendVm, run_dir: &Path, name: &str) -> Result<()> {
    vm.domain().send_keys(&["KEY_LEFTSHIFT"])?;
    std::thread::sleep(Duration::from_secs(2));
    vm.domain().screenshot(&run_dir.join(name))
}

/// The domain's libvirt state (`running`, `pmsuspended`, ...).
fn domstate(vm: &SuspendVm) -> Result<String> {
    let uri = vm.domain().uri().to_owned();
    let name = vm.domain().name().to_owned();
    Ok(recqemu::libvirt::virsh(&uri, &["domstate", &name])?
        .trim()
        .to_string())
}

/// Wait until the domain reports `want`, polling with a time limit.
fn wait_domstate(vm: &mut SuspendVm, want: &str, timeout: Duration) -> Result<()> {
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
fn suspend(vm: &mut SuspendVm) -> Result<()> {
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
fn wake(vm: &SuspendVm) -> Result<()> {
    let uri = vm.domain().uri().to_owned();
    let name = vm.domain().name().to_owned();
    recqemu::libvirt::virsh(&uri, &["dompmwakeup", &name])
        .with_context(|| format!("waking the suspended domain {name}"))?;
    Ok(())
}

/// Wait until the serial console answers again after the wake. The shell
/// froze with the guest, so this waits with a probe rather than `exec`: a
/// timed-out `exec` would leave its done marker pending for the next command.
fn wait_console_back(vm: &mut SuspendVm) -> Result<()> {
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
fn locked_now(vm: &mut SuspendVm, desktop: &str) -> Result<bool> {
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
fn acorn_display(vm: &mut SuspendVm) -> Result<(String, String)> {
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
fn wait_locked(vm: &mut SuspendVm, desktop: &str, locked: bool) -> Result<()> {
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
fn hold_locked(vm: &mut SuspendVm, desktop: &str) -> Result<()> {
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
fn session_id(vm: &mut SuspendVm) -> Result<String> {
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
fn desktop_pids(vm: &mut SuspendVm, desktop: &str) -> Result<Vec<String>> {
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
fn lock_by_person(vm: &mut SuspendVm, desktop: &str) -> Result<()> {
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
fn wait_for_session(vm: &mut SuspendVm, present: bool) -> Result<()> {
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
