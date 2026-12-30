//! other-root: the recab contract on an installed A/B system
//! (`tools/recab/REQUIREMENTS.md`), over the install run's disk and UEFI
//! variables (a disposable overlay, kept for all boots of the run):
//!
//! 1. Root A boots as the default: it is locked (no write at `/`, below `/usr`
//!    or in its own `/etc`), and root B is unlocked at `/run/recab/other`.
//!    `/etc` takes a write: it is the settings overlay both roots share, so the
//!    file lands in `/var/lib/recab/etc/upper` and in neither root. Every later
//!    boot checks the same. `recab update` with `recipe` missing from `PATH`
//!    refuses before it starts any program (REQ-7) and changes nothing; a
//!    set `RECAB_RECIPE_BIN` does not stand in for it. A file is written into
//!    B and `recab boot-other` picks B for the next boot only.
//! 2. Root B boots: the file is there, B is locked and A unlocked, and
//!    `recab-started` makes B the boot default. `recab merge` makes A a copy
//!    of B, and `recab compare --read-all` finds them equal.
//!    B lists cleanly (topic 14's clean-listing check), and the trial option
//!    `rd.emergency=reboot` is on A's entries only.
//! 3. A is then made unable to start (its init removed). Plain `recab
//!    boot-other` refuses (exit 21): its init does not resolve. `recab
//!    boot-other --unchecked` picks it once. That boot stops in the installed
//!    initramfs, before any init, and restarts by itself because A's entry
//!    carries the trial option: no one cuts the power.
//! 4. The next boot starts B again, the root that last finished starting,
//!    with no one-time pick left.
//! 5. RAB-11: B's own entries (the default's) are removed, so nothing can
//!    boot by default, and B's startup counts as not finished (`recab
//!    started --timeout 0`). recab does not restart: it prints the repair
//!    message on the console and leaves A's entries plain.
//!
//! Removing the init is the one way to keep a root from starting that is the
//! same on systemd and OpenRC.

use anyhow::{bail, ensure, Context, Result};
use recab::Slot;
use recqemu::{shell_quote, Guest, Outcome};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use super::machine_state::{BOOTED, SETTINGS_FILE, UPPER};
use super::{overlay_install, Harness, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::wait_installed_boot;

/// The file written into the other root.
const PROBE: &str = "etc/other-root-probe";

/// `recab status --json`, the fields this scenario reads.
#[derive(Debug, Deserialize)]
struct Status {
    booted: Slot,
    other: Slot,
    other_mount: Option<String>,
    /// The other root has its boot entry (false while a copy is unfinished).
    other_bootable: bool,
    boot_default: Option<Slot>,
    next_boot_once: Option<Slot>,
}

/// The run's disk and UEFI variables, booted again and again.
struct Machine<'a> {
    h: &'a Harness,
    flavour: distro_contract::profile::Flavour,
    disk: PathBuf,
    vars: PathBuf,
    run_dir: &'a Path,
    boots: usize,
}

/// A booted root with root logged in on the serial console.
struct Booted {
    vm: session::Vm,
}

impl Machine<'_> {
    fn spawn(&mut self) -> Result<session::Vm> {
        self.boots += 1;
        let log = self
            .run_dir
            .join(format!("boot-{:02}.serial.log", self.boots));
        session::spawn(VmSpec {
            disk: Some(&self.disk),
            flavour: self.flavour,
            vars: Vars::Existing(&self.vars),
            serial_log: Some(&log),
            ..VmSpec::new(&self.h.variant, ScenarioId::OtherRoot)
        })
    }

    /// Boot to the login prompt and log in as root.
    fn boot(&mut self) -> Result<Booted> {
        let variant = &self.h.variant;
        let mut vm = self.spawn()?;
        wait_installed_boot(vm.console()?, variant)?;
        crate::qemu::login(vm.console()?, "root", crate::expect::root_password(variant))?;
        Ok(Booted { vm })
    }

    /// Boot a trial of a root that cannot start: the installed initramfs
    /// stops at the missing init, the login prompt never comes, and the
    /// machine restarts by itself (the trial option on the entry).
    ///
    /// Fail-before: recab before topic 14 wrote no `rd.emergency=reboot`, so
    /// the initramfs waited at its shell and the domain never ended.
    fn boot_without_init(&mut self) -> Result<()> {
        let mut vm = self.spawn()?;
        let log = self.log();
        let stopped = format!(
            "{} in the root filesystem does not resolve to an executable",
            recinit::live::SWITCH_ROOT_INIT
        );
        super::ab_trial::expect_self_reboot(&mut vm, &log, &self.h.variant, &stopped)
            .context("the root without an init was expected to stop in the initramfs and restart by itself")
    }

    /// The serial transcript of the latest boot.
    fn log(&self) -> PathBuf {
        self.run_dir.join(format!("boot-{:02}.serial.log", self.boots))
    }
}

