//! What the UEFI boot chain scenarios of topic 12
//! (docs/production-readiness-designs/12-uefi-boot-chain-and-secure-boot.md,
//! "Verification") share: the firmware variables as the guest and the host's
//! VARS file hold them, the ESP's facts, a live install with a step between
//! partitioning and recsetup, an install of the published 1.0 and the local
//! release build served to it, and a disk booted again and again.
//!
//! Host tools: `virt-fw-vars` (python3-virt-firmware) reads and writes an OVMF
//! VARS file through its JSON form; `sfdisk`, `mkfs.vfat` and `mtools` make the
//! foreign ESP disk. A missing one is named with the package that has it.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::profile::Flavour;
use recboot::esp::Partition;
use recboot::firmware::{LoadOption, decode};
use recboot::vars::GLOBAL_GUID;
use recinit::live::{INITRAMFS_INSTALLED_ISO_PATH, KERNEL_ISO_PATH, LIVE_MEDIA_DIR};
use recpart::InstallMode;
use recpart::types::{ApplyResult, CONFIRM_TOKEN};
use recqemu::shell_quote;
use recshuttle::Remote;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::guest_shell::{host_address, ok, run as run_code};
use super::install::{SERIAL_CONSOLE, VGA_CONSOLE};
use super::machine_state_update::{BaseTar, Channel, ServedRelease, build_files, host, part_names, read_build};
use super::{Harness, ScenarioId};
use crate::budget::Budget;
use crate::expect;
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::{Console, wait_installed_boot};
use crate::release_cache::{self, Published, Want};

/// The loader file of x86-64 systemd-boot, in a root and on the ESP.
pub(super) const LOADER_FILE: &str = "systemd-bootx64.efi";
/// Where a root ships it.
pub(super) const ROOT_LOADER: &str = "usr/lib/systemd/boot/efi/systemd-bootx64.efi";
/// recab 1.0's copy on the ESP.
pub(super) const LEGACY_LOADER: &str = "EFI/systemd/systemd-bootx64.efi";
/// The firmware's fallback path.
pub(super) const FALLBACK: &str = "EFI/BOOT/BOOTX64.EFI";
/// efivarfs.
pub(super) const EFIVARS: &str = "/sys/firmware/efi/efivars";
/// The base's record of the release it is.
const BASE_RELEASE_RECORD: &str = "usr/lib/levitate/release.json";
/// Where `recupdate fetch` keeps a release, one folder per serial.
const RECUPDATE_CACHE: &str = "/var/cache/recupdate";
/// Where the parts are unpacked for Recipe (the 1.0 Recipe has no mirror).
const PARTS_CACHE: &str = "/var/cache/recipe-parts";

/// The ESP's mount point on an installed system.
pub(super) fn esp() -> &'static str {
    recpart::policy::ESP_MOUNT
}

/// `EFI/<ID>/systemd-bootx64.efi`.
pub(super) fn loader_rel(id: &str) -> String {
    format!("EFI/{id}/{LOADER_FILE}")
}

/// A path below the ESP as a load option names it (`\EFI\...`).
pub(super) fn efi_path(rel: &str) -> String {
    format!("\\{}", rel.replace('/', "\\"))
}

/// The SHA-256 of a file in the guest; empty when it does not exist.
pub(super) fn guest_sha(console: &mut Console, path: &str) -> Result<String> {
    let (_, out) = run_code(
        console,
        &format!("if [ -f {p} ]; then sha256sum {p} | cut -d' ' -f1; fi", p = shell_quote(path)),
        Budget::Command,
    )?;
    Ok(out.trim().to_owned())
}

/// Poll `condition` (a shell test) every 2 seconds within `budget`.
pub(super) fn wait_until(console: &mut Console, condition: &str, budget: Budget, what: &str) -> Result<()> {
    let seconds = budget.get().as_secs();
    let rounds = (seconds / 2).max(1);
    ok(
        console,
        &format!("(i=0; while [ $i -lt {rounds} ]; do if {condition}; then exit 0; fi; i=$((i+1)); sleep 2; done; exit 1)"),
        budget,
    )
    .with_context(|| format!("waited {seconds}s for {what}"))?;
    Ok(())
}

// ---- the firmware variables ----

/// The firmware boot variables at one moment: `Boot####` (data without the
/// attributes), `BootOrder`, `BootCurrent`.
#[derive(Debug, Clone, Default)]
pub(super) struct BootVars {
    pub entries: BTreeMap<u16, Vec<u8>>,
    pub order: Vec<u16>,
    pub current: Option<u16>,
}

impl BootVars {
    fn add(&mut self, name: &str, data: &[u8]) {
        let words = |d: &[u8]| d.as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect::<Vec<_>>();
        match name {
            "BootOrder" => self.order = words(data),
            "BootCurrent" => self.current = words(data).first().copied(),
            _ => {
                if let Some(hex) = name.strip_prefix("Boot").filter(|h| h.len() == 4) {
                    if let Ok(number) = u16::from_str_radix(hex, 16) {
                        self.entries.insert(number, data.to_vec());
                    }
                }
            }
        }
    }

    pub fn decoded(&self, number: u16) -> Option<LoadOption> {
        self.entries.get(&number).and_then(|d| decode(d))
    }

    /// The entries naming a file, decoded.
    pub fn with_files(&self) -> Vec<(u16, LoadOption)> {
        self.entries
            .keys()
            .filter_map(|n| self.decoded(*n).map(|o| (*n, o)))
            .filter(|(_, o)| o.file.is_some())
            .collect()
    }

