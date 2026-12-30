//! encrypted: an install with disk encryption (LUKS2), A/B or mutable by
//! `--mode`, from the disk step to the boot prompt.
//!
//! 1. The live medium installs with the steps the install screen runs:
//!    `recpart apply --encrypt --passphrase-file`, recstrap, recfstab and
//!    `recsetup` with the German keymap, the console options the install
//!    screen writes (the screen last) and, on A/B, recpart's disk key. Every
//!    partition but the ESP is LUKS2 with the expected key slots, and each
//!    slot opens with its own secret: 0 the passphrase, 1 the recovery key,
//!    2 (A/B) the disk key.
//! 2. The first boot asks for the passphrase on the serial console, refuses a
//!    wrong one, asks again and takes the right one. Nothing else asks: on
//!    A/B /var and the other root are open too. Their disk key is root's
//!    alone, the same in both roots, and absent from a mutable root.
//! 3. A/B: `recab merge` and `recab boot-other` work, and root B boots with one
//!    prompt and becomes the default.
//! 4. The recovery key opens the disk at another boot.
//! 5. The passphrase is typed on the VM's keyboard with the keys of the US
//!    layout, as a person does who typed it in the live system before choosing
//!    the German layout: the prompt's first try has the German layout and
//!    refuses, a later one has the US layout and opens.
//! 6. After the install and again after the last boot, the raw ESP and the
//!    whole disk image hold no passphrase, recovery key or disk key.
//!
//! The passphrase is a value of this scenario and the disk is thrown away, so
//! nothing is masked in the logs. The prompt echoes nothing.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::profile::Flavour;
use recab::Slot;
use recpart::InstallMode;
use recpart::types::ApplyEncryption;
use recqemu::serial::strip_ansi_codes;
use recqemu::shell_quote;
use recshuttle::Remote;
use serde_json::Value;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::ab_trial::slot;
use super::guest_shell::ok;
use super::install::{SERIAL_CONSOLE, VGA_CONSOLE};
use super::uefi::{Disk, Prepared, prepare_with, recab_status, step, wait_default};
use super::{Harness, ScenarioId};
use crate::budget::Budget;
use crate::channel::Channel;
use crate::qemu::{Console, session, wait_installed_boot};

/// Where the install screen puts the passphrase for recpart.
const PASSPHRASE_FILE: &str = "/run/install/passphrase";
/// `z` and `y` trade places on the German layout, so the US keys of this
/// passphrase type another one there.
const PASSPHRASE: &str = "lazy zebra yard 27";
const WRONG: &str = "not the passphrase";
const KEYMAP: &str = "de";
/// The disk key in each A/B root.
const DISK_KEY: &str = "/usr/lib/recab/disk.key";

/// What the installed initramfs and cryptsetup print at the prompt.
const ASKED: &str = "is encrypted. Type its passphrase";
const PROMPT: &str = "Enter passphrase for";
const REFUSED: &str = "No key available with this passphrase";
const OPENED: &str = "The root partition is unlocked";
const OPENED_ELSEWHERE: &str = "was unlocked on another console";
const GIVEN_UP: &str = "was not unlocked";

/// How long one try on the keyboard may take before it is typed again:
/// cryptsetup runs Argon2id for every key slot it tries.
const KEYBOARD_TRY: Duration = Duration::from_secs(30);

/// The secrets that open the disk.
struct Secrets {
    recovery: String,
    /// A/B only.
    disk_key: Option<Vec<u8>>,
}

