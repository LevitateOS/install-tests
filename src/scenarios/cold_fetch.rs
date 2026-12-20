//! cold-fetch: the published release medium installs with every package part taken from the
//! real public servers. `install` serves the parts from this machine under a throwaway key, so
//! a broken public URL (a part missing, a wrong hash, an address that moved) would be found
//! first by a user; this scenario finds it after `release publish`.
//!
//! Passed for 1.2 serial 3 on 2026-12-17 (after the harness fix `c34964cb`).
//!
//! ```sh
//! cargo xtask test cold-fetch levitate --mode ab
//! cargo xtask test cold-fetch ember --mode mutable
//! ```
//!
//! 1. The distro's public channel (`channels/<os>/stable.json` of `LevitateOS/releases`, its
//!    signature checked against `distro/keys/release`) names the newest published release.
//!    When the repository has no channel for the distro, the scenario fails here, before any
//!    disk or VM, saying that nothing is published.
//! 2. That release's ISO is downloaded and checked against its signed manifest. Every package
//!    part the manifest lists is asked for over https (one byte): a part that answers anything
//!    but 200 or 206 fails the scenario with its URL and the HTTP status.
//! 3. The ISO boots as release media do (`boot_published_live`) and is installed through
//!    `super::install::install` with no local channel: no throwaway key, no `RECUPDATE_*`
//!    variable, no `--parts-from`. Before the install the live session must have no
//!    `RECUPDATE_*` variable and no part present (`recupdate fetch-parts --list`), so the
//!    software step fetches every part. `recupdate fetch-parts` reads the signed manifest from
//!    the public address with the keys the medium ships and verifies each part against it; a
//!    part that is missing or has a wrong hash stops recsetup, and the scenario's error
//!    carries recsetup's reason and every part with its public URL.
//! 4. On the target: Recipe's receipt names every recipe of the medium's own default software
//!    set (`/usr/lib/recsetup/default-set/list`, the groups of that release: for EmberOS
//!    network, firewall, manuals, filesystems and the web console, no desktop).
//! 5. The installed disk boots once, logs in on the serial console, has the same receipt
//!    entries and the init system reports nothing failed.
//!
//! What proves that nothing came from this host: the scenario starts no server and no
//! channel; the install command has no override; the live session has none; the parts are
//! absent before the software step; and the only manifest a fetch accepts is the one at the
//! public address, signed with a key of the medium's own folder.

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::{Flavour, InitSystem};
use recpart::InstallMode;
use recqemu::shell_quote;
use std::path::Path;
use std::process::Command;

use super::guest_shell::{ok, run as run_code};
use super::{Harness, ScenarioId, boot_published_live};
use crate::budget::Budget;
use crate::expect;
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::{login, wait_installed_boot};
use crate::release_cache::{self, Published, Want};

/// The package parts a published release lists, as `(name, url)`.
fn public_parts(release: &Published) -> Result<Vec<(String, String)>> {
    let parts = release.manifest["parts"]
        .as_array()
        .filter(|parts| !parts.is_empty())
        .with_context(|| format!("the manifest of {}-{} lists no package part", release.os, release.serial))?;
    parts
        .iter()
        .map(|part| {
            let name = part["name"].as_str().context("a part of the manifest has no name")?;
            let url = part["url"].as_str().with_context(|| format!("the part {name} has no url"))?;
            Ok((name.to_owned(), url.to_owned()))
        })
        .collect()
}

/// Asks the public server for one byte of every part: the URL and HTTP status of a part that
/// is not there.
fn check_part_urls(parts: &[(String, String)]) -> Result<()> {
    for (name, url) in parts {
        ensure!(url.starts_with("https://"), "the part {name} is published at {url}, which is not an https address");
        eprintln!("    -> Ask for {url}");
        let output = Command::new("curl")
            .args(["-sSL", "--retry", "3", "--connect-timeout", "30", "-r", "0-0", "-o", "/dev/null", "-w", "%{http_code}"])
            .arg(url)
            .output()
            .context("running curl (the host needs it to check the public parts)")?;
        let status = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        ensure!(
            status == "200" || status == "206",
            "the package part {name} at {url} answered HTTP status {status}{}; a release installs only when every part it lists can be fetched",
            if output.status.success() { String::new() } else { format!(" (curl: {})", String::from_utf8_lossy(&output.stderr).trim()) }
        );
    }
    Ok(())
}

/// Every recipe of `names` is in the receipt at `receipt` (a path on whichever system the
/// command runs on).
fn receipt_command(receipt: &str, names: &[String]) -> String {
    let checks: Vec<String> = names
        .iter()
        .map(|name| format!("grep -q {} {} || echo missing:{name}", shell_quote(&format!("\"{name}\"")), shell_quote(receipt)))
        .collect();
    format!("test -f {} && {{ {}; }}", shell_quote(receipt), checks.join("; "))
}