    /// The entries on the ESP `partuuid` naming `file` (case-insensitive).
    pub fn naming(&self, partuuid: &str, file: &str) -> Vec<u16> {
        self.with_files()
            .into_iter()
            .filter(|(_, o)| {
                o.partuuid.as_deref() == Some(partuuid)
                    && o.file.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(file))
            })
            .map(|(n, _)| n)
            .collect()
    }

    /// `BootOrder` without the entries the firmware makes by itself (its
    /// device entries, the shell, the boot manager menu).
    pub fn order_without_firmware(&self) -> Vec<u16> {
        self.order
            .iter()
            .copied()
            .filter(|n| {
                !self.decoded(*n).is_some_and(|o| {
                    o.description.starts_with("UEFI ")
                        || o.description.starts_with("EFI ")
                        || o.description == "UiApp"
                        || o.description == "Boot Manager Menu"
                })
            })
            .collect()
    }

    /// A readable list, for failures.
    pub fn describe(&self) -> String {
        let mut text = format!(
            "BootOrder {}",
            self.order.iter().map(|n| format!("{n:04X}")).collect::<Vec<_>>().join(",")
        );
        if let Some(current) = self.current {
            text.push_str(&format!("; BootCurrent {current:04X}"));
        }
        for (n, data) in &self.entries {
            match decode(data) {
                Some(o) => text.push_str(&format!(
                    "\n  Boot{n:04X} '{}' {} {}",
                    o.description,
                    o.partuuid.as_deref().unwrap_or("-"),
                    o.file.as_deref().unwrap_or("-")
                )),
                None => text.push_str(&format!("\n  Boot{n:04X} (not a load option)")),
            }
        }
        text
    }
}

/// The boot variables as the running guest sees them through efivarfs.
pub(super) fn guest_boot_vars(console: &mut Console) -> Result<BootVars> {
    let command = format!(
        "for f in {EFIVARS}/Boot*-{GLOBAL_GUID}; do [ -e \"$f\" ] || continue; n=${{f##*/}}; printf '%s ' \"${{n%%-*}}\"; base64 < \"$f\" | tr -d '\\n'; echo; done"
    );
    let out = ok(console, &command, Budget::Command)?;
    let mut vars = BootVars::default();
    for line in out.lines() {
        let Some((name, encoded)) = line.trim().split_once(' ') else { continue };
        let bytes = STANDARD
            .decode(encoded.trim())
            .with_context(|| format!("the efivarfs dump of {name} is not base64: {encoded}"))?;
        vars.add(name, bytes.get(4..).unwrap_or_default());
    }
    Ok(vars)
}

/// Write a firmware variable in the guest (4 bytes of attributes, then the
/// data, in one write), as efivarfs takes it.
pub(super) fn guest_write_var(console: &mut Console, name: &str, guid: &str, data: &[u8]) -> Result<()> {
    let mut bytes = recboot::vars::ATTRIBUTES.to_le_bytes().to_vec();
    bytes.extend_from_slice(data);
    ok(
        console,
        &format!(
            "f={EFIVARS}/{name}-{guid}; if [ -e \"$f\" ]; then chattr -i \"$f\" 2>/dev/null; fi; printf '%s' {} | base64 -d > \"$f\"",
            STANDARD.encode(&bytes)
        ),
        Budget::Command,
    )
    .with_context(|| format!("writing the EFI variable {name}"))?;
    Ok(())
}

/// One variable of an OVMF VARS file, in virt-fw-vars' JSON form.
#[derive(Debug, Clone)]
pub(super) struct FwVar {
    pub name: String,
    pub guid: String,
    pub attr: u32,
    pub data: Vec<u8>,
}

const VIRT_FW_VARS: &str = "virt-fw-vars";

fn require_virt_fw_vars() -> Result<()> {
    let found = Command::new(VIRT_FW_VARS).arg("--help").output().is_ok_and(|o| o.status.success());
    ensure!(
        found,
        "this scenario reads and writes the VM's OVMF VARS file with {VIRT_FW_VARS}, which is not on PATH; \
         install it on the host (Fedora/EL: dnf install python3-virt-firmware; elsewhere: pip install virt-firmware) and run the scenario again"
    );
    Ok(())
}

/// Every variable of the VARS file `vars`.
pub(super) fn read_vars_file(vars: &Path, work: &Path) -> Result<Vec<FwVar>> {
    require_virt_fw_vars()?;
    let json_path = work.join("vars-dump.json");
    host(
        VIRT_FW_VARS,
        &["-i", &vars.display().to_string(), "--output-json", &json_path.display().to_string()],
        None,
    )?;
    let doc: Value = serde_json::from_slice(&fs::read(&json_path)?)
        .with_context(|| format!("{VIRT_FW_VARS} wrote {} that is not JSON", json_path.display()))?;
    let list = doc["variables"].as_array().or_else(|| doc.as_array()).with_context(|| {
        format!("{} has no \"variables\" list: {VIRT_FW_VARS} changed its JSON form", json_path.display())
    })?;
    list.iter()
        .map(|v| {
            let data = v["data"].as_str().context("a variable without hex data")?;
            let data = (0..data.len() / 2)
                .map(|i| u8::from_str_radix(&data[i * 2..i * 2 + 2], 16))
                .collect::<std::result::Result<Vec<u8>, _>>()
                .with_context(|| format!("the data of {} is not hex", v["name"]))?;
            Ok(FwVar {
                name: v["name"].as_str().unwrap_or_default().to_owned(),
                guid: v["guid"].as_str().unwrap_or_default().to_ascii_lowercase(),
                attr: v["attr"].as_u64().unwrap_or(7) as u32,
                data,
            })
        })
        .collect()
}

