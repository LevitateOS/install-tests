//! recmcp-events: what an agent is told without asking. On a base install with
//! two roots (a disposable overlay, kept for every boot):
//!
//! 1. The server names `service_failed` and `root_fell_back`.
//! 2. A service that is made to fail arrives once, with the result systemd has,
//!    and `system` tells it too.
//! 3. The connection is broken off and another service fails. Who comes back
//!    with the cursor hears of the second one and not again of the first.
//! 4. A service that always fails is put into the spare root, which is started
//!    (`recab boot-other`). recab holds it back, and whoever comes back there
//!    with the cursor from before hears `root_fell_back`: root, the one it goes
//!    back to, at the next start.
//! 5. After that start the first root runs again. The old cursor still brings
//!    the event, `system` says in words that the root did not start well, and
//!    the new cursor brings nothing a second time.
//!
//! On AcornOS the events come from OpenRC's state and recab's file. OpenRC does
//! not say when a service failed, so `service_failed` has no cursor there and
//! step 3 is different: with the stream still open, the program of the second
//! service is killed. The first one fails to start while `openrc default` runs:
//! OpenRC marks no failed start by hand, which gives no event, and forgets the
//! mark when that run ends. A line
//! forged into the log gives no event, and the file of the fall back is there
//! after the restart for the ordinary account to read.
//!
//! A root that stops in the initramfs, or has no init, is not tried: recab, which
//! writes the line recmcp reads, never runs there, so no event can come of it.
//! ab-bad-boot-files and other-root test that such a start goes back.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use recqemu::Guest;
use serde_json::{Value, json};

use super::ab_trial::{clean_listing, settled_startup};
use super::machine_state::{Machine, require_mode};
use super::mcp::{Host, Mcp, Person, masked, sh, shipped_command, system_is_true, wait_for};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::guest::{self, write_file};

const PASSWORD: &str = "morning-test-only";
/// The service that fails only in the spare root.
const FAILING: &str = "recmcp-events-fails";
/// The least time between two signs of life of a stream, in milliseconds.
const HEARTBEAT: u64 = 5000;
/// How long an event may take. A failed service settles for a moment first.
const SOON: Duration = Duration::from_secs(60);
/// The same for a program that is gone, which OpenRC is asked about once a minute.
const WITHIN_A_MINUTE: Duration = Duration::from_secs(100);
/// recab's record of a root that did not start well.
const FELL_BACK: &str = "/var/lib/recab/fell-back.json";

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::RecmcpEvents)?;
    let mut machine = Machine::new(h, install, ScenarioId::RecmcpEvents, run_dir)?;
    let result = events(&mut machine);
    masked(result, run_dir, machine.boots, &[PASSWORD])
}

fn events(machine: &mut Machine) -> Result<String> {
    let log = machine.run_dir.join("mcp.log");
    let me = Person::new("morning", PASSWORD);
    let host = Host(machine.init());

    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    let other = first.other();
    clean_listing(sys.console()?, "the first start")?;
    let guest = sys.console()?;
    me.add(guest, true)?;
    // The events are read from the system journal, which only its group may read.
    // On OpenRC the group `wheel` reads the log.
    if !host.openrc() {
        sh(guest, "usermod -aG systemd-journal morning")?;
    }
    let command = shipped_command(guest)?;
    services_fail(guest, &me, &command, &log, host)?;

    // 4. The cursor from before anything went wrong with a root.
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let (stream, before) = open_stream(guest, &mut mcp, "root_fell_back", None)?;
    nothing_more(guest, &mut mcp, stream, "before any root went back")?;
    mcp.close(guest)?;
    guest::install_lib(sys.console()?, &machine.h.variant)?;
    let add = format!("svc_add_failing {} {FAILING} && sync", recab::OTHER_MOUNT);
    let added = guest::backend(sys.console()?, &machine.h.variant, &add, Budget::Command)?;
    ensure!(added.success(), "adding the failing service to root {other} failed: {}", added.output().trim());
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;

    let mut sys = machine.boot()?;
    sys.expect_booted(other, "after recab boot-other")?;
    let now = settled_startup(sys.console()?)?;
    ensure!(now["startup"] == "held_back", "root {other} with {FAILING} failing is not held back: {now}");
    let guest = sys.console()?;
    let fell_back = |event: &Value, when: &str| -> Result<()> {
        let data = &event["data"];
        ensure!(
            data["root"] == other.to_string() && data["back_to"] == first.to_string() && data["how"] == "next_start",
            "{when}: root {other} goes back to root {first} at the next start; the event says {data}"
        );
        Ok(())
    };
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let (stream, _) = open_stream(guest, &mut mcp, "root_fell_back", Some(&before))?;
    let told = next_event(guest, &mut mcp, stream, SOON)?.context("root_fell_back did not arrive in the root that was held back")?;
    fell_back(&told, "in the root that was held back")?;
    let after = cursor(&told)?;
    mcp.close(guest)?;
    sys.reboot()?;

    // 5. Back in the first root.
    let mut sys = machine.boot()?;
    sys.expect_booted(first, "the start after the one that was held back")?;
    settled_startup(sys.console()?)?;
    let guest = sys.console()?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let (stream, _) = open_stream(guest, &mut mcp, "root_fell_back", Some(&before))?;
    let again = next_event(guest, &mut mcp, stream, SOON)?.context("root_fell_back did not arrive after the fall back")?;
    fell_back(&again, "after the fall back")?;
    if host.openrc() {
        nothing_more(guest, &mut mcp, stream, "after the one fall back")?;
        let text = me.ok(guest, &format!("cat {FELL_BACK}"), Budget::Command)?;
        let record: Value = serde_json::from_str(&text).with_context(|| format!("{FELL_BACK} is not JSON: {text}"))?;
        ensure!(
            record["root"] == other.to_string() && record["back_to"] == first.to_string() && record["how"] == "next_start",
            "{FELL_BACK} does not tell of this fall back: {record}"
        );
    }
    ensure!(again["eventId"] == told["eventId"], "the same fall back has two numbers: {told} and {again}");
    let (stream, _) = open_stream(guest, &mut mcp, "root_fell_back", Some(&after))?;
    nothing_more(guest, &mut mcp, stream, "with the cursor of the event itself")?;
    let said = system_is_true(guest, &mut mcp, "look")?.to_string();
    ensure!(
        said.contains(&format!("Root {other} was started and did not start well")),
        "after the fall back `system` does not tell that root {other} did not start well: {said}"
    );
    mcp.close(guest)?;
    sys.poweroff()?;
    let how = if host.openrc() { "one killed while listening" } else { "the second after the connection was broken off" };
    Ok(format!(
        "two services that failed arrived once each, {how}; root {other}, held back for {FAILING}, \
         arrived as root_fell_back there and again after the fall back to root {first}, where `system` tells the same"
    ))
}

