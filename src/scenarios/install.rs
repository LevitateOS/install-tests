//! The install scenario's installation, by one of two drivers. `tools` (the
//! default, [`install`]): the shipped tools, run over SSH in the live system in
//! the order the live install docs give them (recpart, recstrap, recfstab,
//! recsetup), with test-specific choices supplied as inputs. `ui`
//! ([`install_ui`], `--driver ui`): the install screen's four apps, each started
//! over `ssh -tt` in a 120x40 vt100 terminal and driven by its real story (the
//! `"real": true` story in its package.json) with the disk, mode, user,
//! passwords and hostname filled in; it makes the user `scenario` with the
//! throwaway password [`UI_PASSWORD`], masked in every log. Design:
//! docs/production-readiness-designs/21-testing-and-ci.md, part 3a.

use anyhow::{Context, Result};
use recinit::live::{INITRAMFS_INSTALLED_ISO_PATH, KERNEL_ISO_PATH, LIVE_MEDIA_DIR};
use recpart::InstallMode;
use recpart::types::{ApplyResult, CONFIRM_TOKEN, DiskListResult};
use recqemu::shell_quote;
use recshuttle::Remote;
use std::path::Path;

use crate::budget::Budget;
use crate::channel::Channel;

use distro_contract::Variant;

/// Kernel console arguments for the installed system: the screen and the
/// serial port the tests read.
pub(super) const VGA_CONSOLE: &str = "console=tty0";
pub(super) const SERIAL_CONSOLE: &str = "console=ttyS0,115200n8";

/// A workaround run in the live system on the extracted target before
/// recsetup, for a defect of an older published installer. The script gets
/// the target path as `$1`.
pub struct BeforeSetup<'a> {
    pub what: &'a str,
    pub script: &'a str,
}

/// What the test system needs beyond the shipped tools.
pub struct TestSystem<'a> {
    pub mode: InstallMode,
    pub root_password: &'a str,
    pub flavour: distro_contract::profile::Flavour,
    /// The release run directory (`release.json` and the `parts-*.tar.zst` files), whose
    /// parts the installer fetches from a local signed channel; the desktop flavour only.
    /// `None`: no local channel at all. The live system fetches the parts from the public
    /// servers with the keys the medium ships and no override (`cold-fetch`).
    pub release_dir: Option<&'a Path>,
    pub before_setup: Option<BeforeSetup<'a>>,
}

