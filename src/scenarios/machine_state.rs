//! machine-state (docs/production-readiness-designs/01-per-machine-state.md,
//! "Verification"): on an installed A/B system, `/etc` is the computer's
//! settings, writable and shared by both roots.
//!
//! On the install run's disk (a disposable overlay, kept for every boot of the
//! run), booted from root A:
//!
//! 1. `/run/recab/settings` says `shared`. The settings are changed the way a
//!    person changes them: a user is added and its password changed
//!    (`useradd`/busybox `adduser`, then `chpasswd` twice), the time zone and
//!    the host name are set (`timedatectl`/`hostnamectl` on systemd, the files
//!    on OpenRC), a NetworkManager connection is saved (`nmcli connection
//!    add`, where NetworkManager is installed), a CUPS queue is added
//!    (`lpadmin`, only where CUPS is installed) and the login
//!    screen's guest entry is switched off in `/etc/reclogin.conf` (where the
//!    login screen is installed). What an install does not have is named in
//!    the evidence, never passed silently.
//! 2. Restart: everything is still there, and the user logs in on the serial
//!    console with the changed password.
//! 3. `recab merge`, `recab boot-other`, restart into the other root: all still
//!    there. `recab boot-other` again, restart into the first root: all still
//!    there.
//! 4. The other root's own `/etc` (`/run/recab/other/etc`) holds none of it.
//! 5. The upper (`/var/lib/recab/etc/upper`) has no `trusted.overlay.redirect`
//!    or `trusted.overlay.metacopy` attribute, and the overlay on `/etc` runs
//!    with `index`, `metacopy`, `redirect_dir` and `xino` off. The kernel
//!    prints an option in `/proc/mounts` only when it differs from the
//!    kernel's default, so an option that `/proc/mounts` leaves out passes only
//!    when the overlay module's default for it (`/sys/module/overlay/
//!    parameters`) is off as well.
//! 6. `/run/recab/booted` is unmounted by hand and `recab merge` runs: recab
//!    makes the bind again, and the other root's `/etc` equals the booted
//!    root's shipped `/etc` (`/run/recab/booted/etc`), `fstab` aside (copy
//!    writes the other root's root line into it).
//!
//! The shutdown check runs at every boot of this and the other topic-01
//! scenarios: the previous shutdown left `/var` clean. The installed initramfs
//! (`recinit-boot`) runs `e2fsck -p` of `/var` only when the superblock does
//! not say clean, so normally there is no line about it. A line must say
//! `<label>: clean,` and replay no journal. It goes to /dev/console, the last
//! `console=` of the boot entry; an install made through the install screen
//! names the screen last, so there it is not in the serial log. With no line in
//! the log, the check reads the facts from `/var`'s superblock on the disk
//! image, as they were before the boot.
//!
//! This module also holds what the other topic-01 scenarios share: the
//! machine booted again and again, the serial-shell session, the settings
//! and their checks.

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::Variant;
use distro_contract::profile::{Flavour, InitSystem};
use recab::Slot;
use recpart::Role;
use recqemu::shell_quote;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::guest_shell::{json, ok, run as run_code};
use super::{Harness, InstallMode, InstallRun, ScenarioId, Skipped, overlay_install};
use crate::budget::Budget;
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::{Console, wait_installed_boot};

/// What the boot wrote about the settings: `shared`, `temporary` or `locked`,
/// and a second line with the reason or notes.
pub(super) const SETTINGS_FILE: &str = "/run/recab/settings";
/// The settings' store on `/var`.
pub(super) const SETTINGS_DIR: &str = "/var/lib/recab/etc";
/// The overlay upper: what this computer changed in `/etc`.
pub(super) const UPPER: &str = "/var/lib/recab/etc/upper";
/// The booted root bound without anything mounted in it.
pub(super) const BOOTED: &str = "/run/recab/booted";
/// What the other root holds.
pub(super) const OTHER_JSON: &str = "/var/lib/recab/other.json";
/// systemd-boot's vendor GUID, which names its EFI variables.
pub(super) const LOADER_VENDOR_GUID: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
/// The overlay options the initramfs pins, and the overlay module parameter
/// that holds each one's kernel default.
const PINNED_OPTIONS: [(&str, &str); 4] = [
    ("index", "index"),
    ("metacopy", "metacopy"),
    ("redirect_dir", "redirect_dir"),
    ("xino", "xino_auto"),
];

/// Skip (no record) when the install run is not of `mode`.
pub(super) fn require_mode(install: &InstallRun, mode: InstallMode, scenario: ScenarioId) -> Result<()> {
    if install.mode != mode {
        return Err(Skipped(format!(
            "{scenario} checks a {mode} install; the selected install run is a {} install (pass --mode {mode})",
            install.mode
        ))
        .into());
    }
    Ok(())
}

/// An installed disk and its UEFI variables, booted again and again.
pub(super) struct Machine<'a> {
    pub h: &'a Harness,
    scenario: ScenarioId,
    flavour: Flavour,
    disk: PathBuf,
    vars: PathBuf,
    pub run_dir: &'a Path,
    pub boots: usize,
    /// Forward the guest's SSH port to the host.
    pub ssh: bool,
    /// root's password as the next boot's settings hold it.
    pub root_password: String,
}

impl<'a> Machine<'a> {
    /// The install run's disk, through an overlay in `run_dir`.
    pub fn new(h: &'a Harness, install: &InstallRun, scenario: ScenarioId, run_dir: &'a Path) -> Result<Self> {
        let (disk, vars) = overlay_install(install, run_dir)?;
        Ok(Self::on_disk(h, scenario, install.flavour, disk, vars, run_dir))
    }

