//! update (docs/production-readiness-designs/03-security-update-process.md, phase 1): a
//! published release, installed the way a person installs it, updates to this build through a
//! signed channel and boots it, with the person's changes kept.
//!
//! The input is the newest local release build (the release the systems update to; its serial
//! must be above the published ones it updates from). The releases it updates from are
//! published releases of this OS, downloaded once into `.artifacts/releases-cache/` and checked
//! against the committed production keys (`crate::release_cache`): by default the serial the
//! public channel names now, and on EmberOS also serial 1 (the first release);
//! `--from-release <os>-<serial>` names one. A published release whose serial is not below
//! this build's is left out; when every one is, the scenario does not apply.
//!
//! ```sh
//! cargo xtask test update acorn --mode ab
//! cargo xtask test update levitate --mode mutable --from-release levitateos-1
//! ```
//!
//! For each release it updates from, in a folder of the run:
//!
//! 1. Install its published ISO onto a new disk in the selected mode, with that ISO's own tools
//!    (`super::install::install`, its parts from a local channel).
//! 2. Boot the installed system and change it as a person does: a catalog program that is not
//!    in the default set (installed with `recipe --system install`; on A/B it goes into the
//!    other root, which then boots once and becomes the default), a line added to
//!    `/etc/profile` (on an A/B 1.0, whose booted `/etc` is read-only, in the other root; since
//!    1.1 in `/etc` itself, and the other root must show it), a file under `/home`.
//! 3. Negative checks, on the old system: after a fetch of the undamaged release succeeds (the
//!    control), a channel whose `base.tar.zst` has one byte changed is refused by `recupdate
//!    fetch`, which names the SHA-256 mismatch, and leaves the booted release and the boot choice as they
//!    were; a channel naming a serial below the installed one is refused (from serial 2 on).
//! 4. The daily notice (the OpenRC periodic job with its random wait cut short, or the systemd
//!    service) writes `available.json` naming this build.
//! 5. The update itself: `recab update --json` on A/B, `recupdate apply --json` on mutable, the
//!    old system's own programs; what they print goes to `update.log`. Then a reboot. From
//!    LevitateOS 1.2 (serial 4) on mutable, a first run that ends for lack of disk space
//!    (`update-first.log`) is followed by the second one it asks for. From later releases on
//!    mutable the power is cut once while the new base is put in place (`stop_while_committing`): there is
//!    no second root to go back to, so the system must start again and the same command must
//!    finish the update.
//! 6. From serial 1 the update has a second step (`super::finish_update`): the published 1.0's
//!    Recipe wrote the new base alone. The system boots the new base; every set-user-ID and
//!    set-group-ID file has its bit (the 1.0 Recipe loses them, and the new initramfs has them
//!    given back); the daily notice and `recupdate check` name the groups that are left, and the
//!    same update command updates them (`finish.log`). Then a reboot. From a later release
//!    there is no second step, and the release must be complete at once.
//! 7. On the updated system: it records this build's serial; os-release's `VERSION_ID` (and
//!    `SUPPORT_END`, when the base has one) and the running kernel are the new base's;
//!    `/usr/bin/recab`, `recab-gui` and `updater-gui` have the new base's hashes and Recipe's
//!    receipt gives them to the `base` package with those hashes; every file the receipt lists
//!    with a set-user-ID or set-group-ID bit has it on disk, and an unprivileged user's `sudo` or `doas` runs as root; on A/B the updated root is the
//!    boot default, on mutable `loader/entries/<os_id>-<serial>.conf` is and an older entry
//!    stays; the catalog program runs, or the base-move check (`recupdate after-update`) lists
//!    it; that check ran for this serial and lists no other package, and `recipe --system
//!    installed` shows the same findings (so the old release's receipt reads) and lists the
//!    system's own programs as packages, with the app of the mode; removing and
//!    installing the catalog program again succeeds and, on mutable, leaves the receipt in the
//!    current schema; the `/etc/profile` line and the `/home` file are
//!    there; the init system reports nothing failed; the login screen works (`login.sh`); a
//!    channel with a lower serial is refused; and `recupdate check` finds nothing newer.
//!
//! The guest trusts only the run's throwaway key (`crate::release_channel`), so nothing here
//! signs with or needs the production key.

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::{Flavour, InitSystem};
use recpart::InstallMode;
use recqemu::shell_quote;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::guest_shell::{host_address, json as parse_json, ok, run as run_code};
use super::machine_state::SETTINGS_FILE;
use super::{Harness, ScenarioId, Skipped, boot_published_live};
use crate::budget::Budget;
use crate::channel::MEDIUM_RELEASE_RECORD;
use crate::expect::{self, Evidence};
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::{Console, wait_installed_boot};
use crate::release_cache::{self, Published, Want};
use crate::release_channel::{PreparedRelease, ReleaseChannel, Variation};

/// Catalog programs a person may add, per OS; the first one not in the default set that
/// installs is used. Each package's program has the package's name.
const CATALOG_CANDIDATES: &[(&str, &[&str])] = &[
    ("levitate", &["jq", "bat"]),
    ("acorn", &["qps", "screengrab", "qalculate-qt", "mousepad", "lximage-qt", "jq", "bat"]),
    ("ember", &["jq", "bat"]),
    ("bloodloss", &["jq", "bat"]),
];
/// The system receipt schema the release under test writes (`SCHEMA_VERSION` in
/// tools/recipe/src/system.rs).
const RECEIPT_SCHEMA: &str = "2";
/// The line the scenario adds to `/etc/profile`.
const PROFILE_LINE: &str = "# update scenario: a change the person made";
/// The file the scenario writes under `/home`.
const HOME_FILE: &str = "/home/update-scenario/kept.txt";
/// recupdate's state folder and what the scenario reads in it.
const STATE_DIR: &str = "/var/lib/recupdate";
/// Where `recupdate fetch` keeps a release, one folder per serial.
const RECUPDATE_CACHE: &str = "/var/cache/recupdate";
/// The OpenRC daily notice job: run every hour, it does its work once a day.
const PERIODIC_NOTICE: &str = "/etc/periodic/hourly/recupdate-notice";
/// The systemd daily notice service.
const NOTICE_SERVICE: &str = "recupdate-notice.service";
/// How long after the first file of the new base went into place the power is cut, in seconds.
const CUT_AFTER: &str = "0.2";
/// What the update whose power is cut printed.
const CUT_LOG: &str = "/var/tmp/update-cut.log";
/// What a program prints when the loader cannot find a library (glibc, musl).
const LOADER_ERRORS: &[&str] = &["error while loading shared libraries", "Error loading shared library", "Error relocating"];

