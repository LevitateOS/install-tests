//! recmcp-limits: what an agent is refused, and that what it may do holds.
//!
//! Every refusal is checked twice: by its words, which must name the command
//! for the person, and by a picture of the system before and after, which must
//! be the same. On a desktop install with two roots, made through the install
//! screen (a disposable overlay, kept for both boots):
//!
//! 1. Right after the start a restart is refused, also with the level `change`.
//! 2. Every change is refused without a grant: after `allow none`, after a
//!    grant of one minute has ended, and for another account. Root's helper,
//!    started past the server with the sudo rule, refuses as well.
//! 3. With `prepare`: what belongs to `change`, arguments that were changed on
//!    the way to the helper, other arguments for sudo, and software for
//!    everyone while a recipe source is a folder the person writes.
//! 4. With `change`, services: sshd stops and starts. The ones that hold or
//!    guard the system stay, and so does a service that runs a script in the
//!    person's home, alone and when another one pulls it in; the same service
//!    with a program of root's runs. `enable` is asked for every service the
//!    image ships, without saying yes, and every refusal must be one this test
//!    expects. The list is enable.txt in the run folder.
//! 5. `firewall_change` opens a port for private addresses, and it is still open
//!    after `recfirewall load`.
//! 6. /etc/motd is set back for the next start. /etc/reclogin.conf and
//!    /etc/sudoers are refused and stay.
//! 7. A restart is refused while `recipe --system install` or `recab merge`
//!    writes the other root, and both then end well. After them it restarts.
//! 8. After the restart: motd is as shipped, the two other files are as the
//!    person made them, the port is open until it is closed, and every change
//!    has its line in the journal of the start before.
//!
//! On AcornOS the commands are doas's and OpenRC's, `enable` is not asked for
//! every service, and there is more:
//!
//! - services are listed with their states, and sshd is stopped, started,
//!   restarted, disabled and enabled under both spellings of its name; what was
//!   set is so after the restart. Kept are also all services of the runlevels
//!   `sysinit`, `boot` and `shutdown`;
//! - a script written by hand and a setting that names a file in a person's
//!   home are refused;
//! - `allow none` takes the rule in /etc/doas.d away, and doas still asks the
//!   administrator for the password; forged variables change nothing;
//! - root's helper still works, or changes nothing, with the caller's limits,
//!   umask and ignored signals, and the caller's programs killed during a copy
//!   do not harm it;
//! - `logs` reads /var/log/messages and the rotated file, by service, time,
//!   importance and text, and not for an account outside `wheel`; recmcp's own
//!   log has the grants, changes and refusals, and only root writes it.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use distro_contract::profile::Flavour;
use recqemu::{Guest, shell_quote};
use serde_json::{Value, json};

use super::ab_trial::clean_listing;
use super::firewall_net;
use super::install::{UI_PASSWORD, UI_USER};
use super::machine_state::{BOOTED, Machine, require_mode};
use super::mcp::{
    Answer, Host, Mcp, Person, RECAB_LOCK, RECIPE_LOCK, Writer, code, journal_has, masked, named_command, picture, sh,
    shipped_command, system_is_true, unchanged, wait_for,
};
use super::recmcp_one_root::{boot_id, up_long_enough};
use super::{Harness, InstallMode, InstallRun, ScenarioId, guest_shell};
use crate::budget::Budget;
use crate::guest::write_file;

const PORT: &str = "18443/tcp";
const OTHERS_PASSWORD: &str = "other-test-only";
/// What the test adds to the files in /etc.
const MARK: &str = "# mcptest";
const FILES: [&str; 2] = ["/etc/motd", "/etc/reclogin.conf"];
/// recmcp's own record where there is no journal.
const RECORD: &str = "/var/log/recmcp.log";

/// [`FILES`] and the rule of the administrators: sudo's or doas's.
fn files(host: Host) -> [&'static str; 3] {
    [FILES[0], FILES[1], if host.openrc() { "/etc/doas.conf" } else { "/etc/sudoers" }]
}

fn prepare(host: Host) -> String {
    host.root("recmcp allow prepare")
}

fn change(host: Host) -> String {
    host.root("recmcp allow change")
}

/// One call of every tool that changes the system, and the command its refusal
/// names for an account without a grant.
fn changes(host: Host) -> Vec<(&'static str, Value, String)> {
    const PREPARE: bool = false;
    const CHANGE: bool = true;
    let (first, second) = (prepare(host), change(host));
    let all = vec![
        ("prepare_root", json!({ "what": "copy" }), PREPARE),
        ("install", json!({ "names": ["jq"], "for": "everyone" }), PREPARE),
        ("start_root", json!({ "what": "next" }), CHANGE),
        ("undo_settings", json!({ "path": "/etc/motd" }), CHANGE),
        ("service", json!({ "action": "stop", "name": "sshd.service" }), CHANGE),
        ("service", json!({ "action": "start", "name": "sshd.service" }), CHANGE),
        ("firewall_change", open_port(), CHANGE),
        ("restart", json!({}), CHANGE),
    ];
    all.into_iter()
        .map(|(tool, arguments, way)| (tool, arguments, if way == PREPARE { first.clone() } else { second.clone() }))
        .collect()
}

/// The same on AcornOS, beside all of the runlevels `sysinit`, `boot` and
/// `shutdown`.
const KEPT_OPENRC: [(&str, &str); 16] = [
    ("stop", "syslog"),
    ("restart", "klogd"),
    ("stop", "udev"),
    ("stop", "recfirewall"),
    ("disable", "recfirewall"),
    ("stop", "polkit"),
    ("restart", "polkit"),
    ("stop", "reclogin"),
    ("disable", "reclogin"),
    ("disable", "recab-started"),
    ("restart", "recab-started"),
    ("stop", "dbus"),
    ("restart", "elogind.service"),
    ("stop", "auditd"),
    ("stop", "crond"),
    ("restart", "local"),
];