    /// A disk and UEFI variables the scenario made itself, changed in place.
    pub fn on_disk(
        h: &'a Harness,
        scenario: ScenarioId,
        flavour: Flavour,
        disk: PathBuf,
        vars: PathBuf,
        run_dir: &'a Path,
    ) -> Self {
        Self {
            h,
            scenario,
            flavour,
            disk,
            vars,
            run_dir,
            boots: 0,
            ssh: false,
            root_password: crate::expect::root_password(&h.variant).to_owned(),
        }
    }

    pub fn init(&self) -> InitSystem {
        self.h.variant.contract.profile.init
    }

    pub fn os_id(&self) -> &str {
        &self.h.variant.contract.identity.os_id
    }

    /// Start the next boot without waiting for anything: the VM and this
    /// boot's serial transcript.
    pub fn spawn(&mut self) -> Result<(session::Vm, PathBuf)> {
        self.boots += 1;
        let log = self.run_dir.join(format!("boot-{:02}.serial.log", self.boots));
        let vm = session::spawn(VmSpec {
            disk: Some(&self.disk),
            flavour: self.flavour,
            vars: Vars::Existing(&self.vars),
            serial_log: Some(&log),
            ssh: if self.ssh { session::Ssh::Free } else { session::Ssh::None },
            ..VmSpec::new(&self.h.variant, self.scenario)
        })?;
        Ok((vm, log))
    }

    /// Boot to the login prompt; nobody is logged in.
    pub fn boot_to_prompt(&mut self) -> Result<Sys> {
        let before = ext4_partitions(&self.disk, self.run_dir).map_err(|err| format!("{err:#}"));
        let (mut vm, log) = self.spawn()?;
        wait_installed_boot(vm.console()?, &self.h.variant)
            .with_context(|| format!("boot {} did not reach the login prompt", self.boots))?;
        Ok(Sys { vm, log, user: None, before })
    }

    /// Boot, log in as root with the password the settings hold, and run the
    /// shutdown check.
    pub fn boot(&mut self) -> Result<Sys> {
        let password = self.root_password.clone();
        self.boot_with(&password)
    }

    /// Boot and log in as root with `password` (a boot that does not use the
    /// stored settings knows the root's own password).
    pub fn boot_with(&mut self, password: &str) -> Result<Sys> {
        let boot = self.boots + 1;
        let mut sys = self.boot_to_prompt()?;
        sys.login_root(password)
            .with_context(|| format!("root could not log in at boot {boot}"))?;
        sys.check_var_clean()?;
        Ok(sys)
    }
}

/// A booted system and its serial console.
pub(super) struct Sys {
    vm: session::Vm,
    /// This boot's serial transcript.
    pub log: PathBuf,
    /// Who is logged in on the console.
    user: Option<String>,
    /// The disk's ext4 filesystems before this boot, or why they could not be read.
    before: std::result::Result<Vec<Ext4>, String>,
}

/// An ext4 filesystem on a partition of a disk no VM runs on.
struct Ext4 {
    /// The partition's number, counted from 1.
    partition: usize,
    /// The journal waits for a replay: it was not unmounted or made read-only.
    needs_recovery: bool,
    /// Marked valid, and no error recorded.
    valid: bool,
}

/// The ext4 filesystems on the GPT partitions of the qcow2 image `disk`, from
/// their superblocks. An encrypted partition is none. `run_dir` takes a scratch file.
fn ext4_partitions(disk: &Path, run_dir: &Path) -> Result<Vec<Ext4>> {
    const SECTOR: u64 = 512;
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let u64_at = |b: &[u8], at: usize| u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32;

    let header = read_sectors(disk, run_dir, 1, 1)?;
    ensure!(header.starts_with(b"EFI PART"), "'{}' has no GPT", disk.display());
    let (count, size) = (u32_at(&header, 80) as usize, u32_at(&header, 84) as usize);
    ensure!(size >= 128 && count <= 1024, "the GPT of '{}' names {count} entries of {size} bytes", disk.display());
    let table = read_sectors(disk, run_dir, u64_at(&header, 72), ((count * size) as u64).div_ceil(SECTOR))?;

    let mut found = Vec::new();
    for (index, entry) in table.chunks_exact(size).take(count).enumerate() {
        if entry[..16].iter().all(|b| *b == 0) {
            continue;
        }
        // The superblock lies 1024 bytes into the filesystem.
        let superblock = read_sectors(disk, run_dir, u64_at(entry, 32) + 2, 2)?;
        if u16_at(&superblock, 0x38) != 0xEF53 {
            continue;
        }
        found.push(Ext4 {
            partition: index + 1,
            needs_recovery: u32_at(&superblock, 0x60) & 0x4 != 0,
            valid: u16_at(&superblock, 0x3A) & 0x3 == 0x1,
        });
    }
    Ok(found)
}

/// `count` 512-byte sectors of the qcow2 image `disk`, from sector `start` of the disk it holds.
fn read_sectors(disk: &Path, run_dir: &Path, start: u64, count: u64) -> Result<Vec<u8>> {
    let copy = run_dir.join("sectors.raw");
    let status = Command::new("qemu-img")
        .args(["dd", "-f", "qcow2", "-O", "raw", "bs=512"])
        .arg(format!("skip={start}"))
        // qemu-img counts the skipped blocks too.
        .arg(format!("count={}", start + count))
        .arg(format!("if={}", disk.display()))
        .arg(format!("of={}", copy.display()))
        .status()
        .context("running qemu-img dd")?;
    ensure!(status.success(), "reading sector {start} of '{}' failed: {status}", disk.display());
    let bytes = fs::read(&copy).with_context(|| format!("reading '{}'", copy.display()))?;
    fs::remove_file(&copy).with_context(|| format!("removing '{}'", copy.display()))?;
    ensure!(
        bytes.len() as u64 == count * 512,
        "qemu-img read {} bytes at sector {start} of '{}', expected {}",
        bytes.len(),
        disk.display(),
        count * 512
    );
    Ok(bytes)
}

impl Sys {
    pub fn console(&mut self) -> Result<&mut Console> {
        self.vm.console()
    }