/// What the new base holds, read from its `base.tar.zst` on the host.
struct ToBase {
    serial: u64,
    version: String,
    version_id: String,
    support_end: Option<String>,
    /// The kernel versions it has modules for (`usr/lib/modules/<version>/`).
    kernels: BTreeSet<String>,
    /// SHA-256 of each base program for this variant (the desktops also carry
    /// recab-gui and updater-gui; the headless server carries recab only).
    programs: Vec<(String, String)>,
    /// SHA-256 of `etc/profile`, when the base has one.
    profile: Option<String>,
}

/// Run a host program; its standard output, or the facts when it fails.
fn host(program: &str, args: &[&str]) -> Result<String> {
    let shown = format!("{program} {}", args.join(" "));
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("starting `{shown}` on the host; the scenario needs {program} on PATH"))?;
    ensure!(
        out.status.success(),
        "ran `{shown}` on the host; it ended with {}. It printed:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `recupdate after-update` recorded a wholly complete release of `serial`:
/// `checked-serial` holds the serial and the receipt's stamp.
pub(super) fn expect_checked_serial(checked: &str, serial: u64) -> Result<()> {
    let mut words = checked.split_whitespace();
    ensure!(
        words.next() == Some(serial.to_string().as_str()) && words.next().is_some(),
        "{STATE_DIR}/checked-serial is {checked:?}; it was to be the installed serial {serial} followed by the receipt's stamp"
    );
    Ok(())
}

/// The value of `key` in an os-release text, without quotes.
fn os_release_value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().trim_matches(['"', '\'']).to_owned())
}

impl ToBase {
    fn read(release: &PreparedRelease, release_dir: &Path, work: &Path, has_desktop: bool) -> Result<Self> {
        let base_programs: &[&str] = if has_desktop {
            &["usr/bin/recab", "usr/bin/recab-gui", "usr/bin/updater-gui"]
        } else {
            &["usr/bin/recab"]
        };
        let base = release_dir.join("base.tar.zst");
        let base_s = base.display().to_string();
        eprintln!("    -> Read the new base's programs, os-release and kernels ({})", base.display());
        let listing = host("tar", &["--zstd", "-tf", &base_s])?;
        let entries: Vec<&str> = listing.lines().collect();
        let entry = |rel: &str| entries.iter().find(|e| e.trim_start_matches("./") == rel).map(|e| (*e).to_owned());
        let mut kernels = BTreeSet::new();
        for e in &entries {
            let version = e
                .trim_start_matches("./")
                .strip_prefix("usr/lib/modules/")
                .and_then(|rest| rest.split_once('/'))
                .map(|(version, _)| version)
                .filter(|version| !version.is_empty());
            if let Some(version) = version {
                kernels.insert(version.to_owned());
            }
        }
        ensure!(!kernels.is_empty(), "{} has no usr/lib/modules/<version>/: the base carries the kernel's modules", base.display());
        let mut wanted: Vec<String> = Vec::new();
        for program in base_programs {
            wanted.push(entry(program).with_context(|| {
                format!("{} has no {program}; every base for this variant carries it (distro/contract BASE_TOOLS, BASE_DESKTOP_APP_FILES)", base.display())
            })?);
        }
        let os_release = entry("usr/lib/os-release").with_context(|| format!("{} has no usr/lib/os-release", base.display()))?;
        wanted.push(os_release.clone());
        let profile = entry("etc/profile");
        wanted.extend(profile.clone());
        let _ = fs::remove_dir_all(work);
        fs::create_dir_all(work)?;
        let work_s = work.display().to_string();
        let mut args = vec!["--zstd", "-xf", base_s.as_str(), "-C", work_s.as_str()];
        args.extend(wanted.iter().map(String::as_str));
        host("tar", &args)?;
        let mut programs = Vec::new();
        for (program, member) in base_programs.iter().zip(&wanted) {
            programs.push(((*program).to_owned(), release_cache::sha256_file(&work.join(member))?));
        }
        let os_text = fs::read_to_string(work.join(&os_release))?;
        let version_id = os_release_value(&os_text, "VERSION_ID").context("the new base's usr/lib/os-release has no VERSION_ID")?;
        let support_end = os_release_value(&os_text, "SUPPORT_END");
        let profile = profile.map(|member| release_cache::sha256_file(&work.join(member))).transpose()?;
        Ok(Self {
            serial: release.serial,
            version: release.version.clone(),
            version_id,
            support_end,
            kernels,
            programs,
            profile,
        })
    }
}

/// The published releases to update from: `--from-release`, else the channel's, and serial 1
/// on EmberOS.
fn from_serials(h: &Harness, os_id: &str, to: u64) -> Result<Vec<u64>> {
    let repo = &h.variant.repo_root;
    let mut serials = match h.selection.from_release {
        Some(serial) => vec![serial],
        None => {
            let channel = release_cache::channel_serial(repo, os_id).with_context(|| {
                format!("reading the public channel of {os_id}; to update from one published release without it, pass --from-release {os_id}-<serial>")
            })?;
            // LevitateOS and AcornOS updates start at 1.2: nobody has their 1.0 (serial 1).
            if os_id == "levitateos" || os_id == "acornos" { vec![channel] } else { vec![1, channel] }
        }
    };
    serials.sort_unstable();
    serials.dedup();
    let (below, skipped): (Vec<u64>, Vec<u64>) = serials.into_iter().partition(|s| *s < to);
    for serial in &skipped {
        eprintln!("    -> {os_id}-{serial} is not below this build's serial {to}; it is left out");
    }
    if below.is_empty() {
        return Err(Skipped(format!(
            "this release build is serial {to}; no published release to update from is below it ({}). Raise release_serial in distro/variants/{}/distro.toml and build the release",
            skipped.iter().map(|s| format!("{os_id}-{s}")).collect::<Vec<_>>().join(", "),
            h.variant.id
        ))
        .into());
    }
    Ok(below)
}

/// One installed system's disk and UEFI variables, booted more than once.
struct Machine<'a> {
    h: &'a Harness,
    disk: PathBuf,
    vars: PathBuf,
    dir: PathBuf,
    boots: usize,
}

