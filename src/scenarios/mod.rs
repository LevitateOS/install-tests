//! The scenarios: each consumes existing artifacts and checks one capability
//! the same way on every variant. Their names, inputs and order are
//! `distro_contract::ScenarioId`; what each expects of a variant is
//! `crate::expect`; what runs in the guest is `crate::guest` and
//! `test-scripts/`. Every run leaves a `distro_contract::runs` record in its
//! own run directory; the newest finished record of a scenario is its status.

mod ab_bad_boot_files;
mod ab_changes;
mod ab_held_back;
mod ab_lock;
mod ab_trial;
mod ab_unhealthy_other;
mod agent_look;
mod agent_mark;
mod app_update;
mod busybox_reproducible;
mod cold_fetch;
mod container;
mod group_mirror_fallback;
mod guest_session;
mod guest_shell;
mod install;
mod install_guards;
mod interrupted_change;
mod late_update;
mod machine_state;
mod machine_state_1_0;
mod machine_state_update;
mod mcp;
mod mutable_update;
mod other_root;
mod other_root_guard;
mod recmcp_agent;
mod recmcp_events;
mod recmcp_limits;
mod recmcp_morning;
mod recmcp_one_root;
mod release_1_0;
mod release_media;
mod settings_fallback;
mod desktop_session;
mod encrypted;
mod finish_update;
mod settings_mutable;
mod suspend_lock;
mod update;
mod update_bridge;
mod uefi;
mod boot_other_no_efivars;
mod esp_checks;
mod esp_private;
mod firewall;
mod firewall_agent;
mod firewall_net;
mod firewall_update;
mod firmware_entry_prepopulated;
mod loader_refresh;
mod shared_esp_foreign_fallback;
use crate::boot_injection::{BootInjection, SSH_AUTHORIZED_KEY};
use crate::budget::Budget;
use crate::expect::{self, Evidence};
use crate::guest;
use crate::preflight::require_preflight;
use crate::private_sources::private_files;
use crate::qemu::session::{self, Ssh, Vars, VmSpec};
use crate::release_cache;
use crate::qemu::{Console, wait_installed_boot, wait_live_boot};
use anyhow::{Context, Result, bail, ensure};
use colored::Colorize;
use distro_builder::install_ux::{LAUNCHER, PROBE_PREFIX, SMOKE_ENV, SPLIT, SPLIT_SMOKE_OK};
use distro_contract::runs::{self, InstallDriver, Run, RunManifest, RunRef, RunStatus};
use distro_contract::{Missing, ProductId, Variant, profile::Flavour};
use recqemu::Guest;
use recshuttle::{Login, Remote};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub use distro_contract::ScenarioId;
pub use recpart::InstallMode;

/// The install run's disk and UEFI variable store, in its run directory.
pub(super) const INSTALL_DISK_FILENAME: &str = "disk.qcow2";
pub(super) const INSTALL_OVMF_VARS_FILENAME: &str = "ovmf-vars.fd";
/// What [`install_identity`] said when the install ended, in its run directory.
const INSTALL_IDENTITY_FILENAME: &str = "install-identity";
/// In the directory of a passing run, naming a newer run with the same mode, flavour and driver
/// that failed: retention may remove that run's record first, and the pass must not count again.
const SUPERSEDED_FILENAME: &str = "failed-since";
/// The harness's own sources: a change to any of them reruns cached results, except a scenario
/// source only another scenario runs (`crate::private_sources`). The scripts are all shared:
/// what each scenario runs is chosen by name at run time.
const HARNESS_SOURCES: &[&str] = &[
    "testing/install-tests/Cargo.toml",
    "testing/install-tests/src",
    "testing/install-tests/test-scripts",
    "tools/recqemu/src",
    "tools/recshuttle/src",
    // The real stories `install --driver ui` replays.
    "tools/tui/apps/install/disk-plan/package.json",
    "tools/tui/apps/install/base-system/package.json",
    "tools/tui/apps/install/system-setup/package.json",
    "tools/tui/apps/install/boot-setup/package.json",
];

/// The latest successful install run of one mode: its disk and UEFI
/// variables, which the installed-system scenarios boot through overlays and
/// never change.
#[derive(Debug, Clone)]
pub struct InstallRun {
    pub run: RunRef,
    pub mode: InstallMode,
    pub flavour: Flavour,
    /// How it was installed: the tools, or the install screen (which made the user `scenario`).
    pub driver: InstallDriver,
    pub disk_path: PathBuf,
    pub ovmf_vars_path: PathBuf,
}

/// A release ISO and the run that built it.
pub(crate) struct ReleaseIso {
    product: ProductId,
    pub(crate) iso: PathBuf,
    run: RunRef,
}

/// The AcornOCI container product run and its archive.
pub(crate) struct ContainerRun {
    pub(crate) tar: PathBuf,
    run: RunRef,
}

/// A scenario's inputs (`ScenarioId::input`), resolved to what exists on disk.
struct Inputs {
    iso: Option<ReleaseIso>,
    /// The install run it boots; `None` also for a scenario that makes its own.
    install: Option<InstallRun>,
    /// The container product run the container scenario checks.
    container: Option<ContainerRun>,
    flavour: Flavour,
    /// `--from-release`, which decides what `update` and `agent-mark` install.
    from_release: Option<u64>,
    /// Without `--from-release`, `update` also updates from the release the public channel
    /// names, which changes without this checkout changing.
    channel_serial: Option<u64>,
    /// `--driver`, which decides how `install` installs.
    driver: InstallDriver,
    /// The run's own extra injection lines.
    injection: Vec<String>,
}

impl Inputs {
    fn resolve(
        repo: &Path,
        distro_id: &str,
        scenario: ScenarioId,
        options: &RunOptions,
    ) -> Result<Self> {
        let input = scenario.input_for(options.flavour);
        // agent-mark installs a named published release itself, as a desktop system.
        let published = scenario == ScenarioId::AgentMark && options.from_release.is_some();
        let iso = input
            .iso
            .map(|product| {
                resolve_release_selected(repo, distro_id, product, options.release_run.as_deref())
            })
            .transpose()?;
        let flavour = iso
            .as_ref()
            .map(|r| r.product.flavour())
            .unwrap_or(if published { Flavour::Desktop } else { options.flavour });
        // A scenario that installs the published 1.0 itself takes one only when it is named.
        let takes_install = (input.install_run && !published)
            || (scenario.installs_published_1_0() && options.install_run.is_some());
        let container = (scenario == ScenarioId::Container)
            .then(|| resolve_container(repo, distro_id))
            .transpose()?;
        let channel_serial = (matches!(scenario, ScenarioId::Update | ScenarioId::FirewallUpdate) && options.from_release.is_none())
            .then(|| {
                let os_id = load_variant(repo, distro_id)?.contract.identity.os_id;
                release_cache::channel_serial(repo, &os_id)
                    .with_context(|| format!("reading the public channel of {os_id}; --from-release {os_id}-<serial> updates from one published release without it"))
            })
            .transpose()?;
        Ok(Self {
            flavour,
            from_release: options.from_release,
            channel_serial,
            driver: options.driver,
            injection: options.injection.clone(),
            iso,
            install: takes_install
                .then(|| resolve_install_selected(repo, distro_id, options, scenario.needs_ui_driver()))
                .transpose()?,
            container,
        })
    }

    fn iso(&self, scenario: ScenarioId) -> Result<&Path> {
        self.iso
            .as_ref()
            .map(|release| release.iso.as_path())
            .with_context(|| format!("the registry gives {scenario} no ISO input"))
    }

    fn install(&self, scenario: ScenarioId) -> Result<&InstallRun> {
        self.install
            .as_ref()
            .with_context(|| format!("the registry gives {scenario} no install-run input"))
    }

    fn container(&self, scenario: ScenarioId) -> Result<&ContainerRun> {
        self.container
            .as_ref()
            .with_context(|| format!("the registry gives {scenario} no container input"))
    }

    /// The runs these inputs come from, for the run record.
    fn refs(&self) -> Vec<RunRef> {
        self.iso
            .iter()
            .map(|release| release.run.clone())
            .chain(self.install.iter().map(|install| install.run.clone()))
            .chain(self.container.iter().map(|container| container.run.clone()))
            .collect()
    }
}

/// The newest successful container product run and its archive.
fn resolve_container(repo: &Path, distro_id: &str) -> Result<ContainerRun> {
    let (dir, manifest) = runs::latest_success(&runs::release_dir(repo, distro_id, ProductId::Container))?
        .ok_or_else(|| Missing::Container { distro: distro_id.to_string() })?;
    let tar = dir.join("acornoci.oci.tar");
    ensure!(
        tar.is_file(),
        "the container run {} has no acornoci.oci.tar; rebuild the container product",
        dir.display()
    );
    Ok(ContainerRun {
        tar,
        run: manifest.reference(),
    })
}

/// The variant `distro_id` of the checkout at `repo`, loaded once for the run.
fn load_variant(repo: &Path, distro_id: &str) -> Result<Variant> {
    Ok(distro_contract::load(repo, distro_id)?)
}

/// The newest finished run of `scenario`, whatever its mode, flavour and driver: its record, or
/// why it cannot be read. `status` shows it; [`reusable_run`] decides what need not run again.
fn latest_result(
    variant: &Variant,
    scenario: ScenarioId,
) -> Result<Option<Result<RunManifest, String>>> {
    let dir = runs::scenario_dir(&variant.repo_root, &variant.id, scenario);
    Ok(runs::list(&dir)?
        .into_iter()
        .map(|run| run.manifest)
        .find(|manifest| !matches!(manifest, Ok(m) if m.status == RunStatus::Building)))
}

/// Whether `run` ran `scenario` with this mode and these inputs' flavour and driver.
fn same_combination(run: &RunManifest, scenario: ScenarioId, inputs: &Inputs, mode: InstallMode) -> bool {
    run.install_mode.as_deref() == Some(mode.to_string().as_str())
        && run.flavour == Some(inputs.flavour)
        && (scenario != ScenarioId::Install
            || match run.driver {
                Some(driver) => driver == inputs.driver,
                // Records from before the field are the tools'. An install that failed early
                // did not record its driver until 2026-12: it counts against both.
                None => run.status == RunStatus::Failed || inputs.driver == InstallDriver::Tools,
            })
}

/// The run directory of the newest finished run of `scenario` with this mode, flavour and
/// driver, when it passed for the same inputs and nothing it left for other scenarios changed.
/// `None` runs the scenario again: a newer failure wins over an older pass, and so does a record
/// that cannot be read, since it may be one.
fn reusable_run(
    h: &Harness,
    scenario: ScenarioId,
    inputs: &Inputs,
    fingerprint: &str,
) -> Result<Option<PathBuf>> {
    let variant = &h.variant;
    let dir = runs::scenario_dir(&variant.repo_root, &variant.id, scenario);
    for run in runs::list(&dir)? {
        let Ok(last) = run.manifest else { return Ok(None) };
        if last.status == RunStatus::Building || !same_combination(&last, scenario, inputs, h.install_mode) {
            continue;
        }
        if last.status != RunStatus::Success
            || last.fingerprint.as_deref() != Some(fingerprint)
            || run.dir.join(SUPERSEDED_FILENAME).exists()
        {
            return Ok(None);
        }
        if scenario == ScenarioId::Install {
            // The scenarios after it boot its disk: the disk must be there as the install left
            // it, and be the one they take.
            let left = fs::read_to_string(run.dir.join(INSTALL_IDENTITY_FILENAME)).ok();
            if left.is_none() || left != install_identity(&run.dir).ok() {
                eprintln!("{} passed before, but its disk is gone or changed.", scenario.title());
                return Ok(None);
            }
            let options = RunOptions { install_run: None, ..h.selection.clone() };
            let taken = resolve_install_selected(&variant.repo_root, &variant.id, &options, false);
            if !taken.is_ok_and(|install| install.run.run_id == last.run_id) {
                return Ok(None);
            }
        }
        return Ok(Some(run.dir));
    }
    Ok(None)
}