impl Booted {
    fn run(&mut self, command: &str, budget: Budget) -> Result<String> {
        match self.vm.console()?.exec(command, budget.get())? {
            Outcome::Exited {
                code: 0, output, ..
            } => Ok(output.trim().to_owned()),
            outcome => bail!("'{command}' {}:\n{}", outcome.describe(), outcome.output()),
        }
    }

    fn sh(&mut self, command: &str) -> Result<String> {
        self.run(command, Budget::Command)
    }

    /// A command's exit code and output, whatever the code.
    fn code(&mut self, command: &str) -> Result<(i32, String)> {
        match self.vm.console()?.exec(command, Budget::Command.get())? {
            Outcome::Exited { code, output, .. } => Ok((code, output)),
            outcome => bail!("'{command}' {}:\n{}", outcome.describe(), outcome.output()),
        }
    }

    fn status(&mut self) -> Result<Status> {
        let out = self.sh("recab --json status")?;
        let text = out
            .find('{')
            .map(|i| &out[i..])
            .context("recab status printed no JSON")?;
        serde_json::from_str(text).with_context(|| format!("parsing recab status: {out}"))
    }

    /// The booted root is `booted`, locked, with the settings on `/var`; the
    /// other root is unlocked and mounted read-write at recab's mount point.
    fn expect_locked(&mut self, booted: Slot) -> Result<Status> {
        let status = self.status()?;
        ensure!(
            status.booted == booted && status.other == booted.other(),
            "expected root {booted} booted: {status:?}"
        );
        ensure!(
            status.other_mount.as_deref() == Some(recab::OTHER_MOUNT),
            "the other root is not mounted at {}: {status:?}",
            recab::OTHER_MOUNT
        );
        self.sh("findmnt -n -o OPTIONS / | tr ',' '\\n' | grep -qx ro")
            .context("the booted root is not mounted read-only")?;
        self.sh(r#"[ "$(blockdev --getro "$(findmnt -n -o SOURCE /)")" = 1 ]"#)
            .context("the booted root's device is not read-only")?;
        self.expect_root_refuses_writes()?;
        self.expect_settings_on_var()?;
        self.sh(&format!(
            "findmnt -n -o OPTIONS {} | tr ',' '\\n' | grep -qx rw",
            recab::OTHER_MOUNT
        ))
        .context("the other root is not mounted read-write")?;
        Ok(status)
    }

    /// The booted root takes no write: not at `/`, not below `/usr`, and not in
    /// its own `/etc`, which the settings overlay hides and recab's bind of the
    /// bare root shows.
    fn expect_root_refuses_writes(&mut self) -> Result<()> {
        for dir in ["/".to_owned(), "/usr/".to_owned(), format!("{BOOTED}/"), format!("{BOOTED}/etc/")] {
            let file = format!("{dir}.other-root-refused");
            let (code, output) = self.code(&format!("LC_ALL=C touch {file} 2>&1"))?;
            ensure!(
                code != 0,
                "the booted root took a write: {file} was made"
            );
            // Any other error (a missing folder) would prove nothing about the lock.
            ensure!(
                output.contains("Read-only file system"),
                "writing {file} in the booted root failed, but not because the root is read-only:\n{output}"
            );
        }
        Ok(())
    }

    /// `/etc` is the computer's settings, an overlay shared by both roots: a
    /// file written there lands in the upper on `/var` and in neither root.
    fn expect_settings_on_var(&mut self) -> Result<()> {
        const NAME: &str = ".other-root-setting";
        let other = recab::OTHER_MOUNT;
        let state = self.sh(&format!("head -n 1 {SETTINGS_FILE}"))?;
        ensure!(
            state == "shared",
            "{SETTINGS_FILE} says '{state}', 'shared' was expected: /etc does not use the stored settings"
        );
        let upper = self.sh(&format!("findmnt -n -o SOURCE -T {UPPER}"))?;
        let var = self.sh("findmnt -n -o SOURCE /var")?;
        ensure!(
            upper == var,
            "the settings' folder {UPPER} is on {upper}, not on the shared /var ({var})"
        );
        self.sh(&format!("printf setting > /etc/{NAME}"))
            .context("/etc, the computer's settings, took no write")?;
        self.sh(&format!("test \"$(cat {UPPER}/{NAME})\" = setting"))
            .with_context(|| format!("a file written to /etc is not in {UPPER}"))?;
        self.sh(&format!("test ! -e {BOOTED}/etc/{NAME} && test ! -e {other}/etc/{NAME}"))
            .context("a file written to /etc is in a root's own /etc")?;
        self.sh(&format!("rm -f /etc/{NAME} && test ! -e {UPPER}/{NAME}"))
            .with_context(|| format!("a file removed from /etc stayed in {UPPER}"))?;
        Ok(())
    }

    /// The roots' state and the ESP's boot entries, to compare before and
    /// after a run that must change nothing.
    fn unchanged_state(&mut self) -> Result<String> {
        self.sh(&format!(
            "recab --json status && sha256sum {esp}/loader/entries/*.conf",
            esp = recpart::policy::ESP_MOUNT
        ))
    }

    /// update-missing-program: `recab update` with a `PATH` that holds
    /// `recupdate` but no `recipe` refuses (exit 21) before it starts any
    /// program, prints no step line and changes nothing. `RECAB_RECIPE_BIN`
    /// is set to show recab ignores it, and the channel URL points nowhere so
    /// no recab can download anything. Before REQ-7, recab started recupdate
    /// first ("Step 1 of 5") and failed at its fetch.
    fn expect_update_refuses_missing_program(&mut self) -> Result<()> {
        let before = self.unchanged_state()?;
        let dir = "/run/other-root-no-recipe";
        self.sh(&format!(
            "rm -rf {dir} && mkdir {dir} && ln -s /usr/bin/recupdate {dir}/recupdate"
        ))
        .context("making a PATH folder that holds only recupdate")?;
        let command = format!(
            "env RECAB_RECIPE_BIN=/bin/true RECUPDATE_CHANNEL_URL=http://127.0.0.1:9/ PATH={dir} {} update 2>&1",
            recab::RECAB_BIN
        );
        let outcome = self.vm.console()?.exec(&command, Budget::Command.get())?;
        let Outcome::Exited { code, output, .. } = &outcome else {
            bail!("'{command}' {}:\n{}", outcome.describe(), outcome.output());
        };
        ensure!(
            *code == 21,
            "recab update without recipe on PATH must refuse with exit 21, got {code}:\n{output}"
        );
        ensure!(
            output.contains("recab update needs 'recipe' on PATH"),
            "recab update did not name the missing recipe:\n{output}"
        );
        ensure!(
            !output.contains("Step "),
            "recab update started a step before it found every program it runs:\n{output}"
        );
        self.sh(&format!("rm -rf {dir}"))?;
        let after = self.unchanged_state()?;
        ensure!(
            before == after,
            "the refused recab update changed the roots or boot entries:\nbefore:\n{before}\nafter:\n{after}"
        );
        Ok(())
    }

    /// Wait for `recab-started` to make `slot` the boot default.
    fn expect_default(&mut self, slot: Slot) -> Result<()> {
        // recab prints pretty JSON, so the colon is followed by a space.
        let wanted = format!("\"boot_default\": *\"{slot}\"");
        // The loop runs in a subshell so its `exit` ends only the subshell; a bare
        // `exit` would log out the guest's interactive login shell.
        self.run(
            &format!(
                "(i=0; while [ $i -lt 100 ]; do recab --json status | grep -Eq {} && exit 0; i=$((i+1)); sleep 2; done; exit 1)",
                shell_quote(&wanted)
            ),
            Budget::Started,
        )
        .with_context(|| format!("root {slot} did not become the boot default after it started"))?;
        Ok(())
    }

    fn reboot(mut self) -> Result<()> {
        self.vm.shutdown_from_guest("reboot")
    }

    fn poweroff(mut self) -> Result<()> {
        self.vm.shutdown_from_guest("poweroff")
    }
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let (disk, vars) = overlay_install(install, run_dir)?;
    let mut machine = Machine {
        h,
        flavour: install.flavour,
        disk,
        vars,
        run_dir,
        boots: 0,
    };
    let os_id = h.variant.contract.identity.os_id.clone();
    let other = recab::OTHER_MOUNT;
    let probe = format!(
        "written into the other root by other-root ({})",
        h.variant.id
    );

    // 1. Root A, the default after installation.
    let mut sys = machine.boot()?;
    let status = sys.expect_locked(Slot::A)?;
    ensure!(
        status.boot_default == Some(Slot::A)
            && status.next_boot_once.is_none()
            && status.other_bootable,
        "after installation root A must be the default with nothing picked and B bootable: {status:?}"
    );
    sys.expect_update_refuses_missing_program()?;
    sys.sh(&format!(
        "printf '%s' {} > {other}/{PROBE} && sync",
        shell_quote(&probe)
    ))
    .context("writing into the unlocked other root")?;
    sys.sh("recab boot-other")?;
    let status = sys.status()?;
    ensure!(
        status.next_boot_once == Some(Slot::B) && status.boot_default == Some(Slot::A),
        "boot-other must pick B once and leave A the default: {status:?}"
    );
    sys.reboot()?;

    // 2. Root B, picked once: locked, carrying the change, then the default.
    let mut sys = machine.boot()?;
    sys.expect_locked(Slot::B)?;
    sys.sh(&format!(
        "test \"$(cat /{PROBE})\" = {}",
        shell_quote(&probe)
    ))
    .context("the file written into the other root is not in the booted root")?;
    sys.sh(&format!("test ! -e {other}/{PROBE}"))
        .context("root A, now the other root, already has the file")?;
    sys.expect_default(Slot::B)?;
    super::ab_trial::clean_listing(sys.vm.console()?, "the trial of root B")?;
    sys.run("recab merge", Budget::Stage)?;
    // Every file is read: a plain compare takes what the copy wrote from its own record.
    let compared = sys.run("recab --json compare --read-all", Budget::Stage)?;
    // recab prints pretty JSON, so parse it rather than match its spacing.
    let parsed = serde_json::from_str::<serde_json::Value>(&compared);
    let equal = parsed.as_ref().is_ok_and(|value| {
        value["differences"].as_array().is_some_and(Vec::is_empty)
            && value["more"].as_u64() == Some(0)
    });
    let parse_note = match &parsed {
        Ok(_) => String::new(),
        Err(error) => format!(" (compare output is not JSON: {error})"),
    };
    ensure!(
        equal,
        "after recab merge the roots still differ{parse_note}:\n{compared}"
    );
    sys.sh(&format!(
        "test \"$(cat {other}/{PROBE})\" = {}",
        shell_quote(&probe)
    ))
    .context("recab merge did not bring the file into root A")?;
    ensure!(
        sys.status()?.other_bootable,
        "after recab merge root A has no boot entry"
    );
    super::ab_trial::expect_entries_follow(sys.vm.console()?, &os_id, Some(Slot::B), "after root B became the default and recab merge")?;

    // 3. Root A made unable to start, picked once.
    sys.sh(&format!(
        "rm -f {other}{init} && test ! -e {other}{init} && sync",
        init = recinit::live::SWITCH_ROOT_INIT
    ))
    .context("removing the other root's init")?;
    // Fail-before: recab before topic 14 picked a root whose init is gone.
    let (code, output) = sys.code("recab boot-other 2>&1")?;
    ensure!(
        code == 21 && output.contains("its init does not resolve"),
        "recab boot-other must refuse (exit 21) a root whose init does not resolve; it exited {code}:\n{output}"
    );
    ensure!(
        sys.status()?.next_boot_once.is_none(),
        "the refused recab boot-other picked a root"
    );
    sys.sh("recab boot-other --unchecked")?;
    let status = sys.status()?;
    ensure!(
        status.next_boot_once == Some(Slot::A) && status.boot_default == Some(Slot::B),
        "boot-other --unchecked must pick A once and leave B the default: {status:?}"
    );
    super::ab_trial::fail_text_on_serial(sys.vm.console()?, &os_id, Slot::A)?;
    sys.reboot()?;
    machine.boot_without_init()?;

    // 4. The next boot starts B, the root that last finished starting.
    let mut sys = machine.boot()?;
    let status = sys.expect_locked(Slot::B)?;
    ensure!(
        status.boot_default == Some(Slot::B) && status.next_boot_once.is_none(),
        "after the failed boot of A, B must be the default with nothing picked: {status:?}"
    );

    // 5. RAB-11: no reboot without a working default.
    sys.sh(&format!(
        "rm -f {} {} && sync",
        super::ab_trial::entry_path(&recab::entry_name(&os_id, Slot::B)),
        super::ab_trial::entry_path(&recab::shipped_entry_name(&os_id, Slot::B)),
    ))
    .context("removing the default root's entries")?;
    ensure!(
        sys.status()?.boot_default.is_none(),
        "with root B's entries gone, recab still names a boot default"
    );
    // Fail-before: recab before RAB-11 restarted here (the booted root was
    // not the default), and printed no repair message.
    super::ab_trial::started_stays_for_repair(sys.vm.console()?, "with the default root's entries removed")?;
    super::ab_trial::expect_trial(sys.vm.console()?, &os_id, Slot::A, false, "with no bootable default")?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: recab update without recipe on PATH refused before starting anything; a change written into the unlocked other root booted with boot-other, the booted root was locked and became the default once started, listing cleanly; copy made the roots equal and only the other root's entries carried the trial option; boot-other refused a root whose init does not resolve, --unchecked picked it, and it restarted by itself into the previous root; with the default's entries removed, a startup that did not finish stayed for repair",
        machine.boots
    ))
}