    /// A short command that must exit 0; what it printed, trimmed.
    pub fn sh(&mut self, command: &str) -> Result<String> {
        ok(self.vm.console()?, command, Budget::Command)
    }

    /// A command that must exit 0 within `budget`.
    pub fn ok(&mut self, command: &str, budget: Budget) -> Result<String> {
        ok(self.vm.console()?, command, budget)
    }

    /// A command's exit code and output.
    pub fn code(&mut self, command: &str, budget: Budget) -> Result<(i32, String)> {
        run_code(self.vm.console()?, command, budget)
    }

    /// What a probe printed, whatever its exit code.
    pub fn probe(&mut self, command: &str) -> Result<String> {
        Ok(self.code(command, Budget::Command)?.1.trim().to_owned())
    }

    pub fn json(&mut self, command: &str) -> Result<Value> {
        let out = self.sh(command)?;
        json(command, &out)
    }

    /// `recab --json status`.
    pub fn status(&mut self) -> Result<Value> {
        self.json("recab --json status")
    }

    /// The booted root, as recab names it.
    pub fn booted(&mut self) -> Result<Slot> {
        let status = self.status()?;
        match status["booted"].as_str() {
            Some("A") | Some("a") => Ok(Slot::A),
            Some("B") | Some("b") => Ok(Slot::B),
            _ => bail!("recab --json status names no booted root A or B: {status}"),
        }
    }

    pub fn expect_booted(&mut self, slot: Slot, when: &str) -> Result<()> {
        let booted = self.booted()?;
        ensure!(booted == slot, "{when}: root {slot} was expected to boot, root {booted} booted");
        Ok(())
    }

    /// The two lines of `/run/recab/settings`.
    pub fn settings(&mut self) -> Result<(String, String)> {
        let text = self
            .sh(&format!("cat {SETTINGS_FILE}"))
            .with_context(|| format!("this boot wrote no {SETTINGS_FILE}: the installed initramfs does not set up the settings"))?;
        let mut lines = text.lines();
        Ok((
            lines.next().unwrap_or_default().trim().to_owned(),
            lines.next().unwrap_or_default().trim().to_owned(),
        ))
    }

    /// `/run/recab/settings` and `recab status` both say `word`.
    pub fn expect_settings(&mut self, word: &str, when: &str) -> Result<(String, String)> {
        let (first, second) = self.settings()?;
        ensure!(
            first == word,
            "{when}: {SETTINGS_FILE} says '{first}' (second line: '{second}'), '{word}' was expected"
        );
        let status = self.status()?;
        ensure!(
            status["settings"].as_str() == Some(word),
            "{when}: {SETTINGS_FILE} says '{word}' but recab --json status has \"settings\": {}",
            status["settings"]
        );
        Ok((first, second))
    }

    /// `cat /proc/sys/kernel/random/boot_id`.
    pub fn boot_id(&mut self) -> Result<String> {
        self.sh("cat /proc/sys/kernel/random/boot_id")
    }

    fn logout(&mut self) -> Result<()> {
        if self.user.take().is_some() {
            self.vm.console()?.send("exit\n").context("logging out on the serial console")?;
        }
        Ok(())
    }

    pub fn login_root(&mut self, password: &str) -> Result<()> {
        self.logout()?;
        crate::qemu::login(self.vm.console()?, "root", password)?;
        self.user = Some("root".to_owned());
        Ok(())
    }

    /// Log in as `user` on the serial console and check the shell runs as it.
    pub fn login_user(&mut self, user: &str, password: &str) -> Result<()> {
        self.logout()?;
        self.vm
            .console()?
            .login(user, password, Budget::Login.get())
            .with_context(|| format!("{user} could not log in on the serial console with its changed password"))?;
        self.user = Some(user.to_owned());
        let who = self.sh("id -un")?;
        ensure!(who == user, "logged in as {user}, but the shell runs as '{who}'");
        Ok(())
    }

    /// Try to log in as `user`; the login must not reach a shell. What the
    /// failed login said.
    pub fn login_fails(&mut self, user: &str, password: &str, what: &str) -> Result<String> {
        self.logout()?;
        match self.vm.console()?.login(user, password, Budget::Login.get()) {
            Ok(()) => {
                self.user = Some(user.to_owned());
                bail!("{what}: the login as {user} reached a shell; it was expected to fail")
            }
            Err(err) => Ok(format!("{err:#}")),
        }
    }

    /// Like [`login_fails`](Self::login_fails), and the password must have
    /// been refused (not a login that timed out).
    pub fn login_refused(&mut self, user: &str, password: &str, what: &str) -> Result<()> {
        let why = self.login_fails(user, password, what)?;
        ensure!(
            why.contains("rejected"),
            "{what}: the login as {user} failed, but not because the password was refused:\n{why}"
        );
        Ok(())
    }

    pub fn reboot(mut self) -> Result<()> {
        self.vm.shutdown_from_guest("reboot")
    }

    pub fn poweroff(mut self) -> Result<()> {
        self.vm.shutdown_from_guest("poweroff")
    }

    /// Something in the guest restarts it: wait for that.
    pub fn restarts_by_itself(mut self) -> Result<()> {
        self.vm.wait_for_exit(Budget::Shutdown.get())
    }

    pub fn vm(&mut self) -> &mut session::Vm {
        &mut self.vm
    }