/// Mark the older passes with the combination of `failed`, a run that is about to be recorded
/// as failed ([`SUPERSEDED_FILENAME`]).
fn supersede_passes(h: &Harness, scenario: ScenarioId, inputs: &Inputs, failed: &Run) -> Result<()> {
    let dir = runs::scenario_dir(&h.variant.repo_root, &h.variant.id, scenario);
    for run in runs::list(&dir)? {
        let passed = run.manifest.is_ok_and(|m| {
            m.status == RunStatus::Success && same_combination(&m, scenario, inputs, h.install_mode)
        });
        if passed && run.dir != failed.dir {
            let mark = run.dir.join(SUPERSEDED_FILENAME);
            fs::write(&mark, &failed.manifest.run_id).with_context(|| format!("writing '{}'", mark.display()))?;
        }
    }
    Ok(())
}

/// The disk and the UEFI variables in an install run's directory. Scenarios boot the disk
/// through overlays, so it never changes after the install.
fn install_identity(run_dir: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let disk = run_dir.join(INSTALL_DISK_FILENAME);
    let m = fs::metadata(&disk).with_context(|| format!("reading '{}'", disk.display()))?;
    Ok(format!(
        "install-disk:{}:{}:{}:{}:{};install-firmware:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        artifact_digest(&run_dir.join(INSTALL_OVMF_VARS_FILENAME))?
    ))
}

/// How `run` runs the scenarios.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Rerun scenarios that already passed for the same inputs.
    pub force: bool,
    /// Extra `KEY=VALUE` lines for every live boot's injection.
    pub injection: Vec<String>,
    /// The private key the guests trust (its `.pub` is injected); default:
    /// the checkout's guest key, created on first use.
    pub login_key: Option<PathBuf>,
    /// The layout `install` installs, and the install run the installed-system
    /// scenarios boot (other-root needs A/B).
    pub install_mode: InstallMode,
    pub flavour: Flavour,
    pub release_run: Option<PathBuf>,
    pub install_run: Option<PathBuf>,
    /// The published release `update` updates from (its serial); default: serial 1 and the
    /// serial the public channel names. `agent-mark` installs it instead of booting an install run.
    pub from_release: Option<u64>,
    /// How `install` installs: the tools over SSH, or the install screen's apps (`ui`).
    pub driver: InstallDriver,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            force: false,
            injection: vec![],
            login_key: None,
            install_mode: Default::default(),
            flavour: Flavour::Base,
            release_run: None,
            install_run: None,
            from_release: None,
            driver: InstallDriver::Tools,
        }
    }
}

/// What became of one scenario.
#[derive(Debug)]
pub enum Outcome {
    /// It ran and passed: what it proved, and its run directory.
    Passed { evidence: String, run: PathBuf },
    /// A passing run for the same inputs exists: its directory.
    Cached { run: PathBuf },
    /// It ran and failed, or could not start. The error holds a [`FailedRun`] when it ran.
    Failed(anyhow::Error),
    /// An input it needs does not exist.
    Missing(Missing),
    /// It did not run because a scenario it consumes failed in this run, or
    /// because the host lacks what it needs ([`NotRunHere`]). Never a pass.
    NotRun(String),
    /// It does not apply to its input (login on a system without reclogin):
    /// why. Not a pass and not a failure; no run is recorded.
    Skipped(String),
}

/// The error a scenario returns when it does not apply to its input: why.
/// `run` turns it into [`Outcome::Skipped`].
#[derive(Debug, Clone)]
pub struct Skipped(pub String);

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Skipped {}

/// The error a scenario returns when the host lacks something a person must
/// bring (recmcp-agent without its key): what. `run` turns it into
/// [`Outcome::NotRun`], which fails the call and the gate; no run is recorded.
#[derive(Debug, Clone)]
pub struct NotRunHere(pub String);

impl std::fmt::Display for NotRunHere {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotRunHere {}

/// In the error of a scenario that ran and failed: the run it left.
#[derive(Debug, Clone)]
pub struct FailedRun {
    what: String,
    pub dir: PathBuf,
}

impl std::fmt::Display for FailedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.what)
    }
}

/// The login screen's program: the login scenario runs only where it exists.
const RECLOGIND: &str = "/usr/bin/reclogind";

/// What every scenario of one run shares: the variant, loaded once, the
/// guest login, the extra injection and the install mode.
pub(crate) struct Harness {
    pub variant: Variant,
    pub login: Option<Login>,
    pub injection: Vec<String>,
    pub install_mode: InstallMode,
    pub selection: RunOptions,
}

impl Harness {
    pub(crate) fn new(
        repo: &Path,
        distro_id: &str,
        options: &RunOptions,
        boots: bool,
    ) -> Result<Self> {
        let variant = load_variant(repo, distro_id)?;
        let login = if boots {
            let key = match &options.login_key {
                Some(key) => key.clone(),
                None => ensure_login_key(repo)?,
            };
            Some(Login {
                key,
                user: "root".to_string(),
            })
        } else {
            None
        };
        Ok(Self {
            variant,
            login,
            injection: options.injection.clone(),
            install_mode: options.install_mode,
            selection: options.clone(),
        })
    }

    fn login(&self) -> Result<&Login> {
        self.login
            .as_ref()
            .context("this run boots no VM, so it resolved no login key")
    }

    /// The guest behind a forwarded SSH port.
    pub(crate) fn remote(&self, port: u16) -> Result<Remote> {
        Ok(Remote::new(port, self.login()?.clone()))
    }

    /// The injection a live boot gets: the login key, `extra`, then the run's own lines.
    pub(crate) fn live_injection(&self, extra: &[String]) -> Result<BootInjection> {
        let mut lines = vec![format!(
            "{SSH_AUTHORIZED_KEY}={}",
            recshuttle::public_key(&self.login()?.key)?
        )];
        lines.extend(extra.iter().cloned());
        lines.extend(self.injection.iter().cloned());
        BootInjection::new(&lines)
    }
}

/// The checkout's guest login key (`runs::ssh_key`), created on first use.
pub fn ensure_login_key(repo: &Path) -> Result<PathBuf> {
    let key = runs::ssh_key(repo);
    recshuttle::ensure_key(&key)?;
    Ok(key)
}

/// Run `scenarios` for a distro of the checkout at `repo`, every one of
/// them, each on its own against the artifacts that exist; a failure does
/// not stop the rest, but a scenario that consumes the install run is not
/// run after the install scenario failed in the same call. Progress goes to
/// stderr.
pub fn run(
    repo: &Path,
    distro_id: &str,
    scenarios: &[ScenarioId],
    options: &RunOptions,
) -> Result<Vec<(ScenarioId, Outcome)>> {
    let boots = scenarios.iter().any(|s| {
        !matches!(
            s,
            ScenarioId::BuildPreflight
                | ScenarioId::BusyboxReproducible
                | ScenarioId::ChannelTrust
                | ScenarioId::ChannelCompat10
                | ScenarioId::Container
                | ScenarioId::FirewallContainers
        )
    });
    let harness = Harness::new(repo, distro_id, options, boots)?;
    let mut outcomes = Vec::new();
    let mut install_failed = false;
    for &scenario in scenarios {
        let outcome = if install_failed
            && scenario.input().install_run
            && options.install_run.is_none()
        {
            Outcome::NotRun("needs a passing install, and install failed in this run".to_string())
        } else {
            match run_one(&harness, scenario, options.force) {
                Ok(outcome) => outcome,
                Err(err) => {
                    if let Some(missing) = err.downcast_ref::<Missing>() {
                        Outcome::Missing(missing.clone())
                    } else if let Some(skipped) = err.downcast_ref::<Skipped>() {
                        Outcome::Skipped(skipped.0.clone())
                    } else if let Some(not_run) = err.downcast_ref::<NotRunHere>() {
                        Outcome::NotRun(not_run.0.clone())
                    } else {
                        Outcome::Failed(err)
                    }
                }
            }
        };
        if scenario == ScenarioId::Install
            && !matches!(outcome, Outcome::Passed { .. } | Outcome::Cached { .. })
        {
            install_failed = true;
        }
        outcomes.push((scenario, outcome));
    }
    Ok(outcomes)
}