/// The boot variables of a VARS file.
pub(super) fn vars_file_boot_vars(vars: &Path, work: &Path) -> Result<BootVars> {
    let mut boot = BootVars::default();
    for var in read_vars_file(vars, work)? {
        if var.guid == GLOBAL_GUID {
            boot.add(&var.name, &var.data);
        }
    }
    Ok(boot)
}

/// A copy of the host's OVMF VARS template at `out` with `vars` set.
pub(super) fn write_vars_file(out: &Path, vars: &[FwVar], work: &Path) -> Result<()> {
    require_virt_fw_vars()?;
    let template = recqemu::find_ovmf_vars()?;
    let doc = json!({
        "version": 2,
        "variables": vars.iter().map(|v| json!({
            "name": v.name,
            "guid": v.guid,
            "attr": v.attr,
            "data": v.data.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        })).collect::<Vec<_>>(),
    });
    let json_path = work.join("vars-set.json");
    fs::write(&json_path, serde_json::to_vec_pretty(&doc)?)?;
    host(
        VIRT_FW_VARS,
        &[
            "-i",
            &template.display().to_string(),
            "-o",
            &out.display().to_string(),
            "--set-json",
            &json_path.display().to_string(),
        ],
        None,
    )?;
    Ok(())
}

// ---- the ESP ----

/// The facts of the ESP mounted at a point, read in the guest: what a
/// firmware entry's device path is made of.
#[derive(Debug, Clone)]
pub(super) struct EspFacts {
    pub device: String,
    pub number: u32,
    pub start: u64,
    pub size: u64,
    pub partuuid: String,
}

impl EspFacts {
    pub fn read(console: &mut Console, mount: &str) -> Result<Self> {
        let out = ok(
            console,
            &format!(
                "dev=$(readlink -f \"$(findmnt -n -o SOURCE {m})\"); n=${{dev##*/}}; echo \"$dev\"; \
                 cat /sys/class/block/$n/partition /sys/class/block/$n/start /sys/class/block/$n/size; \
                 u=$(blkid -p -s PART_ENTRY_UUID -o value \"$dev\" 2>/dev/null); [ -n \"$u\" ] || u=$(lsblk -dno PARTUUID \"$dev\"); echo \"$u\"",
                m = shell_quote(mount)
            ),
            Budget::Command,
        )?;
        let lines: Vec<&str> = out.lines().map(str::trim).collect();
        let [device, number, start, size, partuuid] = lines.as_slice() else {
            bail!("reading the facts of the ESP at {mount} printed:\n{out}");
        };
        Ok(Self {
            device: device.to_string(),
            number: number.parse().with_context(|| format!("partition number '{number}'"))?,
            start: start.parse().with_context(|| format!("start '{start}'"))?,
            size: size.parse().with_context(|| format!("size '{size}'"))?,
            partuuid: partuuid.to_ascii_lowercase(),
        })
    }

    pub fn partition(&self) -> Partition {
        Partition {
            mount: PathBuf::from(esp()),
            device: PathBuf::from(&self.device),
            partuuid: Some(self.partuuid.clone()),
            part_type: None,
            number: Some(self.number),
            start_lba: Some(self.start),
            size_lba: Some(self.size),
        }
    }

    /// The load option recboot writes for `rel` on this ESP.
    pub fn load_option(&self, rel: &str, description: &str) -> Result<Vec<u8>> {
        recboot::firmware::encode(&self.partition(), &efi_path(rel), description)
    }
}

/// The OS's os-release `ID` and `NAME`, as recboot reads them.
pub(super) fn os_id_name(console: &mut Console, root: &str) -> Result<(String, String)> {
    let out = ok(
        console,
        &format!(
            "for f in {r}/etc/os-release {r}/usr/lib/os-release; do [ -f \"$f\" ] && cat \"$f\" && break; done",
            r = if root == "/" { String::new() } else { shell_quote(root) }
        ),
        Budget::Command,
    )?;
    let value = |key: &str| {
        out.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches(['"', '\'']).to_owned())
        })
    };
    let id = value("ID").context("os-release has no ID")?.to_ascii_lowercase();
    let name = value("NAME").filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
    Ok((id, name))
}

/// `recboot status --json`.
pub(super) fn recboot_status(console: &mut Console) -> Result<Value> {
    let command = "recboot status --json";
    super::guest_shell::json(command, &ok(console, command, Budget::Command)?)
}

// ---- a foreign system's ESP on a second disk ----