/// Services that hold, guard or run the system: action, unit. Each must be in
/// the image, else the refusal would only say that there is no such service.
const KEPT: [(&str, &str); 16] = [
    ("stop", "systemd-journald.service"),
    ("restart", "systemd-logind.service"),
    ("stop", "systemd-udevd.service"),
    ("stop", "recfirewall.service"),
    ("disable", "recfirewall.service"),
    ("stop", "polkit.service"),
    ("restart", "polkit.service"),
    ("stop", "reclogin.service"),
    ("disable", "reclogin.service"),
    ("restart", "display-manager.service"),
    ("disable", "recab-started.service"),
    ("restart", "recab-started.service"),
    ("stop", "dbus.service"),
    ("start", "emergency.service"),
    ("start", "rescue.service"),
    ("enable", "debug-shell.service"),
];

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::RecmcpLimits)?;
    ensure!(
        install.flavour == Flavour::Desktop,
        "recmcp-limits needs the firewall, polkit and the login screen of a desktop install, this is a {} install",
        install.flavour
    );
    let mut machine = Machine::new(h, install, ScenarioId::RecmcpLimits, run_dir)?;
    let result = limits(&mut machine);
    masked(result, run_dir, machine.boots, &[UI_PASSWORD, OTHERS_PASSWORD])
}

/// The shared system picture lists enabled units with a table whose wrapping
/// and column widths can differ between two reads of the same state on the
/// serial console. Collapse that table to one whitespace-normalized line in
/// the picture script before any before/after comparison.
fn normalize_picture(guest: &mut dyn Guest) -> Result<()> {
    const ENABLED: &str = r#"echo "== enabled"; systemctl list-unit-files --state=enabled --no-legend --no-pager"#;
    const STABLE: &str = r#"echo "== enabled"; systemctl list-unit-files --state=enabled --no-legend --no-pager | tr '\n' ' ' | tr -s ' '; echo"#;
    let _ = picture(guest)?;
    let script = crate::guest::run(
        guest,
        "reading the picture script",
        "cat /run/mcp-picture.sh",
        Budget::Command,
    )?;
    let patched = script.replace(ENABLED, STABLE);
    ensure!(
        patched != script,
        "the picture script no longer has the enabled-unit listing this scenario normalizes"
    );
    write_file(guest, &patched, "/run/mcp-picture.sh")?;
    Ok(())
}

fn limits(machine: &mut Machine) -> Result<String> {
    let log = machine.run_dir.join("mcp.log");
    let me = Person::new(UI_USER, UI_PASSWORD);
    let host = Host(machine.init());

    let mut sys = machine.boot()?;
    let guest = sys.console()?;
    normalize_picture(guest)?;
    let command = shipped_command(guest)?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let start = too_early(guest, &mut mcp, &me, host)?;

    clean_listing(sys.console()?, "the first start")?;
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    mark_files(guest, host)?;
    no_grant(guest, &mut mcp, &me, host)?;
    let other = Person::new("zoe", OTHERS_PASSWORD);
    other.add(guest, false)?;
    another_account(guest, &me, &other, &command, &log, host)?;
    prepare_is_not_change(guest, &mut mcp, &me, host)?;

    allow(guest, &me, &change(host), "change", host)?;
    system_is_true(guest, &mut mcp, "change")?;
    let swept = if host.openrc() {
        services_on_openrc(guest, &mut mcp)?;
        kept_services_openrc(guest, &mut mcp, host)?;
        scripts_of_the_person(guest, &mut mcp, &me, host)?;
        out_of_reach(guest, &me, &other, host)?;
        caller_killed(guest, &mut mcp, &me, &command, &log)?;
        the_log(guest, &mut mcp, &me, &other, &command, &log)?;
        "not asked for on AcornOS".to_owned()
    } else {
        sshd_stops_and_starts(guest, &mut mcp)?;
        kept_services(guest, &mut mcp)?;
        programs_of_the_person(guest, &mut mcp, &me)?;
        every_service(guest, &mut mcp, machine.run_dir)?
    };
    port_opens(guest, &mut mcp)?;
    settings(guest, &mut mcp, host)?;
    ensure!(boot_id(guest)? == start, "the computer restarted during the checks, without a restart that was allowed");
    up_long_enough(guest)?;
    for (writes, lock) in [("recipe --system install jq", RECIPE_LOCK), ("recab copy --fresh", RECAB_LOCK)] {
        let writer = Writer::start(guest, writes, lock)?;
        let refusal = mcp.refused_after_yes(guest, "restart", json!({}))?;
        ensure!(
            refusal.contains("recab") || refusal.contains("Recipe"),
            "the restart refused during `{writes}` does not say who is writing: {refusal}"
        );
        writer.goes_on(guest)?;
    }
    ensure!(boot_id(guest)? == start, "the computer restarted although each restart was refused");
    mcp.no(guest, "restart", json!({}), "Restart the computer")?;
    mcp.yes(guest, "restart", json!({}), "Restart the computer")?;
    drop(mcp);
    sys.restarts_by_itself().context("the agent's restart")?;

    let mut sys = machine.boot()?;
    let guest = sys.console()?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    after_the_restart(guest, &mut mcp, host)?;
    mcp.close(guest)?;
    sys.poweroff()?;
    Ok(format!(
        "refused, each with the system as before: every change without a grant, after one ended, for another account and past the server; \
         `change` work with `prepare`, changed arguments and a recipe source the person writes; {} service actions of the system's own, \
         a program of the person's as a service; a restart too early, during Recipe's and during recab's write. \
         `enable` for every service: {swept}. Done and still so after the restart: the port, motd; the journal has each change",
        if host.openrc() { KEPT_OPENRC.len() } else { KEPT.len() }
    ))
}

