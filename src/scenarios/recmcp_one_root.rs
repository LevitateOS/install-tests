//! recmcp-one-root: what an agent may do on an installation with one root,
//! where every change goes into the running system.
//!
//! On AcornOS the commands are doas's and OpenRC's, and recmcp's own log
//! stands for the journal. There a service is also stopped and started, and one
//! that starts with the computer and is stopped is listed as such, and one that
//! does not start is answered with the error.
//!
//! On a mutable base install (a disposable overlay, kept for both boots), with
//! an account in `wheel` made for the test:
//!
//! 1. Without a grant `system` tells the truth, and installing for everyone is
//!    refused and names `sudo recmcp allow change`.
//! 2. `sudo recmcp allow prepare` is refused, names the other level and leaves
//!    no grant: there is no spare root to prepare. `prepare_root` and
//!    `start_root` are refused as well.
//! 3. With `change`, after the person's yes, jq for everyone goes into the
//!    running system: it is there at once, in the same start.
//! 4. A restart is refused while `recipe --system install` changes the system,
//!    and that command then ends well. After it the restart happens.
//! 5. jq is there after the restart, `remove` takes it out again, and the
//!    journal has every step, also those from before the restart.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use recqemu::Guest;
use serde_json::json;

use super::machine_state::{Machine, require_mode};
use super::mcp::{Host, Mcp, Person, RECIPE_LOCK, Writer, code, journal_has, masked, named_command, picture, sh, shipped_command, system_is_true, unchanged, wait_for};
use super::{Harness, InstallMode, InstallRun, ScenarioId, guest_shell};
use crate::budget::Budget;
use crate::guest::write_file;

const PASSWORD: &str = "morning-test-only";
/// What the agent installs, and what the person installs meanwhile.
const PROGRAM: &str = "jq";
const THEIRS: &str = "micro";

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Mutable, ScenarioId::RecmcpOneRoot)?;
    let mut machine = Machine::new(h, install, ScenarioId::RecmcpOneRoot, run_dir)?;
    let result = one_root(&mut machine);
    masked(result, run_dir, machine.boots, &[PASSWORD])
}

fn one_root(machine: &mut Machine) -> Result<String> {
    let log = machine.run_dir.join("mcp.log");
    let me = Person::new("morning", PASSWORD);
    let host = Host(machine.init());
    let mut sys = machine.boot()?;
    guest_shell::network(sys.console()?)?;
    me.add(sys.console()?, true)?;

    let guest = sys.console()?;
    let command = shipped_command(guest)?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    refused_before(guest, &mut mcp, &me, host)?;
    if host.openrc() {
        services_change(guest, &mut mcp)?;
    }
    installs(guest, &mut mcp)?;
    restart_waits_for_recipe(guest, &mut mcp)?;
    mcp.yes(guest, "restart", json!({}), "Restart the computer")?;
    drop(mcp);
    sys.restarts_by_itself().context("the agent's restart")?;

    let mut sys = machine.boot()?;
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    system_is_true(guest, &mut mcp, "change")?;
    removes(guest, &mut mcp)?;
    mcp.close(guest)?;
    journal_has(guest, -1, &["grant given, level change", "recipe.install started", "system.restart begins"])?;
    journal_has(guest, 0, &["recipe.remove started"])?;
    sys.poweroff()?;
    Ok(format!(
        "one root: `prepare` was refused and left no grant; with `change` {PROGRAM} went into the running system after a yes, \
         a restart was refused while Recipe wrote and done after it, {PROGRAM} was there after it and was removed again"
    ))
}

/// Steps 1 and 2; the person has the grant `change` afterwards.
fn refused_before(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, host: Host) -> Result<()> {
    system_is_true(guest, mcp, "look")?;
    let refusal = mcp.refused(guest, "install", json!({ "names": [PROGRAM], "for": "everyone" }))?;
    let change = named_command(&refusal)?;

    let before = picture(guest)?;
    let (ended, said) = me.sudo(guest, &host.root("recmcp allow prepare"))?;
    ensure!(ended != 0, "`recmcp allow prepare` ended well on an installation with one root:\n{said}");
    ensure!(named_command(&said)? == change, "`allow prepare` must name `{change}`:\n{said}");
    me.has_grant(guest, "none")?;
    unchanged(&before, &picture(guest)?, "the refused `allow prepare`")?;
    for (tool, what) in [("prepare_root", "copy"), ("prepare_root", "update"), ("start_root", "next")] {
        mcp.refused(guest, tool, json!({ "what": what }))?;
    }

    me.types_what_it_names(guest, &refusal, &host.root("recmcp allow change"))?;
    me.has_grant(guest, "change")
}