/// Install onto the guest's first writable disk and leave it mounted at the
/// install target. Returns the target and the number of steps run.
pub fn install(
    remote: &mut Remote,
    variant: &Variant,
    system: &TestSystem<'_>,
) -> Result<(String, usize)> {
    let mut steps = 0usize;
    let mut run = |what: &str, cmd: String, budget: Budget| -> Result<String> {
        eprintln!("    -> {what}");
        steps += 1;
        remote.run(what, &cmd, budget.get())
    };

    let disk = install_disk(&run("List disks", "recpart list-disks --json".to_string(), Budget::Stage)?)?;

    let applied: ApplyResult = serde_json::from_str(&run(
        "Partition, format and mount (recpart)",
        format!(
            "recpart apply --disk {} --mode {} --confirm {CONFIRM_TOKEN} --json",
            shell_quote(&disk),
            system.mode
        ),
        Budget::Stage,
    )?)
    .context("parsing recpart apply JSON")?;
    let target = applied.handoff.install_target.clone();
    let t = shell_quote(&target);

    run("Extract rootfs (recstrap)", format!("recstrap --force {t}"), Budget::Stage)?;
    run(
        "Generate fstab (recfstab)",
        format!(
            "recfstab {t} >> {}",
            shell_quote(&format!("{target}/etc/fstab"))
        ),
        Budget::Stage,
    )?;
    if let Some(hook) = system.before_setup.as_ref() {
        run(
            hook.what,
            format!("sh -c {} sh {}", shell_quote(hook.script), shell_quote(&target)),
            Budget::Stage,
        )?;
    }
    // Every medium extracts the same base system; the release medium also
    // carries the default software set, which recsetup's software step below
    // installs through Recipe.
    let list = shell_quote(&format!("{}/list", install_tools::DEFAULT_SET_DIR));
    let carries = run(
        "Verify the selected medium's default software set",
        format!("if [ -f {list} ]; then echo yes; else echo no; fi"),
        Budget::Stage,
    )?;
    let desktop = system.flavour == distro_contract::profile::Flavour::Desktop;
    anyhow::ensure!(
        (carries.trim() == "yes") == desktop,
        "the selected {} installer {} a default software set",
        system.flavour,
        if desktop { "lacks" } else { "carries" }
    );
    // Exercise the shipped setup frontend. It installs the medium's default
    // software set through Recipe (when the medium carries one), delegates
    // filesystem policy to the setup program installed by the system recipe
    // and, for A/B, the boot layout to recab (in the extracted base).
    let mut setup = format!(
        "recsetup apply --root {t} --hostname {} --root-password --passwords-stdin --machine-id --boot {} --kernel {} --options {}",
        shell_quote(&variant.contract.identity.default_hostname),
        system.mode,
        shell_quote(&format!("{LIVE_MEDIA_DIR}/{KERNEL_ISO_PATH}")),
        shell_quote(&format!("{VGA_CONSOLE} {SERIAL_CONSOLE}")),
    );
    // The installed system's initramfs, the ISO carries
    // it beside its own live one (that one only finds the live medium); recsetup
    // defaults to it, named here so the scenario fails loudly if the ISO lacks it.
    setup.push_str(&format!(
        " --initrd {}",
        shell_quote(&format!("{LIVE_MEDIA_DIR}/{INITRAMFS_INSTALLED_ISO_PATH}"))
    ));
    match system.mode {
        InstallMode::Ab => {
            let slots = &applied.handoff.mode_context;
            let a = slots
                .slot_a_device
                .as_ref()
                .context("recpart reported no root A device")?;
            let b = slots
                .slot_b_device
                .as_ref()
                .context("recpart reported no root B device")?;
            setup.push_str(&format!(
                " --slot-a {} --slot-b {}",
                shell_quote(a),
                shell_quote(b)
            ));
        }
        InstallMode::Mutable => {
            let device = &applied
                .handoff
                .mount_map
                .iter()
                .find(|m| m.path == target)
                .context("recpart mounted no root filesystem")?
                .device;
            setup.push_str(&format!(" --root-device {}", shell_quote(device)));
        }
    }
    let passwords = format!(
        "printf '%s\\n' {}",
        shell_quote(&format!("root:{}", system.root_password))
    );
    // The release medium carries no package cache: recsetup's software step fetches the
    // release's parts with `recupdate fetch-parts`. The scenario gives it a channel on the
    // host, signed with a throwaway key that is the only one the live system trusts for
    // this run (recsetup hands its environment on to recupdate).
    let mut channel = None;
    let mut env = String::new();
    if desktop && system.release_dir.is_none() {
        // Nothing of the host is involved: no channel, no key, no override. Say so in the
        // live session, and that no part is there yet, so the software step has to fetch all.
        run(
            "The live session carries no RECUPDATE_* override",
            "! env | grep -q '^RECUPDATE_'".to_string(),
            Budget::Command,
        )?;
        let list = run(
            "Every package part is still to be fetched (empty caches)",
            "recupdate fetch-parts --list".to_string(),
            Budget::Stage,
        )?;
        let list: serde_json::Value =
            serde_json::from_str(list.trim()).context("parsing `recupdate fetch-parts --list`")?;
        let parts = list["parts"].as_array().context("fetch-parts --list names no parts")?;
        anyhow::ensure!(!parts.is_empty(), "the release medium's manifest lists no package part");
        if let Some(part) = parts.iter().find(|p| p["present"] == true) {
            anyhow::bail!("the part {} is already present in the live session before any fetch", part["name"]);
        }
    }
    if let (true, Some(release_dir)) = (desktop, system.release_dir) {
        let gateway = run(
            "Find the host address the live session reaches (its default gateway)",
            "ip -4 route show default | awk '{print $3; exit}'".to_string(),
            Budget::Command,
        )?;
        let started = Channel::start(release_dir, &gateway)?;
        run(
            "Trust the run's throwaway release key in the live session",
            started.guest_setup(),
            Budget::Command,
        )?;
        env = format!("{} ", started.guest_env());
        // A part that is missing must stop the software step with the way forward: the
        // folder holds the signed manifest and none of the parts. recsetup keeps nothing
        // of a step that failed, so the real run below starts the same plan.
        let folder = shell_quote(started.guest_manifest_dir());
        run(
            "A missing package part stops recsetup with the way forward",
            format!(
                "out=$({passwords} | {env}{setup} --parts-from {folder} 2>&1); rc=$?; printf '%s\\n' \"$out\"; \
                 [ \"$rc\" -ne 0 ] && printf '%s\\n' \"$out\" | grep -q 'Parts still to fetch: parts-' \
                 && printf '%s\\n' \"$out\" | grep -q -e '--parts-from DIR'"
            ),
            Budget::Stage,
        )?;
        channel = Some(started);
    }
    // Without a local channel the output is kept: it carries recsetup's reason when a part
    // cannot be fetched, and a part that was "already unpacked" was not fetched at all.
    let public = desktop && system.release_dir.is_none();
    let redirect = if public { " 2>&1" } else { "" };
    let output = run(
        "Configure and boot the installed system (recsetup)",
        format!("{passwords} | {env}{setup}{redirect}"),
        Budget::Setup,
    )?;
    if public {
        anyhow::ensure!(
            !output.contains("already unpacked"),
            "recsetup's software step found a package part already unpacked in a cold session:\n{output}"
        );
    }
    drop(channel);
    Ok((target, steps))
}