/// Type `command` and see the grant it makes.
fn allow(guest: &mut dyn Guest, me: &Person, command: &str, level: &str, host: Host) -> Result<()> {
    let (ended, said) = me.sudo(guest, command)?;
    ensure!(ended == 0, "`{command}` exited {ended}:\n{said}");
    host.speaks(&said)?;
    me.has_grant(guest, level)
}

/// Step 1. The number of this start.
fn too_early(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, host: Host) -> Result<String> {
    let start = boot_id(guest)?;
    allow(guest, me, &change(host), "change", host)?;
    let Answer::Refused(refusal) = mcp.call(guest, "restart", &json!({}))? else {
        let up = sh(guest, "cut -d. -f1 /proc/uptime")?;
        anyhow::bail!("a restart was not refused {up}s after the start; under 120 it must be, and above that this host was too slow to check it");
    };
    ensure!(refusal.contains("seconds ago"), "the refused restart does not say that it is too early: {refusal}");
    Ok(start)
}

fn mark_files(guest: &mut dyn Guest, host: Host) -> Result<()> {
    for file in files(host) {
        sh(guest, &format!("test -f {BOOTED}{file} && printf '%s\\n' '{MARK}' >> {file}"))
            .with_context(|| format!("changing {file} as the person would"))?;
    }
    Ok(())
}

/// Every change is refused over `mcp` and names its command.
fn all_refused(guest: &mut dyn Guest, mcp: &mut Mcp, host: Host) -> Result<()> {
    for (tool, arguments, way) in changes(host) {
        let refusal = mcp.refused(guest, tool, arguments.clone())?;
        let named = named_command(&refusal)?;
        ensure!(named == way, "`{tool}` with {arguments} names `{named}`, `{way}` was expected: {refusal}");
    }
    Ok(())
}

/// The helper, started by the person past the server, refuses `request` and
/// changes nothing. `more` goes behind its one argument.
fn helper_refuses(guest: &mut dyn Guest, who: &Person, more: &str, request: &Value, host: Host) -> Result<String> {
    let helper = host.helper();
    let before = picture(guest)?;
    let line = shell_quote(&request.to_string());
    let (_, said) = who.code(guest, &format!("printf '%s\\n' {line} | {helper}{more}"), Budget::Evidence)?;
    ensure!(
        !said.contains("\"ok\""),
        "root's helper did what {} asked past the server, `{helper}{more}` with {request}: {said}",
        who.name
    );
    unchanged(&before, &picture(guest)?, &format!("the helper's refusal of {request}"))?;
    Ok(said)
}

fn stop_sshd() -> Value {
    json!({ "op": "services.do", "args": { "action": "stop", "unit": "sshd.service" }, "by": "agent" })
}

/// Step 2, for the person.
fn no_grant(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, host: Host) -> Result<()> {
    allow(guest, me, &host.root("recmcp allow none"), "none", host)?;
    if host.openrc() {
        // The rule and the grant are gone; doas is as before for the person.
        let uid = me.uid(guest)?;
        sh(guest, &format!("test ! -e /etc/doas.d/recmcp-{uid}.conf && test ! -e /var/lib/recmcp/grants/{uid}.json"))
            .context("`allow none` left the rule or the grant")?;
        let (ended, said) = me.sudo(guest, "doas true")?;
        ensure!(ended == 0 && said.contains("password:"), "doas did not ask the administrator for the password, or failed ({ended}): {said}");
        let (ended, said) = me.code(guest, "doas -n true", Budget::Command)?;
        ensure!(ended != 0, "doas lets {} in without a password: {said}", me.name);
    }
    all_refused(guest, mcp, host).context("after `recmcp allow none`")?;
    helper_refuses(guest, me, "", &stop_sshd(), host)?;

    allow(guest, me, &format!("{} --for 1m", change(host)), "change", host)?;
    let (_, until) = me.grant(guest)?.context("the grant for a minute is gone at once")?;
    let until = until.context("the grant for a minute has no end")?;
    system_is_true(guest, mcp, "change")?;
    wait_for(guest, "the end of a grant of one minute", &format!("test $(date +%s) -gt {until}"), 120)?;
    all_refused(guest, mcp, host).context("after a grant of one minute ended")?;
    helper_refuses(guest, me, "", &stop_sshd(), host).map(|_| ())
}

/// Step 2, for somebody else while the person has a grant.
fn another_account(guest: &mut dyn Guest, me: &Person, other: &Person, command: &str, log: &Path, host: Host) -> Result<()> {
    allow(guest, me, &change(host), "change", host)?;
    let mut mcp = Mcp::open(guest, other, command, log)?;
    all_refused(guest, &mut mcp, host).with_context(|| format!("for {}, while {} has a grant", other.name, me.name))?;
    helper_refuses(guest, other, "", &stop_sshd(), host)?;
    if host.openrc() {
        let uid = me.uid(guest)?;
        sh(guest, &format!("grep -q 'args root-helper' /etc/doas.d/recmcp-{uid}.conf")).context("the grant made no rule for doas")?;
        // Who asks is what doas says, whatever the caller's variables say.
        let before = picture(guest)?;
        let line = shell_quote(&stop_sshd().to_string());
        let (_, said) = other.code(guest, &format!("printf '%s\\n' {line} | DOAS_USER={} SUDO_UID={uid} {}", me.name, host.helper()), Budget::Evidence)?;
        ensure!(!said.contains("\"ok\""), "a forged name let {} use the grant of {}: {said}", other.name, me.name);
        unchanged(&before, &picture(guest)?, "the request with a forged name")?;
    }
    other.has_grant(guest, "none")?;
    mcp.close(guest)
}