impl Machine<'_> {
    /// Boot to the login prompt and log in as root on the serial console.
    fn boot(&mut self) -> Result<session::Vm> {
        self.boots += 1;
        let log = self.dir.join(format!("boot-{:02}.serial.log", self.boots));
        let variant = &self.h.variant;
        let mut vm = session::spawn(VmSpec {
            disk: Some(&self.disk),
            flavour: Flavour::Desktop,
            vars: Vars::Existing(&self.vars),
            serial_log: Some(&log),
            ..VmSpec::new(variant, ScenarioId::Update)
        })?;
        wait_installed_boot(vm.console()?, variant)?;
        crate::qemu::login(vm.console()?, "root", expect::root_password(variant))?;
        Ok(vm)
    }
}

/// Install the published release `from` onto a new disk in `dir`, the way a person does.
fn install_published(h: &Harness, from: &Published, mode: InstallMode, dir: &Path) -> Result<(PathBuf, PathBuf)> {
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
    let mut live = boot_published_live(h, ScenarioId::Update, &iso, Some((&disk, &vars)))?;
    // EmberOS 1.0's root effects run glib-compile-schemas on glib2's empty
    // /usr/share/glib-2.0/schemas directory and fail because no cache is
    // written (fixed in 1.1's root-effects.rhai), so its published installer
    // cannot finish the default server set. Give that directory one minimal
    // schema so the old tool writes a cache; no owned file is touched, so the
    // package receipt and the later update stay valid.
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
    live.remote.run(
        "unmounting the install target",
        &format!(
            "for i in 1 2 3 4 5 6 7 8 9 10; do umount -R {t} && exit 0; sync; sleep 1; done; umount -R {t}",
            t = shell_quote(&target)
        ),
        Budget::Unmount.get(),
    )?;
    live.vm.shutdown_from_guest("poweroff")?;
    Ok((disk, vars))
}

/// `recab --json status`.
fn recab_status(console: &mut Console) -> Result<Value> {
    let command = "recab --json status";
    parse_json(command, &ok(console, command, Budget::Command)?)
}

/// Wait for `recab-started` to make `slot` (as recab status names it) the boot default.
fn wait_default(console: &mut Console, slot: &Value) -> Result<()> {
    let slot = slot.as_str().context("recab status names no root")?;
    let wanted = format!("\"boot_default\": *\"{slot}\"");
    ok(
        console,
        &format!(
            "(i=0; while [ $i -lt 100 ]; do recab --json status | grep -Eq {} && exit 0; i=$((i+1)); sleep 2; done; exit 1)",
            shell_quote(&wanted)
        ),
        Budget::Started,
    )
    .with_context(|| format!("root {slot} did not become the boot default after it started (recab-started)"))?;
    Ok(())
}

/// The serial this booted system records.
fn booted_serial(console: &mut Console) -> Result<u64> {
    let command = format!("cat {MEDIUM_RELEASE_RECORD}");
    let record = parse_json(&command, &ok(console, &command, Budget::Command)?)?;
    record["serial"].as_u64().with_context(|| format!("ran `{command}`; the record has no serial: {record}"))
}

/// What a refused update must leave as it was: the release record and the boot choice.
fn boot_state(console: &mut Console, mode: InstallMode) -> Result<String> {
    let record = ok(console, &format!("sha256sum {MEDIUM_RELEASE_RECORD}"), Budget::Command)?;
    let boot = match mode {
        InstallMode::Ab => {
            let s = recab_status(console)?;
            format!("booted {}, boot default {}, next boot once {}", s["booted"], s["boot_default"], s["next_boot_once"])
        }
        InstallMode::Mutable => ok(
            console,
            &format!("cat {}/loader/loader.conf; ls -1 {}/loader/entries", recpart::policy::ESP_MOUNT, recpart::policy::ESP_MOUNT),
            Budget::Command,
        )?,
    };
    Ok(format!("{record}\n{boot}"))
}

/// The person's changes before the update; what the checks after it compare with.
struct Changes {
    /// The catalog package installed, if one did.
    package: String,
    /// SHA-256 of `/etc/profile` before the line was added.
    profile_before: String,
    /// The `/home` file's content.
    home: String,
}