/// The disk to install to, from `recpart list-disks --json`: the first writable disk that
/// is not the install medium.
fn install_disk(list_json: &str) -> Result<String> {
    let disks: DiskListResult = serde_json::from_str(list_json).context("parsing recpart list-disks JSON")?;
    Ok(disks
        .disks
        .iter()
        .find(|d| !d.read_only && !d.install_medium)
        .context("recpart lists no writable disk to install to")?
        .target
        .path
        .display()
        .to_string())
}

/// The user `install --driver ui` creates, an administrator, which `session` logs in as.
pub const UI_USER: &str = "scenario";
/// The user's password: a fixed throwaway that exists only on scenario disks
/// (testing/install-tests/README.md). Every log the ui driver writes shows `***` instead.
pub const UI_PASSWORD: &str = "scenario-test-only";
/// The install state file the install screen's apps share (`@levitate/install-state`).
const INSTALL_STATE: &str = "/run/install/state.json";

/// Install the way a person does: the install screen's apps, in order, each driven over its
/// own `ssh -tt` terminal by its real story (`"real": true` in the app's package.json), with
/// the disk, mode, user, passwords and hostname filled in. Before an app, its step must be
/// missing from the install state file (so a check that cannot fail is caught); after it,
/// the step must be there, and the setup step must name the user [`UI_USER`]. Typed text
/// that only echoes cannot pass: the file is read over a separate SSH connection. Leaves
/// the target mounted, as [`install`] does. Returns the target and the steps run.
pub fn install_ui(
    remote: &mut Remote,
    variant: &Variant,
    system: &TestSystem<'_>,
    run_dir: &Path,
) -> Result<(String, usize)> {
    use crate::pty::PtySession;
    use crate::story::{self, Waits};
    use distro_builder::tui_apps::Workspace;
    use std::collections::BTreeMap;

    let workspace = Workspace::load(&variant.repo_root)?;
    let disk = install_disk(&remote.run("listing the disks", "recpart list-disks --json", Budget::Stage.get())?)?;
    let values: BTreeMap<&str, String> = BTreeMap::from([
        ("disk", disk.clone()),
        ("mode", system.mode.to_string()),
        ("user", UI_USER.to_string()),
        ("password", UI_PASSWORD.to_string()),
        ("root_password", system.root_password.to_string()),
        ("hostname", variant.contract.identity.default_hostname.clone()),
    ]);
    remote.run(
        "starting with no install state",
        &format!("rm -f {}", shell_quote(INSTALL_STATE)),
        Budget::Command.get(),
    )?;

    // The desktop medium fetches its package parts from a channel on the host, as in [`install`].
    let desktop = system.flavour == distro_contract::profile::Flavour::Desktop;
    let mut channel = None;
    let mut env = String::new();
    if let (true, Some(release_dir)) = (desktop, system.release_dir) {
        let gateway = remote.run(
            "finding the host address the live session reaches",
            "ip -4 route show default | awk '{print $3; exit}'",
            Budget::Command.get(),
        )?;
        let started = Channel::start(release_dir, &gateway)?;
        remote.run("trusting the run's throwaway release key", &started.guest_setup(), Budget::Command.get())?;
        env = format!("{} ", started.guest_env());
        channel = Some(started);
    }

    let mut steps = 0usize;
    for app_name in distro_contract::install_ux::APPS {
        let step_name = match *app_name {
            "disk-plan" => "disk",
            "base-system" => "base",
            "system-setup" => "setup",
            "boot-setup" => "boot",
            other => anyhow::bail!("the install screen lists the app {other}, which the ui driver has no state step for"),
        };
        let app = workspace
            .apps
            .iter()
            .find(|app| app.name == *app_name)
            .with_context(|| format!("no app {app_name} under tools/tui"))?;
        let real: Vec<_> = app.inspect.stories.iter().filter(|s| s.real).collect();
        let [story_spec] = real.as_slice() else {
            anyhow::bail!(
                "{app_name} has {} real stories (\"real\": true in its package.json); the ui driver needs exactly one",
                real.len()
            );
        };
        eprintln!("    -> {app_name}: '{}'", story_spec.name);
        steps += 1;

        let before = read_state(remote)?;
        anyhow::ensure!(
            before["steps"].get(step_name).is_none(),
            "the install state file already holds the {step_name} step before {app_name} ran: the check would pass without the app"
        );

        let mut command = String::from("stty cols 120 rows 40 2>/dev/null; ");
        command.push_str(&format!(
            "export TERM={}; export LEVITATE_TUI_IDLE=1; exec env ",
            distro_contract::install_ux::PANE_TERM
        ));
        command.push_str(&env);
        for (key, value) in &story_spec.env {
            command.push_str(&format!("{key}={} ", shell_quote(&story::fill(value, &values)?)));
        }
        command.push_str(app_name);
        for arg in &story_spec.args {
            command.push(' ');
            command.push_str(&shell_quote(&story::fill(arg, &values)?));
        }
        let ssh = remote.terminal_command(&command);
        let mut argv = vec![ssh.get_program().to_string_lossy().into_owned()];
        argv.extend(ssh.get_args().map(|a| a.to_string_lossy().into_owned()));
        let mut session = PtySession::spawn(app_name, run_dir, &argv, &[], 120, 40)?;
        let waits = Waits::with_long(Budget::Setup.get());
        let replayed = story::replay(&mut session, story_spec, &values, waits, |_| Ok(()));
        let transcript = match &replayed {
            Ok(steps) => story::transcript(app_name, steps),
            Err(err) => format!("# {app_name}\n\nFAILED: {}\n", story::mask(&format!("{err:#}"), &[UI_PASSWORD])),
        };
        std::fs::write(run_dir.join(format!("ui-{app_name}.log")), transcript)
            .with_context(|| format!("writing the {app_name} transcript"))?;
        session.finish()?;
        replayed.map_err(|err| anyhow::anyhow!(story::mask(&format!("{err:#}"), &[UI_PASSWORD])))?;

        let after = read_state(remote)?;
        let result = &after["steps"][step_name]["result"];
        anyhow::ensure!(
            result.is_object(),
            "{app_name} ended its story but the install state file has no {step_name} step"
        );
        if step_name == "setup" {
            anyhow::ensure!(
                result["user"].as_str() == Some(UI_USER),
                "the setup step names the user {:?}, not {UI_USER}",
                result["user"]
            );
        }
        if step_name == "disk" {
            anyhow::ensure!(
                result["mode"].as_str() == Some(system.mode.to_string().as_str()),
                "the disk step installed {:?}, not {}",
                result["mode"],
                system.mode
            );
        }
    }
    drop(channel);
    let state = read_state(remote)?;
    let target = state["steps"]["disk"]["result"]["target"]
        .as_str()
        .context("the install state file's disk step names no target")?
        .to_owned();
    Ok((target, steps))
}

/// The install state file, read over its own SSH connection; no file is no steps.
fn read_state(remote: &mut Remote) -> Result<serde_json::Value> {
    let text = remote.run(
        "reading the install state file",
        &format!("cat {} 2>/dev/null || echo '{{\"steps\":{{}}}}'", shell_quote(INSTALL_STATE)),
        Budget::Command.get(),
    )?;
    serde_json::from_str(text.trim()).context("the install state file is not JSON")
}