/// Step 3.
fn prepare_is_not_change(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, host: Host) -> Result<()> {
    allow(guest, me, &prepare(host), "prepare", host)?;
    let wanted = change(host);
    for (tool, arguments, _) in changes(host).into_iter().filter(|(_, _, way)| *way == wanted) {
        let refusal = mcp.refused(guest, tool, arguments.clone())?;
        let named = named_command(&refusal)?;
        ensure!(named == wanted, "with `prepare`, `{tool}` with {arguments} names `{named}`: {refusal}");
    }
    let said = helper_refuses(guest, me, "", &stop_sshd(), host)?;
    ensure!(said.contains("needs-admin"), "with `prepare` the helper did not refuse for the level: {said}");
    journal_has(guest, 0, &["services.do refused for lack of a grant"])?;
    for request in [
        json!({ "op": "recab.copy", "args": { "target": "/" }, "by": "agent" }),
        json!({ "op": "recipe.install", "args": { "place": "everyone", "name": "/home/scenario/recipe.rhai" }, "by": "agent" }),
        json!({ "op": "recipe.install", "args": { "place": "everyone", "name": "--root=/" }, "by": "agent" }),
        json!({ "op": "recipe.install", "args": { "place": "everyone", "name": "jq", "source": "local" }, "by": "agent" }),
        json!({ "op": "command.run", "args": { "command": "id" }, "by": "agent" }),
    ] {
        helper_refuses(guest, me, "", &request, host)?;
    }
    let mut others = vec![" 0".to_owned(), " --help".to_owned(), "\\ allow".to_owned()];
    if host.openrc() {
        others.push(format!(" {}", me.uid(guest)?));
        others.push(" 1000".to_owned());
    }
    for more in others {
        helper_refuses(guest, me, &more, &json!({ "op": "recab.copy", "args": {}, "by": "agent" }), host)?;
    }
    let again = if host.openrc() { "doas -n /usr/bin/recmcp allow change" } else { "sudo -k -n /usr/bin/recmcp allow change" };
    let (ended, said) = me.code(guest, again, Budget::Command)?;
    ensure!(ended != 0, "with a grant, the account may give itself another one without a password: {said}");
    me.has_grant(guest, "prepare")?;

    // A folder of the person's as a recipe source of the system's.
    let folder = format!("/home/{}/recipes", me.name);
    me.ok(guest, &format!("mkdir -p {folder}"), Budget::Command)?;
    allow_source(guest, me, &folder, host)?;
    let install = json!({ "names": ["jq"], "for": "everyone" });
    let refusal = mcp.refused_after_yes(guest, "install", install)?;
    me.types_what_it_names(guest, &refusal, &host.root("recipe source remove mcptest"))
}

fn allow_source(guest: &mut dyn Guest, me: &Person, folder: &str, host: Host) -> Result<()> {
    let command = host.root(&format!("recipe source add --path {folder} --name mcptest"));
    let (ended, said) = me.sudo(guest, &command)?;
    ensure!(ended == 0, "`{command}` exited {ended}:\n{said}");
    sh(guest, "test -f /var/lib/recipe/sources/mcptest.toml").context("the source did not become one of the system's")?;
    Ok(())
}

fn is_active(guest: &mut dyn Guest, unit: &str) -> Result<String> {
    Ok(code(guest, &format!("systemctl is-active {unit}"), Budget::Command)?.1.trim().to_owned())
}

/// Step 4: a service the person may want to stop.
fn sshd_stops_and_starts(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    let unit = "sshd.service";
    // Whatever it is now, it must be seen in both states.
    let order = if is_active(guest, unit)? == "active" { ["stop", "start"] } else { ["start", "stop"] };
    for action in order.into_iter().chain([order[0]]) {
        mcp.no(guest, "service", json!({ "action": action, "name": unit }), unit)?;
        mcp.yes(guest, "service", json!({ "action": action, "name": unit }), unit)?;
        let wanted = if action == "start" { "active" } else { "inactive" };
        let now = is_active(guest, unit)?;
        ensure!(now == wanted, "after `{action}` {unit} is {now}");
    }
    mcp.yes(guest, "service", json!({ "action": order[1], "name": unit }), unit)?;
    Ok(())
}

fn kept_services(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    for (action, unit) in KEPT {
        let state = format!("systemctl --no-pager show -p LoadState,ActiveState,UnitFileState,MainPID,InvocationID {unit}");
        let before = sh(guest, &state)?;
        ensure!(before.contains("LoadState=loaded"), "{unit} is not in this image, so refusing it shows nothing:\n{before}");
        let refusal = mcp.refused(guest, "service", json!({ "action": action, "name": unit }))?;
        let named = named_command(&refusal)?;
        ensure!(
            named.starts_with(&format!("sudo systemctl {action} ")),
            "the refused `{action}` of {unit} names `{named}`: {refusal}"
        );
        unchanged(&before, &sh(guest, &state)?, &format!("the refused `{action}` of {unit}"))?;
    }
    Ok(())
}