/// Steps 1 to 3.
fn services_fail(guest: &mut dyn Guest, me: &Person, command: &str, log: &Path, host: Host) -> Result<()> {
    let mut mcp = Mcp::open(guest, me, command, log)?;
    let known = mcp.request(guest, "events/list", json!({}))?;
    for name in ["service_failed", "root_fell_back"] {
        ensure!(
            known["events"].as_array().is_some_and(|all| all.iter().any(|each| each["name"] == name)),
            "the server does not know the event {name}: {known}"
        );
    }
    let (stream, _) = open_stream_at(guest, &mut mcp, "service_failed", None)?;
    if host.openrc() {
        // Anybody can write such a line into the log, and it is no failure.
        me.ok(guest, "logger -t openrc -p daemon.err 'ERROR: mcptest-forged failed to start'", Budget::Command)?;
        nothing_more(guest, &mut mcp, stream, "after a forged log line")?;
    }
    if host.openrc() {
        fail_by_hand(guest, "mcptest-one")?;
        nothing_more(guest, &mut mcp, stream, "after a start by hand that failed")?;
        sh(guest, "rc-update add mcptest-one default >/dev/null && { openrc default >/dev/null 2>&1; true; }")?;
    } else {
        fail(guest, "mcptest-one")?;
    }
    let told = next_event(guest, &mut mcp, stream, SOON)?.context("service_failed did not arrive")?;
    is_about(&told, "mcptest-one", "start-failed", host)?;
    if host.openrc() {
        sh(guest, "rc-update del mcptest-one default >/dev/null")?;
    }
    nothing_more(guest, &mut mcp, stream, "after the one service that failed")?;
    // AcornOS with two roots does not keep that this one did not start.
    if !host.openrc() {
        let said = mcp.plain(guest, "system", json!({}))?["attention"].to_string();
        ensure!(said.contains("mcptest-one"), "`system` does not name the service that failed: {said}");
    }
    if host.openrc() {
        kill_program(guest, "mcptest-two")?;
        let told = next_event(guest, &mut mcp, stream, WITHIN_A_MINUTE)?.context("service_failed did not arrive for the killed program")?;
        is_about(&told, "mcptest-two", "crashed", host)?;
        nothing_more(guest, &mut mcp, stream, "after the two services that failed")?;
        mcp.close(guest)?;
        // /etc is for both roots: nothing of this may be there later.
        sh(guest, "for name in mcptest-one mcptest-two; do rc-service $name zap >/dev/null 2>&1; rm /etc/init.d/$name; done; rc-update -u >/dev/null 2>&1")?;
        return Ok(());
    }
    mcp.close(guest)?;

    fail(guest, "mcptest-two")?;
    let mut mcp = Mcp::open(guest, me, command, log)?;
    let (stream, _) = open_stream(guest, &mut mcp, "service_failed", Some(&cursor(&told)?))?;
    let told = next_event(guest, &mut mcp, stream, SOON)?.context("the service that failed while nobody listened did not arrive")?;
    is_about(&told, "mcptest-two", "exit-code", host)?;
    nothing_more(guest, &mut mcp, stream, "after the service that was missed")?;
    mcp.close(guest)?;
    sh(guest, "systemctl reset-failed mcptest-one.service mcptest-two.service")?;
    Ok(())
}