    /// The shutdown check: the previous shutdown left `/var` clean. A line of
    /// this boot's `e2fsck -p` about `/var` must say `clean,` and replay no
    /// journal. The initramfs runs e2fsck only when the superblock does not say
    /// clean, so without a line, or when /dev/console is not the serial port,
    /// the disk before the boot answers. A system without a separate `/var` (a
    /// mutable install) has nothing to check.
    pub fn check_var_clean(&mut self) -> Result<()> {
        let var = self.probe("findmnt -n -o SOURCE /var")?;
        let root = self.probe("findmnt -n -o SOURCE /")?;
        if var.is_empty() || var == root || !var.starts_with('/') {
            return Ok(());
        }
        // The last one listed is /dev/console, where e2fsck prints.
        let consoles = self.sh("cat /sys/class/tty/console/active")?;
        if consoles.split_whitespace().last().is_none_or(|last| !last.starts_with("ttyS")) {
            return self.check_var_clean_on_disk(&var, &format!("e2fsck's line went to the screen (consoles: {consoles})"));
        }
        // e2fsck names a filesystem by its label when it has one, as the installer gives it.
        let label = Role::State.label().context("recpart labels no /var")?;
        let names = [format!("{label}:"), format!("{var}:")];
        let of_var = |line: &str| names.iter().any(|name| line.contains(name.as_str()));
        // A line is printed before the login prompt: only the log's writer may lag.
        let mut text = String::new();
        for _ in 0..4 {
            text = fs::read_to_string(&self.log).unwrap_or_default();
            if text.lines().any(of_var) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let lines: Vec<&str> = text.lines().filter(|l| of_var(l)).collect();
        if lines.is_empty() {
            return self.check_var_clean_on_disk(
                &var,
                "the serial log has no e2fsck line about /var (the initramfs runs e2fsck only when the superblock does not say clean)",
            );
        }
        ensure!(
            !lines.iter().any(|l| l.contains("recovering journal")),
            "the initramfs's e2fsck replayed the journal of /var ({var}) at this boot: the previous shutdown did not leave /var unmounted or read-only and clean. Its lines in {}:\n{}",
            self.log.display(),
            lines.join("\n")
        );
        ensure!(
            lines.iter().any(|l| l.contains(": clean,")),
            "the initramfs's e2fsck -p did not find /var ({var}) clean: no 'clean,' line about it in {}. Its lines:\n{}",
            self.log.display(),
            lines.join("\n")
        );
        Ok(())
    }

    /// The shutdown check without e2fsck's line (`why` there is none):
    /// `/var`'s superblock before this boot. Nothing in the booted system tells any more: e2fsck replays a
    /// journal before the kernel mounts `/var`, and the mount rewrites the
    /// superblock.
    fn check_var_clean_on_disk(&mut self, var: &str, why: &str) -> Result<()> {
        // Only a partition has the file; an encrypted /var is a mapping.
        let number = self.probe(&format!(
            "cat /sys/class/block/$(basename $(readlink -f {}))/partition 2>/dev/null",
            shell_quote(var)
        ))?;
        if number.is_empty() {
            eprintln!(
                "note: not checked: whether the previous shutdown left /var clean. {why}, and /var ({var}) is not a plain partition, so its superblock cannot be read from the disk image"
            );
            return Ok(());
        }
        let partition: usize = number
            .parse()
            .with_context(|| format!("the partition number of /var ({var}): '{number}'"))?;
        let before = self.before.as_ref().map_err(|unread| {
            anyhow!("{why}, and the disk could not be read before this boot: {unread}")
        })?;
        let state = before
            .iter()
            .find(|fs| fs.partition == partition)
            .with_context(|| format!("partition {partition} ({var}, /var) held no ext4 filesystem before this boot"))?;
        ensure!(
            !state.needs_recovery,
            "before this boot the journal of /var ({var}) was waiting for a replay: the previous shutdown did not leave /var unmounted or read-only and clean (read from the superblock on the disk image; {why})"
        );
        ensure!(
            state.valid,
            "before this boot the superblock of /var ({var}) was not marked valid or recorded an error (read from the disk image; {why})"
        );
        eprintln!(
            "note: /var ({var}) was clean before this boot, by its superblock on the disk image: {why}"
        );
        Ok(())
    }
}

/// Write systemd-boot's `LoaderEntryOneShot` so the next boot starts entry
/// `id` (an entry file name on the ESP). recab never picks the
/// shipped-settings entries, so the scenario writes the variable as bootctl
/// does: 4 bytes of attributes and the NUL-terminated UTF-16LE id.
pub(super) fn pick_entry_once(sys: &mut Sys, id: &str) -> Result<()> {
    let entry = format!("{}/{}/{id}", recpart::policy::ESP_MOUNT, recab::ENTRIES_DIR);
    sys.sh(&format!("test -f {entry}"))
        .with_context(|| format!("the boot entry {entry} does not exist"))?;
    let mut bytes = 7u32.to_le_bytes().to_vec();
    for unit in id.encode_utf16().chain([0]) {
        bytes.extend(unit.to_le_bytes());
    }
    let var = format!("/sys/firmware/efi/efivars/LoaderEntryOneShot-{LOADER_VENDOR_GUID}");
    sys.sh(&format!(
        "f={var}; if [ -e \"$f\" ]; then chattr -i \"$f\" 2>/dev/null; rm -f \"$f\"; fi; printf '%s' {} | base64 -d > \"$f\"",
        STANDARD.encode(&bytes)
    ))
    .with_context(|| format!("writing LoaderEntryOneShot = {id}"))?;
    let back = sys.sh(&format!("od -An -tx1 {var} | tr -d ' \\n'; echo"))?;
    let want: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    ensure!(
        back == want,
        "LoaderEntryOneShot reads back as {back}, {want} (entry {id}) was written"
    );
    Ok(())
}

/// A root's shipped-settings entry file (`<os>-a-shipped.conf`).
pub(super) fn shipped_entry(os_id: &str, slot: Slot) -> String {
    format!("{}-shipped.conf", recab::layout_name(os_id, Some(slot)))
}

/// OpenRC starts cupsd after the login screen and the console login does not
/// wait for it: give it 60 s (nothing on systemd, where its socket is waited on).
const WAIT_CUPSD: &str = "if command -v rc-service >/dev/null; then i=0; while [ $i -lt 60 ] && ! LC_ALL=C lpstat -r 2>&1 | grep -q 'is running'; do sleep 1; i=$((i+1)); done; fi";

/// The settings every topic-01 scenario changes.
pub(super) struct Settings {
    pub user: String,
    first_password: String,
    /// The user's password after it was changed.
    pub password: String,
    hostname: String,
    timezone: &'static str,
    connection: &'static str,
    queue: &'static str,
}

/// Which of the settings the install could take (what it has installed).
#[derive(Clone, Copy, Debug)]
pub(super) struct Applied {
    nm: bool,
    cups: bool,
    reclogin: bool,
}

impl Settings {
    pub fn new(variant: &Variant) -> Self {
        Self {
            user: "msuser".into(),
            first_password: "ms-first-1".into(),
            password: "ms-changed-2".into(),
            // The login prompt the boot wait looks for is `<os_id> login:`;
            // a host name that ends in the os id keeps it.
            hostname: format!("ms-{}", variant.contract.identity.os_id),
            timezone: "Europe/Amsterdam",
            connection: "ms-probe",
            queue: "msprobe",
        }
    }