/// Run one scenario, unless a passing run for the same inputs exists
/// ([`reusable_run`]) and `force` is not set. A failure is the error, with its cause.
fn run_one(h: &Harness, scenario: ScenarioId, force: bool) -> Result<Outcome> {
    let variant = &h.variant;
    let repo = variant.repo_root.as_path();
    let distro_id = variant.id.as_str();
    if scenario == ScenarioId::OtherRoot && h.install_mode != InstallMode::Ab {
        bail!(
            "other-root checks an A/B install; a {} install has no other root",
            h.install_mode
        );
    }
    if scenario == ScenarioId::AgentMark && h.selection.from_release.is_some() {
        if h.selection.install_run.is_some() {
            bail!("agent-mark takes --from-release or --install-run, not both");
        }
        if h.install_mode != InstallMode::Ab {
            bail!("agent-mark installs a published release A/B; a {} install is not one it checks (pass --mode {})", h.install_mode, InstallMode::Ab);
        }
    }
    let inputs = Inputs::resolve(repo, distro_id, scenario, &h.selection)?;
    if scenario == ScenarioId::Login
        && inputs.install.as_ref().is_some_and(|install| install.flavour != Flavour::Desktop)
    {
        let why = "login checks the login screen of a desktop install (--flavour desktop); a base install has none";
        eprintln!("{} {}: {why}", "[SKIP]".yellow(), scenario.title());
        return Err(Skipped(why.to_string()).into());
    }
    // A headless variant (EmberOS, `desktop = "none"`) has no login screen,
    // no graphical session and no guest session on any flavour: its
    // release medium's default set is server groups, installed through
    // Recipe exactly like a desktop flavour's, but nothing graphical runs.
    if !variant.contract.profile.has_desktop()
        && matches!(
            scenario,
            ScenarioId::Login
                | ScenarioId::Session
                | ScenarioId::GuestSession
                | ScenarioId::SuspendLock
                | ScenarioId::RecmcpMorning
                | ScenarioId::RecmcpLimits
                | ScenarioId::RecmcpAgent
                | ScenarioId::FirewallAgent
        )
    {
        let why = format!(
            "{} checks a desktop login session; {} is headless (no desktop, no login screen)",
            scenario.key(),
            variant.contract.identity.os_name
        );
        eprintln!("{} {}: {why}", "[SKIP]".yellow(), scenario.title());
        return Err(Skipped(why).into());
    }
    // Build the recupdate the channel-trust host scenario runs before the fingerprint is taken,
    // so the binary digest is part of both the saved and the checked fingerprint.
    if scenario == ScenarioId::ChannelTrust {
        build_channel_recupdate(repo)?;
    }
    // The same for the programs agent-mark copies into an image that does not carry them.
    if scenario == ScenarioId::AgentMark && variant.contract.profile.init == distro_contract::profile::InitSystem::Systemd {
        agent_mark::build_programs(repo)?;
    }
    let fingerprint = scenario_input_fingerprint(variant, scenario, &inputs, h.install_mode)?;

    // The public servers change without the checkout changing: a pass of cold-fetch, or of
    // group-mirror-fallback, says nothing about the next day.
    let force = force || matches!(scenario, ScenarioId::ColdFetch | ScenarioId::GroupMirrorFallback);
    if force {
        eprintln!("Forcing {} rerun.", scenario.title());
    } else if let Some(run) = reusable_run(h, scenario, &inputs, &fingerprint)? {
        eprintln!(
            "{} {} already passed in {} (rerun with --force).",
            "[SKIP]".green(),
            scenario.title(),
            run.display()
        );
        return Ok(Outcome::Cached { run });
    }

    eprintln!("{} {}", ">>".cyan(), scenario.title());
    let mut run = Run::start_scenario(repo, distro_id, scenario)?;
    run.manifest.inputs = inputs.refs();
    run.manifest.flavour = Some(inputs.flavour);
    run.manifest.release_input = inputs
        .iso
        .as_ref()
        .map(|r| r.iso.parent().unwrap().to_path_buf());
    run.manifest.install_input = inputs
        .install
        .as_ref()
        .map(|r| r.disk_path.parent().unwrap().to_path_buf());
    run.manifest.install_mode = Some(h.install_mode.to_string());
    if scenario == ScenarioId::Install {
        run.manifest.driver = Some(inputs.driver);
    }
    run.manifest.fingerprint = Some(fingerprint);
    run.save()?;

    let result = (|| -> Result<String> {
        if let Some(release) = &inputs.iso {
            let preflight = require_preflight(&release.iso, release.product, variant)?;
            if scenario == ScenarioId::BuildPreflight {
                return Ok(preflight);
            }
        }
        match scenario {
            ScenarioId::BuildPreflight => bail!("the registry gives build-preflight no ISO"),
            ScenarioId::TestLiveSsh => run_test_live_ssh(h, inputs.iso(scenario)?),
            ScenarioId::TestInstallBase => run_test_install_base(h, inputs.iso(scenario)?, &run.dir),
            ScenarioId::Install => run_installation(h, inputs.iso(scenario)?, &mut run),
            ScenarioId::InstallGuards => {
                install_guards::run(h, inputs.iso(scenario)?, inputs.flavour, &run.dir)
            }
            ScenarioId::Encrypted => encrypted::run(h, inputs.iso(scenario)?, &run.dir),
            ScenarioId::TestInstalledBoot => run_test_installed_boot(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::AutomatedLogin => {
                run_automated_login(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::Runtime => run_runtime(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::OtherRoot => other_root::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::DesktopBoot => run_desktop_boot(h, inputs.iso(scenario)?),
            ScenarioId::Login => run_login(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::GroupMirrorFallback => {
                group_mirror_fallback::run(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::Release10CacheWorkaround => {
                release_1_0::run(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::LateUpdateFrom10 => {
                late_update::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::MachineState => machine_state::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::MachineStateUpdate => {
                machine_state_update::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::MachineState10 => {
                machine_state_1_0::run(h, inputs.install.as_ref(), inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::SettingsFallback => {
                settings_fallback::run(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::OtherRootGuard => {
                other_root_guard::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::MachineStateMutable => {
                settings_mutable::run(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::MutableUpdate => {
                mutable_update::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::AppUpdate => app_update::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir),
            ScenarioId::InterruptedChange => {
                interrupted_change::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::Update => update::run(h, inputs.iso(scenario)?, &run.dir),
            ScenarioId::UpdateBridge => {
                update_bridge::run(h, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::ColdFetch => cold_fetch::run(h, &run.dir),
            ScenarioId::ChannelTrust => run_channel_host(h, false, &run.dir),
            ScenarioId::ChannelCompat10 => run_channel_host(h, true, &run.dir),
            ScenarioId::ReleaseMedia => release_media::run(h, inputs.iso(scenario)?, &run.dir),
            ScenarioId::BusyboxReproducible => {
                busybox_reproducible::run(h, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::AbBadBootFiles => ab_bad_boot_files::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::AbHeldBack => ab_held_back::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::AbUnhealthyOther => {
                ab_unhealthy_other::run(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::AbLock => ab_lock::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::AbOlderRoot => {
                ab_changes::run_older_root(h, inputs.install(scenario)?, &run.dir)
            }
            ScenarioId::AbCombine => ab_changes::run_combine(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::FirmwareEntryPrepopulated => {
                firmware_entry_prepopulated::run(h, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::SharedEspForeignFallback => {
                shared_esp_foreign_fallback::run(h, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::LoaderRefresh => loader_refresh::run(h, inputs.iso(scenario)?, &run.dir),
            ScenarioId::LoaderRefreshSameVersion => {
                loader_refresh::run_same_version(h, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::LoaderRefreshUserEntry => {
                loader_refresh::run_user_entry(h, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::EspChecks => esp_checks::run(h, inputs.iso(scenario)?, &run.dir),
            ScenarioId::BootOtherNoEfivars => {
                boot_other_no_efivars::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir)
            }
            ScenarioId::EspPrivate => esp_private::run(h, inputs.install(scenario)?, inputs.iso(scenario)?, &run.dir),
            ScenarioId::GuestSession => guest_session::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::Session => desktop_session::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::SuspendLock => suspend_lock::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::RecmcpMorning => recmcp_morning::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::RecmcpOneRoot => recmcp_one_root::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::RecmcpLimits => recmcp_limits::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::RecmcpEvents => recmcp_events::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::RecmcpAgent => recmcp_agent::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::Firewall => firewall::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::FirewallUpdate => firewall_update::run(h, inputs.iso(scenario)?, &run.dir),
            // Published ports and guests are what the real programs make of them;
            // a stand-in would prove nothing. recfirewall's own side of bridges,
            // with br_netfilter loaded, is in `firewall`.
            ScenarioId::FirewallContainers => Err(NotRunHere(
                "no recipe installs Podman, Docker or libvirt on LevitateOS, EmberOS or AcornOS, so the real programs \
                 cannot be tried (docs/recfirewall.md, section 8); firewall-containers was not run, and that is no pass"
                    .to_string(),
            )
            .into()),
            ScenarioId::FirewallAgent => firewall_agent::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::AgentLook => agent_look::run(h, inputs.install(scenario)?, &run.dir),
            ScenarioId::AgentMark => {
                agent_mark::run(h, inputs.install.as_ref(), inputs.from_release, &run.dir)
            }
            ScenarioId::Container => container::run(h, inputs.container(scenario)?, &run.dir),
        }
    })();

    // A scenario that does not apply leaves no record: nothing was checked.
    if let Some(skipped) = result.as_ref().err().and_then(|e| e.downcast_ref::<Skipped>()).cloned() {
        let dir = run.dir.clone();
        drop(run);
        fs::remove_dir_all(&dir).with_context(|| format!("removing the skipped run '{}'", dir.display()))?;
        eprintln!("{} {}: {skipped}", "[SKIP]".yellow(), scenario.title());
        return Err(skipped.into());
    }
    // The same for one the host cannot run; that it did not run is an error.
    if let Some(not_run) = result.as_ref().err().and_then(|e| e.downcast_ref::<NotRunHere>()).cloned() {
        let dir = run.dir.clone();
        drop(run);
        fs::remove_dir_all(&dir).with_context(|| format!("removing the run '{}' that did not start", dir.display()))?;
        eprintln!("{} {}: {not_run}", "[NOT RUN]".red(), scenario.title());
        return Err(not_run.into());
    }

    let result = result.and_then(|evidence| {
        anyhow::ensure!(
            scenario_input_fingerprint(variant, scenario, &inputs, h.install_mode)?
                == run
                    .manifest
                    .fingerprint
                    .as_deref()
                    .context("input fingerprint missing")?,
            "scenario inputs changed while it was running"
        );
        if scenario == ScenarioId::Install {
            // The VM's flushes stop at the host's page cache (`DiskCache::Throwaway`): write the
            // disk out, or a host crash could leave other content with the same size and time.
            let disk = run.dir.join(INSTALL_DISK_FILENAME);
            fs::File::open(&disk)
                .and_then(|file| file.sync_all())
                .with_context(|| format!("writing '{}' out", disk.display()))?;
            fs::write(run.dir.join(INSTALL_IDENTITY_FILENAME), install_identity(&run.dir)?)?;
        }
        Ok(evidence)
    });
    let superseded = match &result {
        Ok(_) => Ok(()),
        Err(_) => supersede_passes(h, scenario, &inputs, &run),
    };
    run.manifest.evidence = Some(match &result {
        Ok(evidence) => evidence.clone(),
        Err(err) => format!("FAIL: {err:#}"),
    });
    let run_dir = run.dir.clone();
    let recorded = run
        .finish(result.is_ok())
        .with_context(|| format!("recording the {scenario} run for {distro_id}"))
        .and_then(|_| {
            let dir = runs::scenario_dir(repo, distro_id, scenario);
            Ok(runs::prune(
                repo,
                distro_id,
                &dir,
                runs::SCENARIO_RETENTION,
            )?)
        })
        .and(superseded);
    match result {
        Ok(evidence) => {
            recorded?;
            eprintln!(
                "{} {} passed: {}",
                "[PASS]".green().bold(),
                scenario.title(),
                evidence
            );
            Ok(Outcome::Passed { evidence, run: run_dir })
        }
        Err(e) => {
            print_failure(scenario, &e);
            let e = e.context(FailedRun {
                what: format!("scenario {scenario} failed for {distro_id}"),
                dir: run_dir,
            });
            Err(match recorded {
                Ok(()) => e,
                Err(record) => e.context(format!("and its run record failed: {record:#}")),
            })
        }
    }
}

/// Where a scenario stands for a distro.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScenarioStatus {
    NotRun,
    Pass,
    Fail,
    /// Has a result, but its inputs changed since.
    Stale,
    /// Its latest record cannot be read, or its inputs cannot be resolved
    /// now (an ISO or the install run is missing or unreadable): why.
    Error(String),
}

impl ScenarioStatus {
    /// `not-run`, `pass`, `fail`, `stale` or `error`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::NotRun => "not-run",
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Stale => "stale",
            Self::Error(_) => "error",
        }
    }

    /// Why an `Error` status is one.
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Error(why) => Some(why),
            _ => None,
        }
    }
}

/// Each scenario's status for a distro, in run order, from its run records.
pub fn scenario_statuses(
    repo: &Path,
    distro_id: &str,
) -> Result<Vec<(ScenarioId, ScenarioStatus)>> {
    statuses(&load_variant(repo, distro_id)?)
}

/// Recheck the exact recorded inputs, including their system flavour and public descriptor.
fn statuses(variant: &Variant) -> Result<Vec<(ScenarioId, ScenarioStatus)>> {
    ScenarioId::ALL
        .into_iter()
        .map(|scenario| {
            let last = match latest_result(variant, scenario)? {
                None => return Ok((scenario, ScenarioStatus::NotRun)),
                Some(Err(why)) => return Ok((scenario, ScenarioStatus::Error(why))),
                Some(Ok(last)) => last,
            };
            let mode = last
                .install_mode
                .as_deref()
                .and_then(|s| serde_json::from_value(serde_json::Value::String(s.into())).ok())
                .unwrap_or_default();
            let mut options = RunOptions {
                install_mode: mode,
                flavour: last.flavour.unwrap_or(Flavour::Base),
                release_run: last.release_input.clone(),
                install_run: last.install_input.clone(),
                driver: last.driver.unwrap_or_default(),
                ..Default::default()
            };
            for input in &last.inputs {
                if input.target_kind == runs::RunKind::ReleaseProduct {
                    if let Some(product) = ProductId::from_name(&input.target_name)
                        .filter(|_| options.release_run.is_none())
                    {
                        options.release_run = Some(
                            runs::release_dir(&variant.repo_root, &variant.id, product)
                                .join(&input.run_id),
                        );
                    }
                } else if input.target_name == ScenarioId::Install.key()
                    && options.install_run.is_none()
                {
                    options.install_run = Some(
                        runs::scenario_dir(&variant.repo_root, &variant.id, ScenarioId::Install)
                            .join(&input.run_id),
                    );
                }
            }
            let fingerprint = Inputs::resolve(&variant.repo_root, &variant.id, scenario, &options)
                .and_then(|inputs| scenario_input_fingerprint(variant, scenario, &inputs, mode));
            let status = match fingerprint {
                Err(err) => ScenarioStatus::Error(format!("{err:#}")),
                Ok(fingerprint) if last.fingerprint.as_deref() != Some(fingerprint.as_str()) => {
                    ScenarioStatus::Stale
                }
                Ok(_) if last.status == RunStatus::Success => ScenarioStatus::Pass,
                Ok(_) => ScenarioStatus::Fail,
            };
            Ok((scenario, status))
        })
        .collect()
}

/// Remove every scenario run of a distro (their records and disks).
pub fn reset(repo: &Path, distro_id: &str) -> Result<()> {
    let variant = load_variant(repo, distro_id)?;
    for scenario in ScenarioId::ALL {
        let dir = runs::scenario_dir(repo, &variant.id, scenario);
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("removing '{}'", dir.display()))?;
        }
    }
    Ok(())
}

/// A booted live ISO with its SSH login ready.
struct Live {
    vm: session::Vm,
    remote: Remote,
}

/// Boot `iso` for `scenario`, wait for the live shell and an SSH login; a
/// login that does not come is diagnosed from the serial shell.
fn boot_live(
    h: &Harness,
    scenario: ScenarioId,
    iso: &Path,
    disk: Option<(&Path, &Path)>,
) -> Result<Live> {
    let variant = &h.variant;
    let (mut vm, mut remote) = spawn_live(h, scenario, iso, disk)?;
    wait_live_boot(vm.console()?, variant)?;
    verify_live_boot_ssh_login(h, &mut vm, &mut remote)?;
    Ok(Live { vm, remote })
}

/// Start `iso` for `scenario` with the harness's boot injection medium and an
/// SSH forward, on `disk` (with its UEFI variables) when given.
fn spawn_live(
    h: &Harness,
    scenario: ScenarioId,
    iso: &Path,
    disk: Option<(&Path, &Path)>,
) -> Result<(session::Vm, Remote)> {
    let variant = &h.variant;
    let injection = h.live_injection(&[])?;
    let vm = session::spawn(VmSpec {
        iso: Some(iso),
        flavour: scenario
            .input_for(h.selection.flavour)
            .iso
            .map(|product| product.flavour())
            .unwrap_or(Flavour::Desktop),
        disk: disk.map(|(disk, _)| disk),
        vars: match disk {
            Some((_, vars)) => Vars::FreshAt(vars),
            None => Vars::Temporary,
        },
        ssh: Ssh::Free,
        injection: Some(&injection),
        ..VmSpec::new(variant, scenario)
    })?;
    let remote = h.remote(vm.ssh_port()?)?;
    Ok((vm, remote))
}

/// [`boot_live`] for a published ISO, which may be release media without
/// test hooks (every release from 1.1 on): it waits for the plain live shell
/// on the serial console, then opens SSH the way `live-help` says
/// ([`release_media::open_ssh`]: the harness key into
/// `/root/.ssh/authorized_keys`, sshd started unless it runs). On a medium
/// with test hooks sshd already runs with that key, and the steps change
/// nothing.
fn boot_published_live(
    h: &Harness,
    scenario: ScenarioId,
    iso: &Path,
    disk: Option<(&Path, &Path)>,
) -> Result<Live> {
    let variant = &h.variant;
    let (mut vm, mut remote) = spawn_live(h, scenario, iso, disk)?;
    crate::qemu::wait_release_live_boot(vm.console()?, variant)?;
    release_media::open_ssh(h, vm.console()?)?;
    verify_live_boot_ssh_login(h, &mut vm, &mut remote)?;
    Ok(Live { vm, remote })
}

/// Wait for SSH to take a login; when it does not, the error carries the
/// serial shell's diagnostics.
pub(crate) fn verify_live_boot_ssh_login(
    h: &Harness,
    vm: &mut session::Vm,
    remote: &mut Remote,
) -> Result<()> {
    remote.wait_ready(Budget::SshReady.get()).map_err(|err| {
        let diagnostics = match vm.console() {
            Ok(console) => guest::ssh_diagnostics(console, &h.variant),
            Err(err) => format!("(no serial shell to diagnose from: {err:#})"),
        };
        anyhow::anyhow!(
            "the live system booted but SSH did not take a login: {err:#}\n\n{diagnostics}"
        )
    })
}

/// Live boot: the ISO boots, takes an SSH login, and its services run.
fn run_test_live_ssh(h: &Harness, iso: &Path) -> Result<String> {
    let mut live = boot_live(h, ScenarioId::TestLiveSsh, iso, None)?;
    let evidence = guest::run_evidence(
        &mut live.remote,
        &h.variant,
        &scenario_evidence(ScenarioId::TestLiveSsh)?,
        &[],
    )?;
    Ok(format!("live shell up, SSH login works; {evidence}"))
}

/// Live tools: every tool the contract lists runs, the install screen's
/// launcher works, and the live environment is set up (all over SSH).
fn run_test_install_base(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let mut live = boot_live(h, ScenarioId::TestInstallBase, iso, None)?;
    let remote = &mut live.remote;
    let tools = guest::check_tools(remote, variant, &variant.contract.live_tools())?;
    remote.run(
        "checking the install screen launcher",
        &format!("test -x /{LAUNCHER}"),
        Budget::Command.get(),
    )?;
    let ux = verify_install_ux_split_behavior(remote)?;
    guest::install_pty(
        remote,
        variant,
        &format!("/{LAUNCHER}"),
        &run_dir.join("install-pty.log"),
    )?;
    let evidence = guest::run_evidence(
        remote,
        variant,
        &scenario_evidence(ScenarioId::TestInstallBase)?,
        &[],
    )?;
    // The live system's services, sshd, route and root filesystem, on this same boot: the
    // gate runs no test-live-ssh cell, and its script gets the same SCENARIO_SERVICES.
    let live_ssh = guest::run_evidence(
        remote,
        variant,
        &scenario_evidence(ScenarioId::TestLiveSsh)?,
        &[],
    )?;
    Ok(format!(
        "{tools}; {ux}; actual installer PTY interaction passed (install-pty.log); {evidence}; live services and SSH checks (the test-live-ssh script) passed on this boot: {live_ssh}"
    ))
}

/// Desktop boot: the release ISO boots into the installer, like every live
/// ISO. No service failed, the live session has its network, the install
/// screen holds tty1, and the medium carries what recsetup's software step
/// installs: the default set's list and recipes and the tools that fetch its
/// package parts (`recupdate`, the release record, the production release
/// key); the medium itself holds no package cache. It also carries the recab
/// app's and the Updater's programs and policies in every base (on the live
/// system's PATH), and each app's launcher and icon in the tree its install
/// mode copies into the target (`desktop-boot.sh`, over SSH).
/// The desktop itself is installed into the target, never run on the medium.
fn run_desktop_boot(h: &Harness, iso: &Path) -> Result<String> {
    let variant = &h.variant;
    let mut live = boot_live(h, ScenarioId::DesktopBoot, iso, None)?;
    let default_set = variant.contract.desktop.recipes.join(" ");
    let network_service = match variant.contract.profile.init {
        distro_contract::profile::InitSystem::Systemd => "NetworkManager",
        distro_contract::profile::InitSystem::Openrc => "networkmanager",
    };
    let evidence = guest::run_evidence(
        &mut live.remote,
        variant,
        &scenario_evidence(ScenarioId::DesktopBoot)?,
        &[
            (
                "SCENARIO_INSTALL_SPLIT",
                distro_contract::install_ux::SPLIT,
            ),
            ("SCENARIO_NETWORK_SERVICE", network_service),
            ("SCENARIO_DEFAULT_SET_DIR", install_tools::DEFAULT_SET_DIR),
            ("SCENARIO_DEFAULT_SET", default_set.as_str()),
            ("SCENARIO_RECIPE_CACHE", install_tools::RECIPE_CACHE_DIR),
            ("SCENARIO_RELEASE_RECORD", crate::channel::MEDIUM_RELEASE_RECORD),
            ("SCENARIO_RELEASE_KEYS", crate::channel::MEDIUM_RELEASE_KEYS),
            (
                "SCENARIO_APP_RECIPES",
                // The recipes of the two apps, of which an install gets one. A
                // headless medium carries neither.
                if variant.contract.profile.has_desktop() {
                    format!("{} {}", install_tools::AB_APP, install_tools::MUTABLE_APP)
                } else {
                    String::new()
                }
                .as_str(),
            ),
            (
                "SCENARIO_AB_DESKTOP_FILES",
                // The launcher and icon only an A/B system gets, with the recab
                // app's package. A headless medium has no apps: empty.
                if variant.contract.profile.has_desktop() {
                    distro_contract::mode_only_app_files(distro_contract::AB_DESKTOP_APP_FILES).join(" ")
                } else {
                    String::new()
                }
                .as_str(),
            ),
            (
                "SCENARIO_MUTABLE_DESKTOP_FILES",
                if variant.contract.profile.has_desktop() {
                    distro_contract::mode_only_app_files(distro_contract::MUTABLE_DESKTOP_APP_FILES).join(" ")
                } else {
                    String::new()
                }
                .as_str(),
            ),
            (
                "SCENARIO_BASE_DESKTOP_FILES",
                // Every desktop base carries both apps' programs and
                // policies; a headless base carries neither (empty list).
                if variant.contract.profile.has_desktop() {
                    distro_contract::BASE_DESKTOP_APP_FILES.join(" ")
                } else {
                    String::new()
                }
                .as_str(),
            ),
        ],
    )?;
    Ok(format!("the release medium boots to the installer with its default software set; {evidence}"))
}

/// Install: the test-install-base ISO installs to a disk in `h.install_mode` with
/// the tools it ships, and `install.sh` finds a complete install; the guest
/// then powers off cleanly.
fn run_installation(h: &Harness, iso: &Path, run: &mut Run) -> Result<String> {
    let variant = &h.variant;
    let mode = h.install_mode;
    run.manifest.install_mode = Some(mode.to_string());
    run.save()?;
    let disk_path = run.dir.join(INSTALL_DISK_FILENAME);
    let vars_path = run.dir.join(INSTALL_OVMF_VARS_FILENAME);
    // An A/B layout holds two 20 GiB root slots and at least 4 GiB of state
    // (recpart's defaults); a root with the default software set needs larger
    // roots. recpart
    // assigns remaining space to state. Every image remains sparse.
    let disk_size = match mode {
        InstallMode::Ab if h.selection.flavour == Flavour::Desktop => "96G",
        InstallMode::Ab => "48G",
        InstallMode::Mutable => "20G",
    };
    recqemu::create_disk(&disk_path, disk_size)?;

    let mut live = boot_live(h, ScenarioId::Install, iso, Some((&disk_path, &vars_path)))?;
    let release_dir = crate::preflight::update_release_dir(iso, variant)?;
    let system = install::TestSystem {
        mode,
        root_password: expect::root_password(variant),
        flavour: h.selection.flavour,
        release_dir: Some(&release_dir),
        before_setup: None,
    };
    let driver = h.selection.driver;
    let (target, steps) = match driver {
        InstallDriver::Tools => install::install(&mut live.remote, variant, &system)?,
        InstallDriver::Ui => install::install_ui(&mut live.remote, variant, &system, &run.dir)?,
    };
    let started_link = recab::started_service_link(variant.contract.profile.init);
    // The directory recab puts the installed kernel in: root A's, or the one root's.
    let kernel_dir = recab::layout_name(
        &variant.contract.identity.os_id,
        (mode == InstallMode::Ab).then_some(recab::Slot::A),
    );
    let installation_file = recab::installation_file();
    // The launchers only one install mode gets, and what every base carries.
    // A headless variant's base carries no desktop apps (no recab-gui, no
    // updater-gui), so all three lists are empty there.
    let has_desktop = variant.contract.profile.has_desktop();
    let ab_desktop_files = if has_desktop {
        distro_contract::mode_only_app_files(distro_contract::AB_DESKTOP_APP_FILES).join(" ")
    } else {
        String::new()
    };
    let mutable_desktop_files = if has_desktop {
        distro_contract::mode_only_app_files(distro_contract::MUTABLE_DESKTOP_APP_FILES).join(" ")
    } else {
        String::new()
    };
    let base_desktop_files = if has_desktop {
        distro_contract::BASE_DESKTOP_APP_FILES.join(" ")
    } else {
        String::new()
    };
    let has_desktop_text = if has_desktop { "1" } else { "0" };
    let default_set = variant.contract.desktop.recipes.join(" ");
    let mode_name = mode.to_string();
    let evidence = guest::run_evidence(
        &mut live.remote,
        variant,
        &scenario_evidence(ScenarioId::Install)?,
        &[
            ("SCENARIO_INSTALL_TARGET", target.as_str()),
            ("SCENARIO_INSTALL_MODE", mode_name.as_str()),
            ("SCENARIO_KERNEL_DIR", kernel_dir.as_str()),
            ("SCENARIO_INSTALLATION_FILE", installation_file.as_str()),
            ("SCENARIO_STARTED_LINK", &started_link),
            ("SCENARIO_OTHER_MOUNT", recab::OTHER_MOUNT),
            ("SCENARIO_FLAVOUR", h.selection.flavour.as_str()),
            ("SCENARIO_AB_DESKTOP_FILES", ab_desktop_files.as_str()),
            ("SCENARIO_MUTABLE_DESKTOP_FILES", mutable_desktop_files.as_str()),
            ("SCENARIO_BASE_DESKTOP_FILES", base_desktop_files.as_str()),
            ("SCENARIO_HAS_DESKTOP", has_desktop_text),
            ("SCENARIO_RECIPE_RECEIPT", levitate_recipe::system::RECEIPT),
            ("SCENARIO_DEFAULT_SET", default_set.as_str()),
            ("SCENARIO_RECIPE_CACHE", install_tools::RECIPE_CACHE_DIR),
            ("SCENARIO_FETCHED_PARTS_DIR", install_tools::FETCHED_PARTS_DIR),
            ("SCENARIO_DEFAULT_SET_DIR", install_tools::DEFAULT_SET_DIR),
            ("SCENARIO_TRIAL_OPTION", recinit::live::FAIL_REBOOT_OPTION),
        ],
    )?;
    let target_q = recqemu::shell_quote(&target);
    // Flushing a freshly extracted install is a disk-writing stage, not a
    // short probe. Keep it separate from unmount so a timeout identifies the
    // operation that stalled; neither failure permits a passing install.
    eprintln!("    -> Flush installed filesystem writes");
    live.remote.run(
        "flushing installed filesystem writes",
        "sync",
        Budget::Stage.get(),
    )?;
    eprintln!("    -> Unmount the install target");
    live.remote.run(
        "unmounting the install target",
        &format!("umount -R {target_q}"),
        Budget::Unmount.get(),
    )?;
    // A clean power-off, so the install disk is left as a shut-down system.
    live.vm.shutdown_from_guest("poweroff")?;
    Ok(match driver {
        InstallDriver::Tools => format!("{mode} install: {steps} install steps over SSH; {evidence}"),
        InstallDriver::Ui => format!(
            "{mode} install through the install screen: {steps} apps driven by their real stories (ui-*.log), user {} made; {evidence}",
            install::UI_USER
        ),
    })
}

/// Boot the install run's overlay and log in as root on the serial getty.
fn installed_login(
    h: &Harness,
    install: &InstallRun,
    scenario: ScenarioId,
    run_dir: &Path,
) -> Result<session::Vm> {
    let variant = &h.variant;
    let mut vm = installed_vm(variant, install, scenario, run_dir)?;
    let console = vm.console()?;
    wait_installed_boot(console, variant)?;
    crate::qemu::login(console, "root", expect::root_password(variant))?;
    expect_recorded_software(console, variant, install.flavour)?;
    Ok(vm)
}

/// What Recipe's receipt in the booted root records. Every root records the
/// release's base as the package `base` (the build's `record-base`, so `recab
/// update` can replace it). The desktop flavour's install got the default
/// software set through Recipe on top of it; the base install got nothing else.
pub(super) fn expect_recorded_software(console: &mut Console, variant: &Variant, flavour: Flavour) -> Result<()> {
    const BASE: &str = "base";
    let command = format!(
        "grep -o '\"name\": *\"[^\"]*\"' /{} | cut -d'\"' -f4 | sort -u",
        levitate_recipe::system::RECEIPT
    );
    let output = guest_shell::ok(console, &command, Budget::Command)?;
    let recorded: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    anyhow::ensure!(
        recorded.contains(&BASE),
        "Recipe's receipt /{} in the booted root does not record the release's base as the package '{BASE}'; it records: {recorded:?}",
        levitate_recipe::system::RECEIPT
    );
    match flavour {
        Flavour::Desktop => {
            let missing: Vec<&String> = variant
                .contract
                .desktop
                .recipes
                .iter()
                .filter(|name| !recorded.contains(&name.as_str()))
                .collect();
            anyhow::ensure!(
                missing.is_empty(),
                "booted install differs from the selected desktop artifact: Recipe's receipt lacks {missing:?} of the default software set; it records: {recorded:?}"
            );
        }
        Flavour::Base => anyhow::ensure!(
            recorded == [BASE],
            "booted install differs from the selected base artifact: Recipe's receipt records more than the package '{BASE}': {recorded:?}"
        ),
    }
    Ok(())
}

/// Installed boot: the installed system reaches its login prompt, starts up
/// with no failed service, and is not a live system (`test-installed-boot.sh`).
fn run_test_installed_boot(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let mut vm = installed_login(h, install, ScenarioId::TestInstalledBoot, run_dir)?;
    let evidence = guest::run_evidence(
        vm.console()?,
        &h.variant,
        &scenario_evidence(ScenarioId::TestInstalledBoot)?,
        &[],
    )?;
    Ok(format!(
        "{} install booted to its login prompt; {evidence}",
        install.mode
    ))
}

/// Automated login: root logs in on the serial getty and the shell runs commands.
fn run_automated_login(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let mut vm = installed_login(h, install, ScenarioId::AutomatedLogin, run_dir)?;
    let evidence = guest::run_evidence(
        vm.console()?,
        &h.variant,
        &scenario_evidence(ScenarioId::AutomatedLogin)?,
        &[],
    )?;
    Ok(format!("root logged in; {evidence}"))
}

/// Runtime: every tool the contract lists for the installed system runs (a
/// desktop install also the default set's, such as nmcli), and a recipe builds
/// in Ginux: the first time with the runtime image copied into `/var`, the
/// second time at once (`runtime.sh`).
fn run_runtime(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let mut vm = installed_login(h, install, ScenarioId::Runtime, run_dir)?;
    let console = vm.console()?;
    let tools = guest::check_tools(console, variant, &variant.contract.installed_tools(install.flavour))?;
    // The script's first Recipe build copies the runtime image into /var.
    let evidence = guest::run_evidence_within(
        console,
        variant,
        &scenario_evidence(ScenarioId::Runtime)?,
        &[],
        Budget::Stage,
    )?;
    Ok(format!("{tools}; {evidence}"))
}

/// Login: on a desktop install, whose login screen is reclogin (the
/// `login-screen` group of the default set), reclogind and the greeter run (the
/// greeter as the account `reclogin`), console 7 is the shown console, nothing
/// of SDDM is left, and console 1 still offers a text login (`login.sh`). A
/// desktop install without `/usr/bin/reclogind` fails.
fn run_login(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let mut vm = installed_login(h, install, ScenarioId::Login, run_dir)?;
    let console = vm.console()?;
    if !console.exec(&format!("test -x {RECLOGIND}"), Budget::Command.get())?.success() {
        bail!("this desktop install has no {RECLOGIND}: the login-screen group of the default set is not installed");
    }
    let evidence = guest::run_evidence(
        console,
        variant,
        &scenario_evidence(ScenarioId::Login)?,
        &[("SCENARIO_LOGIN_CONSOLE", "7"), ("SCENARIO_TEXT_CONSOLE", "1")],
    )?;
    Ok(format!("reclogin is the login screen on console 7; {evidence}"))
}

/// The recupdate binary `channel-trust` runs unless `--recupdate` names another one.
fn channel_recupdate_bin(repo: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo.join("target"))
        .join("debug/recupdate")
}

/// Build the recupdate this checkout's `channel-trust` scenario runs.
fn build_channel_recupdate(repo: &Path) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let build = std::process::Command::new(&cargo)
        .args(["build", "-p", "recupdate"])
        .current_dir(repo)
        .output()
        .context("running `cargo build -p recupdate` (the channel-trust scenario needs the recupdate this checkout builds)")?;
    anyhow::ensure!(
        build.status.success(),
        "`cargo build -p recupdate` failed ({}):\n{}",
        build.status,
        String::from_utf8_lossy(&build.stderr)
    );
    Ok(())
}

/// The two channel-trust host scenarios (`src/bin/channel-trust.rs`): no VM and no root. They
/// run in their own process. `trust` runs the recupdate this checkout builds (built before the
/// fingerprint); `compat-1.0` runs the published `<os>-1` recupdate, which it downloads once
/// into `.artifacts/releases-cache/`. The log is kept in the run folder.
fn run_channel_host(h: &Harness, compat: bool, run_dir: &Path) -> Result<String> {
    let repo = h.variant.repo_root.as_path();
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mode = if compat { "compat-1.0" } else { "trust" };
    let mut command = std::process::Command::new(&cargo);
    command
        .args(["run", "--quiet", "-p", "install-tests", "--bin", "channel-trust", "--"])
        .arg(mode)
        .current_dir(repo);
    if compat {
        command.arg("--os").arg(&h.variant.contract.identity.os_id);
    }
    let output = command
        .output()
        .context("running the channel-trust host scenario; the checkout needs `cargo` on PATH")?;
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&output.stderr));
    fs::write(run_dir.join(format!("{mode}.log")), &log)
        .with_context(|| format!("writing the {mode} log"))?;
    anyhow::ensure!(
        output.status.success(),
        "the {mode} host checks failed ({}); the log is {}/{mode}.log:\n{log}",
        output.status,
        run_dir.display()
    );
    let summary = log
        .lines()
        .rev()
        .find(|line| line.contains(" PASSED "))
        .unwrap_or("every case passed")
        .trim()
        .to_owned();
    Ok(summary)
}

/// The ISO of the latest successful release build of `product`, and its run.
pub(crate) fn resolve_release(
    repo: &Path,
    distro_id: &str,
    product: ProductId,
) -> Result<ReleaseIso> {
    let release_dir = runs::release_dir(repo, distro_id, product);
    let missing = || Missing::ReleaseIso {
        distro: distro_id.to_string(),
        product,
    };
    let (_, manifest) = runs::latest_success(&release_dir)?.ok_or_else(missing)?;
    let iso = runs::latest_release_iso(repo, distro_id, product)?.ok_or_else(missing)?;
    Ok(ReleaseIso {
        product,
        iso,
        run: manifest.reference(),
    })
}

/// The latest successful install run of `distro_id` that installed `mode`.
pub fn resolve_latest_install_run(
    repo: &Path,
    distro_id: &str,
    mode: InstallMode,
) -> Result<InstallRun> {
    let install_dir = runs::scenario_dir(repo, distro_id, ScenarioId::Install);
    let missing = || Missing::InstallRun {
        distro: distro_id.to_string(),
    };
    let mode_name = mode.to_string();
    let (run_dir, manifest) = runs::list(&install_dir)?
        .into_iter()
        .find_map(|run| match run.manifest {
            Ok(m)
                if m.status == RunStatus::Success
                    && m.install_mode.as_deref() == Some(mode_name.as_str())
                    && m.flavour.unwrap_or(Flavour::Base) == Flavour::Base =>
            {
                Some((run.dir, m))
            }
            _ => None,
        })
        .ok_or_else(missing)?;
    let disk_path = run_dir.join(INSTALL_DISK_FILENAME);
    let ovmf_vars_path = run_dir.join(INSTALL_OVMF_VARS_FILENAME);
    if !disk_path.is_file() || !ovmf_vars_path.is_file() {
        return Err(anyhow::Error::new(missing()).context(format!(
            "the install run '{}' has lost its disk or UEFI variables",
            manifest.run_id
        )));
    }
    Ok(InstallRun {
        run: manifest.reference(),
        mode,
        flavour: manifest.flavour.unwrap_or(Flavour::Base),
        driver: manifest.driver.unwrap_or_default(),
        disk_path,
        ovmf_vars_path,
    })
}

pub(crate) fn resolve_release_selected(
    repo: &Path,
    distro: &str,
    product: ProductId,
    selected: Option<&Path>,
) -> Result<ReleaseIso> {
    let Some(directory) = selected else {
        return resolve_release(repo, distro, product);
    };
    let directory = fs::canonicalize(directory)
        .with_context(|| format!("explicit --release-run {}", directory.display()))?;
    let manifest = runs::read(&directory).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        manifest.status == RunStatus::Success
            && manifest.distro_id == distro
            && manifest.product() == Some(product),
        "explicit release run does not match selected distro/product/flavour or did not pass"
    );
    let iso = manifest
        .iso_path
        .as_ref()
        .context("explicit release run has no ISO")?
        .clone();
    anyhow::ensure!(
        iso.is_file() && iso.parent() == Some(directory.as_path()),
        "explicit release ISO must exist in its recorded run directory"
    );
    Ok(ReleaseIso {
        product,
        iso,
        run: manifest.reference(),
    })
}
/// The install run an installed-system scenario boots: `--install-run`, else the newest
/// successful install of the requested mode and flavour. With `needs_ui`, only an install
/// made through the install screen (`driver: ui`) counts; when there is none, the scenario is
/// missing its input and the message names the install that makes it.
pub(crate) fn resolve_install_selected(
    repo: &Path,
    distro: &str,
    options: &RunOptions,
    needs_ui: bool,
) -> Result<InstallRun> {
    let candidates = if let Some(path) = &options.install_run {
        vec![
            fs::canonicalize(path)
                .with_context(|| format!("explicit --install-run {}", path.display()))?,
        ]
    } else {
        runs::list(&runs::scenario_dir(repo, distro, ScenarioId::Install))?
            .into_iter()
            .map(|r| r.dir)
            .collect()
    };
    for path in candidates {
        let m = match runs::read(&path) {
            Ok(m) => m,
            Err(_) if options.install_run.is_none() => continue,
            Err(e) => return Err(anyhow::Error::msg(e)),
        };
        let matches = m.status == RunStatus::Success
            && m.target_kind == runs::RunKind::Scenario
            && m.target_name == "install"
            && m.distro_id == distro
            && m.install_mode.as_deref() == Some(options.install_mode.to_string().as_str())
            && m.flavour.unwrap_or(Flavour::Base) == options.flavour
            && (!needs_ui || m.driver == Some(InstallDriver::Ui));
        if !matches {
            anyhow::ensure!(
                options.install_run.is_none(),
                "explicit install run differs from the requested mode/flavour{}",
                if needs_ui { ", or was not made through the install screen (--driver ui)" } else { "" }
            );
            continue;
        }
        let disk_path = path.join(INSTALL_DISK_FILENAME);
        let ovmf_vars_path = path.join(INSTALL_OVMF_VARS_FILENAME);
        anyhow::ensure!(
            disk_path.is_file() && ovmf_vars_path.is_file(),
            "selected install run has lost its disk/UEFI variables"
        );
        return Ok(InstallRun {
            run: m.reference(),
            mode: options.install_mode,
            flavour: options.flavour,
            driver: m.driver.unwrap_or_default(),
            disk_path,
            ovmf_vars_path,
        });
    }
    if needs_ui {
        return Err(Missing::UiInstallRun {
            distro: distro.to_string(),
            mode: options.install_mode.to_string(),
            flavour: options.flavour.to_string(),
        }
        .into());
    }
    bail!(
        "no existing successful {} {} install matches the requested inputs; supply --install-run DIR",
        options.flavour,
        options.install_mode
    )
}

/// What a passing run depends on: the runs its inputs come from, the
/// variant's contract, and the harness's own sources (its derived
/// expectations, guest-side scripts, and the VM and SSH crates it drives)
/// but for the files only another scenario runs, so a change to any of them
/// reruns it.
fn scenario_input_fingerprint(
    variant: &Variant,
    scenario: ScenarioId,
    inputs: &Inputs,
    mode: InstallMode,
) -> Result<String> {
    // Content-addressed cache keys. Run IDs and run manifest timestamps differ
    // on every rebuild even when the artifacts are byte-identical, so they must
    // not take part in the fingerprint: only what a scenario actually runs on.
    let mut parts: Vec<String> = Vec::new();
    let sources: Vec<PathBuf> = HARNESS_SOURCES
        .iter()
        .map(|dir| variant.repo_root.join(dir))
        .collect();
    // Private to a scenario that is not this one: this one cannot reach the file.
    let name = format!("{scenario:?}");
    let others: BTreeSet<PathBuf> = private_files(&variant.repo_root)?
        .into_iter()
        .filter(|(_, owners)| !owners.contains(&name))
        .map(|(path, _)| path)
        .collect();
    parts.push(format!("harness:{:016x}", content_hash(&sources, &others)?));
    parts.push(format!(
        "contract:{:016x}",
        content_hash(std::slice::from_ref(&variant.manifest), &BTreeSet::new())?
    ));
    parts.push(format!("mode:{mode}"));
    if scenario == ScenarioId::Install && inputs.driver == InstallDriver::Ui {
        parts.push("driver:ui".to_string());
    }
    parts.push(format!("scenario:{scenario};flavour:{}", inputs.flavour));
    if matches!(scenario, ScenarioId::Update | ScenarioId::FirewallUpdate) {
        parts.push(format!("from-release:{:?};channel:{:?}", inputs.from_release, inputs.channel_serial));
    }
    if !inputs.injection.is_empty() {
        parts.push(format!("injection:{:?}", inputs.injection));
    }
    if scenario.installs_published_1_0() && inputs.install.is_none() {
        // The signed manifest names the SHA-256 of every file the scenario installs from; the
        // ISO and the parts are downloaded by the scenario.
        let published = release_cache::fetch(
            &variant.repo_root,
            &variant.contract.identity.os_id,
            1,
            release_cache::Want::default(),
        )?;
        parts.push(format!(
            "published-release:{}",
            artifact_digest(&published.dir.join(release_cache::MANIFEST))?
        ));
    }
    if let Some(serial) = inputs.from_release.filter(|_| scenario == ScenarioId::AgentMark) {
        let published = release_cache::fetch(
            &variant.repo_root,
            &variant.contract.identity.os_id,
            serial,
            release_cache::Want::default(),
        )?;
        parts.push(format!(
            "published-release:{serial}:{}",
            artifact_digest(&published.dir.join(release_cache::MANIFEST))?
        ));
    }
    if scenario == ScenarioId::ChannelTrust {
        let recupdate = variant.repo_root.join("tools/recupdate");
        parts.push(format!(
            "recupdate-source:{:016x}",
            content_hash(&[recupdate.join("src"), recupdate.join("Cargo.toml")], &BTreeSet::new())?
        ));
        let binary = channel_recupdate_bin(&variant.repo_root);
        if binary.is_file() {
            parts.push(format!("recupdate-binary:{}", artifact_digest(&binary)?));
        }
    }
    if scenario == ScenarioId::AgentMark && variant.contract.profile.init == distro_contract::profile::InitSystem::Systemd {
        let recagent = variant.repo_root.join("tools/recagent");
        parts.push(format!(
            "recagent-source:{:016x}",
            content_hash(&[recagent.join("src"), recagent.join("dist"), recagent.join("Cargo.toml")], &BTreeSet::new())?
        ));
        parts.push(format!("agent-mark-sudoers:{}", artifact_digest(&variant.repo_root.join(agent_mark::SUDOERS))?));
        for binary in agent_mark::binaries(&variant.repo_root) {
            if binary.is_file() {
                parts.push(format!("recagent-binary:{}", artifact_digest(&binary)?));
            }
        }
    }
    if scenario == ScenarioId::ChannelCompat10 {
        let published = release_cache::fetch(
            &variant.repo_root,
            &variant.contract.identity.os_id,
            1,
            release_cache::Want {
                install: false,
                base: true,
            },
        )?;
        parts.push(format!(
            "published-base:{}",
            artifact_digest(&published.file("base")?)?
        ));
    }
    if let Some(iso) = &inputs.iso {
        parts.push(format!("release-product:{}", iso.product.name()));
        let run_dir = iso.iso.parent().unwrap();
        let release_set = run_dir.join("release-set.json");
        if release_set.is_file() {
            parts.push(format!("release-set:{}", artifact_digest(&release_set)?));
        }
        parts.push(format!("iso:{}", release_content_digest(run_dir)?));
    }
    if let Some(install) = &inputs.install {
        let run_dir = install.disk_path.parent().unwrap();
        parts.push(format!(
            "install-driver:{};install-flavour:{};install-mode:{}",
            install.driver, install.flavour, install.mode
        ));
        parts.push(install_identity(run_dir)?);
    }
    if let Some(container) = &inputs.container {
        parts.push(format!("container-tar:{}", artifact_digest(&container.tar)?));
        let digest = fs::read_to_string(container.tar.with_file_name("acornoci.oci.tar.digest"))
            .with_context(|| format!("reading the container digest beside {}", container.tar.display()))?;
        parts.push(format!("container-digest:{}", digest.trim()));
    }
    Ok(parts.join(";"))
}

/// Digest of the bytes a product runs, independent of the ISO container's
/// timestamps: the rootfs/overlay images, live initramfs, microcode, boot
/// files, test hooks and release set. Rebuilding identical parts gives a
/// different ISO file (xorriso writes a new volume timestamp) but the same
/// digest, so cached scenario runs stay valid across identical rebuilds.
fn release_content_digest(run_dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for name in [
        "release-set.json",
        "release.json",
        "sources.json",
        "SOURCES.txt",
        "filesystem.erofs",
        "overlayfs.erofs",
        "initramfs-live.cpio.gz",
        "initramfs-installed.img",
        "microcode.img",
    ] {
        let path = run_dir.join(name);
        if path.is_file() {
            hasher.update(name.as_bytes());
            hasher.update([0]);
            hasher.update(artifact_digest(&path)?.as_bytes());
            hasher.update(b"\n");
        }
    }
    let mut tarballs: Vec<_> = fs::read_dir(run_dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|ext| ext.to_str()) == Some("zst")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".tar.zst"))
        })
        .collect();
    tarballs.sort();
    for path in tarballs {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(artifact_digest(&path)?.as_bytes());
        hasher.update(b"\n");
    }
    for dir in ["boot", "test-hooks"] {
        let path = run_dir.join(dir);
        if path.is_dir() {
            hasher.update(dir.as_bytes());
            hasher.update([0]);
            hasher.update(
                format!(
                    "{:016x}\n",
                    content_hash(std::slice::from_ref(&path), &BTreeSet::new())?
                )
                .as_bytes(),
            );
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn artifact_digest(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, OnceLock};
    // The same artifact is fingerprinted before and after every run (and
    // again for the next cell): memoise by identity, so an unchanged file
    // hashes once per process. A changed file moves its change time, which
    // nothing can set back, and misses.
    static MEMO: OnceLock<Mutex<std::collections::HashMap<String, String>>> = OnceLock::new();
    let meta = fs::metadata(path)?;
    let key = format!(
        "{}:{}:{}:{}:{}:{}",
        path.display(),
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec()
    );
    if let Some(hit) = MEMO
        .get()
        .and_then(|memo| memo.lock().ok())
        .and_then(|memo| memo.get(&key).cloned())
    {
        return Ok(hit);
    }
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    let digest = format!("{:x}", hash.finalize());
    let memo = MEMO.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut known) = memo.lock() {
        known.insert(key, digest.clone());
    }
    Ok(digest)
}

/// A hash of the names and contents of the files at or under `paths`, but for those in `skip`.
///
/// Symbolic links are hashed by their target path and never followed: a
/// product's test-hooks tree carries links into the guest root (such as
/// OpenRC's `/etc/runlevels/default/sshd -> /etc/init.d/sshd`), which do not
/// exist at that absolute path on the host.
fn content_hash(paths: &[PathBuf], skip: &BTreeSet<PathBuf>) -> Result<u64> {
    use std::hash::{Hash, Hasher};
    let mut files = Vec::new();
    let mut pending = paths.to_vec();
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("reading '{}'", path.display()))?;
        if meta.is_dir() {
            for entry in
                fs::read_dir(&path).with_context(|| format!("reading '{}'", path.display()))?
            {
                pending.push(entry?.path());
            }
        } else if !skip.contains(&path) {
            files.push(path);
        }
    }
    files.sort();
    // Memoised by the files' identities, as in artifact_digest: the harness
    // sources are re-hashed for every cell's fingerprint, and they do not
    // change mid-run.
    {
        use std::os::unix::fs::MetadataExt;
        use std::sync::{Mutex, OnceLock};
        static MEMO: OnceLock<Mutex<std::collections::HashMap<String, u64>>> = OnceLock::new();
        let mut key = String::new();
        for file in &files {
            let meta = fs::symlink_metadata(file)
                .with_context(|| format!("reading '{}'", file.display()))?;
            key.push_str(&format!(
                "{}:{}:{}:{}:{}:{};",
                file.display(),
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.ctime(),
                meta.ctime_nsec()
            ));
            if meta.file_type().is_symlink() {
                let target = fs::read_link(file)
                    .with_context(|| format!("reading link '{}'", file.display()))?;
                key.push_str(&format!("->{};", target.display()));
            }
        }
        if let Some(hit) = MEMO
            .get()
            .and_then(|memo| memo.lock().ok())
            .and_then(|memo| memo.get(&key).cloned())
        {
            return Ok(hit);
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for file in &files {
            file.hash(&mut hasher);
            let meta = fs::symlink_metadata(file)
                .with_context(|| format!("reading '{}'", file.display()))?;
            if meta.file_type().is_symlink() {
                fs::read_link(file)
                    .with_context(|| format!("reading link '{}'", file.display()))?
                    .hash(&mut hasher);
            } else {
                fs::read(file)
                    .with_context(|| format!("reading '{}'", file.display()))?
                    .hash(&mut hasher);
            }
        }
        let finish = hasher.finish();
        let memo = MEMO.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        if let Ok(mut memo) = memo.lock() {
            memo.insert(key, finish);
        }
        Ok(finish)
    }
}

fn verify_install_ux_split_behavior(remote: &mut Remote) -> Result<String> {
    let probe = remote.run(
        "probing the install helper",
        &format!("/{LAUNCHER} --probe"),
        Budget::Command.get(),
    )?;
    let helper = probe
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix(PROBE_PREFIX))
        .unwrap_or("")
        .trim();
    if helper != format!("/{SPLIT}") {
        bail!(
            "install UX helper mismatch: expected '/{SPLIT}', found '{}'.\nProbe output: {}",
            if helper.is_empty() { "<empty>" } else { helper },
            probe.trim()
        );
    }
    let smoke = remote.run(
        "running the split-pane smoke launch",
        &format!("{SMOKE_ENV}=1 /{LAUNCHER}"),
        Budget::Command.get(),
    )?;
    if !smoke.contains(SPLIT_SMOKE_OK) {
        bail!(
            "split-pane smoke output lacks '{SPLIT_SMOKE_OK}':\n{}",
            smoke.trim()
        );
    }
    Ok("install UX split-pane smoke verified (shell-left + docs-right)".to_string())
}

/// The evidence of a scenario that runs a guest-side script.
fn scenario_evidence(scenario: ScenarioId) -> Result<Evidence> {
    Evidence::of(scenario).with_context(|| format!("{scenario} runs no guest-side script"))
}

/// Boot the install run's disk through an overlay and a copy of its UEFI
/// variables in `run_dir`, so the install run stays as the install left it.
fn installed_vm(
    variant: &Variant,
    install: &InstallRun,
    scenario: ScenarioId,
    run_dir: &Path,
) -> Result<session::Vm> {
    let (disk, vars) = overlay_install(install, run_dir)?;
    session::spawn(VmSpec {
        disk: Some(&disk),
        flavour: install.flavour,
        vars: Vars::Existing(&vars),
        ..VmSpec::new(variant, scenario)
    })
}

/// A copy-on-write disk over the install run's disk and a copy of its UEFI
/// variables, in `run_dir`.
pub(crate) fn overlay_install(install: &InstallRun, run_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    overlay_disk(&install.disk_path, &install.ovmf_vars_path, run_dir)
}

/// The same over any installed disk and its UEFI variables.
fn overlay_disk(installed: &Path, installed_vars: &Path, run_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let disk = run_dir.join(INSTALL_DISK_FILENAME);
    let vars = run_dir.join(INSTALL_OVMF_VARS_FILENAME);
    recqemu::create_overlay(installed, &disk)?;
    fs::copy(installed_vars, &vars)
        .with_context(|| format!("copying the install's UEFI variables '{}'", installed_vars.display()))?;
    Ok((disk, vars))
}

/// Where to look when a scenario fails.
fn failure_hints(scenario: ScenarioId) -> &'static [&'static str] {
    match scenario {
        ScenarioId::BuildPreflight => {
            &["the test-base-rootfs ISO or the kernel predates the variant's contract: rebuild them"]
        }
        ScenarioId::TestLiveSsh => &[
            "the ISO is not built or is corrupted",
            "the kernel panics, or the live initramfs cannot find the live medium",
            "the UEFI firmware finds no boot entry",
        ],
        ScenarioId::TestInstallBase => &[
            "a tool is missing from the variant's packages or the builder's live tools",
            "a tool is on PATH but fails to run (a missing library)",
        ],
        ScenarioId::Install => &[
            "recpart, recstrap, recfstab, recchroot or recsetup failed",
            "the disk is too small or partitioning failed",
            "the boot loader or the slot entries were not written",
        ],
        ScenarioId::TestInstalledBoot => &[
            "the boot loader entry, kernel or installed initramfs on the ESP is wrong",
            "kernel modules for the disk are missing",
        ],
        ScenarioId::AutomatedLogin => &[
            "no getty on the serial console",
            "root's password was not set by the install",
        ],
        ScenarioId::Runtime => &[
            "a tool is missing from the variant's packages",
            "PATH is misconfigured",
        ],
        ScenarioId::OtherRoot => &[
            "the base lacks recab (a rootfs tool), or the A/B boot step did not install its recab-started service",
            "the installed initramfs did not lock the booted root or mount the other root read-write",
            "recab-started did not run once startup finished, so the default did not move",
            "one-shot boot variables were not kept in the UEFI variable store",
        ],
        ScenarioId::DesktopBoot => &[
            "the desktop system lacks a package its session needs (the desktop lock)",
            "the display manager did not start, or its autologin found no session",
            "a desktop package's setup (accounts, caches, services) did not run in the rootfs recipe",
            "a desktop app is missing, or was compiled against another Qt than the desktop ships",
        ],
        ScenarioId::Login => &[
            "the login-screen group is not installed, or its service is not enabled (display-manager.service, the default runlevel)",
            "reclogind gave up after three greeter failures: its reason is in the system log and on console 1",
            "the account reclogin is missing, so the greeter cannot start",
            "a group still pins an SDDM package or file: regenerate the pins (cargo xtask base lock, base groups)",
            "console 1's getty is still masked (plasma's configure)",
        ],
        ScenarioId::InstallGuards => &[
            "recsetup ran the boot request on a partition of the second disk: the medium's recsetup or recab has no root B check (the 1.0 medium has none)",
            "the configuration finished before the kill: recsetup's steps after the time zone ran faster than the poll; run it again",
            "the live system has no sfdisk, mkfs.ext4, setsid or losetup (the builder's live tools)",
        ],
        ScenarioId::Encrypted => &[
            "no question on the serial console: the boot entry names no console=ttyS0, or the initramfs was built before it asked on every console",
            "the keymap warning: the initramfs carries no de.bmap (recinit compiles them from the rootfs's kbd)",
            "the keyboard never opened the disk: look at keyboard-prompt.png and keyboard-refused.png in the run folder for the layout the prompt names",
            "/var or the other root is not on a mapping: the booted root's /usr/lib/recab/disk.key does not open it (key slot 2)",
        ],
        ScenarioId::GroupMirrorFallback => &[
            "the mirror does not hold every file printing pins: run cargo xtask mirror sync, then mirror check",
            "Recipe did not fall back on a 404, or prints no mirror detail line (tools/recipe, the mirror fallback)",
            "the guest has no route to the internet (its default gateway, DNS)",
        ],
        ScenarioId::Release10CacheWorkaround => &[
            "the install run is not of the published 1.0: install it with --release-run <the 1.0 release run> --flavour desktop",
            "the published 1.0 parts are not reachable from the guest (github.com, its default gateway, DNS)",
            "the unpacked parts are not world-readable: the note's chmod -R a+rX line is needed",
        ],
        ScenarioId::LateUpdateFrom10 => &[
            "the install run is not an A/B install of the published 1.0",
            "the newest release build has no serial above 1, or lacks base.tar.zst, recipes.tar.zst, boot.tar.zst or its parts",
            "the 1.0 Recipe read the release's groups: the base must ship usr/lib/recipe/release-recipes empty (distro/builder/src/update_release.rs)",
            "recupdate refused the parts folder (its serial check), or Recipe did not read RECIPE_CACHE_DIR",
        ],
        ScenarioId::MachineState | ScenarioId::MachineStateMutable => &[
            "the installed initramfs did not mount the overlay on /etc (see /run/recab/settings and the boot log)",
            "a tool wrote outside /etc, or the install lacks tzdata, NetworkManager or CUPS it was expected to have",
            "recab merge read / instead of /run/recab/booted, or did not bind it again",
        ],
        ScenarioId::MachineStateUpdate => &[
            "Recipe did not add the release's system account to the running /etc and the root's own files",
            "recab update did not save before-<serial>, or printed no hidden_settings event",
            "the initramfs did not apply the restore or reset line in /var/lib/recab/etc/requests",
        ],
        ScenarioId::MutableUpdate => &[
            "recupdate apply failed or printed a failed event: its own output is in the error; the channel is the run's throwaway key and local address",
            "the ESP is mounted read-only at /boot or the EFI variables cannot be written, so the new entry could not become the default",
            "Recipe did not keep the user's edited /etc file or did not write the release's version beside it as <file>.recipe-new",
            "the new entry is not the one systemd-boot started (LoaderEntrySelected), or loader.conf and LoaderEntryDefault disagree",
        ],
        ScenarioId::AppUpdate => &[
            "the installed release carries no firefox, or a base from before release 1.4 (no /usr/lib/recipe/own-programs.json)",
            "the guest has no route to the internet: the first install of firefox takes its packages from upstream or the LevitateOS mirror",
            "Recipe refused the good list: its line is in the error (tools/recipe/src/program_updates.rs)",
            "Recipe ignored the list it kept: /var/lib/recipe/signed or a folder above it is not root's alone (tools/recipe/src/program_updates.rs)",
        ],
        ScenarioId::MachineState10 => &[
            "the published 1.0 could not be downloaded from GitHub, or its installer failed on this host (the from-1.0 folder of the run)",
            "--install-run names an install that is not an A/B desktop install of the published 1.0",
            "the candidate's base does not carry usr/bin/recab (D8), so the 1.0 Recipe could not replace it",
            "the new recab's copy does not apply the retired list to the other root",
        ],
        ScenarioId::SettingsFallback => &[
            "the shipped-settings entry is missing, or the initramfs ignored recab.settings=temporary",
            "the initramfs did not copy the stored account files into the temporary upper, or did not check them",
            "the initramfs did not set aside or remove the from-root paths before mounting the overlay",
        ],
        ScenarioId::Update => &[
            "a published release or the public channel could not be downloaded, or does not verify against distro/keys/release",
            "the published ISO's installer failed on this host (see the from-<serial> folder's serial logs)",
            "the catalog program did not install: the guest needs a route to the internet (its default gateway, DNS)",
            "the old system's recab update or recupdate apply failed: update.log in the from-<serial> folder",
            "the second step of an update from 1.0 failed: finish.log there; recipe --system release-state --json names the groups that are left",
            "the base-move check could not run: recipe --system check-libraries is missing or failed (after-update.json)",
        ],
        ScenarioId::ColdFetch => &[
            "the distro has no published release: the channel file channels/<os>/stable.json is missing in LevitateOS/releases (publish first)",
            "a package part answered an HTTP error, or is not where the signed manifest says: the message names its URL and status",
            "a part's SHA-256 is not the signed manifest's: the part was replaced or damaged after the manifest was signed",
            "recupdate on the medium could not verify the manifest against the keys the medium ships (/usr/share/levitate/release-keys), or the guest has no route to the internet",
        ],
        ScenarioId::UpdateBridge => &[
            "the published 1.0 could not be downloaded from GitHub: run on a host with network access to LevitateOS/releases",
            "the local 1.1 build is not newer than the published 1.0: raise release_serial and build the release",
            "the release asset or bridge.json did not reach the old key: the 1.0 system must trust the manifest's signer, and the 1.1 base must carry the committed keys under usr/share/levitate/release-keys (distro/keys/release and the scenario's /run/bridge-keys)",
            "the updated system did not follow a channel signed only by the new key: its key folder must hold that key after the update",
            "the fetched release was not verified offline: recupdate must use the cached release and the remembered revocation list, not the channel (tools/recupdate/src/release.rs and apply.rs)",
            "the old recab did not hand RECUPDATE_SKIP_REVOCATION_CHECK on, or the new recupdate did not refuse an unchecked revocation list: tools/recab/src/update.rs and tools/recupdate/src/trust.rs",
            "a 1.1 install failed with the old key retired: the medium's release.json must be signed by the old key and the base must still trust old, new and root; after revocation the medium must be signed by the new key and install online or from a local parts folder",
        ],
        ScenarioId::ChannelTrust => &[
            "the recupdate this checkout builds did not compile: cargo build -p recupdate",
            "the published 1.0 recupdate could not be downloaded from LevitateOS/releases, or cannot run on this host: pass --old-recupdate PATH",
            "the key folder, revocation list or channel got a rule wrong: tools/recupdate/src/trust.rs, and the case name in the log names the rule",
        ],
        ScenarioId::ChannelCompat10 => &[
            "the published <os>-1 base could not be downloaded from LevitateOS/releases",
            "the 1.0 recupdate is static musl, so a glibc host is not the problem: if it cannot execute here, the error from `--version` names the reason (wrong architecture or a damaged binary); pass --os for the other OS or run it where it executes",
            "a channel written the new way is refused: keep every new field optional and the stable channel's .sig one line until the cut-off (distro/keys/release/README.md)",
        ],
        ScenarioId::Container => &[
            "the container product was not built: cargo xtask build container acorn",
            "the archive's sidecar digest does not match the OCI manifest inside acornoci.oci.tar (distro/builder/src/container.rs, pack_oci)",
            "Podman is missing or cannot load/run the image on this host: check `podman --version` and the run log",
            "the container's /etc/os-release differs from the AcornOS contract, or recmcp/Recipe/the acorn account are missing from the image (distro/builder/src/container.rs, installed-system.rhai)",
        ],
        ScenarioId::ReleaseMedia => &[
            "the release initramfs has test hooks: recinit rendered test_hooks.fragment for a release /init (the combiner passes test_hooks only to test products)",
            "the release overlay enables sshd or carries the serial test profile (live-overlay.rhai must not; test-hooks.rhai does)",
            "the release UKIs force video= (release.rs shared_tokens)",
            "sshd did not start after the live-help steps: /run/sshd is missing (installed-system.rhai sshd_runtime_dir)",
        ],
        ScenarioId::BusyboxReproducible => &[
            "busybox-static.rhai leaves something to the build's time, path or environment (compare work-1.busybox and work-2.busybox)",
            "the release's sources.json has no busybox or build entries, or their mirror URLs are not published (cargo xtask release sources <distro>)",
            "busybox-static.rhai or busybox/ changed since the release's commit: rebuild the release from this checkout",
        ],
        ScenarioId::InterruptedChange => &[
            "the install run is not a mutable install: install with --mode mutable",
            "the watch loop missed a point three times: the change ran faster than the loop; run it again",
            "Recipe did not write the journal before the change, or recover did not undo or finish it (tools/recipe src/system/journal.rs)",
            "the install medium has no recipe, or it predates recover",
            "the guest has no route to the internet for the catalog install (its default gateway, DNS)",
        ],
        ScenarioId::AbBadBootFiles => &[
            "recab wrote the other root's entry without rd.emergency=reboot (entry.rs TRIAL_OPTION, boot.rs copy_slot), or the default root's with it",
            "the installed initramfs's fail() did not reboot on rd.emergency=reboot (recinit init_installed.template)",
            "recinit-boot is missing in the installed initramfs, or the kernel did not read the archive the script added to it",
            "recab started reconciled the trial option although no A/B root is the bootable default (boot.rs reconcile_trial)",
        ],
        ScenarioId::AbHeldBack => &[
            "recab started made the root the default although a service failed that did not fail on the default root (ab.rs started, proven.rs new_failures)",
            "no /var/lib/recab/last-good.json from the default root's start: the baseline was never written",
            "recab keep wrote the baseline while startup still ran, or started dropped kept",
            "the guest has no route to the internet for the Recipe install (its default gateway, DNS)",
        ],
        ScenarioId::AbUnhealthyOther => &[
            "recab started did not run the other root's checks or did not cache them in /run/recab/other-health.json",
            "recab status ran e2fsck instead of reading the cached checks",
            "boot-other picked the other root without the checks, or --unchecked still refused",
            "recab other-check did not record writing.by in /var/lib/recab/other.json",
        ],
        ScenarioId::Session => &[
            "the install run was made by the tools, not through the install screen: install with --driver ui (only that makes the user scenario)",
            "the login screen's focus order changed: the harness presses Enter on the user list, types the password, presses Enter (tools/reclogin/docs/how-it-works.md)",
            "the session started but its desktop, PipeWire or WirePlumber did not: see 2-session.png and the user's journal",
            "AcornOS: XLibre does not drive the VM's display (virtio-gpu): see 2-session.png and /var/log/Xorg.0.log",
            "the privilege tool lets the user in without a password (a sudo NOPASSWD or doas nopass rule) or not at all (not in wheel)",
        ],
        ScenarioId::SuspendLock => &[
            "the install run was made by the tools, not through the install screen: install with --driver ui (only that makes the user scenario)",
            "the login screen's focus order changed: the harness presses Enter on the user list, types the password, presses Enter (tools/reclogin/docs/how-it-works.md)",
            "the session did not lock across the suspend: the desktop's inhibitor never took the lock (lxqt-session's LockScreenManager, or KScreenLocker on LevitateOS), or the domain has no S3 suspend (the scenario's own <pm> entry)",
            "the domain never reported pmsuspended: the guest has no suspend path (elogind/systemd suspend through the kernel's S3), or the suspend arrived before the harness polled for it",
            "after the wake the lock screen never took the password: see the numbered screenshots and the user's journal; on AcornOS a missing setuid bit on xscreensaver-auth locks the screen without a way back",
            "a wrong password unlocked the session: the locker never engaged, so the check passed vacuously before the suspend",
        ],
        ScenarioId::GuestSession => &[
            "the install run is a base install: install with --flavour desktop (only a desktop has the login screen)",
            "no guest session started: reclogind's guest code (stage 7) or automatic login (stage 6) failed; read reclogind's log in the error and record the bug in docs/v1.0.0-issues.md",
            "pkcheck allowed a system action for the guest: a polkit rule file sorts before 00-reclogin-guest.rules, or the guest's rule lacks the action",
            "the guard did not log 'Guest is off': guest::rules_first in tools/reclogin src/bin/reclogind/guest.rs",
            "AcornOS: reclogind's lines are not in syslog (logread or /var/log/messages)",
        ],
        ScenarioId::AbLock => &[
            "Recipe did not take /run/lock/recab.lock before change.lock, or wrote no holder line",
            "recab merge did not print the holder while it waited (target.rs lock)",
            "a process still holds recab's lock after Recipe and copy ended: a passed descriptor leaked",
            "a ginux CLI, guard or helper held the passed lock while Recipe ran: Recipe must set FD_CLOEXEC on the adopted descriptor before it starts a program (tools/recipe/src/bin/recipe/recab_lock.rs adopt)",
            "the guest has no route to the internet for the Recipe install (its default gateway, DNS)",
        ],
        ScenarioId::AbOlderRoot => &[
            "something copied the running system over the older root before Recipe's install into it",
            "boot-other picked the older root without --older (tools/recab src/ab.rs require_not_older)",
            "recab merge did not put the other root's own program back (tools/recab src/copy.rs)",
            "a change dropped with --fresh came back: a leftover in /var/lib/recab/combine, or Recipe wrote it again",
            "the guest has no route to the internet for the Recipe installs (its default gateway, DNS)",
        ],
        ScenarioId::AbCombine => &[
            "recab merge did not compare both roots with the base, or merged a clash without --take (tools/recab src/copy.rs)",
            "a program's file changed by hand did not make its update in the other root a clash, or the answer did not put the update back (tools/recab src/copy.rs in_the_way)",
            "recipe replay did not wait on the change lock, so the kill did not land in it",
            "the second recab merge did not finish from the saved plan in /var/lib/recab/combine",
            "the guest has no route to the internet for the Recipe installs (its default gateway, DNS)",
        ],
        ScenarioId::FirmwareEntryPrepopulated => &[
            "virt-fw-vars (python3-virt-firmware) is missing on the host, or its JSON form changed",
            "recboot appended its entry after the foreign Boot0000 instead of putting it first",
            "recboot encoded the device path (partition number, start, size, PARTUUID) or the description differently",
        ],
        ScenarioId::SharedEspForeignFallback => &[
            "recab init wrote its loader over another system's EFI/BOOT/BOOTX64.EFI",
            "recab init did not refuse when the entry cannot be written and the fallback is foreign (section 3)",
            "--take-fallback did not move the foreign file to BOOTX64.EFI.<ID>-saved",
            "OVMF started the disk's fallback, not the entry (BootCurrent): QEMU's fw_cfg boot order",
        ],
        ScenarioId::LoaderRefresh | ScenarioId::LoaderRefreshSameVersion | ScenarioId::LoaderRefreshUserEntry => &[
            "the published 1.0 could not be downloaded from GitHub, or the release build is missing",
            "recboot-refresh did not run after the proven boot (unit or OpenRC service not enabled in the base)",
            "the 1.0 loader is not in recboot's shipped-loaders list, so EFI/systemd/ counts as foreign",
            "the refresh used the strictly-newer rule on the first run, or changed a hand-made entry for EFI/systemd/",
        ],
        ScenarioId::EspChecks => &[
            "recsetup plan does not run recboot's install-level ESP check",
            "--esp-type-any is not passed through to recab init",
            "recboot refresh on a running system refuses the type instead of warning",
        ],
        ScenarioId::BootOtherNoEfivars => &[
            "recab boot-other took a failed EFI variable write for success (exit 0)",
            "recab update did not report next_boot choose-in-menu with read-only variables",
            "systemd-boot's menu is not on the serial console, or Space did not open the menu",
            "recab started did not write the default into loader.conf when the variables are read-only",
        ],
        ScenarioId::EspPrivate => &[
            "recfstab copied the live mount's fmask=0022,dmask=0022 into the new install",
            "recboot refresh did not rewrite a mutable 1.0 fstab line, or rewrote it twice",
            "the new recab's fstab::for_slot did not rewrite the /boot line on the second A/B update",
        ],
        ScenarioId::OtherRootGuard => &[
            "recab merge or update did not put back what the other root had of its own (tools/recab src/copy.rs)",
            "Recipe did not call recab other-check and other-written around its writes",
            "recab update did not compare the channel's serial before step 1",
            "the guest has no route to the internet for the Recipe installs (its default gateway, DNS)",
        ],
        ScenarioId::RecmcpMorning => &[
            "the user unit recmcp-connect.path is not enabled, or does not watch where the program appeared",
            "a program's own list command says something else than it did when this was written",
            "the guest has no route to the internet for the programs' downloads",
            "mcp.log in the run folder has every request and answer",
        ],
        ScenarioId::RecmcpOneRoot | ScenarioId::RecmcpLimits => &[
            "recmcp allows or refuses something else than docs/full-systems.md in tools/recmcp says",
            "a refusal names another command than the person needs, or more than one",
            "mcp.log in the run folder has every request and answer",
        ],
        ScenarioId::AgentLook => &[
            "agent-look-report.txt in the run folder has what each attempt printed as an ordinary program, with no_new_privs alone and inside the walls",
            "`unknown` is mostly an attempt that fails for an ordinary program too: the script may need the fix",
            "`broken` is a way out of the walls: a finding about docs/ai-accounts.md, section 14",
        ],
        ScenarioId::AgentMark => &[
            "agent-mark-report.txt in the run folder has what each probe observed, its control and its reason",
            "`unknown` is mostly a control that failed: the probe could not tell, and the script may need the fix",
            "a core probe that is `broken` is a finding about docs/ai-accounts.md on this system",
        ],
        ScenarioId::RecmcpEvents => &[
            "the account cannot read the system's journal",
            "recab says what became of a root in other words than recmcp reads",
            "mcp.log in the run folder has every request and answer",
        ],
        ScenarioId::Firewall => &[
            "docs/recfirewall.md says what recfirewall does at each step; mcp.log in the run folder has every request and answer",
            "the guest has no `ip netns`, veth or br_netfilter: the other machines are namespaces in the guest",
        ],
        ScenarioId::FirewallUpdate => &[
            "update.log in the run folder has what the update printed",
            "recfirewall's taking over (tools/recfirewall/src/firewalld.rs) or recipes/firewall.rhai",
        ],
        ScenarioId::FirewallContainers => &["no recipe installs a container program"],
        ScenarioId::FirewallAgent => &[
            "improve recmcp's tool descriptions or recfirewall's answers, never the question",
            "the sessions are kept in the run folder",
        ],
        ScenarioId::RecmcpAgent => &[
            "the model looked around by itself first: improve recmcp's instructions or its tool descriptions, never the question",
            "the key is not valid any more, or the guest has no route to the internet",
            "the sessions are kept in the run folder",
        ],
    }
}

fn print_failure(scenario: ScenarioId, err: &anyhow::Error) {
    eprintln!();
    eprintln!(
        "{} {} FAILED: {}",
        "[FAIL]".red().bold(),
        scenario.title(),
        scenario.key()
    );
    eprintln!();
    eprintln!("  Error: {:#}", err);
    eprintln!();
    eprintln!("  Common causes:");
    for hint in failure_hints(scenario) {
        eprintln!("    - {hint}");
    }
    eprintln!();
}