pub(super) fn run(h: &Harness, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let mode = h.install_mode;
    let repo = &variant.repo_root;
    let os_id = variant.contract.identity.os_id.clone();

    // 1. The published release, before any disk or VM.
    let serial = release_cache::published_serial(repo, &os_id)?.with_context(|| {
        format!(
            "{os_id} has no published release: https://raw.githubusercontent.com/{}/main/channels/{os_id}/stable.json does not exist (HTTP 404). cold-fetch checks what `cargo xtask release publish {}` published; publish a release first",
            release_cache::RELEASES_REPO,
            variant.id
        )
    })?;
    let published = release_cache::fetch(repo, &os_id, serial, Want::default())?;
    let parts = public_parts(&published)?;

    // 2. The ISO and every part on the public server.
    check_part_urls(&parts)?;
    release_cache::fetch_iso(&published)?;
    let iso = published.iso()?;

    // 3. Install it with nothing local.
    let disk = run_dir.join(super::INSTALL_DISK_FILENAME);
    let vars = run_dir.join(super::INSTALL_OVMF_VARS_FILENAME);
    recqemu::create_disk(
        &disk,
        match mode {
            InstallMode::Ab => "96G",
            InstallMode::Mutable => "40G",
        },
    )?;
    eprintln!("    -> Install {os_id}-{serial} ({}) from its published ISO, {mode}, parts from the public servers", published.version);
    let mut live = boot_published_live(h, ScenarioId::ColdFetch, &iso, Some((&disk, &vars)))?;
    let list = live.remote.run(
        "reading the medium's own default software set",
        &format!("cat {}/list", install_tools::DEFAULT_SET_DIR),
        Budget::Command.get(),
    )?;
    let default_set: Vec<String> = list.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect();
    ensure!(
        !default_set.is_empty(),
        "the published medium of {os_id}-{serial} carries no default software set ({}/list); cold-fetch installs the release's default groups",
        install_tools::DEFAULT_SET_DIR
    );
    let system = super::install::TestSystem {
        mode,
        root_password: expect::root_password(variant),
        flavour: Flavour::Desktop,
        release_dir: None,
        before_setup: None,
    };
    let listed = parts.iter().map(|(name, url)| format!("  {name}: {url}")).collect::<Vec<_>>().join("\n");
    let (target, _) = super::install::install(&mut live.remote, variant, &system).with_context(|| {
        format!("installing {os_id}-{serial} with its package parts from the public servers; the release lists these parts:\n{listed}")
    })?;

    // 4. The receipts on the target.
    let receipt = format!("{target}/{}", levitate_recipe::system::RECEIPT);
    let missing = live.remote.run("reading Recipe's receipt on the target", &receipt_command(&receipt, &default_set), Budget::Command.get())?;
    ensure!(missing.trim().is_empty(), "Recipe's receipt on the target lacks default recipes of the medium: {}", missing.trim());
    live.remote.run("flushing installed filesystem writes", "sync", Budget::Stage.get())?;
    live.remote.run("unmounting the install target", &format!("umount -R {}", shell_quote(&target)), Budget::Unmount.get())?;
    live.vm.shutdown_from_guest("poweroff")?;
    drop(live);

    // 5. One boot of the installed disk.
    let log = run_dir.join("boot.serial.log");
    let mut vm = session::spawn(VmSpec {
        disk: Some(&disk),
        flavour: Flavour::Desktop,
        vars: Vars::Existing(&vars),
        serial_log: Some(&log),
        ..VmSpec::new(variant, ScenarioId::ColdFetch)
    })?;
    wait_installed_boot(vm.console()?, variant)?;
    login(vm.console()?, "root", expect::root_password(variant))?;
    let console = vm.console()?;
    let missing = ok(console, &receipt_command(&format!("/{}", levitate_recipe::system::RECEIPT), &default_set), Budget::Command)?;
    ensure!(missing.trim().is_empty(), "the booted system's Recipe receipt lacks default recipes: {}", missing.trim());
    match variant.contract.profile.init {
        InitSystem::Openrc => {
            // rc-status --crashed exits 1 when it lists none, 0 when it lists some.
            let (code, crashed) = run_code(console, "rc-status --crashed 2>&1", Budget::Command)?;
            ensure!(
                code == 1 && crashed.trim().is_empty(),
                "OpenRC reports crashed services on the installed system (rc-status exited {code}):\n{crashed}"
            );
        }
        InitSystem::Systemd => {
            let (_, state) = run_code(console, "systemctl is-system-running --wait 2>&1", Budget::Started)?;
            if state.trim() != "running" {
                let failed = run_code(console, "systemctl --failed --no-legend 2>&1", Budget::Command)?.1;
                bail!("systemd reports the installed system {}; failed units:\n{failed}", state.trim());
            }
        }
    }
    vm.shutdown_from_guest("poweroff")?;
    Ok(format!(
        "{os_id}-{serial} ({}) {mode}: installed from its published ISO with its {} package parts fetched from the public servers (no channel, key or environment override; every part answered, the caches were empty before the fetch); receipts of {} and one boot with nothing failed",
        published.version,
        parts.len(),
        default_set.join(", ")
    ))
}