    /// Add the user (when it is not there yet) and set its password twice.
    pub fn add_user(&self, sys: &mut Sys) -> Result<()> {
        let user = &self.user;
        if sys.probe(&format!("grep '^{user}:' /etc/passwd"))?.is_empty() {
            sys.sh(&format!(
                "if command -v useradd >/dev/null 2>&1; then useradd -m -s /bin/sh {user}; else adduser -D -s /bin/sh {user}; fi 2>&1"
            ))
            .with_context(|| format!("adding the user {user}"))?;
        }
        for password in [&self.first_password, &self.password] {
            sys.sh(&format!(
                "printf '%s\\n' {} | chpasswd 2>&1",
                shell_quote(&format!("{user}:{password}"))
            ))
            .with_context(|| format!("setting {user}'s password"))?;
        }
        Ok(())
    }

    /// Change every setting the install has the program for.
    pub fn apply(&self, sys: &mut Sys, init: InitSystem) -> Result<Applied> {
        self.add_user(sys)?;
        let tz = self.timezone;
        sys.sh(&format!("test -e /usr/share/zoneinfo/{tz}"))
            .with_context(|| format!("the system has no /usr/share/zoneinfo/{tz} (tzdata)"))?;
        let host = &self.hostname;
        match init {
            InitSystem::Systemd => {
                sys.sh(&format!("timedatectl set-timezone {tz} 2>&1"))?;
                sys.sh(&format!("hostnamectl set-hostname {host} 2>&1"))?;
            }
            InitSystem::Openrc => {
                sys.sh(&format!("ln -sf /usr/share/zoneinfo/{tz} /etc/localtime 2>&1"))?;
                sys.sh(&format!("printf '%s\\n' {host} > /etc/hostname && hostname {host} 2>&1"))?;
            }
        }
        let nm = !sys.probe("command -v nmcli")?.is_empty();
        if nm {
            sys.sh(&format!(
                "nmcli connection add type ethernet ifname ms-none con-name {} autoconnect no 2>&1",
                self.connection
            ))
            .context("saving a NetworkManager connection")?;
        }
        let cups = !sys.probe("command -v lpadmin")?.is_empty();
        if cups {
            sys.sh(WAIT_CUPSD)?;
            sys.sh(&format!(
                "lpadmin -p {} -v socket://127.0.0.1:9100 -E 2>&1",
                self.queue
            ))
            .context("adding a CUPS queue")?;
        }
        let reclogin = sys.code("test -f /etc/reclogin.conf", Budget::Command)?.0 == 0;
        if reclogin {
            sys.sh("printf 'guest = off\\n' >> /etc/reclogin.conf")
                .context("switching the login screen's guest entry off")?;
        }
        Ok(Applied { nm, cups, reclogin })
    }

    /// What the evidence says about what was changed.
    pub fn describe(&self, applied: Applied) -> String {
        let mut done = vec!["a user and its password", "the time zone", "the host name"];
        let mut left = Vec::new();
        for (on, what) in [
            (applied.nm, "a NetworkManager connection"),
            (applied.cups, "a CUPS queue"),
            (applied.reclogin, "the login screen's guest switch"),
        ] {
            if on { done.push(what) } else { left.push(what) }
        }
        let mut text = done.join(", ");
        if !left.is_empty() {
            text.push_str(&format!(" (not on this install: {})", left.join(", ")));
        }
        text
    }