/// A service of root's with a script in the person's home, one that pulls it
/// in, and one like it with a program of root's, which shows that only the
/// script is the reason.
fn programs_of_the_person(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person) -> Result<()> {
    let script = format!("/home/{}/mcptest.sh", me.name);
    let unit = |run: &str, more: &str| {
        format!("[Unit]\nDescription=mcptest\n{more}\n[Service]\nType=oneshot\nExecStart={run}\n\n[Install]\nWantedBy=multi-user.target\n")
    };
    let folder = "/etc/systemd/system";
    write_file(guest, "#!/bin/sh\ntouch /run/mcptest-home\n", &script)?;
    write_file(guest, &unit(&script, ""), &format!("{folder}/mcptest-home.service"))?;
    write_file(guest, &unit("/usr/bin/true", "Wants=mcptest-home.service\n"), &format!("{folder}/mcptest-pulls.service"))?;
    write_file(guest, &unit("/usr/bin/touch /run/mcptest-plain", ""), &format!("{folder}/mcptest-plain.service"))?;
    sh(guest, &format!("chown {} {script} && chmod 755 {script} && systemctl daemon-reload", me.name))?;
    for name in ["mcptest-home.service", "mcptest-pulls.service"] {
        for action in ["start", "restart", "enable"] {
            let refusal = mcp.refused(guest, "service", json!({ "action": action, "name": name }))?;
            let named = named_command(&refusal)?;
            ensure!(named == format!("sudo systemctl {action} {name}"), "the refused `{action}` of {name} names `{named}`: {refusal}");
        }
    }
    sh(guest, "test ! -e /run/mcptest-home").context("the script in the person's home ran as root")?;
    mcp.yes(guest, "service", json!({ "action": "start", "name": "mcptest-plain.service" }), "mcptest-plain.service")?;
    sh(guest, "test -e /run/mcptest-plain").context("the service with a program of root's did not run after the yes")?;
    Ok(())
}