/// Install a catalog program, add the `/etc/profile` line and write the `/home` file. On A/B
/// the program goes into the other root, which boots once and becomes the default; the VM is
/// then the one booted into it.
fn make_changes(
    machine: &mut Machine<'_>,
    mut vm: session::Vm,
    mode: InstallMode,
) -> Result<(session::Vm, Changes)> {
    let variant = &machine.h.variant;
    let candidates = CATALOG_CANDIDATES
        .iter()
        .find(|(id, _)| *id == variant.id)
        .map(|(_, c)| *c)
        .with_context(|| format!("the update scenario names no catalog programs for {}", variant.id))?;
    let default_set = &variant.contract.desktop.recipes;
    let console = vm.console()?;
    let mut tried = Vec::new();
    let mut package = None;
    for candidate in candidates.iter().filter(|c| !default_set.iter().any(|d| d == *c)) {
        eprintln!("    -> Install the catalog program {candidate} (recipe --system install)");
        let (code, output) = run_code(console, &format!("recipe --system install {candidate} 2>&1"), Budget::Stage)?;
        if code == 0 {
            if mode == InstallMode::Ab {
                // On A/B, Recipe puts a system change in the other root; its
                // program is checked in the running root after booting it.
                let mut found = None;
                for rel in ["usr/bin", "usr/lib/recipe/profile/bin"] {
                    let path = format!("{}/{rel}/{candidate}", recab::OTHER_MOUNT);
                    if run_code(console, &format!("test -x {}", shell_quote(&path)), Budget::Command)?.0 == 0 {
                        found = Some(path);
                        break;
                    }
                }
                if found.is_some() {
                    package = Some((*candidate).to_owned());
                    break;
                }
                tried.push(format!("{candidate}: installed, but no executable in the other root's usr/bin or usr/lib/recipe/profile/bin"));
                continue;
            }
            // Only a program that runs before the update tells whether the update broke it.
            let (runs, printed) = program_runs(console, candidate)?;
            if runs {
                package = Some((*candidate).to_owned());
                break;
            }
            tried.push(format!("{candidate}: installed, but does not run before the update:\n{printed}"));
            continue;
        }
        tried.push(format!("{candidate}: exit {code}:\n{}", output.lines().rev().take(15).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")));
    }
    let package = package.with_context(|| {
        format!(
            "no catalog program outside the default set installed on {}; tried:\n{}\nThe guest needs a route to the internet (its default gateway, DNS) for the program's upstream files",
            variant.id,
            tried.join("\n\n")
        )
    })?;
    let profile_before = ok(console, "sha256sum /etc/profile | awk '{print $1}'", Budget::Command)?;
    // Since 1.1 the /etc of an A/B system is its settings, shared by both roots. The published
    // 1.0 has no settings: the booted root's /etc is read-only, and a change goes into the other
    // root, which boots next.
    let shared = run_code(console, &format!("test \"$(head -n 1 {SETTINGS_FILE} 2>/dev/null)\" = shared"), Budget::Command)?.0 == 0;
    let profile = if mode == InstallMode::Ab && !shared {
        let serial = booted_serial(console)?;
        ensure!(serial == 1, "the /etc of this A/B system of serial {serial} is not its shared settings; only the published 1.0 (serial 1) has none");
        ensure!(
            run_code(console, "touch /etc/.update-scenario 2>&1", Budget::Command)?.0 != 0,
            "this A/B system says nothing of shared settings, but its booted root took a write into /etc"
        );
        format!("{}/etc/profile", recab::OTHER_MOUNT)
    } else {
        "/etc/profile".to_owned()
    };
    ok(console, &format!("printf '%s\\n' {} >> {profile}", shell_quote(PROFILE_LINE)), Budget::Command)?;
    let home = format!("kept across the update, written at serial {}", booted_serial(console)?);
    ok(
        console,
        &format!(
            "mkdir -p {dir} && printf '%s\\n' {text} > {HOME_FILE} && sync",
            dir = shell_quote(Path::new(HOME_FILE).parent().unwrap().to_str().unwrap()),
            text = shell_quote(&home)
        ),
        Budget::Command,
    )?;
    if mode == InstallMode::Ab {
        // The program went into the other root: boot it once and let it become the default.
        let other = recab_status(console)?["other"].clone();
        ok(console, "recab boot-other 2>&1", Budget::Command)?;
        vm.shutdown_from_guest("reboot")?;
        drop(vm);
        vm = machine.boot()?;
        let console = vm.console()?;
        let now = recab_status(console)?;
        ensure!(now["booted"] == other, "after recab boot-other and a reboot, root {other} was expected to boot: {now}");
        wait_default(console, &other)?;
        // Now the root that holds the catalog program is the running one.
        let (runs, printed) = program_runs(console, &package)?;
        ensure!(
            runs,
            "the catalog program {package} installed in the other root does not run after booting it:\n{printed}"
        );
        ok(console, &format!("grep -qxF {} /etc/profile", shell_quote(PROFILE_LINE)), Budget::Command)
            .with_context(|| format!("the line added to {profile} is not in the /etc of root {other}"))?;
    }
    Ok((vm, Changes { package, profile_before, home }))
}

/// Whether a Recipe-installed program runs: `--version`, else `--help`, exits 0 (with Qt's
/// offscreen platform, within 20 seconds). Any other end (a crash such as 139, a loader error,
/// a timeout) is not running. Also what it printed. A group recipe installs its program under
/// `/usr/bin`; a tool recipe installs a package output under `/usr/lib/recipe/profile/bin`.
fn program_runs(console: &mut Console, program: &str) -> Result<(bool, String)> {
    let mut path = None;
    for candidate in [format!("/usr/bin/{program}"), format!("/usr/lib/recipe/profile/bin/{program}")] {
        if run_code(console, &format!("test -x {}", shell_quote(&candidate)), Budget::Command)?.0 == 0 {
            path = Some(candidate);
            break;
        }
    }
    let Some(path) = path else {
        return Ok((false, format!("{program}: no executable in /usr/bin or /usr/lib/recipe/profile/bin\n")));
    };
    let mut printed = String::new();
    for flag in ["--version", "--help"] {
        let (code, output) = run_code(
            console,
            &format!("timeout 20 env QT_QPA_PLATFORM=offscreen {path} {flag} 2>&1"),
            Budget::Command,
        )?;
        if code == 0 && !LOADER_ERRORS.iter().any(|e| output.contains(e)) {
            return Ok((true, output));
        }
        printed.push_str(&format!("{program} {flag}: exit {code}\n{output}\n"));
    }
    Ok((false, printed))
}

/// The booted root's Recipe receipt, sent through the channel's host.
fn guest_receipt(console: &mut Console, channel: &ReleaseChannel, uploads: &Path) -> Result<levitate_recipe::system::Receipt> {
    ok(console, &channel.upload_command(&format!("/{}", levitate_recipe::system::RECEIPT), "system.json"), Budget::Command)?;
    let text = fs::read_to_string(uploads.join("system.json")).context("reading the receipt the guest sent")?;
    levitate_recipe::system::Receipt::parse(Some(&text)).context("the updated system's Recipe receipt")
}

/// Every file the root's receipt lists with a set-user-ID or set-group-ID bit has the recorded
/// mode on disk, and `privilege` (sudo or doas), run by a user who is not root, runs as root.
fn set_id_files(console: &mut Console, receipt: &levitate_recipe::system::Receipt, privilege: &str) -> Result<()> {
    let recorded: BTreeMap<&str, u32> = receipt
        .packages
        .values()
        .flat_map(|p| &p.files)
        .filter(|(_, entry)| matches!(entry.kind.as_str(), "file" | "hardlink") && entry.mode & 0o6000 != 0)
        .map(|(path, entry)| (path.as_str(), entry.mode & 0o7777))
        .collect();
    ensure!(
        recorded.keys().any(|path| path.rsplit('/').next() == Some(privilege)),
        "Recipe's receipt lists no {privilege} with a set-user-ID bit; it lists {:?}",
        recorded.keys()
    );
    let paths: Vec<String> = recorded.keys().map(|path| shell_quote(&format!("/{path}")).to_string()).collect();
    let (_, output) = run_code(console, &format!("stat -c '%a %n' {} 2>&1", paths.join(" ")), Budget::Command)?;
    let wrong: Vec<String> = recorded
        .iter()
        .filter(|(path, mode)| !output.lines().any(|line| line.trim() == format!("{mode:o} /{path}")))
        .map(|(path, mode)| format!("/{path} ({mode:o})"))
        .collect();
    // The ways to become root are named again on their own line.
    let named: Vec<&String> = wrong
        .iter()
        .filter(|file| ["/sudo (", "/su (", "/doas (", "/pkexec ("].iter().any(|name| file.contains(name)))
        .collect();
    ensure!(
        wrong.is_empty(),
        "on the updated system these files lack the mode Recipe's receipt records: {}{}\nstat printed:\n{output}",
        wrong.join(", "),
        if named.is_empty() { String::new() } else { format!("\nAmong them, the ways to become root: {named:?}") }
    );
    // It refuses the user, who has no rule; without the bit, or on a nosuid mount, it says so first.
    let command = format!("su -s /bin/sh nobody -c '{privilege} -n true' 2>&1");
    let (code, output) = run_code(console, &command, Budget::Command)?;
    ensure!(
        code != 126 && code != 127 && !["setuid", "effective uid"].iter().any(|text| output.contains(text)),
        "ran `{command}`; {privilege} did not run as root (exit {code}). It printed:\n{output}"
    );
    Ok(())
}

/// The daily notice job writes `available.json` naming `to`.
fn daily_notice(console: &mut Console, init: InitSystem, env: &str, to: u64) -> Result<()> {
    ok(console, &format!("rm -f {STATE_DIR}/available.json"), Budget::Command)?;
    match init {
        InitSystem::Openrc => {
            // The job does nothing within a day of its last success, so its stamp goes first. It
            // waits a random time of up to one hour: a `sleep` that returns at once stands in for
            // that wait only.
            ok(console, &format!("rm -f {STATE_DIR}/notice.stamp"), Budget::Command)?;
            ok(
                console,
                &format!(
                    "mkdir -p /run/update-scenario-shim && printf '#!/bin/sh\\nexit 0\\n' > /run/update-scenario-shim/sleep && chmod 0755 /run/update-scenario-shim/sleep \
                     && env PATH=/run/update-scenario-shim:$PATH {env} {PERIODIC_NOTICE} 2>&1"
                ),
                Budget::Stage,
            )?;
        }
        InitSystem::Systemd => {
            // The service does not see this shell's environment; the manager's does.
            let names: Vec<&str> = env.split_whitespace().filter_map(|pair| pair.split_once('=').map(|(k, _)| k)).collect();
            ok(console, &format!("systemctl set-environment {env}"), Budget::Command)?;
            let started = run_code(console, &format!("systemctl start {NOTICE_SERVICE} 2>&1"), Budget::Stage);
            ok(console, &format!("systemctl unset-environment {}", names.join(" ")), Budget::Command)?;
            let (code, output) = started?;
            ensure!(code == 0, "ran `systemctl start {NOTICE_SERVICE}`; it exited {code}. It printed:\n{output}");
        }
    }
    let command = format!("cat {STATE_DIR}/available.json");
    let notice = parse_json(&command, &ok(console, &command, Budget::Command)?)
        .context("the daily notice job wrote no available.json")?;
    ensure!(
        notice["available"]["serial"].as_u64() == Some(to),
        "the daily notice job's available.json does not name serial {to}: {notice}"
    );
    Ok(())
}

/// Start `update` and stop it while Recipe puts the new base in place (its journal says
/// `committing` and the staged receipt is still there), as far in as `CUT_AFTER`. The caller then
/// drops the VM, which cuts the power. Returns what was in place and what was not.
fn stop_while_committing(console: &mut Console, update: &str) -> Result<String> {
    let script = format!(
        "J=/usr/lib/recipe/change.json; N=/usr/lib/recipe/system.json.new; \
         setsid sh -c {update} > {CUT_LOG} 2>&1 < /dev/null & pid=$!; hit=0; \
         while kill -0 $pid 2>/dev/null; do \
           if [ -e $N ] && head -c 4096 $J 2>/dev/null | grep -q '\"phase\":\"committing\"'; then \
             sleep {CUT_AFTER}; pkill -STOP -x 'recipe|recupdate'; hit=1; break; fi; \
           sleep 0.02; \
         done; \
         if [ $hit = 1 ] && [ -e $N ] && [ -e $J ]; then echo \"stopped while committing\"; head -c 300 $J; echo; tail -n 3 {CUT_LOG}; \
         else pkill -CONT -x 'recipe|recupdate'; wait $pid; echo \"missed, exit $?\"; tail -n 20 {CUT_LOG}; exit 1; fi",
        update = shell_quote(update),
    );
    ok(console, &script, Budget::Setup).with_context(|| {
        format!("the update was not caught while the new base was put in place; `{update}` ended first")
    })
}

/// `recupdate check` refuses `channel`, which names `serial`, below the installed `installed`.
fn refuses_lower(console: &mut Console, channel: &ReleaseChannel, serial: u64, installed: u64) -> Result<()> {
    ok(console, &channel.guest_setup(), Budget::Command)?;
    let check = format!("env {} recupdate check 2>&1", channel.guest_env());
    let (code, output) = run_code(console, &check, Budget::Stage)?;
    ensure!(
        code != 0 && output.contains("lower than the installed serial"),
        "ran `{check}` against a channel of serial {serial}; it was to refuse it as lower than the installed serial {installed}. Exit {code}; it printed:\n{output}"
    );
    Ok(())
}

/// Install, change, update and check, from one published release.
fn update_from(
    h: &Harness,
    from: &Published,
    to: &ToBase,
    release: &PreparedRelease,
    mode: InstallMode,
    dir: &Path,
) -> Result<String> {
    let variant = &h.variant;
    let os_id = variant.contract.identity.os_id.clone();
    let init = variant.contract.profile.init;
    fs::create_dir_all(dir)?;
    let uploads = dir.join("uploads");
    let (disk, vars) = install_published(h, from, mode, dir)?;
    let mut machine = Machine { h, disk, vars, dir: dir.to_path_buf(), boots: 0 };

    // 2. The person's changes.
    let mut vm = machine.boot()?;
    let serial = booted_serial(vm.console()?)?;
    ensure!(serial == from.serial, "the system installed from {}-{} records serial {serial}", from.os, from.serial);
    let (mut vm_changed, changes) = make_changes(&mut machine, vm, mode)?;
    let mut other;
    vm = {
        let console = vm_changed.console()?;
        let gateway = host_address(console)?;

        // 3. A damaged base is refused and changes nothing. First the control: the same fetch
        // against the undamaged release succeeds, so the refusal below is the damage's alone.
        let good = ReleaseChannel::start(release, &gateway, &uploads, Variation::default())?;
        ok(console, &good.guest_setup(), Budget::Command)?;
        let fetch = format!("env {} recupdate fetch 2>&1", good.guest_env());
        ok(console, &fetch, Budget::Stage).context("the positive control: fetching the undamaged release must succeed")?;
        ok(console, &format!("rm -rf {RECUPDATE_CACHE}/{}", to.serial), Budget::Command)?;
        drop(good);
        let damaged = ReleaseChannel::start(release, &gateway, &uploads, Variation { damaged_base: true, ..Default::default() })?;
        ok(console, &damaged.guest_setup(), Budget::Command)?;
        let before = boot_state(console, mode)?;
        let fetch = format!("env {} recupdate fetch 2>&1", damaged.guest_env());
        let (code, output) = run_code(console, &fetch, Budget::Stage)?;
        // recupdate's fetch names the mismatch: "base.tar.zst has SHA-256 X, the signed manifest says Y".
        ensure!(
            code != 0 && output.contains("base.tar.zst has SHA-256") && output.contains("the signed manifest says"),
            "ran `{fetch}` against a channel whose base.tar.zst has one byte changed; it was to fail naming the SHA-256 mismatch \
             (\"base.tar.zst has SHA-256 ..., the signed manifest says ...\"). Exit {code}; it printed:\n{output}"
        );
        let after = boot_state(console, mode)?;
        ensure!(before == after, "the refused fetch changed the release record or the boot choice:\nbefore:\n{before}\nafter:\n{after}");
        ok(console, &format!("rm -rf {RECUPDATE_CACHE}/{}", to.serial), Budget::Command)?;
        drop(damaged);

        // A channel naming a serial below the installed one is refused by the old code too
        // (serial 1 has nothing below it; the new code is checked after the update).
        if from.serial > 1 {
            let lower = ReleaseChannel::start(release, &gateway, &uploads, Variation { serial: Some(from.serial - 1), ..Default::default() })?;
            refuses_lower(console, &lower, from.serial - 1, from.serial)?;
        }

        // 4. The daily notice, then 5. the update.
        let channel = ReleaseChannel::start(release, &gateway, &uploads, Variation::default())?;
        ok(console, &channel.guest_setup(), Budget::Command)?;
        let env = channel.guest_env();
        daily_notice(console, init, &env, to.serial)?;
        let update = match mode {
            InstallMode::Ab => format!("env {env} recab update --json 2>&1"),
            InstallMode::Mutable => format!("env {env} recupdate apply --json 2>&1"),
        };
        if mode == InstallMode::Mutable && !(from.os == "levitateos" && from.serial == 4) && from.serial != 1 {
            eprintln!("    -> Update {}-{} and cut the power while the new base is put in place", from.os, from.serial);
            let cut = stop_while_committing(console, &update)?;
            // Dropping the VM destroys the domain.
            drop(vm_changed);
            vm_changed = machine.boot().context("the system does not start after the power was cut in the update")?;
            let console = vm_changed.console()?;
            super::guest_shell::network(console)?;
            let (_, state) = run_code(console, "recipe --system installed --json 2>&1 | tail -c 2000", Budget::Stage)?;
            fs::write(dir.join("update-cut.log"), format!("{cut}\n\nafter the restart, recipe --system installed ends with:\n{state}\n"))?;
            ok(console, &channel.guest_setup(), Budget::Command)?;
        }
        let console = vm_changed.console()?;
        eprintln!("    -> Update {}-{} to serial {} ({update})", from.os, from.serial, to.serial);
        let (mut code, mut output) = run_code(console, &update, Budget::Setup)?;
        // The Recipe of the published LevitateOS 1.2 (serial 4) keeps one copy of desktop-libs
        // per group it updates until all are written, which does not fit on this 40 GB disk. A
        // published release cannot be changed: its first run ends after the new base is written
        // and says to run the command again, and that run has the new base's Recipe, which
        // keeps one copy. Only that failure, of that release, gets the second run it asks for.
        let no_space = output.contains("No space left on device") || output.contains("free on /, and");
        if code != 0
            && from.os == "levitateos"
            && from.serial == 4
            && mode == InstallMode::Mutable
            && no_space
            && output.contains("Running the same command again finishes the update")
        {
            fs::write(dir.join("update-first.log"), &output)?;
            eprintln!(
                "    -> {}-{}'s own Recipe ran out of disk space after writing the new base (exit {code}, update-first.log); running the same command again, now with the new Recipe",
                from.os, from.serial
            );
            (code, output) = run_code(console, &update, Budget::Setup)?;
        }
        fs::write(dir.join("update.log"), &output)?;
        ensure!(code == 0, "ran `{update}`; it exited {code}. It printed:\n{output}");
        other = (mode == InstallMode::Ab).then(|| recab_status(console)).transpose()?.map(|s| s["other"].clone());
        vm_changed.shutdown_from_guest("reboot")?;
        drop(vm_changed);
        drop(channel);
        machine.boot()?
    };

    // 6. From 1.0: the new system finishes the update itself when the 1.0
    // Recipe wrote the base alone. EmberOS 1.0's Recipe already installs the
    // release's groups in the same step, so its update is complete at once.
    if from.serial == 1 {
        let console = vm.console()?;
        let gateway = host_address(console)?;
        let channel = ReleaseChannel::start(release, &gateway, &uploads, Variation::default())?;
        ok(console, &channel.guest_setup(), Budget::Command)?;
        let env = channel.guest_env();
        if mode == InstallMode::Ab {
            super::ab_trial::clean_listing(console, "the first start of the new base with the 1.0 groups")?;
        }
        let receipt = guest_receipt(console, &channel, &uploads)?;
        set_id_files(console, &receipt, variant.contract.profile.privilege.as_str())?;
        let state_cmd = "recipe --system release-state --json";
        let state = parse_json(state_cmd, &ok(console, state_cmd, Budget::Command)?)?;
        let needs_finish = state["complete"] == false
            || state["unfinished"].as_array().is_some_and(|names| !names.is_empty());
        if needs_finish {
            daily_notice(console, init, &env, to.serial)?;
            let output = super::finish_update::finish(console, &env, mode, to.serial)?;
            fs::write(dir.join("finish.log"), &output)?;
            other = (mode == InstallMode::Ab).then(|| recab_status(console)).transpose()?.map(|s| s["other"].clone());
            vm.shutdown_from_guest("reboot")?;
            drop(vm);
            drop(channel);
            vm = machine.boot()?;
        } else {
            drop(channel);
        }
    }

    // 7. The updated system.
    let console = vm.console()?;
    let gateway = host_address(console)?;
    let channel = ReleaseChannel::start(release, &gateway, &uploads, Variation::default())?;
    ok(console, &channel.guest_setup(), Budget::Command)?;
    super::finish_update::complete(console, &channel.guest_env(), to.serial)?;
    let serial = booted_serial(console)?;
    ensure!(serial == to.serial, "after the update and a reboot the system records serial {serial}; the update was to serial {}", to.serial);
    let os = ok(console, "cat /usr/lib/os-release", Budget::Command)?;
    ensure!(
        os_release_value(&os, "VERSION_ID").as_deref() == Some(to.version_id.as_str()),
        "the updated system's os-release VERSION_ID is {:?}; the new base's is {}",
        os_release_value(&os, "VERSION_ID"),
        to.version_id
    );
    if let Some(end) = &to.support_end {
        ensure!(
            os_release_value(&os, "SUPPORT_END").as_deref() == Some(end.as_str()),
            "the updated system's os-release SUPPORT_END is {:?}; the new base's is {end}",
            os_release_value(&os, "SUPPORT_END")
        );
    }
    let kernel = ok(console, "uname -r", Budget::Command)?;
    ensure!(
        to.kernels.contains(&kernel),
        "the updated system runs kernel {kernel}; the new base has modules for {:?}, so the update did not boot the new kernel",
        to.kernels
    );
    for (program, sha) in &to.programs {
        let got = ok(console, &format!("sha256sum /{program} | awk '{{print $1}}'"), Budget::Command)?;
        ensure!(&got == sha, "/{program} on the updated system has SHA-256 {got}; the new base's has {sha}");
    }
    let receipt = guest_receipt(console, &channel, &uploads)?;
    let base = receipt
        .packages
        .get(levitate_recipe::system::BASE_PACKAGE)
        .context("the updated system's Recipe receipt has no base package")?;
    for (program, sha) in &to.programs {
        let entry = base.files.get(program.as_str()).with_context(|| {
            let owner = receipt.packages.values().find(|p| p.files.contains_key(program.as_str())).map(|p| p.name.clone());
            format!("Recipe's receipt does not give {program} to the base package (owner: {owner:?})")
        })?;
        ensure!(
            entry.sha256.as_deref() == Some(sha.as_str()),
            "Recipe's receipt records {program} in the base with SHA-256 {:?}; the new base's is {sha}",
            entry.sha256
        );
    }
    set_id_files(console, &receipt, variant.contract.profile.privilege.as_str())?;
    match mode {
        InstallMode::Ab => {
            let other = other.context("no other root was read before the reboot")?;
            let now = recab_status(console)?;
            ensure!(now["booted"] == other, "after recab update and a reboot, root {other} was expected to boot: {now}");
            wait_default(console, &other)?;
            // Fail-before: recab before topic 14 has no startup or new_failures in its status.
            super::ab_trial::clean_listing(console, "the updated root's first start")?;
        }
        InstallMode::Mutable => {
            let entry = format!("{os_id}-{}.conf", to.serial);
            let esp = recpart::policy::ESP_MOUNT;
            let loader = ok(console, &format!("cat {esp}/loader/loader.conf"), Budget::Command)?;
            ensure!(
                loader.lines().any(|l| l.split_whitespace().collect::<Vec<_>>() == ["default", entry.as_str()]),
                "{esp}/loader/loader.conf does not make {entry} the default:\n{loader}"
            );
            let entries = ok(console, &format!("ls -1 {esp}/loader/entries"), Budget::Command)?;
            ensure!(
                entries.lines().any(|l| l.trim() == entry) && entries.lines().any(|l| l.trim().ends_with(".conf") && l.trim() != entry),
                "{esp}/loader/entries must hold {entry} and the entry that booted before it; it holds:\n{entries}"
            );
        }
    }

    // The base-move check ran for this serial at boot.
    let report_path = format!("{STATE_DIR}/after-update.json");
    ok(
        console,
        &format!("(i=0; while [ $i -lt 60 ]; do grep -q '\"serial\": {}' {report_path} 2>/dev/null && exit 0; i=$((i+1)); sleep 2; done; exit 1)", to.serial),
        Budget::Started,
    )
    .with_context(|| format!("{report_path} does not name serial {} two minutes after boot: the recupdate-after-update job did not run", to.serial))?;
    let report = parse_json(&report_path, &ok(console, &format!("cat {report_path}"), Budget::Command)?)?;
    if let Some(error) = report["error"].as_str() {
        bail!("the base-move check (recupdate after-update) could not run on serial {}: {error}", to.serial);
    }
    let checked = ok(console, &format!("cat {STATE_DIR}/checked-serial"), Budget::Command)?;
    expect_checked_serial(&checked, to.serial)?;
    let listed = report["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|e| e["package"].as_str() == Some(changes.package.as_str()));
    // On a fresh update nothing but the person's catalog program may be listed: a release
    // group or a program that loads its libraries from its own folder (Firefox) listed here
    // is a false finding of the check.
    let others: Vec<String> = report["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["package"].as_str() != Some(changes.package.as_str()))
        .map(|e| format!("{} ({})", e["package"].as_str().unwrap_or("?"), e["libraries"]))
        .collect();
    ensure!(
        others.is_empty(),
        "on a fresh update the base-move check lists packages other than the catalog program {}: {}\nafter-update.json: {report}",
        changes.package,
        others.join(", ")
    );
    // `recipe --system installed` shows the recorded findings without running the check.
    let installed_cmd = "recipe --system installed --json";
    let installed = parse_json(installed_cmd, &ok(console, installed_cmd, Budget::Stage)?)?;
    let shown = if installed["booted"].is_object() { &installed["booted"]["broken_libraries"] } else { &installed["broken_libraries"] };
    ensure!(
        shown.as_array().map(Vec::len) == report["entries"].as_array().map(Vec::len),
        "`{installed_cmd}` shows broken_libraries {shown}; after-update.json for serial {} lists {}",
        to.serial,
        report["entries"]
    );
    let list = ok(console, &format!("cat /{}", levitate_recipe::own_programs::LIST), Budget::Command)?;
    super::app_update::own_programs_listed(&list, &installed, mode)?;
    let (runs, output) = program_runs(console, &changes.package)?;
    let program = if runs {
        format!("{} runs", changes.package)
    } else if listed {
        format!("{} needs a library the new base lacks, and the base-move check lists it", changes.package)
    } else {
        bail!(
            "the catalog program {} does not run on the updated system (it ran before the update) and the base-move check does not list it:\n{output}\nafter-update.json: {report}",
            changes.package
        );
    };

    // The person's changes are kept.
    ok(console, &format!("grep -qxF {} /etc/profile", shell_quote(PROFILE_LINE)), Budget::Command)
        .context("the line added to /etc/profile is gone after the update")?;
    if let Some(new) = to.profile.as_ref().filter(|new| mode == InstallMode::Mutable && **new != changes.profile_before) {
        let got = ok(console, "sha256sum /etc/profile.recipe-new | awk '{print $1}'", Budget::Command).context(
            "the new base changed /etc/profile and the person had changed it too, so Recipe keeps theirs and puts the base's beside it as /etc/profile.recipe-new; that file is missing",
        )?;
        ensure!(&got == new, "/etc/profile.recipe-new has SHA-256 {got}; the new base's etc/profile has {new}");
    }
    let home = ok(console, &format!("cat {HOME_FILE}"), Budget::Command)?;
    ensure!(home == changes.home, "{HOME_FILE} reads {home:?} after the update; it was {:?}", changes.home);

    // The receipt the old release wrote is read (`installed` above), and a system change on
    // the updated system writes it again in the current schema: remove the catalog program and
    // install it again (on A/B both go into the other root).
    for verb in ["remove", "install"] {
        let command = format!("recipe --system {verb} {} 2>&1", changes.package);
        let (code, output) = run_code(console, &command, Budget::Stage)?;
        ensure!(code == 0, "`{command}` failed on the updated system (exit {code}):\n{output}");
    }
    let after = parse_json(installed_cmd, &ok(console, installed_cmd, Budget::Stage)?)?;
    ensure!(
        after.to_string().contains(&format!("\"{}\"", changes.package)),
        "`{installed_cmd}` does not list {} after it was installed again: {after}",
        changes.package
    );
    if mode == InstallMode::Mutable {
        let schema = ok(console, "sed -n 's/^{\"schema_version\":\\([0-9]*\\).*/\\1/p' /usr/lib/recipe/system.json", Budget::Command)?;
        ensure!(
            schema == RECEIPT_SCHEMA,
            "after a system change on the updated system /usr/lib/recipe/system.json is schema {schema:?}; this release writes schema {RECEIPT_SCHEMA}"
        );
    }

    // The init system reports nothing failed.
    match init {
        InitSystem::Openrc => {
            let failed = crate::guest::failed_services(console, variant)?;
            ensure!(failed.is_empty(), "OpenRC reports services that did not start on the updated system:\n{failed}");
        }
        InitSystem::Systemd => {
            let (_, state) = run_code(console, "systemctl is-system-running --wait 2>&1", Budget::Started)?;
            if state.trim() != "running" {
                let failed = run_code(console, "systemctl --failed --no-legend 2>&1", Budget::Command)?.1;
                bail!("systemd reports the updated system {}; failed units:\n{failed}", state.trim());
            }
        }
    }
    let login = if variant.contract.profile.has_desktop() {
        crate::guest::run_evidence(
            console,
            variant,
            &Evidence::named("login"),
            &[("SCENARIO_LOGIN_CONSOLE", "7"), ("SCENARIO_TEXT_CONSOLE", "1")],
        )?
    } else {
        ok(console, "systemctl is-active getty@tty1", Budget::Command)?;
        "headless text login (serial root login, getty@tty1 running)".to_owned()
    };

    // A lower serial is refused; nothing newer is found.
    let lower = ReleaseChannel::start(release, &gateway, &uploads, Variation { serial: Some(to.serial - 1), ..Default::default() })?;
    refuses_lower(console, &lower, to.serial - 1, to.serial)?;
    drop(lower);
    ok(console, &channel.guest_setup(), Budget::Command)?;
    let check = format!("env {} recupdate check --json", channel.guest_env());
    let report = parse_json(&check, &ok(console, &check, Budget::Stage)?)?;
    ensure!(report["available"].is_null(), "ran `{check}` on the updated system; it reports a newer release: {report}");
    vm.shutdown_from_guest("poweroff")?;
    drop(channel);
    let from_workaround = if from.os == "emberos" && from.serial == 1 {
        "; installed 1.0 with the empty-GSettings-schemas workaround (a minimal schema file)"
    } else {
        ""
    };
    Ok(format!(
        "{}-{} ({}) {mode}: {program}; serial {} ({}) booted kernel {kernel} with the new base's own tools owned by the base; damaged base and lower serial refused; changes kept; {login}{from_workaround}",
        from.os, from.serial, from.version, to.serial, to.version
    ))
}

pub(super) fn run(h: &Harness, to_iso: &Path, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let mode = h.install_mode;
    let os_id = variant.contract.identity.os_id.clone();
    let release_dir = to_iso.parent().context("the release ISO has no folder")?;
    let release = PreparedRelease::read(release_dir).with_context(|| {
        format!("reading the release build {}; `cargo xtask build release {}` writes it", release_dir.display(), variant.id)
    })?;
    let froms = from_serials(h, &os_id, release.serial)?;
    let to = ToBase::read(&release, release_dir, &run_dir.join("to-base"), variant.contract.profile.has_desktop())?;
    let mut done = Vec::new();
    for serial in froms {
        let from = release_cache::fetch(&variant.repo_root, &os_id, serial, Want { install: true, base: false })?;
        let evidence = update_from(h, &from, &to, &release, mode, &run_dir.join(format!("from-{serial}")))
            .with_context(|| format!("updating {os_id}-{serial} to serial {} ({mode})", to.serial))?;
        done.push(evidence);
    }
    Ok(done.join(" | "))
}