    /// Every setting is in the running `/etc`, and the user logs in with its
    /// changed password. root is logged in again afterwards.
    pub fn check(&self, sys: &mut Sys, applied: Applied, root_password: &str, when: &str) -> Result<()> {
        let user = &self.user;
        let line = sys.probe(&format!("grep '^{user}:' /etc/passwd"))?;
        ensure!(!line.is_empty(), "{when}: /etc/passwd has no {user}");
        let host = sys.probe("cat /etc/hostname")?;
        ensure!(host == self.hostname, "{when}: /etc/hostname is '{host}', '{}' was set", self.hostname);
        let tz = sys.probe("readlink /etc/localtime")?;
        ensure!(
            tz.ends_with(self.timezone),
            "{when}: /etc/localtime points at '{tz}', {} was set",
            self.timezone
        );
        if applied.nm {
            let names = sys.probe("nmcli -t -f NAME connection show 2>&1")?;
            ensure!(
                names.lines().any(|l| l.trim() == self.connection),
                "{when}: NetworkManager does not know the saved connection {}; it lists:\n{names}",
                self.connection
            );
            let files = sys.probe("ls /etc/NetworkManager/system-connections 2>&1")?;
            ensure!(
                files.contains(self.connection),
                "{when}: /etc/NetworkManager/system-connections holds no file of {}:\n{files}",
                self.connection
            );
        }
        if applied.cups {
            sys.sh(WAIT_CUPSD)?;
            let (code, out) = sys.code(&format!("lpstat -v {} 2>&1", self.queue), Budget::Command)?;
            ensure!(code == 0, "{when}: CUPS does not know the queue {} (lpstat exit {code}):\n{out}", self.queue);
            // cupsd writes printers.conf lazily (DirtyCleanInterval, 30 s by
            // default), so the queue shows up in the file after a delay; wait
            // for it, bounded, and keep the check itself.
            let q = self.queue;
            let (_, waited) = sys.code(
                &format!(
                    "i=0; while [ $i -lt 60 ] && ! grep -qs '{q}' /etc/cups/printers.conf; do sleep 1; i=$((i+1)); done; echo waited=$i"
                ),
                Budget::Evidence,
            )?;
            let conf = sys.probe(&format!("grep -s '{q}' /etc/cups/printers.conf"))?;
            ensure!(
                !conf.is_empty(),
                "{when}: /etc/cups/printers.conf does not name the queue {q} ({} within 60 s)",
                waited.trim()
            );
            eprintln!("{when}: printers.conf names {q} ({})", waited.trim());
        }
        if applied.reclogin {
            let line = sys.probe("grep -x 'guest = off' /etc/reclogin.conf")?;
            ensure!(!line.is_empty(), "{when}: /etc/reclogin.conf lost the line 'guest = off'");
        }
        sys.login_user(user, &self.password).with_context(|| when.to_owned())?;
        sys.login_root(root_password)
            .with_context(|| format!("{when}: root could not log in again after {user}"))?;
        Ok(())
    }

    /// The root's own `/etc` at `etc` holds none of the settings.
    pub fn absent_in(&self, sys: &mut Sys, etc: &str, applied: Applied) -> Result<()> {
        let user = &self.user;
        let line = sys.probe(&format!("grep -s '^{user}:' {etc}/passwd"))?;
        ensure!(line.is_empty(), "{etc}/passwd holds the user {user}: {line}");
        let host = sys.probe(&format!("cat {etc}/hostname 2>/dev/null"))?;
        ensure!(host != self.hostname, "{etc}/hostname holds the host name set on the running system");
        let tz = sys.probe(&format!("readlink {etc}/localtime"))?;
        ensure!(!tz.ends_with(self.timezone), "{etc}/localtime points at the time zone set on the running system ({tz})");
        if applied.nm {
            let files = sys.probe(&format!("ls {etc}/NetworkManager/system-connections 2>/dev/null"))?;
            ensure!(!files.contains(self.connection), "{etc}/NetworkManager/system-connections holds {}", self.connection);
        }
        if applied.cups {
            let conf = sys.probe(&format!("grep -s '{}' {etc}/cups/printers.conf", self.queue))?;
            ensure!(conf.is_empty(), "{etc}/cups/printers.conf names the queue {}", self.queue);
        }
        if applied.reclogin {
            let line = sys.probe(&format!("grep -sx 'guest = off' {etc}/reclogin.conf"))?;
            ensure!(line.is_empty(), "{etc}/reclogin.conf holds the line 'guest = off'");
        }
        Ok(())
    }
}

/// The upper has no redirect or metacopy attribute, and the overlay on
/// `/etc` runs with the four pinned options off (see the module comment).
pub(super) fn check_overlay(sys: &mut Sys) -> Result<()> {
    // getfattr is absent from AcornOS and LevitateOS (attr is not in their
    // bases). LevitateOS has python3, whose os.listxattr reads the same
    // list; AcornOS ships GNU tar, whose --xattrs prints extended attributes
    // as SCHILY.xattr records in a POSIX archive.
    let found = if sys.code("command -v getfattr", Budget::Command)?.0 == 0 {
        sys.sh(&format!(
            "find {UPPER} | while IFS= read -r f; do for a in trusted.overlay.redirect trusted.overlay.metacopy; do if getfattr -h -n $a \"$f\" >/dev/null 2>&1; then echo \"$a $f\"; fi; done; done"
        ))?
    } else if sys.code("command -v python3", Budget::Command)?.0 == 0 {
        // An empty answer would prove nothing if the attributes could not be
        // seen this way: the script first sets and lists one of its own, on
        // the same filesystem but outside the mounted upper.
        let script = format!(
            r#"import os, sys
names = ("trusted.overlay.redirect", "trusted.overlay.metacopy")
probe = "/var/lib/recab/overlay-attribute-check"
open(probe, "w").close()
os.setxattr(probe, names[1], b"y")
seen = names[1] in os.listxattr(probe)
os.unlink(probe)
if not seen:
    sys.exit("an overlay attribute just set on " + probe + " is not listed")
for folder, folders, files in os.walk("{UPPER}"):
    for path in [folder] + [os.path.join(folder, name) for name in folders + files]:
        for name in os.listxattr(path, follow_symlinks=False):
            if name in names:
                print(name, path)
"#
        );
        super::ab_trial::put_file(sys.console()?, "/run/overlay-attributes.py", &script, 0o644)?;
        sys.sh("python3 -I /run/overlay-attributes.py 2>&1")
            .context("reading the upper's overlay attributes needs getfattr or python3 in the installed system")?
    } else {
        // The fixture is a minimal POSIX tar archive holding `probe` with
        // trusted.overlay.metacopy=y. Extracting and listing it back proves
        // that GNU tar can see the attributes, so an empty scan below is
        // meaningful.
        let fixture = "Li9QYXhIZWFkZXJzL3Byb2JlAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADAwMDA2NDQAMDAwMDAwMAAwMDAwMDAwADAwMDAwMDAwMjA1ADE1MzExNzQwMDU0ADAxMTMyNAAgeAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB1c3RhcgAwMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAzMCBtdGltZT0xNzk3NzY3MjEyLjQwNTg5MzczOAozMCBhdGltZT0xNzk3NzY3MjEyLjQwNTg5MzczOAozMCBjdGltZT0xNzk3NzY3MjE4Ljk3NTg5NDYxMgo0MyBTQ0hJTFkueGF0dHIudHJ1c3RlZC5vdmVybGF5Lm1ldGFjb3B5PXkKAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAHByb2JlAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwMDAwNjQ0ADAwMDAwMDAAMDAwMDAwMAAwMDAwMDAwMDAwMAAxNTMxMTc0MDA1NAAwMDcwMjQAIDAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAdXN0YXIAMDAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
        let script = format!(
            r#"set -eu
dir=/var/lib/recab/overlay-attribute-check
rm -rf "$dir"
mkdir -p "$dir"
printf '%s' '{fixture}' | base64 -d | tar --xattrs --xattrs-include='trusted.overlay.*' -xf - -C "$dir"
if ! tar --xattrs --xattrs-include='trusted.overlay.*' --format=posix -cf - -C "$dir" . | grep -aq 'SCHILY.xattr.trusted.overlay.metacopy=y'; then
  echo "GNU tar did not list the overlay attribute set on the fixture" >&2
  exit 1
fi
rm -rf "$dir"
find {UPPER} | while IFS= read -r f; do
  d=$(dirname "$f")
  b=$(basename "$f")
  for a in trusted.overlay.redirect trusted.overlay.metacopy; do
    if tar --xattrs --xattrs-include='trusted.overlay.*' --format=posix --no-recursion -cf - -C "$d" -- "$b" 2>/dev/null | grep -aqF "SCHILY.xattr.$a="; then
      echo "$a $f"
    fi
  done
done
"#
        );
        super::ab_trial::put_file(sys.console()?, "/run/overlay-attributes.sh", &script, 0o644)?;
        sys.sh("sh /run/overlay-attributes.sh 2>&1")
            .context("reading the upper's overlay attributes needs getfattr, python3 or GNU tar in the installed system")?
    };
    ensure!(
        found.is_empty(),
        "the upper {UPPER} carries overlay attributes the pinned options never write:\n{found}"
    );
    let mounts = sys.probe("awk '$2 == \"/etc\" && $3 == \"overlay\"' /proc/mounts")?;
    let line = mounts
        .lines()
        .last()
        .with_context(|| format!("/proc/mounts shows no overlay on /etc:\n{}", mounts))?;
    let options: Vec<&str> = line.split_whitespace().nth(3).unwrap_or_default().split(',').collect();
    for (option, parameter) in PINNED_OPTIONS {
        let given = options.iter().find_map(|o| o.strip_prefix(&format!("{option}=")[..]));
        match given {
            Some("off") => {}
            Some(other) => bail!("the overlay on /etc runs with {option}={other}; the initramfs pins {option}=off. /proc/mounts: {line}"),
            None => {
                let default = sys.probe(&format!("cat /sys/module/overlay/parameters/{parameter}"))?;
                ensure!(
                    default == "N",
                    "/proc/mounts shows no {option}= for the overlay on /etc, so it runs with the kernel's default, and that default is on ({parameter} = '{default}'): the initramfs did not pass {option}=off. /proc/mounts: {line}"
                );
            }
        }
    }
    Ok(())
}

/// The retired runtime-policy files (design section 10), relative to `/etc`.
pub(super) fn retired_paths(init: InitSystem) -> &'static [&'static str] {
    match init {
        InitSystem::Systemd => &[
            "systemd/system/systemd-sysusers.service.d/90-recab-immutable.conf",
            "systemd/system/sshd-keygen@.service.d/90-recab-immutable.conf",
        ],
        InitSystem::Openrc => &["conf.d/hwclock"],
    }
}