/// An x86-64 EFI application that powers the machine off: a PE32+ image of
/// one section whose code calls `gRT->ResetSystem(EfiResetShutdown, 0, 0,
/// NULL)`. It uses no absolute address, so it needs no relocations.
pub(super) fn poweroff_efi() -> Vec<u8> {
    const CODE: &[u8] = &[
        0x48, 0x83, 0xEC, 0x28, // sub rsp, 0x28
        0x48, 0x8B, 0x42, 0x58, // mov rax, [rdx+0x58]  SystemTable->RuntimeServices
        0x48, 0x8B, 0x40, 0x68, // mov rax, [rax+0x68]  RuntimeServices->ResetSystem
        0xB9, 0x02, 0x00, 0x00, 0x00, // mov ecx, 2 (EfiResetShutdown)
        0x31, 0xD2, // xor edx, edx
        0x45, 0x31, 0xC0, // xor r8d, r8d
        0x45, 0x31, 0xC9, // xor r9d, r9d
        0xFF, 0xD0, // call rax
        0x48, 0x83, 0xC4, 0x28, // add rsp, 0x28
        0x31, 0xC0, // xor eax, eax
        0xC3, // ret
    ];
    let mut image = vec![0u8; 0x400];
    let put16 = |image: &mut Vec<u8>, at: usize, v: u16| image[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |image: &mut Vec<u8>, at: usize, v: u32| image[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let put64 = |image: &mut Vec<u8>, at: usize, v: u64| image[at..at + 8].copy_from_slice(&v.to_le_bytes());
    image[0..2].copy_from_slice(b"MZ");
    put32(&mut image, 0x3C, 0x40);
    image[0x40..0x44].copy_from_slice(b"PE\0\0");
    let coff = 0x44;
    put16(&mut image, coff, 0x8664); // x86-64
    put16(&mut image, coff + 2, 1); // one section
    put16(&mut image, coff + 16, 240); // optional header size
    put16(&mut image, coff + 18, 0x0022); // executable, large address aware
    let opt = coff + 20;
    put16(&mut image, opt, 0x20B); // PE32+
    put32(&mut image, opt + 4, 0x200); // size of code
    put32(&mut image, opt + 16, 0x1000); // entry point
    put32(&mut image, opt + 20, 0x1000); // base of code
    put64(&mut image, opt + 24, 0x1000_0000); // image base
    put32(&mut image, opt + 32, 0x1000); // section alignment
    put32(&mut image, opt + 36, 0x200); // file alignment
    put32(&mut image, opt + 56, 0x2000); // size of image
    put32(&mut image, opt + 60, 0x200); // size of headers
    put16(&mut image, opt + 68, 10); // EFI application
    put64(&mut image, opt + 72, 0x10_0000); // stack reserve
    put64(&mut image, opt + 80, 0x1000); // stack commit
    put64(&mut image, opt + 88, 0x10_0000); // heap reserve
    put64(&mut image, opt + 96, 0x1000); // heap commit
    put32(&mut image, opt + 108, 16); // data directories (all empty)
    let section = opt + 240;
    image[section..section + 8].copy_from_slice(b".text\0\0\0");
    put32(&mut image, section + 8, 0x200); // virtual size
    put32(&mut image, section + 12, 0x1000); // virtual address
    put32(&mut image, section + 16, 0x200); // raw size
    put32(&mut image, section + 20, 0x200); // raw pointer
    put32(&mut image, section + 36, 0x6000_0020); // code, execute, read
    image[0x200..0x200 + CODE.len()].copy_from_slice(CODE);
    image
}

/// The second disk of firmware-entry-prepopulated: a raw GPT image with one
/// ESP whose `EFI/foreign/poweroff.efi` is [`poweroff_efi`]. Returns the
/// ESP's facts.
pub(super) fn foreign_esp_disk(path: &Path, work: &Path) -> Result<EspFacts> {
    const PARTUUID: &str = "5f0c3a1e-12ab-4c7d-9e21-0b5e0f0e1a12";
    const FAT_SECTORS: u64 = 120_832; // 59 MiB
    const START: u64 = 2048;
    for (tool, package) in [("sfdisk", "util-linux"), ("mkfs.vfat", "dosfstools"), ("mcopy", "mtools"), ("mmd", "mtools")] {
        ensure!(
            Command::new("sh").args(["-c", &format!("command -v {tool}")]).output().is_ok_and(|o| o.status.success()),
            "this scenario makes the foreign ESP disk with {tool}, which is not on PATH; install {package} on the host"
        );
    }
    let efi = work.join("poweroff.efi");
    fs::write(&efi, poweroff_efi())?;
    let fat = work.join("foreign-esp.fat");
    let _ = fs::remove_file(&fat);
    host("mkfs.vfat", &["-C", "-F", "32", "-n", "FOREIGN", &fat.display().to_string(), &(FAT_SECTORS / 2).to_string()], None)?;
    let fat_s = fat.display().to_string();
    host("mmd", &["-i", &fat_s, "::/EFI", "::/EFI/foreign"], None)?;
    host("mcopy", &["-i", &fat_s, &efi.display().to_string(), "::/EFI/foreign/poweroff.efi"], None)?;
    let image = fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    image.set_len(64 << 20)?;
    drop(image);
    let script = format!(
        "label: gpt\nstart={START}, size={FAT_SECTORS}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, uuid={PARTUUID}\n"
    );
    let mut sfdisk = Command::new("sfdisk")
        .args(["-q", &path.display().to_string()])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("starting sfdisk")?;
    sfdisk.stdin.as_mut().context("sfdisk's stdin")?.write_all(script.as_bytes())?;
    ensure!(sfdisk.wait()?.success(), "sfdisk could not partition {}", path.display());
    let bytes = fs::read(&fat)?;
    let mut image = fs::OpenOptions::new().write(true).open(path)?;
    image.seek(SeekFrom::Start(START * 512))?;
    image.write_all(&bytes)?;
    fs::remove_file(&fat)?;
    Ok(EspFacts {
        device: "/dev/vdb1".into(),
        number: 1,
        start: START,
        size: FAT_SECTORS,
        partuuid: PARTUUID.into(),
    })
}

// ---- a live install with a step before recsetup ----

/// The disk recpart laid out and mounted, before recsetup.
pub(super) struct Prepared {
    pub target: String,
    pub mode: InstallMode,
    pub slot_a: Option<String>,
    pub slot_b: Option<String>,
    pub root_device: Option<String>,
    /// The device mounted at the target's `/boot`.
    pub esp_device: String,
    /// The kernel options recsetup gives the boot entries.
    pub options: String,
    /// What recpart apply reported.
    pub applied: ApplyResult,
}

/// Run a step that must succeed over SSH; its output.
pub(super) fn step(remote: &mut Remote, what: &str, command: &str, budget: Budget) -> Result<String> {
    eprintln!("    -> {what}");
    remote.run(what, command, budget.get())
}

/// Run a step that must fail; everything it printed.
pub(super) fn refused(remote: &mut Remote, what: &str, command: &str) -> Result<String> {
    use recqemu::{Guest, Outcome};
    eprintln!("    -> {what}");
    match remote.exec(&format!("{command} 2>&1"), Budget::Setup.get())? {
        Outcome::Exited { code, output, .. } if code != 0 => Ok(output),
        Outcome::Exited { output, .. } => bail!("{what}: it ran instead of being refused:\n{output}"),
        Outcome::TimedOut { partial } => bail!("{what}: it did not end:\n{partial}"),
    }
}

/// recpart, recstrap and recfstab on `/dev/vda`, as the install docs give them.
pub(super) fn prepare(remote: &mut Remote, mode: InstallMode) -> Result<Prepared> {
    prepare_with(remote, mode, "")
}

/// [`prepare`] with `extra` flags for `recpart apply`.
pub(super) fn prepare_with(remote: &mut Remote, mode: InstallMode, extra: &str) -> Result<Prepared> {
    let applied: ApplyResult = serde_json::from_str(&step(
        remote,
        "Partition, format and mount the first disk (recpart)",
        &format!("recpart apply --disk /dev/vda --mode {mode} --confirm {CONFIRM_TOKEN} --json {extra}"),
        Budget::Stage,
    )?)
    .context("parsing recpart apply JSON")?;
    let target = applied.handoff.install_target.clone();
    let t = shell_quote(&target);
    step(remote, "Extract rootfs (recstrap)", &format!("recstrap --force {t}"), Budget::Stage)?;
    step(
        remote,
        "Generate fstab (recfstab)",
        &format!("recfstab {t} >> {}", shell_quote(&format!("{target}/etc/fstab"))),
        Budget::Stage,
    )?;
    let boot = format!("{target}/boot");
    let esp_device = applied
        .handoff
        .mount_map
        .iter()
        .find(|m| m.path == boot)
        .map(|m| m.device.clone())
        .context("recpart mounted nothing at the target's /boot")?;
    let slots = &applied.handoff.mode_context;
    Ok(Prepared {
        root_device: applied.handoff.mount_map.iter().find(|m| m.path == target).map(|m| m.device.clone()),
        slot_a: slots.slot_a_device.clone(),
        slot_b: slots.slot_b_device.clone(),
        target,
        mode,
        esp_device,
        options: format!("{VGA_CONSOLE} {SERIAL_CONSOLE}"),
        applied,
    })
}

impl Prepared {
    /// `recsetup <verb>` for the base system with the boot step, root's
    /// password on stdin, and `extra` flags.
    pub fn recsetup(&self, h: &Harness, verb: &str, extra: &str) -> Result<String> {
        self.recsetup_with_env(h, verb, extra, "")
    }

    /// [`Prepared::recsetup`] with `env` (shell assignments) in front of recsetup.
    pub fn recsetup_with_env(&self, h: &Harness, verb: &str, extra: &str, env: &str) -> Result<String> {
        let variant = &h.variant;
        let t = shell_quote(&self.target);
        let tool = if env.is_empty() { "recsetup".to_string() } else { format!("env {env} recsetup") };
        let mut setup = format!(
            "{tool} {verb} --root {t} --hostname {} --root-password --machine-id --boot {} --kernel {} --initrd {} --options {}",
            shell_quote(&variant.contract.identity.default_hostname),
            self.mode,
            shell_quote(&format!("{LIVE_MEDIA_DIR}/{KERNEL_ISO_PATH}")),
            shell_quote(&format!("{LIVE_MEDIA_DIR}/{INITRAMFS_INSTALLED_ISO_PATH}")),
            shell_quote(&self.options),
        );
        match self.mode {
            InstallMode::Ab => setup.push_str(&format!(
                " --slot-a {} --slot-b {}",
                shell_quote(self.slot_a.as_deref().context("recpart reported no root A")?),
                shell_quote(self.slot_b.as_deref().context("recpart reported no root B")?)
            )),
            InstallMode::Mutable => setup.push_str(&format!(
                " --root-device {}",
                shell_quote(self.root_device.as_deref().context("recpart mounted no root")?)
            )),
        }
        if !extra.is_empty() {
            setup.push(' ');
            setup.push_str(extra);
        }
        if verb == "apply" {
            setup = format!(
                "printf '%s\\n' {} | {setup} --passwords-stdin",
                shell_quote(&format!("root:{}", expect::root_password(variant)))
            );
        }
        Ok(setup)
    }

    /// Flush, unmount the target and power the live system off.
    pub fn finish(&self, remote: &mut Remote, vm: &mut session::Vm) -> Result<()> {
        step(remote, "Flush installed filesystem writes", "sync", Budget::Stage)?;
        step(remote, "Unmount the install target", &format!("umount -R {}", shell_quote(&self.target)), Budget::Unmount)?;
        vm.shutdown_from_guest("poweroff")
    }
}

// ---- a disk booted again and again ----

/// An installed disk and its UEFI variables, booted again and again, each
/// boot's serial transcript in the run folder.
pub(super) struct Disk<'a> {
    pub h: &'a Harness,
    pub scenario: ScenarioId,
    pub flavour: Flavour,
    pub disk: PathBuf,
    pub vars: PathBuf,
    pub extra: Vec<PathBuf>,
    pub dir: PathBuf,
    pub boots: usize,
}

impl<'a> Disk<'a> {
    /// A new empty disk of `size` and a fresh copy of the host's OVMF VARS
    /// template in `dir`.
    pub fn new(h: &'a Harness, scenario: ScenarioId, dir: &Path, size: &str, extra: Vec<PathBuf>) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let disk = dir.join(super::INSTALL_DISK_FILENAME);
        let vars = dir.join(super::INSTALL_OVMF_VARS_FILENAME);
        recqemu::create_disk(&disk, size)?;
        let template = recqemu::find_ovmf_vars()?;
        fs::copy(&template, &vars).with_context(|| format!("copying the OVMF VARS template '{}'", template.display()))?;
        Ok(Self { h, scenario, flavour: Flavour::Base, disk, vars, extra, dir: dir.to_path_buf(), boots: 0 })
    }

    /// A copy-on-write disk over the install run's disk and a copy of its
    /// UEFI variables, in `dir`.
    pub fn overlay(h: &'a Harness, scenario: ScenarioId, install: &super::InstallRun, dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let (disk, vars) = super::overlay_install(install, dir)?;
        Ok(Self { h, scenario, flavour: install.flavour, disk, vars, extra: Vec::new(), dir: dir.to_path_buf(), boots: 0 })
    }

    /// Boot the live `iso` with this disk, its UEFI variables as they are
    /// and the extra disks; wait for the live shell and an SSH login.
    pub fn live(&mut self, iso: &Path) -> Result<(session::Vm, Remote)> {
        self.boots += 1;
        let log = self.dir.join(format!("boot-{:02}-live.serial.log", self.boots));
        let extra: Vec<&Path> = self.extra.iter().map(PathBuf::as_path).collect();
        let injection = self.h.live_injection(&[])?;
        let mut vm = session::spawn(VmSpec {
            iso: Some(iso),
            flavour: self.flavour,
            disk: Some(&self.disk),
            extra_disks: &extra,
            vars: Vars::Existing(&self.vars),
            ssh: session::Ssh::Free,
            injection: Some(&injection),
            serial_log: Some(&log),
            ..VmSpec::new(&self.h.variant, self.scenario)
        })?;
        let mut remote = self.h.remote(vm.ssh_port()?)?;
        crate::qemu::wait_live_boot(vm.console()?, &self.h.variant)?;
        super::verify_live_boot_ssh_login(self.h, &mut vm, &mut remote)?;
        Ok((vm, remote))
    }

    /// Start the VM; nothing is waited for.
    pub fn start(&mut self) -> Result<session::Vm> {
        self.boots += 1;
        let log = self.dir.join(format!("boot-{:02}.serial.log", self.boots));
        let extra: Vec<&Path> = self.extra.iter().map(PathBuf::as_path).collect();
        session::spawn(VmSpec {
            disk: Some(&self.disk),
            extra_disks: &extra,
            flavour: self.flavour,
            vars: Vars::Existing(&self.vars),
            serial_log: Some(&log),
            ..VmSpec::new(&self.h.variant, self.scenario)
        })
    }

    /// Wait for the login prompt of `vm` and log in as root.
    pub fn login(&self, vm: &mut session::Vm) -> Result<()> {
        let variant = &self.h.variant;
        wait_installed_boot(vm.console()?, variant)
            .with_context(|| format!("boot {} did not reach the login prompt", self.boots))?;
        crate::qemu::login(vm.console()?, "root", expect::root_password(variant))
    }

    /// Boot to the login prompt and log in as root.
    pub fn boot(&mut self) -> Result<session::Vm> {
        let mut vm = self.start()?;
        self.login(&mut vm)?;
        Ok(vm)
    }
}

// ---- the published 1.0 and the release it updates to ----

/// The published 1.0 of this OS, its ISO, parts and base downloaded.
pub(super) fn published_1_0(h: &Harness) -> Result<Published> {
    let os_id = &h.variant.contract.identity.os_id;
    release_cache::fetch(&h.variant.repo_root, os_id, 1, Want { install: true, base: true })
        .with_context(|| format!("downloading the published 1.0 ({os_id}-1), which this scenario installs"))
}

/// Install `from` (its published ISO, its own tools) in `mode` onto a new
/// disk in `dir`, the way a person does; the disk, booted later.
pub(super) fn install_published<'a>(
    h: &'a Harness,
    scenario: ScenarioId,
    from: &Published,
    mode: InstallMode,
    dir: &Path,
) -> Result<Disk<'a>> {
    fs::create_dir_all(dir)?;
    let disk = dir.join(super::INSTALL_DISK_FILENAME);
    let vars = dir.join(super::INSTALL_OVMF_VARS_FILENAME);
    recqemu::create_disk(
        &disk,
        match mode {
            InstallMode::Ab => "96G",
            InstallMode::Mutable => "40G",
        },
    )?;
    let iso = from.iso()?;
    eprintln!("    -> Install {}-{} ({}) from its published ISO, {mode}", from.os, from.serial, from.version);
    // A published ISO from 1.1 on is release media: no test hooks, so no SSH
    // until the harness opens it over the serial console.
    let mut live = super::boot_published_live(h, scenario, &iso, Some((&disk, &vars)))?;
    // EmberOS 1.0's root effects run glib-compile-schemas on glib2's empty
    // /usr/share/glib-2.0/schemas directory and fail because no cache is
    // written (fixed in 1.1's root-effects.rhai), so its published installer
    // cannot finish the default server set. Give that directory one minimal
    // schema so the old tool writes a cache; no owned file is touched.
    let workaround = (from.os == "emberos" && from.serial == 1).then_some(super::install::BeforeSetup {
        what: "Work around EmberOS 1.0's empty GSettings schemas cache failure",
        script: r#"mkdir -p "$1/usr/share/glib-2.0/schemas" && printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>' '<schemalist>' '  <schema id="org.levitateos.update-scenario" path="/org/levitateos/update-scenario/">' '    <key name="placeholder" type="b">' '      <default>false</default>' '    </key>' '  </schema>' '</schemalist>' > "$1/usr/share/glib-2.0/schemas/zz-update-scenario.gschema.xml""#,
    });
    let system = super::install::TestSystem {
        mode,
        root_password: expect::root_password(&h.variant),
        flavour: Flavour::Desktop,
        release_dir: Some(&from.dir),
        before_setup: workaround,
    };
    let (target, _) = super::install::install(&mut live.remote, &h.variant, &system)?;
    live.remote.run("flushing installed filesystem writes", "sync", Budget::Stage.get())?;
    live.remote
        .run("unmounting the install target", &format!("umount -R {}", shell_quote(&target)), Budget::Unmount.get())?;
    live.vm.shutdown_from_guest("poweroff")?;
    Ok(Disk {
        h,
        scenario,
        flavour: Flavour::Desktop,
        disk,
        vars,
        extra: Vec::new(),
        dir: dir.to_path_buf(),
        boots: 0,
    })
}