/// The ESP's place on the disk, in MiB.
struct Esp {
    start: u64,
    size: u64,
}

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let mode = h.install_mode;
    let size = match mode {
        InstallMode::Ab => "32G",
        InstallMode::Mutable => "20G",
    };
    let mut disk = Disk::new(h, ScenarioId::Encrypted, run_dir, size, Vec::new())?;
    disk.flavour = h.selection.flavour;
    let (secrets, esp) = install(h, &mut disk, iso, mode)?;
    expect_no_secret(&disk.disk, run_dir, &esp, &secrets).context("after the install")?;

    // The first boot: a wrong passphrase, then the right one.
    let mut vm = disk.start()?;
    let console = vm.console()?;
    wait_for(console, ASKED).context("the first boot did not ask for the disk's passphrase")?;
    answer(console, WRONG)?;
    wait_for(console, REFUSED).context("a wrong passphrase was not refused")?;
    wait_for(console, "Try 2 of 6").context("after a wrong passphrase the boot did not ask again")?;
    answer(console, PASSPHRASE)?;
    opened(&disk, &mut vm, 2)?;
    let console = vm.console()?;
    expect_open(console, mode, Slot::A, &secrets)?;
    ok(
        console,
        &format!("grep -qw recinit.keymap={KEYMAP} /proc/cmdline"),
        Budget::Command,
    )
    .context("the boot entry does not carry the keymap for the prompt")?;
    super::expect_recorded_software(console, &h.variant, h.selection.flavour)?;

    if mode == InstallMode::Ab {
        wait_default(console)?;
        super::guest_shell::network(console)?;
        ok(console, "recipe --system install jq 2>&1", Budget::Setup)
            .context("installing jq through Recipe on the encrypted A/B system")?;
        // jq is a change of root B, which a copy without --fresh keeps.
        ok(console, "recab copy --fresh 2>&1", Budget::Stage)
            .context("copying the encrypted root A to root B")?;
        expect_open(console, mode, Slot::A, &secrets).context("after recab merge")?;
        ok(console, "recab boot-other 2>&1", Budget::Command)?;
        vm.shutdown_from_guest("reboot")?;

        // Root B.
        let mut vm = disk.start()?;
        answer(vm.console()?, PASSPHRASE)?;
        opened(&disk, &mut vm, 1).context("root B, picked with recab boot-other")?;
        let console = vm.console()?;
        expect_open(console, mode, Slot::B, &secrets)?;
        wait_default(console)?;
        vm.shutdown_from_guest("poweroff")?;
    } else {
        vm.shutdown_from_guest("poweroff")?;
    }
    let booted = match mode {
        InstallMode::Ab => Slot::B,
        InstallMode::Mutable => Slot::A,
    };

    // The recovery key.
    let mut vm = disk.start()?;
    answer(vm.console()?, &secrets.recovery)?;
    opened(&disk, &mut vm, 1).context("the recovery key at the boot prompt")?;
    expect_open(vm.console()?, mode, booted, &secrets)?;
    vm.shutdown_from_guest("poweroff")?;

    // The keyboard.
    let mut vm = disk.start()?;
    let tries = type_on_keyboard(&mut vm, run_dir)?;
    started(&disk, &mut vm, 1).context("the passphrase typed on the keyboard")?;
    expect_open(vm.console()?, mode, booted, &secrets)?;
    vm.shutdown_from_guest("poweroff")?;
    expect_no_secret(&disk.disk, run_dir, &esp, &secrets).context("after the last boot")?;

    let roots = match mode {
        InstallMode::Ab => "/var and the other root opened with the disk key, the selected flavour's default root on a 32 GB disk installed jq through Recipe and a recab merge succeeded without running out of space, and recab boot-other worked and root B booted with one prompt; ",
        InstallMode::Mutable => "",
    };
    Ok(format!(
        "{} boots of an encrypted {mode} install: every partition but the ESP is LUKS2 with the expected key slots; the prompt refused a wrong passphrase, asked again and took the right one; {roots}the recovery key opened the disk; the passphrase typed on the keyboard with US keys under the German keymap opened it at try {tries}; no key in the clear on the ESP or the disk",
        disk.boots - 1 // the first one is the live medium
    ))
}

/// The install, its LUKS2 containers checked before the target is configured.
fn install(h: &Harness, disk: &mut Disk, iso: &Path, mode: InstallMode) -> Result<(Secrets, Esp)> {
    let (mut vm, mut remote) = disk.live(iso)?;
    let r = &mut remote;
    step(
        r,
        "Write the passphrase file",
        &format!(
            "umask 077; mkdir -p \"$(dirname {PASSPHRASE_FILE})\" && printf '%s\\n' {} > {PASSPHRASE_FILE}",
            shell_quote(PASSPHRASE)
        ),
        Budget::Command,
    )?;
    let mut prepared = prepare_with(r, mode, &format!("--encrypt --passphrase-file {PASSPHRASE_FILE}"))?;
    step(r, "Remove the passphrase file", &format!("rm -f {PASSPHRASE_FILE}"), Budget::Command)?;
    prepared.options = format!("{SERIAL_CONSOLE} {VGA_CONSOLE}");

    let encryption = prepared
        .applied
        .encryption
        .clone()
        .context("recpart apply --encrypt reported no encryption")?;
    ensure!(
        encryption.key_file.is_some() == (mode == InstallMode::Ab),
        "recpart made the disk key {:?}; only an A/B install has one",
        encryption.key_file
    );
    let secrets = Secrets {
        recovery: encryption.recovery_key.clone(),
        disk_key: match &encryption.key_file {
            Some(file) => {
                let text = step(r, "Read the disk key", &format!("base64 -w0 {}", shell_quote(file)), Budget::Command)?;
                Some(STANDARD.decode(text.trim()).context("decoding the disk key")?)
            }
            None => None,
        },
    };
    expect_containers(r, mode, &encryption)?;
    let esp = esp_of(&prepared)?;

    let mut extra = format!("--keymap {KEYMAP}");
    if let Some(file) = &encryption.key_file {
        extra.push_str(&format!(" --disk-key {}", shell_quote(file)));
    }
    let desktop = h.selection.flavour == Flavour::Desktop;
    let mut channel = None;
    let mut env = String::new();
    if desktop {
        let release_dir = crate::preflight::update_release_dir(iso, &h.variant)?;
        let gateway = step(
            r,
            "Find the host address the live session reaches (its default gateway)",
            "ip -4 route show default | awk '{print $3; exit}'",
            Budget::Command,
        )?;
        let started = Channel::start(&release_dir, &gateway)?;
        step(
            r,
            "Trust the run's throwaway release key in the live session",
            &started.guest_setup(),
            Budget::Command,
        )?;
        env = started.guest_env();
        channel = Some(started);
    }
    let setup = prepared.recsetup_with_env(h, "apply", &extra, &env)?;
    step(r, "Configure the system (recsetup)", &setup, Budget::Setup)?;
    drop(channel);
    prepared.finish(r, &mut vm)?;
    Ok((secrets, esp))
}