/// Which retired policy pieces the `/etc` at `etc` still holds: the two
/// systemd drop-ins, or OpenRC's `# recab immutable clock` block.
pub(super) fn retired_present(sys: &mut Sys, etc: &str, init: InitSystem) -> Result<Vec<String>> {
    let mut present = Vec::new();
    match init {
        InitSystem::Systemd => {
            for path in retired_paths(init) {
                if sys.code(&format!("test -e {}", shell_quote(&format!("{etc}/{path}"))), Budget::Command)?.0 == 0 {
                    present.push(format!("{etc}/{path}"));
                }
            }
        }
        InitSystem::Openrc => {
            if !sys.probe(&format!("grep -s '^# recab immutable clock' {etc}/conf.d/hwclock"))?.is_empty() {
                present.push(format!("{etc}/conf.d/hwclock (the '# recab immutable clock' block)"));
            }
        }
    }
    Ok(present)
}

/// The trees at `a` and `b` hold the same paths with the same kind, mode,
/// owner, content and link target; `exclude` (relative paths, with what is
/// below them) is left out.
pub(super) fn trees_equal(sys: &mut Sys, a: &str, b: &str, exclude: &[&str]) -> Result<()> {
    let filter: String = exclude
        .iter()
        .map(|p| format!(" ! -path {} ! -path {}", shell_quote(&format!("./{p}")), shell_quote(&format!("./{p}/*"))))
        .collect();
    let list = |dir: &str, out: &str| {
        format!(
            "(cd {dir} && find .{filter} | LC_ALL=C sort | while IFS= read -r p; do m=$(stat -c '%a %u %g' \"$p\"); if [ -L \"$p\" ]; then echo \"L $p $m -> $(readlink \"$p\")\"; elif [ -f \"$p\" ]; then echo \"F $p $m $(sha256sum < \"$p\" | cut -d' ' -f1)\"; else echo \"D $p $m\"; fi; done) > {out}"
        )
    };
    sys.ok(&list(a, "/run/ms-tree-a.lst"), Budget::Stage)?;
    sys.ok(&list(b, "/run/ms-tree-b.lst"), Budget::Stage)?;
    let (code, diff) = sys.code("diff /run/ms-tree-a.lst /run/ms-tree-b.lst | head -n 40", Budget::Command)?;
    ensure!(
        code == 0 && diff.trim().is_empty(),
        "{a} and {b} differ (excluding {}); the first lines of the difference (< {a}, > {b}):\n{diff}",
        if exclude.is_empty() { "nothing".to_owned() } else { exclude.join(", ") }
    );
    Ok(())
}