/// The loader a base archive ships.
pub(super) fn base_loader(base: &Path, work: &Path) -> Result<Vec<u8>> {
    fs::create_dir_all(work)?;
    let tar = BaseTar::open(base, work.join("loader-base.tar"))?;
    let bytes = tar.read(ROOT_LOADER)?;
    tar.remove()?;
    Ok(bytes)
}

/// The newest local release build next to `iso`, ready to serve: with the
/// serial `serial` (also in the base's own record) when given, and the
/// base's systemd-boot replaced by `loader` when given. The base is unpacked
/// and packed again only when something changes. Returns the release and its
/// serial.
pub(super) fn served_build(
    h: &Harness,
    iso: &Path,
    work: &Path,
    serial: Option<u64>,
    loader: Option<&[u8]>,
) -> Result<(ServedRelease, u64)> {
    let (dir, mut manifest) = read_build(h, iso)?;
    let mut files = build_files(&dir, &manifest)?;
    let serial = match serial {
        Some(serial) => {
            manifest["serial"] = json!(serial);
            serial
        }
        None => manifest["serial"].as_u64().with_context(|| format!("{}/release.json has no serial", dir.display()))?,
    };
    if serial_changes(&manifest, &dir)? || loader.is_some() {
        fs::create_dir_all(work)?;
        eprintln!("    -> Make the served base from the build (serial {serial}{})", if loader.is_some() { ", another systemd-boot" } else { "" });
        let base = BaseTar::open(&dir.join("base.tar.zst"), work.join("base.tar"))?;
        let tar = base.tar.display().to_string();
        let mut changed: Vec<(String, Vec<u8>, &str)> = Vec::new();
        let mut record: Value = serde_json::from_slice(&base.read(BASE_RELEASE_RECORD)?)
            .with_context(|| format!("the base's {BASE_RELEASE_RECORD} is not JSON"))?;
        if record["serial"].as_u64() != Some(serial) {
            record["serial"] = json!(serial);
            changed.push((BASE_RELEASE_RECORD.into(), serde_json::to_vec_pretty(&record)?, "--mode=0644"));
        }
        if let Some(bytes) = loader {
            changed.push((ROOT_LOADER.into(), bytes.to_vec(), "--mode=0644"));
        }
        let files_dir = work.join("files");
        let _ = fs::remove_dir_all(&files_dir);
        fs::create_dir_all(&files_dir)?;
        let files_s = files_dir.display().to_string();
        for (rel, bytes, mode) in &changed {
            let entry = base.entry(rel).with_context(|| format!("the base holds no {rel}"))?;
            host("tar", &["--delete", "-f", &tar, &entry], None)?;
            let path = files_dir.join(rel);
            fs::create_dir_all(path.parent().context("a path without a folder")?)?;
            fs::write(&path, bytes)?;
            host("tar", &["-rf", &tar, "-C", &files_s, "--owner=0", "--group=0", "--numeric-owner", mode, &entry], None)
                .or_else(|_| host("tar", &["-rf", &tar, "-C", &files_s, "--owner=0", "--group=0", "--numeric-owner", mode, rel], None))?;
        }
        // `entry` may carry `./`; the files folder holds the path without it,
        // which tar finds through `-C` either way.
        let out = work.join("base.tar.zst");
        host("zstd", &["-q", "-T0", "-f", &tar, "-o", &out.display().to_string()], None)?;
        base.remove()?;
        fs::remove_dir_all(&files_dir)?;
        for (name, file) in files.iter_mut() {
            if name == "base.tar.zst" {
                *file = out.clone();
            }
        }
    }
    Ok((ServedRelease { manifest, files }, serial))
}

