//! ab-held-back (docs/production-readiness-designs/14-ab-rollback-robustness.md,
//! "Verification", RAB-05 and RAB-06): a root that finishes starting with a
//! service failing that did not fail on the default root is not made the
//! default. The other root is open all the same.
//!
//! On the install run's disk (a disposable overlay, kept for every boot):
//!
//! 1. Root A boots as the default and lists cleanly; its start is the
//!    baseline (`/var/lib/recab/last-good.json`, slot A).
//! 2. A service that always fails is added to root B (a systemd unit wanted
//!    by multi-user.target, or an OpenRC service in the default runlevel,
//!    through the init backend's `svc_add_failing`). `recab boot-other`,
//!    restart: B finishes starting, `startup` is `held_back`, `new_failures`
//!    names the service and A stays the boot default.
//! 3. While held back, `recipe --system install jq` puts jq into root A, the
//!    boot default, without a question.
//! 4. Restart: A starts, the default, with jq.
//! 5. A service that runs `recab keep` while startup runs (and saves
//!    `started.json` and `last-good.json` right after it) is added to B.
//!    `recab boot-other`, restart: keep made B the default during startup
//!    without writing the baseline (`kept`, verdict `starting`, the baseline
//!    still A's); once startup ended, B is the default, and the baseline is
//!    B's of this boot. `recab merge` keeps jq in root A.

use anyhow::{Context, Result, ensure};
use distro_contract::profile::InitSystem;
use std::path::Path;

use super::ab_trial::{LAST_GOOD, STARTED_FILE, clean_listing, put_file, settled_startup, slot, status};
use super::machine_state::{Machine, Sys, require_mode};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::guest;

/// The service that always fails.
const FAILING: &str = "ab-held-back-fails";
/// The service that runs `recab keep` during startup.
const KEEPER: &str = "ab-held-back-keep";
/// What the keeper saves.
const KEEP_OUT: &str = "/run/ab-keep.out";
const KEEP_STARTED: &str = "/run/ab-keep-started.json";
const KEEP_LAST_GOOD: &str = "/run/ab-keep-last-good.json";
/// jq, installed for everyone.
const JQ: &str = "/usr/lib/recipe/profile/bin/jq";

/// What the keeper runs: wait for recab-started to begin, keep, save the
/// state, then stay in startup a while longer.
fn keeper_commands() -> String {
    format!(
        "sleep 5; {bin} keep > {KEEP_OUT} 2>&1; cp {STARTED_FILE} {KEEP_STARTED}; cp {LAST_GOOD} {KEEP_LAST_GOOD}; sleep 20",
        bin = recab::RECAB_BIN
    )
}