/// On a systemd system the journal survives a restart: `journalctl
/// --list-boots` lists both starts, and /var/log/journal is the directory
/// systemd wants (mode 2755, group systemd-journal).
/// On OpenRC, BusyBox syslog keeps `/var/log/messages` on `/var`.
pub(super) fn check_journal(sys: &mut Sys, init: InitSystem, when: &str) -> Result<()> {
    if init != InitSystem::Systemd {
        let info = sys.probe("test -s /var/log/messages && stat -c '%a %U' /var/log/messages || echo missing")?;
        ensure!(
            info != "missing",
            "{when}: /var/log/messages is missing or empty on OpenRC"
        );
        return Ok(());
    }
    let out = sys.sh("journalctl --list-boots --no-pager 2>&1")?;
    // The header row ("IDX BOOT ID ...") is not a boot; only rows whose first
    // field is a boot index count.
    let boots = out
        .lines()
        .filter(|line| line.split_whitespace().next().is_some_and(|index| index.parse::<i32>().is_ok()))
        .count();
    ensure!(
        boots >= 2,
        "{when}: journalctl --list-boots lists {boots} boot(s); the system journal must survive the restart (at least 2 boots):\n{out}"
    );
    let dir = sys.probe("stat -c '%a %U %G' /var/log/journal")?;
    ensure!(
        dir == "2755 root systemd-journal",
        "{when}: /var/log/journal is '{dir}', expected '2755 root systemd-journal'"
    );
    Ok(())
}

/// The machine-state steps 1 to 6 from `sys` (booted, root logged in).
/// `on_other` runs in the boot of the other root (step 3); `exclude` is left
/// out of the `/etc` comparison of step 6 besides `fstab`. Returns the first
/// root's session, root logged in, and what was checked.
pub(super) fn body(
    machine: &mut Machine,
    mut sys: Sys,
    settings: &Settings,
    on_other: &mut dyn FnMut(&mut Sys) -> Result<()>,
    exclude: &[&str],
) -> Result<(Sys, String)> {
    let init = machine.init();
    let other = recab::OTHER_MOUNT;
    let first = sys.booted()?;
    sys.expect_settings("shared", "before any change")?;

    // 1. The changes.
    let applied = settings.apply(&mut sys, init)?;
    let root_password = machine.root_password.clone();
    settings.check(&mut sys, applied, &root_password, "right after the changes")?;

    // 2. Restart.
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(first, "after the restart")?;
    settings.check(&mut sys, applied, &root_password, "after a restart")?;
    check_journal(&mut sys, init, "after a restart")?;

    // 3. Copy, the other root, the first root again.
    sys.ok("recab merge 2>&1", Budget::Stage)?;
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(first.other(), "after recab merge and recab boot-other")?;
    // Fail-before: recab before topic 14 has no startup or new_failures in its status.
    super::ab_trial::clean_listing(sys.console()?, "the trial of the copied other root")?;
    sys.expect_settings("shared", "in the other root")?;
    settings.check(&mut sys, applied, &root_password, &format!("in root {} after recab merge", first.other()))?;
    on_other(&mut sys)?;
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(first, "after recab boot-other from the other root")?;
    super::ab_trial::clean_listing(sys.console()?, &format!("the trial of root {first} again"))?;
    settings.check(&mut sys, applied, &root_password, &format!("back in root {first}"))?;

    // 4. The other root's own /etc holds none of it.
    settings
        .absent_in(&mut sys, &format!("{other}/etc"), applied)
        .context("the other root's own /etc holds a setting made on the running system")?;

    // 5. The overlay.
    check_overlay(&mut sys)?;

    // 6. The bare-root bind, removed by hand.
    sys.sh(&format!("umount {BOOTED}"))
        .with_context(|| format!("unmounting {BOOTED} by hand"))?;
    let gone = sys.probe(&format!("findmnt -n {BOOTED}"))?;
    ensure!(gone.is_empty(), "{BOOTED} is still mounted after umount: {gone}");
    sys.ok("recab merge 2>&1", Budget::Stage)
        .with_context(|| format!("recab merge with {BOOTED} unmounted"))?;
    let back = sys.probe(&format!("findmnt -n -o SOURCE,OPTIONS {BOOTED}"))?;
    ensure!(!back.is_empty(), "recab merge ran without {BOOTED} and did not bind the booted root there again");
    let mut left_out = vec!["fstab"];
    left_out.extend_from_slice(exclude);
    trees_equal(&mut sys, &format!("{BOOTED}/etc"), &format!("{other}/etc"), &left_out)
        .context("after recab merge, the other root's /etc is not the booted root's shipped /etc")?;

    Ok((
        sys,
        format!(
            "{} kept across a restart, recab merge into root {}, a boot of it and a boot back; none of it in root {}'s own /etc; the upper has no redirect or metacopy attribute and the overlay runs with index, metacopy, redirect_dir and xino off; with {BOOTED} unmounted by hand recab merge bound it again and wrote the shipped /etc",
            settings.describe(applied),
            first.other(),
            first.other()
        ),
    ))
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::MachineState)?;
    let mut machine = Machine::new(h, install, ScenarioId::MachineState, run_dir)?;
    let settings = Settings::new(&h.variant);
    let sys = machine.boot()?;
    let (sys, evidence) = body(&mut machine, sys, &settings, &mut |_| Ok(()), &[])?;
    sys.poweroff()?;
    Ok(format!(
        "{} boots, /var clean at each: {evidence}",
        machine.boots
    ))
}
