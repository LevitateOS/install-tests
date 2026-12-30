//! machine-state-1.0 (docs/production-readiness-designs/01-per-machine-state.md,
//! "Verification", and D8): an installed 1.0 A/B system gets per-machine
//! settings through one update with its own 1.0 tools.
//!
//! Inputs: the newest local release build, the candidate, whose serial must
//! be above 1, and the published 1.0, which the scenario downloads (once, into
//! `.artifacts/releases-cache/`, checked against the production keys) and
//! installs A/B from its own ISO into `from-1.0/` of the run, as
//! `super::uefi::install_published` does. That is always a desktop install:
//! the release medium carries the default software set, whose `network` group
//! has the nmcli of step 1.
//!
//! ```sh
//! cargo xtask test machine-state-1.0 levitate --flavour desktop --mode ab
//! ```
//!
//! With `--install-run <an A/B desktop install of the published 1.0>` it boots
//! that install through an overlay instead, after checking it as
//! release-1.0-cache-workaround does.
//!
//! 1. Fail-before, on the published 1.0: `/etc` is read-only, and a password
//!    change (`chpasswd`) and `nmcli connection add` both fail for it.
//! 2. The candidate is served from the host as late-update-from-1.0 serves
//!    its release (signed with a throwaway key the guest alone trusts). The
//!    1.0 tools update to it: the release file and the parts are copied from
//!    the host into `/var/cache/recupdate/<serial>`, `recupdate fetch-parts
//!    --from` unpacks the parts into `/var/cache/recipe-parts`, and
//!    `RECIPE_CACHE_DIR=… recab update` runs all five steps (the 1.0 Recipe
//!    has no mirror, so a pin upstream has dropped since 1.0 cannot stop it).
//! 3. The new root boots: it records the candidate's serial, its
//!    `/usr/bin/recab` (and `/usr/bin/recab-gui`, when the base has it) is the
//!    candidate base's (`recab --version` is in the evidence), the settings
//!    are `shared`, and the retired policy files the 1.0 recab wrote are still
//!    in this first root's own `/etc` (the 1.0 recab made it).
//! 4. machine-state runs on it. In its boot of the other root (written by the
//!    new recab's `recab merge`), the retired policy files are gone from that
//!    root's own `/etc`. The `/etc` comparison of machine-state leaves the
//!    retired files out, since the first root still has them.
//! 5. The second step of an update from 1.0 (`super::finish_update`): the
//!    candidate's own `recab update` updates the groups the 1.0 Recipe left,
//!    and the root it wrote boots complete, with its set-user-ID files.

use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

use super::machine_state::{self, BOOTED, Machine, Settings, Sys, require_mode, retired_paths, retired_present};
use super::machine_state_update::{BaseTar, Channel, ServedRelease, build_files, part_names, read_build};
use super::release_1_0::{PARTS_CACHE, booted_serial, require_published_1_0};
use super::uefi::install_published;
use super::{Harness, InstallMode, InstallRun, ScenarioId, Skipped};
use crate::budget::Budget;
use crate::release_cache::{self, Want};

/// Where `recupdate fetch` keeps a release, one folder per serial.
const RECUPDATE_CACHE: &str = "/var/cache/recupdate";

/// How a program says that it could not write: the kernel's own error.
const READ_ONLY: &str = "read-only file system";
/// What shadow-utils' chpasswd says instead when it cannot take its lock in
/// `/etc`: it does not give the reason.
const NO_LOCK: &str = "cannot lock /etc/passwd";

/// The fail-before: `command` must fail and print one of `says`.
fn refused(sys: &mut Sys, what: &str, command: &str, says: &[&str]) -> Result<()> {
    let (code, output) = sys.code(command, Budget::Command)?;
    let printed = output.to_ascii_lowercase();
    if code == 0 || !says.iter().any(|text| printed.contains(text)) {
        bail!(
            "fail-before: ran `{command}` ({what}) on the published 1.0. Expected: a failure that says '{}'. Got: exit {code}. It printed:\n{output}",
            says.join("' or '")
        );
    }
    Ok(())
}