/// With `change` on OpenRC: a service is started and stopped, and one that
/// starts with the computer and is down is listed as `stopped-or-failed`, for
/// with one root nothing records which.
fn services_change(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    let runs = code(guest, "rc-service sshd status", Budget::Command)?.0 == 0;
    let order = if runs { ["stop", "start"] } else { ["start", "stop"] };
    for action in order {
        mcp.yes(guest, "service", json!({ "action": action, "name": "sshd" }), "sshd")?;
        let running = code(guest, "rc-service sshd status", Budget::Command)?.0 == 0;
        ensure!(running == (action == "start"), "after `{action}` sshd runs: {running}");
    }
    mcp.yes(guest, "service", json!({ "action": "stop", "name": "chronyd.service" }), "chronyd")?;
    let said = mcp.plain(guest, "system", json!({ "part": "services" }))?;
    let listed = &said["parts"]["services"]["services"];
    let chronyd = listed.as_array().into_iter().flatten().find(|each| each["unit"] == "chronyd");
    ensure!(
        chronyd.is_some_and(|each| each["active"] == "inactive" && each["sub"] == "stopped-or-failed"),
        "a stopped service that starts with the computer is listed as {chronyd:?}"
    );
    mcp.yes(guest, "service", json!({ "action": "start", "name": "chronyd" }), "chronyd")?;
    sh(guest, "rc-service chronyd status")?;

    // One that does not start: the tool answers with the error.
    const BROKEN: &str = "/etc/init.d/mcptest-broken";
    write_file(guest, "#!/sbin/openrc-run\nstart() {\n\treturn 1\n}\n", BROKEN)?;
    sh(guest, &format!("chmod 755 {BROKEN}"))?;
    mcp.refused_after_yes(guest, "service", json!({ "action": "start", "name": "mcptest-broken" }))?;
    journal_has(guest, 0, &["services.do begins", "services.do went wrong"])?;
    sh(guest, &format!("rm {BROKEN} && rc-update -u >/dev/null 2>&1"))?;
    Ok(())
}

/// Step 3.
fn installs(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    let start = boot_id(guest)?;
    sh(guest, &format!("! command -v {PROGRAM}")).context("it is in the system already, so installing it would show nothing")?;
    let what = json!({ "names": [PROGRAM], "for": "everyone" });
    // A no first: nothing may happen.
    mcp.no(guest, "install", what.clone(), PROGRAM)?;
    let begun = mcp.yes(guest, "install", what, PROGRAM)?;
    mcp.follow(guest, &begun)?;
    let sum = sh(guest, &format!("sh -lc '{PROGRAM} -n 20+22'"))?;
    ensure!(sum == "42", "{PROGRAM} does not run in the running system: {sum}");
    sh(guest, &format!("grep -q '\"{PROGRAM}\"' /usr/lib/recipe/system.json"))
        .context("the system's receipt does not name the program")?;
    ensure!(boot_id(guest)? == start, "the computer restarted while a program was installed");
    Ok(())
}

/// Step 4, up to the restart that is allowed.
fn restart_waits_for_recipe(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    up_long_enough(guest)?;
    let writer = Writer::start(guest, &format!("recipe --system install {THEIRS}"), RECIPE_LOCK)?;
    let refusal = mcp.refused_after_yes(guest, "restart", json!({}))?;
    ensure!(refusal.contains("Recipe"), "the refused restart does not say that Recipe is writing: {refusal}");
    writer.goes_on(guest)?;
    sh(guest, &format!("sh -lc '{THEIRS} -version'")).with_context(|| format!("{THEIRS} after the refused restart"))?;
    Ok(())
}

/// Step 5.
fn removes(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    let sum = sh(guest, &format!("sh -lc '{PROGRAM} -n 20+22'")).context("the program for everyone is gone after the restart")?;
    ensure!(sum == "42", "{PROGRAM} does not run after the restart: {sum}");
    let begun = mcp.yes(guest, "remove", json!({ "names": [PROGRAM], "for": "everyone" }), PROGRAM)?;
    mcp.follow(guest, &begun)?;
    let (left, said) = code(guest, &format!("sh -lc 'command -v {PROGRAM}'"), Budget::Command)?;
    ensure!(left != 0, "{PROGRAM} is still there after `remove`: {said}");
    Ok(())
}

pub(super) fn boot_id(guest: &mut dyn Guest) -> Result<String> {
    sh(guest, "cat /proc/sys/kernel/random/boot_id")
}

/// `restart` is refused in the first two minutes of a start.
pub(super) fn up_long_enough(guest: &mut dyn Guest) -> Result<()> {
    wait_for(guest, "the end of the first two minutes", "test $(cut -d. -f1 /proc/uptime) -gt 125", 300)
}