/// Every container is LUKS2 with exactly the expected slots, and each slot
/// opens with its own secret.
fn expect_containers(remote: &mut Remote, mode: InstallMode, encryption: &ApplyEncryption) -> Result<()> {
    let (labels, slots): (&[&str], &[&str]) = match mode {
        InstallMode::Ab => (&["LUKS_ROOT_A", "LUKS_ROOT_B", "LUKS_STATE"], &["0", "1", "2"]),
        InstallMode::Mutable => (&["LUKS_ROOT"], &["0", "1"]),
    };
    let mut found = Vec::new();
    for device in &encryption.devices {
        let partition = shell_quote(&device.partition);
        found.push(
            step(
                remote,
                &format!("{} is LUKS2", device.partition),
                &format!("cryptsetup isLuks --type luks2 {partition} && blkid -p -s LABEL -o value {partition}"),
                Budget::Evidence,
            )?
            .trim()
            .to_owned(),
        );
        let dump = step(
            remote,
            &format!("Read the key slots of {}", device.partition),
            &format!("cryptsetup luksDump --dump-json-metadata {partition}"),
            Budget::Evidence,
        )?;
        let header: Value = serde_json::from_str(&dump).context("parsing cryptsetup luksDump")?;
        let keyslots = header["keyslots"].as_object().context("luksDump names no key slots")?;
        let mut numbers: Vec<&str> = keyslots.keys().map(String::as_str).collect();
        numbers.sort_unstable();
        ensure!(numbers == slots, "{} has the key slots {numbers:?}, expected {slots:?}", device.partition);
        ensure!(
            keyslots["0"]["kdf"]["type"] == "argon2id",
            "the passphrase's slot of {} does not use argon2id: {}",
            device.partition,
            keyslots["0"]["kdf"]
        );
        let mut keys = vec![("0", PASSPHRASE), ("1", encryption.recovery_key.as_str())]
            .into_iter()
            .map(|(slot, secret)| (slot, format!("printf '%s' {} | ", shell_quote(secret)), "-".to_owned()))
            .collect::<Vec<_>>();
        if let Some(file) = &encryption.key_file {
            keys.push(("2", String::new(), shell_quote(file)));
        }
        for (slot, input, file) in keys {
            step(
                remote,
                &format!("Key slot {slot} of {} opens with its own secret", device.partition),
                &format!("{input}cryptsetup open --test-passphrase --key-slot {slot} --key-file {file} {partition}"),
                Budget::Evidence,
            )?;
        }
    }
    found.sort_unstable();
    ensure!(found == labels, "recpart encrypted {found:?}, expected {labels:?}");
    Ok(())
}

/// Where recpart put the ESP.
fn esp_of(prepared: &Prepared) -> Result<Esp> {
    const MIB: u64 = 1024 * 1024;
    let placed = prepared
        .applied
        .summary
        .iter()
        .find(|change| change.device == prepared.esp_device)
        .and_then(|change| change.after.as_ref())
        .context("recpart's summary does not place the ESP")?;
    ensure!(
        placed.start_bytes % MIB == 0 && placed.size_bytes % MIB == 0,
        "the ESP is not on MiB boundaries: {placed:?}"
    );
    Ok(Esp { start: placed.start_bytes / MIB, size: placed.size_bytes / MIB })
}