/// Whether the manifest's serial differs from the build's own.
fn serial_changes(manifest: &Value, dir: &Path) -> Result<bool> {
    let built: Value = serde_json::from_slice(&fs::read(dir.join("release.json"))?)?;
    Ok(built["serial"] != manifest["serial"])
}

/// Which tools the booted system has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tools {
    /// The published 1.0's: Recipe has no mirror, recab no `--json`.
    Release10,
    /// This build's.
    Current,
}

/// Update the booted system to `release`, with the 1.0 tools the way they can (the
/// 1.0 Recipe has no mirror, so the parts are copied from the host and
/// unpacked first, as machine-state-1.0 does): `recab update` on A/B,
/// `recupdate apply` on mutable. With the current tools the channel alone.
/// What it printed.
pub(super) fn update(
    console: &mut Console,
    release: &ServedRelease,
    serial: u64,
    mode: InstallMode,
    tools: Tools,
) -> Result<String> {
    let gateway = host_address(console)?;
    let channel = Channel::start(release, &gateway)?;
    ok(console, &channel.guest_setup(), Budget::Command)?;
    let env = channel.env();
    let folder = format!("{RECUPDATE_CACHE}/{serial}");
    let fetch = |name: &str| {
        format!(
            "f={folder}/{name}; u={}{name}; if command -v curl >/dev/null 2>&1; then curl -fsS -o \"$f\" \"$u\"; else wget -q -O \"$f\" \"$u\"; fi",
            channel.base
        )
    };
    ok(console, &format!("mkdir -p {folder}"), Budget::Command)?;
    for name in ["release.json", "release.json.sig"] {
        ok(console, &fetch(name), Budget::Command).with_context(|| format!("copying {name} from the host into {folder}"))?;
    }
    let parts = part_names(&release.manifest);
    if tools == Tools::Release10 && !parts.is_empty() {
        for part in &parts {
            ok(console, &fetch(&format!("{part}.tar.zst")), Budget::Stage)
                .with_context(|| format!("copying {part}.tar.zst from the host into {folder}"))?;
        }
        ok(
            console,
            &format!(
                "env {env} RECUPDATE_RELEASE_FILE={folder}/release.json RECUPDATE_RECIPE_CACHE_DIR={PARTS_CACHE} recupdate fetch-parts --from {folder} 2>&1"
            ),
            Budget::Setup,
        )?;
    }
    let cache = match tools {
        Tools::Release10 => format!("RECIPE_CACHE_DIR={PARTS_CACHE} "),
        Tools::Current => String::new(),
    };
    let command = match (mode, tools) {
        (InstallMode::Ab, Tools::Release10) => format!("env {env} {cache}recab update 2>&1"),
        (InstallMode::Ab, Tools::Current) => format!("env {env} recab --json update 2>&1"),
        (InstallMode::Mutable, _) => format!("env {env} {cache}recupdate apply 2>&1"),
    };
    eprintln!("    -> Update to serial {serial} ({command})");
    let output = ok(console, &command, Budget::Setup)?;
    ok(console, &format!("rm -rf {PARTS_CACHE}"), Budget::Command)?;
    drop(channel);
    Ok(output)
}

