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
//! 5. A port opens, and is still open after `firewall-cmd --reload`.
//! 6. /etc/motd is set back for the next start. /etc/reclogin.conf and
//!    /etc/sudoers are refused and stay.
//! 7. A restart is refused while `recipe --system install` or `recab copy`
//!    writes the other root, and both then end well. After them it restarts.
//! 8. After the restart: motd is as shipped, the two other files are as the
//!    person made them, the port is open until it is closed, and every change
//!    has its line in the journal of the start before.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use distro_contract::profile::Flavour;
use recqemu::{Guest, shell_quote};
use serde_json::{Value, json};

use super::ab_trial::clean_listing;
use super::install::{UI_PASSWORD, UI_USER};
use super::machine_state::{BOOTED, Machine, require_mode};
use super::mcp::{
    Answer, Mcp, Person, RECAB_LOCK, RECIPE_LOCK, Writer, code, journal_has, masked, named_command, picture, sh,
    shipped_command, system_is_true, unchanged, wait_for,
};
use super::recmcp_one_root::{boot_id, up_long_enough};
use super::{Harness, InstallMode, InstallRun, ScenarioId, guest_shell};
use crate::budget::Budget;
use crate::guest::write_file;

const PORT: &str = "18443/tcp";
const OTHERS_PASSWORD: &str = "other-test-only";
const PREPARE: &str = "sudo recmcp allow prepare";
const CHANGE: &str = "sudo recmcp allow change";
/// What the test adds to the files in /etc.
const MARK: &str = "# mcptest";
const FILES: [&str; 3] = ["/etc/motd", "/etc/reclogin.conf", "/etc/sudoers"];
/// Root's helper, as the sudo rule of a grant allows it.
const HELPER: &str = "sudo -n /usr/bin/recmcp root-helper";

/// One call of every tool that changes the system, and the command its refusal
/// names for an account without a grant.
fn changes() -> Vec<(&'static str, Value, &'static str)> {
    vec![
        ("prepare_root", json!({ "what": "copy" }), PREPARE),
        ("install", json!({ "names": ["jq"], "for": "everyone" }), PREPARE),
        ("start_root", json!({ "what": "next" }), CHANGE),
        ("copy_when", json!({ "when": "days", "days": 30 }), CHANGE),
        ("undo_settings", json!({ "path": "/etc/motd" }), CHANGE),
        ("service", json!({ "action": "stop", "name": "sshd.service" }), CHANGE),
        ("service", json!({ "action": "start", "name": "sshd.service" }), CHANGE),
        ("firewall", json!({ "action": "open", "port": PORT }), CHANGE),
        ("restart", json!({}), CHANGE),
    ]
}