// ---- the prompt ----

/// Read the console until a line has `want`. A stopped boot or a console
/// that stays silent is an error.
fn wait_for(console: &mut Console, want: &str) -> Result<()> {
    let silence = Budget::BootSilence.get();
    if find(console, want, |_, quiet| quiet > silence)? {
        return Ok(());
    }
    bail!("the console was silent for {}s; a line with '{want}' was expected", silence.as_secs())
}

/// Read the console until a line has `want` (true) or `stop`, given the time
/// since the start and since the last line, says to (false).
fn find(console: &mut Console, want: &str, stop: impl Fn(Duration, Duration) -> bool) -> Result<bool> {
    let start = Instant::now();
    let mut last = start;
    loop {
        if let Some(line) = console.recv_line(Duration::from_millis(500))? {
            last = Instant::now();
            let line = strip_ansi_codes(&line);
            if line.contains(want) {
                return Ok(true);
            }
            if line.contains(GIVEN_UP) || line.contains("Kernel panic") {
                bail!("the boot failed while a line with '{want}' was expected: {}", line.trim());
            }
        }
        if stop(start.elapsed(), last.elapsed()) {
            return Ok(false);
        }
    }
}

/// Wait for cryptsetup's question on the serial console and answer it.
fn answer(console: &mut Console, secret: &str) -> Result<()> {
    wait_for(console, PROMPT).context("the boot did not ask for the disk's passphrase")?;
    // cryptsetup drops what was typed before it turned the echo off.
    std::thread::sleep(Duration::from_secs(1));
    console.send(&format!("{secret}\n"))
}

/// The right secret was typed on the serial console: the disk opens and the
/// system starts, see [`started`].
fn opened(disk: &Disk, vm: &mut session::Vm, prompts: usize) -> Result<()> {
    wait_for(vm.console()?, OPENED).context("the disk did not open")?;
    started(disk, vm, prompts)
}

/// The disk is open: wait for the login prompt, log in, and check that the
/// whole boot asked `prompts` times on the serial console.
fn started(disk: &Disk, vm: &mut session::Vm, prompts: usize) -> Result<()> {
    let variant = &disk.h.variant;
    let console = vm.console()?;
    wait_installed_boot(console, variant)
        .with_context(|| format!("boot {} did not reach the login prompt after the disk opened", disk.boots))?;
    crate::qemu::login(console, "root", crate::expect::root_password(variant))?;

    let log = disk.dir.join(format!("boot-{:02}.serial.log", disk.boots));
    let text = std::fs::read(&log).with_context(|| format!("reading '{}'", log.display()))?;
    let text = String::from_utf8_lossy(&text);
    let asked = text.matches(PROMPT).count();
    ensure!(asked == prompts, "the boot asked for a passphrase {asked} times, expected {prompts} ({})", log.display());
    ok(console, "! dmesg | grep 'initramfs: WARNING: the console keymap'", Budget::Command)
        .with_context(|| format!("the initramfs did not load the keymap {KEYMAP} for the prompt"))?;
    Ok(())
}

/// Type the passphrase on the VM's keyboard until the disk opens; the number
/// of tries. The first one has the German layout and must not open it.
fn type_on_keyboard(vm: &mut session::Vm, run_dir: &Path) -> Result<usize> {
    wait_for(vm.console()?, PROMPT)?;
    // The screen asks at the same time; its cryptsetup may start a little later.
    std::thread::sleep(Duration::from_secs(3));
    vm.domain().screenshot(&run_dir.join("keyboard-prompt.png"))?;
    for typed in 1..=6 {
        vm.domain().type_text(&format!("{PASSPHRASE}\n"))?;
        if find(vm.console()?, OPENED_ELSEWHERE, |total, _| total > KEYBOARD_TRY)? {
            ensure!(
                typed > 1,
                "the US keys opened the disk at the first try: the prompt does not have the {KEYMAP} layout"
            );
            return Ok(typed);
        }
        if typed == 1 {
            vm.domain().screenshot(&run_dir.join("keyboard-refused.png"))?;
        }
    }
    bail!(
        "the passphrase typed six times on the VM's keyboard did not open the disk; see keyboard-prompt.png and keyboard-refused.png in {}",
        run_dir.display()
    )
}

// ---- the booted system ----