/// A service of OpenRC whose program stays, and then is killed.
fn kill_program(guest: &mut dyn Guest, name: &str) -> Result<()> {
    let file = format!("/etc/init.d/{name}");
    write_file(
        guest,
        &format!("#!/sbin/openrc-run\ncommand=/bin/sleep\ncommand_args=infinity\ncommand_background=yes\npidfile=/run/{name}.pid\n"),
        &file,
    )?;
    sh(guest, &format!("chmod 755 {file} && rc-service {name} start >/dev/null 2>&1 && sleep 2 && kill -9 $(cat /run/{name}.pid)"))?;
    wait_for(guest, "OpenRC seeing the program gone", &format!("rc-status --crashed 2>/dev/null | grep -qw {name}"), 30)
}

/// A service of OpenRC that does not start, started by hand.
fn fail_by_hand(guest: &mut dyn Guest, name: &str) -> Result<()> {
    let file = format!("/etc/init.d/{name}");
    write_file(guest, "#!/sbin/openrc-run\nstart() {\n\treturn 1\n}\n", &file)?;
    sh(guest, &format!("chmod 755 {file} && ! rc-service {name} start >/dev/null 2>&1"))?;
    Ok(())
}

/// A service of this start alone, which fails. systemd must say so.
fn fail(guest: &mut dyn Guest, name: &str) -> Result<()> {
    let file = format!("/run/systemd/system/{name}.service");
    sh(
        guest,
        &format!("printf '[Service]\\nType=oneshot\\nExecStart=/bin/false\\n' > {file} && systemctl daemon-reload && ! systemctl start {name}.service 2>/dev/null"),
    )?;
    let result = sh(guest, &format!("systemctl --no-pager show -p ActiveState -p Result {name}.service"))?;
    ensure!(result.contains("ActiveState=failed") && result.contains("Result=exit-code"), "{name} did not fail as it should: {result}");
    Ok(())
}

/// The event is about `service`. systemd's result is `exit-code`; on OpenRC it
/// is `openrc_result`.
fn is_about(event: &Value, service: &str, openrc_result: &str, host: Host) -> Result<()> {
    let data = &event["data"];
    if host.openrc() {
        let named = data["service"].as_str().unwrap_or_default();
        ensure!(
            named.strip_suffix(".service").unwrap_or(named) == service && data["result"] == openrc_result,
            "{service} failed with {openrc_result}; the event says {data}"
        );
        return Ok(());
    }
    ensure!(
        data["service"] == format!("{service}.service") && data["result"] == "exit-code",
        "{service} failed with exit-code; the event says {data}"
    );
    Ok(())
}

/// Listen to one event, from `cursor` on. The stream's number, and its first cursor.
fn open_stream(guest: &mut dyn Guest, mcp: &mut Mcp, name: &str, cursor: Option<&str>) -> Result<(u64, String)> {
    let (stream, from) = open_stream_at(guest, mcp, name, cursor)?;
    Ok((stream, from.with_context(|| format!("the stream of {name} began without a cursor"))?))
}

/// [`open_stream`] for an event that may have no place to go on from.
fn open_stream_at(guest: &mut dyn Guest, mcp: &mut Mcp, name: &str, cursor: Option<&str>) -> Result<(u64, Option<String>)> {
    let params = json!({ "name": name, "arguments": {}, "cursor": cursor, "heartbeatMs": HEARTBEAT });
    let stream = mcp.send(guest, "events/stream", params)?;
    let first = mcp.event(guest, stream, SOON)?.with_context(|| format!("the stream of {name} did not begin"))?;
    ensure!(first["method"] == "notifications/events/active", "the stream of {name} began with {first}");
    Ok((stream, first["params"]["cursor"].as_str().map(str::to_owned)))
}

/// The next event of the stream, past its signs of life.
fn next_event(guest: &mut dyn Guest, mcp: &mut Mcp, stream: u64, within: Duration) -> Result<Option<Value>> {
    let end = std::time::Instant::now() + within;
    while std::time::Instant::now() < end {
        let Some(note) = mcp.event(guest, stream, SOON)? else { return Ok(None) };
        match note["method"].as_str() {
            Some("notifications/events/event") => return Ok(Some(note["params"].clone())),
            Some("notifications/events/heartbeat") => {}
            _ => anyhow::bail!("the stream brought {note}"),
        }
    }
    Ok(None)
}

/// Two more signs of life come, and no event before them.
fn nothing_more(guest: &mut dyn Guest, mcp: &mut Mcp, stream: u64, when: &str) -> Result<()> {
    for _ in 0..2 {
        let note = mcp.event(guest, stream, SOON)?.with_context(|| format!("{when}: the stream gave no sign of life"))?;
        ensure!(note["method"] == "notifications/events/heartbeat", "{when}: nothing more should come, this did: {note}");
    }
    Ok(())
}

fn cursor(event: &Value) -> Result<String> {
    Ok(event["cursor"].as_str().with_context(|| format!("an event without a cursor: {event}"))?.to_owned())
}