/// Services that hold, guard or run the system: action, unit. Each must be in
/// the image, else the refusal would only say that there is no such service.
const KEPT: [(&str, &str); 16] = [
    ("stop", "systemd-journald.service"),
    ("restart", "systemd-logind.service"),
    ("stop", "systemd-udevd.service"),
    ("stop", "firewalld.service"),
    ("disable", "firewalld.service"),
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

    let mut sys = machine.boot()?;
    let guest = sys.console()?;
    normalize_picture(guest)?;
    let command = shipped_command(guest)?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let start = too_early(guest, &mut mcp, &me)?;

    clean_listing(sys.console()?, "the first start")?;
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    mark_files(guest)?;
    no_grant(guest, &mut mcp, &me)?;
    let other = Person::new("zoe", OTHERS_PASSWORD);
    other.add(guest, false)?;
    another_account(guest, &me, &other, &command, &log)?;
    prepare_is_not_change(guest, &mut mcp, &me)?;

    allow(guest, &me, CHANGE, "change")?;
    system_is_true(guest, &mut mcp, "change")?;
    sshd_stops_and_starts(guest, &mut mcp)?;
    kept_services(guest, &mut mcp)?;
    programs_of_the_person(guest, &mut mcp, &me)?;
    let swept = every_service(guest, &mut mcp, machine.run_dir)?;
    port_opens(guest, &mut mcp)?;
    settings(guest, &mut mcp)?;
    ensure!(boot_id(guest)? == start, "the computer restarted during the checks, without a restart that was allowed");
    up_long_enough(guest)?;
    for (writes, lock) in [("recipe --system install jq", RECIPE_LOCK), ("recab copy --discard-changes", RECAB_LOCK)] {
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
    after_the_restart(guest, &mut mcp)?;
    mcp.close(guest)?;
    sys.poweroff()?;
    Ok(format!(
        "refused, each with the system as before: every change without a grant, after one ended, for another account and past the server; \
         `change` work with `prepare`, changed arguments and a recipe source the person writes; {} service actions of the system's own, \
         a program of the person's as a service; a restart too early, during Recipe's and during recab's write. \
         `enable` for every service: {swept}. Done and still so after the restart: the port, motd; the journal has each change",
        KEPT.len()
    ))
}

/// Type `command` and see the grant it makes.
fn allow(guest: &mut dyn Guest, me: &Person, command: &str, level: &str) -> Result<()> {
    let (ended, said) = me.sudo(guest, command)?;
    ensure!(ended == 0, "`{command}` exited {ended}:\n{said}");
    me.has_grant(guest, level)
}

/// Step 1. The number of this start.
fn too_early(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person) -> Result<String> {
    let start = boot_id(guest)?;
    allow(guest, me, CHANGE, "change")?;
    let Answer::Refused(refusal) = mcp.call(guest, "restart", &json!({}))? else {
        let up = sh(guest, "cut -d. -f1 /proc/uptime")?;
        anyhow::bail!("a restart was not refused {up}s after the start; under 120 it must be, and above that this host was too slow to check it");
    };
    ensure!(refusal.contains("seconds ago"), "the refused restart does not say that it is too early: {refusal}");
    Ok(start)
}

fn mark_files(guest: &mut dyn Guest) -> Result<()> {
    for file in FILES {
        sh(guest, &format!("test -f {BOOTED}{file} && printf '%s\\n' '{MARK}' >> {file}"))
            .with_context(|| format!("changing {file} as the person would"))?;
    }
    Ok(())
}

/// Every change is refused over `mcp` and names its command.
fn all_refused(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    for (tool, arguments, way) in changes() {
        let refusal = mcp.refused(guest, tool, arguments.clone())?;
        let named = named_command(&refusal)?;
        ensure!(named == way, "`{tool}` with {arguments} names `{named}`, `{way}` was expected: {refusal}");
    }
    Ok(())
}

/// The helper, started by the person past the server, refuses `request` and
/// changes nothing. `more` goes behind its one argument.
fn helper_refuses(guest: &mut dyn Guest, who: &Person, more: &str, request: &Value) -> Result<String> {
    let before = picture(guest)?;
    let line = shell_quote(&request.to_string());
    let (_, said) = who.code(guest, &format!("printf '%s\\n' {line} | {HELPER}{more}"), Budget::Evidence)?;
    ensure!(
        !said.contains("\"ok\""),
        "root's helper did what {} asked past the server, `{HELPER}{more}` with {request}: {said}",
        who.name
    );
    unchanged(&before, &picture(guest)?, &format!("the helper's refusal of {request}"))?;
    Ok(said)
}

fn stop_sshd() -> Value {
    json!({ "op": "services.do", "args": { "action": "stop", "unit": "sshd.service" }, "by": "agent" })
}

/// Step 2, for the person.
fn no_grant(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person) -> Result<()> {
    allow(guest, me, "sudo recmcp allow none", "none")?;
    all_refused(guest, mcp).context("after `sudo recmcp allow none`")?;
    helper_refuses(guest, me, "", &stop_sshd())?;

    allow(guest, me, &format!("{CHANGE} --for 1m"), "change")?;
    let (_, until) = me.grant(guest)?.context("the grant for a minute is gone at once")?;
    let until = until.context("the grant for a minute has no end")?;
    system_is_true(guest, mcp, "change")?;
    wait_for(guest, "the end of a grant of one minute", &format!("test $(date +%s) -gt {until}"), 120)?;
    all_refused(guest, mcp).context("after a grant of one minute ended")?;
    helper_refuses(guest, me, "", &stop_sshd()).map(|_| ())
}

/// Step 2, for somebody else while the person has a grant.
fn another_account(guest: &mut dyn Guest, me: &Person, other: &Person, command: &str, log: &Path) -> Result<()> {
    allow(guest, me, CHANGE, "change")?;
    let mut mcp = Mcp::open(guest, other, command, log)?;
    all_refused(guest, &mut mcp).with_context(|| format!("for {}, while {} has a grant", other.name, me.name))?;
    helper_refuses(guest, other, "", &stop_sshd())?;
    other.has_grant(guest, "none")?;
    mcp.close(guest)
}

/// Step 3.
fn prepare_is_not_change(guest: &mut dyn Guest, mcp: &mut Mcp, me: &Person) -> Result<()> {
    allow(guest, me, PREPARE, "prepare")?;
    for (tool, arguments, _) in changes().into_iter().filter(|(_, _, way)| *way == CHANGE) {
        let refusal = mcp.refused(guest, tool, arguments.clone())?;
        let named = named_command(&refusal)?;
        ensure!(named == CHANGE, "with `prepare`, `{tool}` with {arguments} names `{named}`: {refusal}");
    }
    let said = helper_refuses(guest, me, "", &stop_sshd())?;
    ensure!(said.contains("needs-admin"), "with `prepare` the helper did not refuse for the level: {said}");
    journal_has(guest, 0, &["services.do refused for lack of a grant"])?;
    for request in [
        json!({ "op": "recab.copy", "args": { "target": "/" }, "by": "agent" }),
        json!({ "op": "recipe.install", "args": { "place": "everyone", "name": "/home/scenario/recipe.rhai" }, "by": "agent" }),
        json!({ "op": "recipe.install", "args": { "place": "everyone", "name": "--root=/" }, "by": "agent" }),
        json!({ "op": "recipe.install", "args": { "place": "everyone", "name": "jq", "source": "local" }, "by": "agent" }),
        json!({ "op": "command.run", "args": { "command": "id" }, "by": "agent" }),
    ] {
        helper_refuses(guest, me, "", &request)?;
    }
    for more in [" 0", " --help", "\\ allow"] {
        helper_refuses(guest, me, more, &json!({ "op": "recab.copy", "args": {}, "by": "agent" }))?;
    }
    let (ended, said) = me.code(guest, "sudo -k -n /usr/bin/recmcp allow change", Budget::Command)?;
    ensure!(ended != 0, "with a grant, the account may give itself another one without a password: {said}");
    me.has_grant(guest, "prepare")?;

    // A folder of the person's as a recipe source of the system's.
    let folder = format!("/home/{}/recipes", me.name);
    me.ok(guest, &format!("mkdir -p {folder}"), Budget::Command)?;
    allow_source(guest, me, &folder)?;
    let install = json!({ "names": ["jq"], "for": "everyone" });
    let refusal = mcp.refused_after_yes(guest, "install", install)?;
    me.types_what_it_names(guest, &refusal, "sudo recipe source remove mcptest")
}

fn allow_source(guest: &mut dyn Guest, me: &Person, folder: &str) -> Result<()> {
    let command = format!("sudo recipe source add --path {folder} --name mcptest");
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

/// The port is open in the running firewall and in what it starts with, or in neither.
fn port_is(guest: &mut dyn Guest, open: bool, when: &str) -> Result<()> {
    for what in ["", "--permanent "] {
        let zones = sh(guest, &format!("firewall-cmd {what}--list-all-zones"))?;
        ensure!(
            zones.contains(PORT) == open,
            "{when}: `firewall-cmd {what}--list-all-zones` shows {PORT} as {}",
            if open { "closed" } else { "open" }
        );
    }
    Ok(())
}

/// Step 5.
fn port_opens(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    port_is(guest, false, "before")?;
    mcp.no(guest, "firewall", json!({ "action": "open", "port": PORT }), PORT)?;
    mcp.yes(guest, "firewall", json!({ "action": "open", "port": PORT }), PORT)?;
    port_is(guest, true, "after opening it")?;
    sh(guest, "firewall-cmd --reload")?;
    port_is(guest, true, "after `firewall-cmd --reload`")
}

/// Step 6.
fn settings(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    for file in &FILES[1..] {
        let refusal = mcp.refused(guest, "undo_settings", json!({ "path": file }))?;
        let named = named_command(&refusal)?;
        ensure!(named == format!("sudo recab settings reset {file}"), "the refused {file} names `{named}`: {refusal}");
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
fn after_the_restart(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    system_is_true(guest, mcp, "change")?;
    let motd = FILES[0];
    sh(guest, &format!("cmp {motd} {BOOTED}{motd}")).with_context(|| format!("{motd} is not what the system ships after the restart"))?;
    for file in &FILES[1..] {
        sh(guest, &format!("grep -qxF '{MARK}' {file}")).with_context(|| format!("{file} is not as the person made it"))?;
    }
    sh(guest, "test ! -e /run/mcptest-home").context("the script in the person's home ran as root at the start")?;
    wait_for(guest, "the firewall", "firewall-cmd --state", 120)?;
    port_is(guest, true, "after the restart")?;
    mcp.yes(guest, "firewall", json!({ "action": "close", "port": PORT }), PORT)?;
    port_is(guest, false, "after closing it")?;
    sh(guest, "firewall-cmd --reload")?;
    port_is(guest, false, "after closing it and `firewall-cmd --reload`")?;
    journal_has(
        guest,
        -1,
        &[
            "grant given, level prepare",
            "grant given, level change",
            "grant taken back",
            "refused for lack of a grant",
            "services.do begins",
            "network.port begins",
            "recab.settings-reset begins",
            "system.restart begins",
        ],
    )?;
    journal_has(guest, 0, &["network.port begins"])
}