/// The root, and on A/B /var and the other root, are on open containers; the
/// disk key is root's alone and the same in both roots.
fn expect_open(console: &mut Console, mode: InstallMode, booted: Slot, secrets: &Secrets) -> Result<()> {
    let mounts: &[&str] = match mode {
        InstallMode::Ab => &["/", "/var", recab::OTHER_MOUNT],
        InstallMode::Mutable => &["/"],
    };
    for mount in mounts {
        let source = ok(console, &format!("findmnt -n -o SOURCE {mount}"), Budget::Command)?;
        ensure!(source.starts_with("/dev/mapper/luks-"), "{mount} is on {source}, not on an open LUKS container");
    }
    let Some(key) = &secrets.disk_key else {
        ok(console, &format!("test ! -e {DISK_KEY}"), Budget::Command)
            .context("a mutable root holds a disk key")?;
        return Ok(());
    };
    let status = recab_status(console)?;
    ensure!(slot(&status["booted"]) == Some(booted), "root {booted} was expected to be booted: {status}");
    for file in [DISK_KEY.to_owned(), format!("{}{DISK_KEY}", recab::OTHER_MOUNT)] {
        let owner = ok(console, &format!("stat -c '%a %u:%g' {file}"), Budget::Command)?;
        ensure!(owner == "600 0:0" || owner == "400 0:0", "{file} is not root's alone: {owner}");
        let text = ok(console, &format!("base64 -w0 {file}; echo"), Budget::Command)?;
        ensure!(
            STANDARD.decode(text.trim()).is_ok_and(|bytes| bytes == *key),
            "{file} is not the disk key recpart made"
        );
    }
    Ok(())
}

// ---- the raw disk ----

/// No secret lies in the clear on the raw ESP, nor anywhere in the disk
/// image: all the rest of the disk is inside the containers.
fn expect_no_secret(disk: &Path, run_dir: &Path, esp: &Esp, secrets: &Secrets) -> Result<()> {
    let mut wanted: Vec<(&str, Vec<u8>)> =
        vec![("the passphrase", PASSPHRASE.into()), ("the recovery key", secrets.recovery.clone().into())];
    if let Some(key) = &secrets.disk_key {
        wanted.push(("the disk key", key.clone()));
    }
    let raw = run_dir.join("esp.raw");
    let status = Command::new("qemu-img")
        .args(["dd", "-f", "qcow2", "-O", "raw", "bs=1M"])
        .arg(format!("skip={}", esp.start))
        // qemu-img counts the skipped blocks too.
        .arg(format!("count={}", esp.start + esp.size))
        .arg(format!("if={}", disk.display()))
        .arg(format!("of={}", raw.display()))
        .status()
        .context("running qemu-img dd")?;
    ensure!(status.success(), "reading the ESP out of '{}' failed: {status}", disk.display());
    let copied = std::fs::metadata(&raw)?.len();
    ensure!(copied == esp.size * 1024 * 1024, "the copy of the ESP has {copied} bytes, expected {} MiB", esp.size);

    // The boot entry's keymap option shows that the search sees the ESP's files.
    let marker = format!("recinit.keymap={KEYMAP}").into_bytes();
    ensure!(contains(&raw, &marker)?, "the search of the raw ESP does not find its own boot entry");
    for (what, secret) in &wanted {
        ensure!(!contains(&raw, secret)?, "the raw ESP holds {what} in the clear");
        ensure!(!contains(disk, secret)?, "the disk holds {what} in the clear");
    }
    std::fs::remove_file(&raw).with_context(|| format!("removing '{}'", raw.display()))
}

/// Whether the file at `path` holds `pattern`.
fn contains(path: &Path, pattern: &[u8]) -> Result<bool> {
    const CHUNK: usize = 8 * 1024 * 1024;
    let mut file = File::open(path).with_context(|| format!("opening '{}'", path.display()))?;
    let mut buffer = vec![0u8; CHUNK + pattern.len()];
    let mut kept = 0;
    loop {
        let read = match file.read(&mut buffer[kept..]) {
            Ok(0) => return Ok(false),
            Ok(read) => read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).with_context(|| format!("reading '{}'", path.display())),
        };
        let filled = kept + read;
        if find_bytes(&buffer[..filled], pattern) {
            return Ok(true);
        }
        // The pattern may straddle two reads.
        let tail = filled.min(pattern.len() - 1);
        buffer.copy_within(filled - tail..filled, 0);
        kept = tail;
    }
}

/// libc's search: a debug build of one in Rust would take minutes over a disk image.
fn find_bytes(haystack: &[u8], pattern: &[u8]) -> bool {
    // SAFETY: both pointers are to slices of the lengths given, and memmem only reads them.
    unsafe {
        !libc::memmem(haystack.as_ptr().cast(), haystack.len(), pattern.as_ptr().cast(), pattern.len()).is_null()
    }
}