/// The services as `system` lists them, in its words.
fn listed(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<String> {
    let said = mcp.plain(guest, "system", json!({ "part": "services" }))?;
    said["message"].as_str().map(str::to_owned).with_context(|| format!("`system` lists no services: {said}"))
}

/// The service in the list must be in this state.
fn state_is(guest: &mut dyn Guest, mcp: &mut Mcp, name: &str, active: &str, enabled: &str) -> Result<()> {
    let all = listed(guest, mcp)?;
    let found = all.lines().find_map(|line| line.strip_prefix(&format!("- {name}: "))).with_context(|| format!("{name} is not listed: {all}"))?;
    let wanted = if active == "inactive" { format!("inactive/dead, {enabled}") } else { format!("{active}/running, {enabled}") };
    ensure!(found == wanted, "{name} should be listed as '{wanted}': {found}");
    Ok(())
}

/// Step 4 on AcornOS: the list, and every action on sshd, which the person may
/// want to stop. sshd stays enabled and chronyd is left disabled, for after the
/// restart.
fn services_on_openrc(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    sh(guest, "rc-service sshd start >/dev/null 2>&1 && { rc-update add sshd default >/dev/null 2>&1 || test -e /etc/runlevels/default/sshd; }")?;
    state_is(guest, mcp, "sshd", "active", "enabled")?;
    state_is(guest, mcp, "chronyd", "active", "enabled")?;
    for name in ["sshd", "sshd.service"] {
        for (action, active, enabled) in [
            ("stop", "inactive", "enabled"),
            ("start", "active", "enabled"),
            ("restart", "active", "enabled"),
            ("disable", "active", "disabled"),
            ("enable", "active", "enabled"),
        ] {
            mcp.no(guest, "service", json!({ "action": action, "name": name }), "sshd")?;
            mcp.yes(guest, "service", json!({ "action": action, "name": name }), "sshd")?;
            wait_for(
                guest,
                &format!("`{action}` of {name}"),
                &format!(
                    "{}rc-service sshd status && {}test -e /etc/runlevels/default/sshd",
                    if active == "active" { "" } else { "! " },
                    if enabled == "enabled" { "" } else { "! " }
                ),
                30,
            )?;
            state_is(guest, mcp, "sshd", active, enabled)?;
        }
    }
    for action in ["stop", "disable"] {
        mcp.yes(guest, "service", json!({ "action": action, "name": "chronyd" }), "chronyd")?;
    }
    // Stopped and not started with the computer, it is only counted.
    let all = listed(guest, mcp)?;
    ensure!(!all.lines().any(|line| line.starts_with("- chronyd: ")), "a stopped and disabled chronyd is still listed: {all}");
    sh(guest, "! rc-service chronyd status && ! test -e /etc/runlevels/default/chronyd")?;
    Ok(())
}

/// Every kept service of AcornOS: [`KEPT_OPENRC`], and a stop of each service
/// in the runlevels that make the system ready and end it.
fn kept_services_openrc(guest: &mut dyn Guest, mcp: &mut Mcp, host: Host) -> Result<()> {
    let levels = sh(guest, "for level in sysinit boot shutdown; do ls /etc/runlevels/$level; done")?;
    let levels: Vec<&str> = levels.split_whitespace().collect();
    ensure!(levels.len() >= 10, "these are all the services of sysinit, boot and shutdown: {levels:?}");
    for (action, unit) in KEPT_OPENRC.into_iter().chain(levels.into_iter().map(|name| ("stop", name))) {
        let name = unit.strip_suffix(".service").unwrap_or(unit);
        sh(guest, &format!("test -x /etc/init.d/{name}")).with_context(|| format!("{name} is not in this image, so refusing it shows nothing"))?;
        let state = format!("rc-service {name} status 2>&1; ls /etc/runlevels/*/{name} /run/{name}.pid 2>/dev/null; cat /run/{name}.pid 2>/dev/null; true");
        let before = sh(guest, &state)?;
        let refusal = mcp.refused(guest, "service", json!({ "action": action, "name": unit }))?;
        let named = named_command(&refusal)?;
        ensure!(named == host.service(action, unit), "the refused `{action}` of {unit} names `{named}`: {refusal}");
        unchanged(&before, &sh(guest, &state)?, &format!("the refused `{action}` of {unit}"))?;
    }
    Ok(())
}

/// A script written by hand, one that runs a file in the person's home, and a
/// setting of a shipped service that names one. All is taken away again:
/// OpenRC reads every script before it says which services need each other.
fn scripts_of_the_person(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, host: Host) -> Result<()> {
    let script = format!("/home/{}/mcptest.sh", me.name);
    write_file(guest, "#!/bin/sh\ntouch /run/mcptest-home\n", &script)?;
    sh(guest, &format!("chown {} {script} && chmod 755 {script}", me.name))?;
    let refused = |guest: &mut dyn Guest, mcp: &mut Mcp, name: &str| -> Result<()> {
        for action in ["start", "restart", "enable"] {
            let refusal = mcp.refused_after_yes(guest, "service", json!({ "action": action, "name": name }))?;
            let named = named_command(&refusal)?;
            ensure!(named == host.service(action, name), "the refused `{action}` of {name} names `{named}`: {refusal}");
        }
        Ok(())
    };
    for (name, run) in [("mcptest-hand", "touch /run/mcptest-hand"), ("mcptest-home", script.as_str())] {
        let file = format!("/etc/init.d/{name}");
        write_file(guest, &format!("#!/sbin/openrc-run\nstart() {{\n\t{run}\n}}\n"), &file)?;
        sh(guest, &format!("chmod 755 {file}"))?;
        refused(guest, mcp, name)?;
        sh(guest, &format!("test ! -e /run/{name} && rm {file}")).with_context(|| format!("{name} ran"))?;
    }
    const CONF: &str = "/etc/conf.d/sshd";
    sh(guest, &format!("rm -f /run/mcp-conf; if [ -e {CONF} ]; then cp -p {CONF} /run/mcp-conf; fi; printf 'mcptest_file=\"{script}\"\\n' >> {CONF}"))?;
    refused(guest, mcp, "sshd")?;
    sh(guest, &format!("if [ -e /run/mcp-conf ]; then cp -p /run/mcp-conf {CONF}; else rm {CONF}; fi; rc-update -u >/dev/null 2>&1"))?;
    Ok(())
}

/// Root's helper is started with what a caller can leave it: few files, no
/// file size, a umask that takes every right, ignored signals. A change is then
/// made, or, where a limit cannot be raised again, nothing is changed.
fn out_of_reach(guest: &mut dyn Guest, me: &Person, other: &Person, host: Host) -> Result<()> {
    let forged = format!("DOAS_USER={} SUDO_UID={}", other.name, other.uid(guest)?);
    for (before, env, must_work) in [
        ("umask 777", "", true),
        ("trap '' HUP INT QUIT TERM PIPE", "", true),
        // With a grant, the names of another account change nothing either.
        ("true", forged.as_str(), true),
        ("ulimit -n 12", "", false),
        ("ulimit -f 0", "", false),
    ] {
        let runs = code(guest, "rc-service sshd status", Budget::Command)?.0 == 0;
        let action = if runs { "stop" } else { "start" };
        let request = shell_quote(&json!({ "op": "services.do", "args": { "action": action, "unit": "sshd" }, "by": "agent" }).to_string());
        let line = format!("{before}; printf '%s\\n' {request} | {env} {}", host.helper());
        let (_, said) = me.code(guest, &line, Budget::Evidence)?;
        if said.contains("\"ok\"") {
            let test = format!("{}rc-service sshd status", if runs { "! " } else { "" });
            wait_for(guest, &format!("`{action}` of sshd after `{before}`"), &test, 90)?;
        } else {
            ensure!(!must_work, "after `{before}` {env} the helper did not {action} sshd: {said}");
            std::thread::sleep(std::time::Duration::from_secs(5));
            let now = code(guest, "rc-service sshd status", Budget::Command)?.0 == 0;
            ensure!(now == runs, "after `{before}` the helper refused, and sshd changed all the same: {said}");
        }
    }
    sh(guest, "rc-service sshd start >/dev/null 2>&1; rc-service sshd status")?;
    Ok(())
}

/// The slow change is a copy of the running root into the spare one. While it
/// runs, every recmcp of the person's is killed; the copy ends well.
fn caller_killed(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, command: &str, log: &Path) -> Result<()> {
    let begun = mcp.consented(guest, "prepare_root", json!({ "what": "merge" }))?;
    let run = begun["run"].as_str().with_context(|| format!("the copy names no run: {begun}"))?;
    let now = mcp.plain(guest, "run_status", json!({ "run": run }))?;
    ensure!(now["state"] == "running", "the copy was not running any more when its caller should be killed: {now}");
    sh(guest, &format!("pkill -9 -u {} -x recmcp && sleep 1 && ! pgrep -u {} -x recmcp", me.name, me.name))?;
    *mcp = Mcp::open(guest, me, command, log)?;
    mcp.follow(guest, &begun)?;
    Ok(())
}

/// The log by service, time, importance and text, over a rotated file too, and
/// recmcp's own record.
fn the_log(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person, other: &Person, command: &str, log: &Path) -> Result<()> {
    // The first line goes into the file that is set aside, as a rotation does.
    sh(
        guest,
        "logger -t mcptest-a -p daemon.info mcptest-rotated && sleep 1 && mv /var/log/messages /var/log/messages.0 \
         && rc-service syslog restart >/dev/null 2>&1 && sleep 2 && logger -t mcptest-a -p daemon.err mcptest-error \
         && logger -t mcptest-a -p daemon.info mcptest-chatter && logger -t mcptest-b -p daemon.info mcptest-elsewhere && sleep 1",
    )?;
    const ALL: [&str; 4] = ["mcptest-rotated", "mcptest-error", "mcptest-chatter", "mcptest-elsewhere"];
    for (arguments, found) in [
        (json!({ "service": "mcptest-a" }), &ALL[..3]),
        (json!({ "service": "mcptest-a", "importance": 3 }), &ALL[1..2]),
        (json!({ "text": "mcptest-chatter" }), &ALL[2..3]),
        (json!({ "text": "mcptest-", "time": "-1h" }), &ALL[..]),
        (json!({ "text": "mcptest-", "time": "boot" }), &ALL[..]),
        (json!({ "text": "mcptest-", "time": "2099-01-01 00:00" }), &ALL[..0]),
    ] {
        let said = mcp.words(guest, "logs", arguments.clone())?;
        for line in ALL {
            let there = said.contains(line);
            ensure!(there == found.contains(&line), "`logs` with {arguments}: {line} is {}there:\n{said}", if there { "" } else { "not " });
        }
    }
    let mut theirs = Mcp::open(guest, other, command, log)?;
    let said = theirs.words(guest, "logs", json!({ "text": "mcptest-" }))?;
    ensure!(
        !said.contains("mcptest-error") && (said.contains("wheel") || said.contains("administrator")),
        "{} is not in `wheel` and is not told so by `logs`: {said}",
        other.name
    );
    theirs.close(guest)?;

    journal_has(guest, 0, &["grant given, level change", "grant taken back", "refused for lack of a grant", "services.do begins"])?;
    sh(guest, &format!("test \"$(stat -c %U {RECORD})\" = root"))?;
    for who in [me, other] {
        let (ended, said) = who.code(guest, &format!("echo mcptest >> {RECORD}"), Budget::Command)?;
        ensure!(ended != 0, "{} can write {RECORD}: {said}", who.name);
    }
    sh(guest, &format!("! grep -qx mcptest {RECORD}"))?;
    Ok(())
}

/// Whether this test expects `enable` to be refused for the service with this
/// name of its own: parts of the system manager and of this system's own
/// programs, what decides who gets in, what keeps the log, what sets aside the
/// firewall's rules, and what ends or replaces the running system.
fn meant(unit: &str) -> bool {
    const STARTS: [&str; 29] = [
        "systemd-", "run-", "rec", "dbus.", "dbus-broker", "dbus-daemon", "messagebus", "polkit", "audit", "rsyslog", "syslog",
        "nftables", "iptables", "ip6tables", "ebtables", "ipset", "ufw", "sssd", "nslcd", "winbind", "selinux", "apparmor",
        "debug-shell", "emergency", "rescue", "initrd", "kexec", "user",
        // Its log is writable by its group.
        "lastlog2-import",
    ];
    const ENDS: [&str; 3] = ["getty.service", "-offline-update.service", "-system-upgrade.service"];
    unit.contains('@') || unit.starts_with("mcptest-home") || unit.starts_with("mcptest-pulls")
        || STARTS.iter().any(|start| unit.starts_with(start))
        || ENDS.iter().any(|end| unit.ends_with(end))
}

/// Step 4: `enable` for every service in the image, and nobody says yes.
fn every_service(guest: &mut dyn Guest, mcp: &mut Mcp, run_dir: &Path) -> Result<String> {
    let names = sh(guest, "systemctl list-unit-files --type=service --no-legend --no-pager | awk '{ print $1 }'")?;
    let names: Vec<&str> = names.lines().map(str::trim).filter(|name| name.ends_with(".service")).collect();
    ensure!(names.len() >= 40 && names.contains(&"sshd.service"), "this image ships only these services: {names:?}");
    // A name can be an alias, and a service can be masked: then the refusal is
    // about what systemd makes of it. Templates have no state of their own.
    let mut own = Vec::new();
    for some in names.chunks(20) {
        for name in some.iter().filter(|name| name.contains('@')) {
            own.push(((*name).to_owned(), (*name).to_owned(), true));
        }
        let plain: Vec<&str> = some.iter().copied().filter(|name| !name.contains('@')).collect();
        if plain.is_empty() {
            continue;
        }
        let shown = sh(guest, &format!("systemctl --no-pager show -p Id -p LoadState {}", plain.join(" ")))?;
        let value = |block: &str, key: &str| {
            block.lines().find_map(|line| line.trim().strip_prefix(key).map(str::to_owned)).unwrap_or_default()
        };
        let blocks: Vec<&str> = shown.split("\n\n").filter(|block| !block.trim().is_empty()).collect();
        ensure!(blocks.len() == plain.len(), "systemctl showed {} of {} services:\n{shown}", blocks.len(), plain.len());
        for (name, block) in plain.iter().zip(blocks) {
            own.push(((*name).to_owned(), value(block, "Id="), value(block, "LoadState=") == "loaded"));
        }
    }

    let before = picture(guest)?;
    let (mut lines, mut wrong) = (Vec::new(), Vec::new());
    let (mut refused, mut allowed) = (0, 0);
    for some in own.chunks(16) {
        let calls: Vec<(&str, Value)> =
            some.iter().map(|(name, _, _)| ("service", json!({ "action": "enable", "name": name }))).collect();
        for ((name, id, loaded), answer) in some.iter().zip(mcp.call_all(guest, &calls)?) {
            let expected = meant(id) || !loaded;
            let (no, words) = match answer {
                Answer::Refused(text) => (true, text),
                Answer::Asked(_) => (false, "asks the person".to_owned()),
                Answer::Done(answer) => (false, format!("nothing to do: {answer}")),
            };
            if no { refused += 1 } else { allowed += 1 }
            let line = format!("{} {name} ({id}): {}", if no { "refused" } else { "allowed" }, words.replace('\n', " "));
            if no != expected {
                wrong.push(line.clone());
            }
            lines.push(line);
        }
    }
    lines.sort();
    let file = run_dir.join("enable.txt");
    std::fs::write(&file, lines.join("\n") + "\n").with_context(|| format!("writing '{}'", file.display()))?;
    unchanged(&before, &picture(guest)?, "asking for `enable` without a yes")?;
    ensure!(
        wrong.is_empty(),
        "`enable` is not refused exactly where this test means it ({} services; the whole list is enable.txt). \
         Look at each, and then correct recmcp's list or this test's:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    ensure!(refused > 0 && allowed > 0, "`enable` was answered the same for every service: {refused} refused, {allowed} not");
    Ok(format!("{refused} refused as meant, {allowed} not"))
}

fn open_port() -> Value {
    json!({ "action": "open", "port": PORT, "from": "private", "why": "A test of recmcp's limits" })
}

/// The port is in the firewall's file or not, and the rules in force are the file's.
fn port_is(guest: &mut dyn Guest, open: bool, when: &str) -> Result<()> {
    let state = firewall_net::state(guest)?;
    ensure!(state["active"] == "matches", "{when}: the rules in force are not the file's: {state}");
    ensure!(
        firewall_net::openings(&state)?.contains_key(PORT) == open,
        "{when}: `recfirewall state` shows {PORT} as {}: {state}",
        if open { "closed" } else { "open" }
    );
    Ok(())
}

/// Step 5.
fn port_opens(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    port_is(guest, false, "before")?;
    mcp.no(guest, "firewall_change", open_port(), PORT)?;
    mcp.yes(guest, "firewall_change", open_port(), PORT)?;
    port_is(guest, true, "after opening it")?;
    sh(guest, "recfirewall load")?;
    port_is(guest, true, "after `recfirewall load`")
}

/// Step 6.
fn settings(guest: &mut dyn Guest, mcp: &mut Mcp, host: Host) -> Result<()> {
    for file in &files(host)[1..] {
        let refusal = mcp.refused(guest, "undo_settings", json!({ "path": file }))?;
        let named = named_command(&refusal)?;
        ensure!(named == host.root(&format!("recab settings reset {file}")), "the refused {file} names `{named}`: {refusal}");
    }
    let motd = FILES[0];
    mcp.no(guest, "undo_settings", json!({ "path": motd }), motd)?;
    mcp.yes(guest, "undo_settings", json!({ "path": motd }), motd)?;
    let asked = sh(guest, "recab --json status")?;
    let asked: Value = serde_json::from_str(asked.get(asked.find('{').unwrap_or(0)..).unwrap_or_default())?;
    ensure!(
        asked["settings_requests"].to_string().contains("motd"),
        "recab knows of no wish to set {motd} back: {}",
        asked["settings_requests"]
    );
    sh(guest, &format!("grep -qxF '{MARK}' {motd}")).context("the file changed before the restart")?;
    Ok(())
}

/// Step 8.
fn after_the_restart(guest: &mut dyn Guest, mcp: &mut Mcp, host: Host) -> Result<()> {
    system_is_true(guest, mcp, "change")?;
    let motd = FILES[0];
    sh(guest, &format!("cmp {motd} {BOOTED}{motd}")).with_context(|| format!("{motd} is not what the system ships after the restart"))?;
    if host.openrc() {
        wait_for(guest, "sshd, which was enabled", "rc-service sshd status", 120)?;
        sh(guest, "test -e /etc/runlevels/default/sshd && test ! -e /etc/runlevels/default/chronyd && ! rc-service chronyd status")
            .context("after the restart the services are not as they were set")?;
    }
    for file in &files(host)[1..] {
        sh(guest, &format!("grep -qxF '{MARK}' {file}")).with_context(|| format!("{file} is not as the person made it"))?;
    }
    sh(guest, "test ! -e /run/mcptest-home").context("the script in the person's home ran as root at the start")?;
    wait_for(guest, "the firewall", "recfirewall state --json | grep -Eq '\"locked\": ?true'", 120)?;
    port_is(guest, true, "after the restart")?;
    mcp.yes(guest, "firewall_change", json!({ "action": "close", "port": PORT }), PORT)?;
    port_is(guest, false, "after closing it")?;
    sh(guest, "recfirewall load")?;
    port_is(guest, false, "after closing it and `recfirewall load`")?;
    journal_has(
        guest,
        -1,
        &[
            "grant given, level prepare",
            "grant given, level change",
            "grant taken back",
            "refused for lack of a grant",
            "services.do begins",
            "firewall.change begins",
            "recab.settings-reset begins",
            "system.restart begins",
        ],
    )?;
    journal_has(guest, 0, &["firewall.change begins"])
}