/// Add the keeper to the root at `root`, enabled in the normal boot.
fn add_keeper(sys: &mut Sys, init: InitSystem, root: &str) -> Result<()> {
    match init {
        InitSystem::Systemd => {
            let unit = format!(
                "[Unit]\nDescription=ab-held-back: recab keep while startup runs\nAfter=recab-started.service\n\n[Service]\nType=oneshot\nExecStart=/bin/sh -c \"{}\"\n\n[Install]\nWantedBy=multi-user.target\n",
                keeper_commands()
            );
            put_file(sys.console()?, &format!("{root}/etc/systemd/system/{KEEPER}.service"), &unit, 0o644)?;
            sys.sh(&format!(
                "mkdir -p {root}/etc/systemd/system/multi-user.target.wants && ln -sf /etc/systemd/system/{KEEPER}.service {root}/etc/systemd/system/multi-user.target.wants/{KEEPER}.service && sync"
            ))?;
        }
        InitSystem::Openrc => {
            let script = format!(
                "#!/sbin/openrc-run\ndescription=\"ab-held-back: recab keep while startup runs\"\n\ndepend() {{\n\tafter recab-started\n}}\n\nstart() {{\n\t{}\n\treturn 0\n}}\n",
                keeper_commands().replace("; ", "\n\t")
            );
            put_file(sys.console()?, &format!("{root}/etc/init.d/{KEEPER}"), &script, 0o755)?;
            sys.sh(&format!(
                "mkdir -p {root}/etc/runlevels/default && ln -sf /etc/init.d/{KEEPER} {root}/etc/runlevels/default/{KEEPER} && sync"
            ))?;
        }
    }
    Ok(())
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::AbHeldBack)?;
    let mut machine = Machine::new(h, install, ScenarioId::AbHeldBack, run_dir)?;
    let init = machine.init();
    let mount = recab::OTHER_MOUNT;

    // 1. The default root and its baseline.
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();
    clean_listing(sys.console()?, &format!("root {first}, the default"))?;
    let baseline = sys.json(&format!("cat {LAST_GOOD}"))
        .context("the default root's start wrote no baseline")?;
    ensure!(slot(&baseline["slot"]) == Some(first), "the baseline is not root {first}'s start: {baseline}");

    // 2. A trial with a service that fails nowhere else.
    guest::install_lib(sys.console()?, &h.variant)?;
    let added = guest::backend(sys.console()?, &h.variant, &format!("svc_add_failing {mount} {FAILING} && sync"), Budget::Command)?;
    ensure!(added.success(), "adding the failing service {FAILING} to root {other} failed: {}", added.output().trim());
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(other, "after recab boot-other")?;
    let now = settled_startup(sys.console()?)?;
    // Fail-before: recab before topic 14 made every root that finished
    // starting the default (and its status has no startup field).
    ensure!(
        now["startup"].as_str() == Some("held_back"),
        "root {other} finished starting with {FAILING} failing, which did not fail on root {first}; startup must be held_back: {now}"
    );
    ensure!(
        now["new_failures"].as_array().is_some_and(|f| f.iter().any(|v| v.as_str().is_some_and(|s| s.contains(FAILING)))),
        "the held-back start does not name {FAILING} in new_failures: {}",
        now["new_failures"]
    );
    ensure!(slot(&now["boot_default"]) == Some(first), "the held-back root {other} changed the boot default: {now}");

    // 3. The other root is open.
    super::guest_shell::network(sys.console()?)?;
    sys.ok("recipe --system install jq 2>&1", Budget::Stage)
        .context("installing jq into the other root while the booted one is held back")?;
    let now = status(sys.console()?)?;
    ensure!(slot(&now["boot_default"]) == Some(first), "the install changed the boot default: {now}");
    sys.reboot()?;

    // 4. The next start goes back.
    let mut sys = machine.boot()?;
    sys.expect_booted(first, "the start after the held-back trial")?;
    let now = settled_startup(sys.console()?)?;
    ensure!(slot(&now["boot_default"]) == Some(first), "root {first} is not the default after the held-back trial: {now}");
    sys.sh(&format!("test -e {JQ}")).with_context(|| format!("root {first} does not have the jq installed during the trial"))?;

    // 5. recab keep while startup runs.
    add_keeper(&mut sys, init, mount)?;
    // The other root lacks jq: that is the one warning.
    sys.sh("recab boot-other --older 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_booted(other, "the second trial")?;
    let now = settled_startup(sys.console()?)?;
    let boot_id = sys.boot_id()?;
    let kept = sys.probe(&format!("cat {KEEP_OUT}"))?;
    // Fail-before: recab before topic 14 has no keep command.
    ensure!(
        kept.contains(&format!("Root {other} is now the boot default")),
        "recab keep during startup did not make root {other} the default; it printed:\n{kept}"
    );
    let during = sys.json(&format!("cat {KEEP_STARTED}"))?;
    ensure!(
        during["kept"] == true && during["verdict"] == "starting",
        "right after recab keep during startup, {STARTED_FILE} must say kept and starting: {during}"
    );
    let base_then = sys.json(&format!("cat {KEEP_LAST_GOOD}"))?;
    ensure!(
        slot(&base_then["slot"]) == Some(first) && base_then["boot_id"].as_str() != Some(boot_id.as_str()),
        "recab keep wrote the baseline while startup still ran: {base_then}"
    );
    ensure!(
        slot(&now["boot_default"]) == Some(other) && matches!(now["startup"].as_str(), Some("default" | "made_default")),
        "after recab keep and the end of startup root {other} must be the default: {now}"
    );
    let base_now = sys.json(&format!("cat {LAST_GOOD}"))?;
    ensure!(
        slot(&base_now["slot"]) == Some(other) && base_now["boot_id"].as_str() == Some(boot_id.as_str()),
        "once startup ended the baseline must be root {other}'s start of this boot: {base_now}"
    );
    // The copy installs jq again from its recipe, which downloads it.
    super::guest_shell::network(sys.console()?)?;
    sys.ok("recab merge 2>&1", Budget::Stage)
        .context("recab merge after recab keep")?;
    sys.sh(&format!("test -e {mount}{JQ}")).with_context(|| format!("recab merge lost root {first}'s jq"))?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: root {other} with {FAILING} failing was held back (A stayed the default); jq went into root {first} meanwhile; the next start went back to root {first} with jq; recab keep during startup made root {other} the default, and the baseline was written only when startup ended",
        machine.boots
    ))
}