/// `install` is the run `--install-run` names; without it the scenario
/// installs the published 1.0 itself.
pub(super) fn run(h: &Harness, install: Option<&InstallRun>, iso: &Path, run_dir: &Path) -> Result<String> {
    let scenario = ScenarioId::MachineState10;
    let variant = &h.variant;
    match install {
        Some(install) => {
            require_mode(install, InstallMode::Ab, scenario)?;
            require_published_1_0(variant, install)?;
        }
        None if h.install_mode != InstallMode::Ab => {
            return Err(Skipped(format!(
                "{scenario} updates an A/B install of the published 1.0 (pass --mode {})",
                InstallMode::Ab
            ))
            .into());
        }
        None => {}
    }
    let (dir, manifest) = read_build(h, iso)?;
    let serial = manifest["serial"]
        .as_u64()
        .with_context(|| format!("{}/release.json has no serial", dir.display()))?;
    if serial <= 1 {
        return Err(Skipped(format!(
            "the newest release build ({}) is serial {serial}, not above the published 1.0 (serial 1); raise release_serial in distro/variants/{}/distro.toml and build the release",
            dir.display(),
            variant.id
        ))
        .into());
    }
    let files = build_files(&dir, &manifest)?;
    let parts = part_names(&manifest);
    eprintln!("    -> Read recab and its app from the candidate's base");
    let base = BaseTar::open(&dir.join("base.tar.zst"), run_dir.join("candidate-base.tar"))?;
    let recab_sha = base.sha256("usr/bin/recab")?.with_context(|| {
        format!("the candidate's base ({}) carries no usr/bin/recab, so an update cannot bring the new recab (D8)", dir.display())
    })?;
    let gui_sha = base.sha256("usr/bin/recab-gui")?;
    base.remove()?;
    let release = ServedRelease { manifest, files };

    let mut machine = match install {
        Some(install) => Machine::new(h, install, scenario, run_dir)?,
        None => {
            let os_id = &variant.contract.identity.os_id;
            let from = release_cache::fetch(&variant.repo_root, os_id, 1, Want { install: true, base: false })
                .with_context(|| format!("downloading the published 1.0 ({os_id}-1), which this scenario installs"))?;
            let made = install_published(h, scenario, &from, InstallMode::Ab, &run_dir.join("from-1.0"))
                .with_context(|| format!("installing the published 1.0 ({os_id}-1) from its ISO"))?;
            Machine::on_disk(h, scenario, made.flavour, made.disk, made.vars, run_dir)
        }
    };
    let init = machine.init();
    let mut sys = machine.boot()?;
    ensure!(
        booted_serial(sys.console()?)? == 1,
        "the booted system is not the published 1.0 (serial 1) it was installed from"
    );
    let first = sys.booted()?;

    // 1. Fail-before.
    refused(&mut sys, "a write into /etc", "touch /etc/machine-state-probe 2>&1", &[READ_ONLY])?;
    let root_line = format!("root:{}", machine.root_password);
    refused(
        &mut sys,
        "a password change",
        &format!("printf '%s\\n' {} | chpasswd 2>&1", recqemu::shell_quote(&root_line)),
        &[READ_ONLY, NO_LOCK],
    )?;
    sys.sh("command -v nmcli")
        .context("the published 1.0 install has no nmcli, which its default set's network group installs")?;
    refused(
        &mut sys,
        "saving a NetworkManager connection",
        "nmcli connection add type ethernet ifname ms-none con-name ms-probe autoconnect no 2>&1",
        &[READ_ONLY],
    )?;

    // 2. The update, with the 1.0 tools.
    let channel = Channel::start_for(&release, &mut sys)?;
    let env = channel.env();
    let folder = format!("{RECUPDATE_CACHE}/{serial}");
    let fetch = |name: &str| {
        format!(
            "f={folder}/{name}; u={}{name}; if command -v curl >/dev/null 2>&1; then curl -fsS -o \"$f\" \"$u\"; else wget -q -O \"$f\" \"$u\"; fi",
            channel.base
        )
    };
    sys.sh(&format!("mkdir -p {folder}"))?;
    for name in ["release.json", "release.json.sig"] {
        sys.ok(&fetch(name), Budget::Command)
            .with_context(|| format!("copying {name} from the host into {folder}"))?;
    }
    if !parts.is_empty() {
        for part in &parts {
            sys.ok(&fetch(&format!("{part}.tar.zst")), Budget::Stage)
                .with_context(|| format!("copying {part}.tar.zst from the host into {folder}"))?;
        }
        sys.ok(
            &format!(
                "env {env} RECUPDATE_RELEASE_FILE={folder}/release.json RECUPDATE_RECIPE_CACHE_DIR={PARTS_CACHE} recupdate fetch-parts --from {folder} 2>&1"
            ),
            Budget::Setup,
        )?;
    }
    let update = format!("env {env} RECIPE_CACHE_DIR={PARTS_CACHE} recab update 2>&1");
    let done = sys.ok(&update, Budget::Setup)?;
    ensure!(
        done.contains("Step 5 of 5"),
        "ran `{update}` with the 1.0 recab; it exited 0 without reaching step 5 of 5. It printed:\n{done}"
    );
    sys.sh(&format!("rm -rf {PARTS_CACHE}"))?;
    let picked = sys.status()?;
    ensure!(
        picked["next_boot_once"].as_str() == Some(&first.other().to_string()),
        "after the 1.0 recab update root {} is not picked for the next boot: {picked}",
        first.other()
    );
    sys.reboot()?;
    drop(channel);

    // 3. The new root.
    let mut sys = machine.boot()?;
    sys.expect_booted(first.other(), "after the update")?;
    // Fail-before: recab before topic 14 has no startup or new_failures in its status.
    super::ab_trial::clean_listing(sys.console()?, "the updated root's first start")?;
    let booted = booted_serial(sys.console()?)?;
    ensure!(booted == serial, "the updated root records serial {booted}; the candidate is serial {serial}");
    let have = sys.sh("sha256sum /usr/bin/recab | cut -d' ' -f1")?;
    ensure!(
        have == recab_sha,
        "/usr/bin/recab in the updated root is not the candidate base's (sha256 {have}, the base's {recab_sha}): the 1.0 Recipe did not replace the 1.0 recab"
    );
    if let Some(gui_sha) = &gui_sha {
        let have = sys.sh("sha256sum /usr/bin/recab-gui | cut -d' ' -f1")?;
        ensure!(
            &have == gui_sha,
            "/usr/bin/recab-gui in the updated root is not the candidate base's (sha256 {have}, the base's {gui_sha})"
        );
    }
    let version = sys.sh("recab --version 2>&1 | head -n 1")?;
    sys.expect_settings("shared", "on the first updated root")?;
    let present = retired_present(&mut sys, &format!("{BOOTED}/etc"), init)?;
    ensure!(
        !present.is_empty(),
        "the root the 1.0 recab updated holds none of the retired policy files the 1.0 recab writes ({}); this run cannot show that the next copy removes them",
        retired_paths(init).join(", ")
    );

    // 4. machine-state, with the retired files checked in the copy's boot.
    let settings = Settings::new(variant);
    let mut on_other = |sys: &mut Sys| -> Result<()> {
        let left = retired_present(sys, &format!("{BOOTED}/etc"), init)?;
        ensure!(
            left.is_empty(),
            "the root the new recab copied into still holds retired policy: {}",
            left.join(", ")
        );
        Ok(())
    };
    // The 1.0 tools left no record of a copy, so recab cannot tell which root
    // made which difference: the first copy asks one question, `root`.
    super::uefi::wait_default(sys.console()?)?;
    let (code, output) = sys.code("recab merge 2>&1", Budget::Stage)?;
    ensure!(
        code == 21 && output.contains("--take"),
        "after the 1.0 update, `recab merge` must refuse with exit 21 and ask about `root` for want of a record; it exited {code}:\n{output}"
    );
    let booted = sys.booted()?;
    sys.ok(&format!("recab merge --take {booted} root 2>&1"), Budget::Stage)?;
    let (mut sys, evidence) = machine_state::body(&mut machine, sys, &settings, &mut on_other, retired_paths(init))?;

    // 5. The groups the 1.0 Recipe left.
    let channel = Channel::start_for(&release, &mut sys)?;
    super::finish_update::finish(sys.console()?, &channel.env(), InstallMode::Ab, serial)?;
    let other = sys.booted()?.other();
    sys.reboot()?;
    drop(channel);
    let mut sys = machine.boot()?;
    sys.expect_booted(other, "after the second step of the update")?;
    let channel = Channel::start_for(&release, &mut sys)?;
    super::finish_update::complete(sys.console()?, &channel.env(), serial)?;
    drop(channel);
    sys.poweroff()?;

    Ok(format!(
        "{}; {} boots, /var clean at each: on the published 1.0 a password change and nmcli connection add failed read-only; the 1.0 tools updated to serial {serial}, whose root holds the candidate's recab ({version}){} and shared settings, with the 1.0 retired policy still present ({}); machine-state on it: {evidence}; the copy's root had no retired policy; a second recab update completed the release",
        match install {
            Some(install) => format!("the published 1.0 of install run {}", install.run.run_id),
            None => "the published 1.0, installed A/B from its own ISO".to_owned(),
        },
        machine.boots,
        if gui_sha.is_some() { " and recab-gui" } else { "" },
        present.join(", ")
    ))
}