/// The serial the booted system records.
pub(super) fn booted_serial(console: &mut Console) -> Result<u64> {
    super::release_1_0::booted_serial(console)
}

/// Wait for `recab-started` to make the booted root the boot default (A/B).
pub(super) fn wait_default(console: &mut Console) -> Result<()> {
    let budget = Budget::Started.get();
    let start = std::time::Instant::now();
    loop {
        let status = recab_status(console)?;
        if status["booted"].is_string() && status["booted"] == status["boot_default"] {
            return Ok(());
        }
        if start.elapsed() > budget {
            bail!("recab-started did not make the booted root the boot default within {}s: {status}", budget.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// `recab --json status`.
pub(super) fn recab_status(console: &mut Console) -> Result<Value> {
    let command = "recab --json status";
    super::guest_shell::json(command, &ok(console, command, Budget::Command)?)
}

/// Wait for recboot-refresh to end its work after the proven boot: the
/// root's loader in `EFI/<ID>/` (or a newer one kept there) and recab 1.0's
/// copy gone, which it removes last, after the firmware entries.
pub(super) fn wait_refreshed(console: &mut Console, id: &str) -> Result<()> {
    let loader = format!("{}/{}", esp(), loader_rel(id));
    let legacy = format!("{}/{LEGACY_LOADER}", esp());
    wait_until(
        console,
        &format!("[ -f {loader} ] && [ ! -e {legacy} ]"),
        Budget::Started,
        &format!("recboot-refresh to put this root's systemd-boot at {loader} after the proven boot"),
    )
}
