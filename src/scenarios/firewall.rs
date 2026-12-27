//! firewall: recfirewall on an installed system (docs/recfirewall.md, section
//! 11, points 1 to 4, 6, 8, and the part of docs/recfirewall-tests.md that
//! needs a whole system). Changes go through the MCP tools, with a grant and
//! root's helper; the proof is a connection from another machine over IPv4 and
//! IPv6 (network namespaces in the guest and, for SSH, the host through passt:
//! see `firewall_net`).
//!
//! On a desktop install with two roots (a disposable overlay, kept for every
//! boot):
//!
//! 1. As shipped: the file of the release, locked and in force; no firewalld;
//!    only SSH answers.
//! 2. `firewall_change` is refused without a grant; with `change`, a preview
//!    changes nothing, a no changes nothing, and after a yes ports are open for
//!    private addresses, for anywhere and for named addresses, as `state` says.
//!    recab saved the settings first.
//! 3. `firewall_check` names each of its five causes, and who was refused.
//! 4. Restart: the rules were in force before the network had an address, and
//!    `state` and the other machines see what they saw before. A port closes
//!    again through MCP.
//! 5. Who may: an ordinary account reads and is refused a change, also with
//!    polkit stopped; an AI in a mark changes without being asked, and the same
//!    command outside a mark does not.
//! 6. NetworkManager connections come, go and change name: the rules stay.
//! 7. The lock: `nft flush ruleset` by root leaves the rules; the service is
//!    killed, the rules stay and the init system starts it again, locked; it is
//!    stopped, nothing opens, and a change starts it.
//! 8. SSH is closed over SSH, nobody new gets in, and the same connection opens
//!    it again.
//! 9. 1,000 openings and one opening with 10,000 addresses load, and are
//!    changed, each within [`LARGE`]. The measure against firewalld is in
//!    testing/recfirewall.
//! 10. Bridges with `br_netfilter` loaded: a guest of a bridge named like
//!     Podman's reaches out and the guest beside it, a stranger does not reach
//!     it. The real Podman is firewall-containers.
//! 11. A broken file at a start: the last rules that worked, and `state` names
//!     the line. Without them: nothing open, SSH neither.
//! 12. `recab settings reset` brings the shipped file back at the next start.
//!
//! Not here: the Firewall page and the password window of the desktop
//! (testing/hardware/checklist.md).

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use distro_contract::profile::Flavour;
use recqemu::{shell_quote, Guest, HOSTFWD_ADDRESS};
use recshuttle::{Login, Remote};
use serde_json::{json, Value};

use super::firewall_net::{self as net, expect, Device, PROBE};
use super::guest_shell;
use super::machine_state::{require_mode, Machine, Sys};
use super::mcp::{code, journal_has, masked, sh, shipped_command, wait_for, Host, Mcp, Person};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::guest::write_file;

const PASSWORD: &str = "morning-test-only";
const OTHERS_PASSWORD: &str = "plain-test-only";
const SHIPPED: &str = "tools/recfirewall/data/recfirewall.toml";
/// The shipped openings, as `state` names them.
const BASE: [&str; 2] = ["22/tcp", "5353/udp"];
/// The longest a load or a change of a large file may take.
const LARGE: u64 = 30;

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::Firewall)?;
    ensure!(
        install.flavour == Flavour::Desktop,
        "firewall needs the default software, which has recfirewall: a desktop install, this is a {} install",
        install.flavour
    );
    let probe = net::build_probe(&h.variant.repo_root, run_dir)?;
    let shipped = fs::read_to_string(h.variant.repo_root.join(SHIPPED))
        .with_context(|| format!("reading {SHIPPED}"))?;
    let mut machine = Machine::new(h, install, ScenarioId::Firewall, run_dir)?;
    machine.ssh = true;
    let result = firewall(&mut machine, &probe, &shipped);
    masked(result, run_dir, machine.boots, &[PASSWORD, OTHERS_PASSWORD])
}

/// The listeners. Their names are what `state` calls the programs.
fn listeners(guest: &mut dyn Guest) -> Result<()> {
    net::serve(guest, "mediaserver", &["tcp:8096", "udp:8096"])?;
    net::serve(
        guest,
        "fwothers",
        &[
            "tcp:8097",
            "tcp:9090",
            "tcp:127.0.0.1:8098",
            "tcp:20999",
            "tcp:30000",
        ],
    )
}

/// Every start: the network, the other machines and the listeners.
fn arrive(sys: &mut Sys) -> Result<()> {
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    net::devices(guest)?;
    listeners(guest)
}

fn why() -> &'static str {
    "A test of the firewall"
}

fn open(port: &str, from: Value) -> Value {
    json!({ "action": "open", "port": port, "from": from, "why": why() })
}

fn close(port: &str) -> Value {
    json!({ "action": "close", "port": port })
}

/// What the release opens and nothing else, from the other machines.
fn only_ssh(guest: &mut dyn Guest, when: &str) -> Result<()> {
    for device in [Device::Home, Device::Far] {
        expect(guest, device, "tcp", 22, true, when)?;
        for port in [8096, 8097, 9090] {
            expect(guest, device, "tcp", port, false, when)?;
        }
        expect(guest, device, "udp", 8096, false, when)?;
        // Open for multicast alone.
        expect(guest, device, "udp", 5353, false, when)?;
    }
    Ok(())
}

/// What is open from step 2 on.
const OPENED: [&str; 5] = ["22/tcp", "5353/udp", "8096/tcp", "8096/udp", "9090/tcp"];

fn opened(guest: &mut dyn Guest, when: &str) -> Result<Value> {
    let now = net::in_force(guest, &OPENED, when)?;
    let from = net::openings(&now)?;
    ensure!(
        from["8096/tcp"] == "\"private\"" && from["8096/udp"] == "\"anywhere\"",
        "{when}: {now}"
    );
    ensure!(
        from["9090/tcp"].contains("192.168.77.2") && from["9090/tcp"].contains("fd77::2"),
        "{when}: {now}"
    );
    expect(guest, Device::Home, "tcp", 8096, true, when)?;
    expect(guest, Device::Far, "tcp", 8096, false, when)?;
    expect(guest, Device::Home, "udp", 8096, true, when)?;
    expect(guest, Device::Far, "udp", 8096, true, when)?;
    expect(guest, Device::Home, "tcp", 9090, true, when)?;
    expect(guest, Device::Far, "tcp", 9090, false, when)?;
    expect(guest, Device::Home, "tcp", 8097, false, when)?;
    Ok(now)
}

fn firewall(machine: &mut Machine, probe: &Path, shipped: &str) -> Result<String> {
    let log = machine.run_dir.join("mcp.log");
    let me = Person::new("morning", PASSWORD);
    let plain = Person::new("fwplain", OTHERS_PASSWORD);
    let host = Host(machine.init());
    let openrc = host.openrc();

    // 1.
    let mut sys = machine.boot()?;
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    net::install_probe(guest, probe)?;
    net::devices(guest)?;
    net::sshd(guest, openrc)?;
    listeners(guest)?;
    net::witness(guest, openrc)?;
    write_file(guest, shipped, &format!("{}/shipped.toml", net::DIR))?;
    sh(
        guest,
        &format!("cmp /etc/recfirewall.toml {}/shipped.toml", net::DIR),
    )
    .context("the installed file is not the shipped one")?;
    sh(guest, "! command -v firewall-cmd && ! pidof -x firewalld && ! nft list table inet rec_early_firewall 2>/dev/null")
        .context("firewalld or its early rules are still on the system")?;
    let now = net::in_force(guest, &BASE, "as shipped")?;
    ensure!(
        now["listening_but_closed"].to_string().contains("9090/tcp"),
        "`state` does not name the program that listens on 9090 and is closed: {now}"
    );
    only_ssh(guest, "as shipped")?;

    // 2.
    me.add(guest, true)?;
    plain.add(guest, false)?;
    let command = shipped_command(guest)?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let grant = host.root("recmcp allow change");
    let refusal = mcp.refused(guest, "firewall_change", open("8096/tcp", json!("private")))?;
    ensure!(
        refusal.contains(&grant),
        "the refusal without a grant does not name `{grant}`: {refusal}"
    );
    let (ended, said) = me.sudo(guest, &grant)?;
    ensure!(ended == 0, "`{grant}` exited {ended}:\n{said}");
    me.has_grant(guest, "change")?;

    let mut preview = open("8096/tcp", json!("private"));
    preview["preview"] = json!(true);
    let would = mcp.plain(guest, "firewall_change", preview)?;
    ensure!(
        would["preview"] == true && would["changed"] == true,
        "the preview: {would}"
    );
    expect(guest, Device::Home, "tcp", 8096, false, "after a preview")?;
    mcp.no(
        guest,
        "firewall_change",
        open("8096/tcp", json!("private")),
        "Open a port in the firewall",
    )?;
    for (port, from) in [
        ("8096/tcp", json!("private")),
        ("8096/udp", json!("anywhere")),
        ("9090/tcp", json!(["192.168.77.2", "fd77::2"])),
    ] {
        let done = mcp.yes(
            guest,
            "firewall_change",
            open(port, from),
            "Open a port in the firewall",
        )?;
        ensure!(
            done["changed"] == true && done["confirmed_by"].is_string(),
            "opening {port}: {done}"
        );
    }
    let through = mcp.plain(guest, "firewall_state", json!({}))?;
    let now = opened(guest, "after opening through MCP")?;
    ensure!(
        net::openings(&through)? == net::openings(&now)? && through["active"] == "matches",
        "`firewall_state` and `recfirewall state` differ: {through} and {now}"
    );
    let saved = guest_shell::json("recab --json status", &sh(guest, "recab --json status")?)?;
    ensure!(
        saved["settings_saved"]
            .as_array()
            .is_some_and(|list| !list.is_empty()),
        "recab saved no settings before the first change: {saved}"
    );

    // 3.
    five_causes(guest, &mut mcp)?;
    journal_has(guest, 0, &["firewall.change begins"])?;
    mcp.close(guest)?;
    sys.reboot()?;

    // 4.
    let mut sys = machine.boot()?;
    arrive(&mut sys)?;
    let guest = sys.console()?;
    let early = net::witnessed(guest)?;
    ensure!(
        early["active"] == "matches"
            && net::openings(&early)?.keys().map(String::as_str).eq(OPENED),
        "before the network the rules were not the file's: {early}"
    );
    opened(guest, "after a restart")?;
    let mut mcp = Mcp::open(guest, &me, &command, &log)?;
    let done = mcp.yes(
        guest,
        "firewall_change",
        close("8096/udp"),
        "Close a port in the firewall",
    )?;
    ensure!(done["changed"] == true, "closing: {done}");
    expect(guest, Device::Far, "udp", 8096, false, "after closing it")?;
    mcp.close(guest)?;

    // 5. to 7.
    who_may(guest, &me, &plain, openrc)?;
    networks(guest)?;
    lock(guest, openrc)?;

    // 8.
    ssh_over_ssh(&mut sys, machine.h, machine.run_dir)?;

    // 9. and 10.
    let guest = sys.console()?;
    let timed = large(guest)?;
    bridges(guest)?;

    // 11. The last file that worked holds these.
    let guest = sys.console()?;
    let kept = net::openings(&net::state(guest)?)?;
    sh(
        guest,
        "printf '\\n[[open]]\\nport = 8097\\n' >> /etc/recfirewall.toml && sync",
    )?;
    sys.reboot()?;

    let mut sys = machine.boot()?;
    arrive(&mut sys)?;
    let guest = sys.console()?;
    let early = net::witnessed(guest)?;
    ensure!(
        net::openings(&early)? == kept,
        "with a broken file the rules before the network were not the last that worked: {early}"
    );
    let now = net::state(guest)?;
    ensure!(
        now["active"] == "differs"
            && now["file_mistake"]["line"].is_u64()
            && net::openings(&now)? == kept,
        "`state` with a broken file does not name the line and the last rules: {now}"
    );
    expect(guest, Device::Home, "tcp", 8096, true, "with a broken file")?;
    expect(
        guest,
        Device::Home,
        "tcp",
        8097,
        false,
        "with a broken file",
    )?;
    sh(guest, "rm /var/lib/recfirewall/last.toml && sync")?;
    sys.reboot()?;

    let mut sys = machine.boot()?;
    arrive(&mut sys)?;
    let guest = sys.console()?;
    let early = net::witnessed(guest)?;
    ensure!(
        net::openings(&early)?.is_empty(),
        "with a broken file and nothing kept, something is open: {early}"
    );
    for port in [22, 8096] {
        expect(
            guest,
            Device::Home,
            "tcp",
            port,
            false,
            "with a broken file and nothing kept",
        )?;
    }

    // 12.
    sh(guest, "recab settings reset /etc/recfirewall.toml 2>&1")?;
    sys.reboot()?;

    let mut sys = machine.boot()?;
    arrive(&mut sys)?;
    let guest = sys.console()?;
    sh(
        guest,
        &format!("cmp /etc/recfirewall.toml {}/shipped.toml", net::DIR),
    )
    .context("`recab settings reset` did not bring the shipped file back")?;
    net::in_force(guest, &BASE, "after `recab settings reset`")?;
    only_ssh(guest, "after `recab settings reset`")?;

    Ok(format!(
        "{} boots: as shipped only SSH answers other machines; ports opened and closed through MCP with a grant, over IPv4 and IPv6, \
         stay after a restart and are in force before the network; check names its five causes; an ordinary account is refused, an AI \
         in a mark is not; the lock holds against flush, kill and stop; SSH closed over SSH and opened on the same connection; {timed}; \
         a broken file at boot keeps the last rules, without them closed; recab settings reset brings the shipped file back",
        machine.boots
    ))
}

fn five_causes(guest: &mut dyn Guest, mcp: &mut Mcp) -> Result<()> {
    let mut check = |guest: &mut dyn Guest, port: &str, cause: &str| -> Result<Value> {
        let said = mcp.plain(
            guest,
            "firewall_check",
            json!({ "port": port, "from": "192.168.77.2" }),
        )?;
        ensure!(
            said["cause"] == cause,
            "`firewall_check` {port}: `{cause}` was expected: {said}"
        );
        Ok(said)
    };
    check(guest, "8099/tcp", "not_listening")?;
    check(guest, "8098/tcp", "this_computer_only")?;
    // It was refused when `opened` tried it.
    let said = check(guest, "8097/tcp", "no_opening")?;
    ensure!(
        said["refused_lately"].to_string().contains("192.168.77.2")
            && said["next"].to_string().contains("firewall_change"),
        "`firewall_check` does not say that the device was refused, or how to open: {said}"
    );
    check(guest, "8096/tcp", "nothing_here")?;
    sh(
        guest,
        "nft add table inet fwother && nft 'add chain inet fwother input { type filter hook input priority 0; policy accept; }' \
         && nft add rule inet fwother input tcp dport 8096 reject with tcp reset",
    )?;
    expect(
        guest,
        Device::Home,
        "tcp",
        8096,
        false,
        "with another program's rule",
    )?;
    check(guest, "8096/tcp", "other_rules")?;
    sh(guest, "nft delete table inet fwother")?;
    expect(
        guest,
        Device::Home,
        "tcp",
        8096,
        true,
        "without the other rule",
    )
}

fn who_may(guest: &mut dyn Guest, me: &Person, plain: &Person, openrc: bool) -> Result<()> {
    let before = sh(guest, "sha256sum /etc/recfirewall.toml")?;
    let answer = net::parse(&plain.ok(guest, "recfirewall state --json", Budget::Command)?)?;
    ensure!(
        answer["active"] == "unknown" && !net::openings(&answer)?.is_empty(),
        "`state` for an ordinary account: {answer}"
    );
    plain.ok(guest, "recfirewall check 8097/tcp --json", Budget::Command)?;
    let refused = |guest: &mut dyn Guest, command: &str| -> Result<()> {
        let (ended, said) = plain.code(guest, command, Budget::Command)?;
        ensure!(
            ended == 1 && net::parse(&said)?["error"]["kind"] == "needs_root",
            "`{command}` by an ordinary account exited {ended}:\n{said}"
        );
        Ok(())
    };
    let change = "recfirewall change open 8097/tcp --from private --why x --json";
    refused(guest, change)?;
    refused(guest, "recfirewall load --json")?;
    for (action, wanted) in [
        ("state", "auth_admin_keep"),
        ("check", "auth_admin_keep"),
        ("run", "auth_admin"),
    ] {
        let said = sh(
            guest,
            &format!("pkaction --verbose --action-id org.levitateos.recfirewall.{action}"),
        )?;
        let active = said
            .lines()
            .find_map(|line| line.trim().strip_prefix("implicit active:"))
            .map(str::trim);
        ensure!(active == Some(wanted), "polkit's action {action} for an active session is {active:?}, {wanted} was expected:\n{said}");
    }
    let (stop, start) = if openrc {
        (
            "rc-service polkit stop 2>&1",
            "rc-service polkit start 2>&1",
        )
    } else {
        (
            "systemctl stop polkit.service 2>&1",
            "systemctl start polkit.service 2>&1",
        )
    };
    sh(guest, stop)?;
    refused(guest, change)?;
    sh(guest, start)?;
    ensure!(
        sh(guest, "sha256sum /etc/recfirewall.toml")? == before,
        "a refused change changed the file"
    );

    let marked = "sudo -n /usr/bin/recfirewall change open 8097/tcp --from private --why 'A test by an AI' --json";
    let (ended, said) = me.code(
        guest,
        &format!("sudo -k 2>/dev/null; {marked}"),
        Budget::Command,
    )?;
    ensure!(
        ended != 0,
        "outside a mark, `{marked}` asked for no password:\n{said}"
    );
    let (ended, said) = me
        .at_terminal(guest, &format!("recagent run sh -c {}", shell_quote(marked)))
        .context("an AI in a mark changing the firewall")?;
    ensure!(ended == 0, "an AI in a mark changing the firewall ended with {ended}:\n{said}");
    let now = net::state(guest)?;
    let by = now["open"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|one| one["port"] == "8097/tcp")
        .map(|one| one["by"].clone());
    ensure!(
        by == Some(json!("agent")),
        "what an AI in a mark opened is not marked `agent`: {now}"
    );
    expect(
        guest,
        Device::Home,
        "tcp",
        8097,
        true,
        "after an AI in a mark opened it",
    )?;
    net::recfirewall(guest, "change close 8097/tcp")?;
    Ok(())
}

fn networks(guest: &mut dyn Guest) -> Result<()> {
    let rules = sh(guest, "nft list chain inet recfirewall input")?;
    sh(
        guest,
        "ip netns add fwnm && ip link add fwnm type veth peer name eth0 netns fwnm \
         && ip -n fwnm addr add 192.168.88.2/24 dev eth0 && ip -n fwnm link set eth0 up \
         && nmcli device set fwnm managed yes \
         && nmcli connection add type ethernet con-name fwtest ifname fwnm ipv4.method manual ipv4.addresses 192.168.88.1/24 ipv6.method disabled",
    )?;
    let reaches = |guest: &mut dyn Guest, when: &str| -> Result<()> {
        for (port, wanted) in [(8096, "open"), (8097, "refused")] {
            let got = sh(
                guest,
                &format!("ip netns exec fwnm {PROBE} get tcp 192.168.88.1 {port}"),
            )?;
            ensure!(
                got == wanted,
                "{when}: the device on the NetworkManager connection got `{got}` from port {port}"
            );
        }
        ensure!(
            sh(guest, "nft list chain inet recfirewall input")? == rules,
            "{when}: the rules changed"
        );
        Ok(())
    };
    sh(guest, "nmcli -w 60 connection up fwtest")?;
    reaches(guest, "a connection that came up")?;
    sh(guest, "nmcli -w 60 connection down fwtest && nmcli connection modify fwtest connection.id fwrenamed && nmcli -w 60 connection up fwrenamed")?;
    reaches(guest, "after the connection was renamed")?;
    sh(
        guest,
        "nmcli -w 60 connection down fwrenamed && ip link set fwnm down && ip link set fwnm name fwnm2 && nmcli device set fwnm2 managed yes \
         && nmcli connection modify fwrenamed connection.interface-name fwnm2 && nmcli -w 60 connection up fwrenamed",
    )?;
    reaches(guest, "after the interface was renamed")?;
    sh(
        guest,
        "nmcli connection delete fwrenamed && ip link del fwnm2 && ip netns del fwnm",
    )?;
    ensure!(
        sh(guest, "nft list chain inet recfirewall input")? == rules,
        "removing the connection changed the rules"
    );
    Ok(())
}

/// 8097 is closed and 8096 open, as before.
fn as_before(guest: &mut dyn Guest, when: &str) -> Result<()> {
    expect(guest, Device::Home, "tcp", 8096, true, when)?;
    expect(guest, Device::Home, "tcp", 8097, false, when)
}

fn lock(guest: &mut dyn Guest, openrc: bool) -> Result<()> {
    sh(guest, "nft flush ruleset")?;
    sh(guest, "nft list table inet recfirewall >/dev/null")
        .context("`nft flush ruleset` removed the table")?;
    for command in [
        "nft add rule inet recfirewall input tcp dport 8097 accept",
        "nft delete table inet recfirewall",
    ] {
        let (ended, said) = code(guest, &format!("{command} 2>&1"), Budget::Command)?;
        ensure!(
            ended != 0,
            "root could `{command}` while the service holds the table:\n{said}"
        );
    }
    as_before(guest, "after `nft flush ruleset`")?;

    let pid = sh(guest, "pidof recfirewall")?;
    sh(guest, &format!("kill -KILL {pid}"))?;
    as_before(guest, "right after the service was killed")?;
    wait_for(
        guest,
        "the init system starting recfirewall again, with the lock",
        &format!("new=$(pidof recfirewall) && [ \"$new\" != {pid} ] && recfirewall state --json | grep -Eq '\"locked\": ?true'"),
        90,
    )?;
    as_before(guest, "after the service was started again")?;

    let stop = if openrc {
        "rc-service recfirewall stop 2>&1"
    } else {
        "systemctl stop recfirewall.service 2>&1"
    };
    sh(guest, stop)?;
    let now = net::state(guest)?;
    ensure!(
        now["locked"] == false,
        "`state` with the service stopped: {now}"
    );
    as_before(guest, "with the service stopped")?;
    net::recfirewall(
        guest,
        "change open 8097/tcp --from private --why 'Starts the service'",
    )?;
    let now = net::state(guest)?;
    ensure!(
        now["locked"] == true && now["active"] == "matches",
        "a change did not start the service: {now}"
    );
    net::recfirewall(guest, "change close 8097/tcp")?;
    as_before(guest, "after the change that started the service")
}

/// A new login over SSH from the host, which must succeed or not.
fn new_login(h: &Harness, port: u16, run_dir: &Path) -> Result<bool> {
    let ssh = Command::new("ssh")
        .args(["-F", "/dev/null", "-T", "-i"])
        .arg(&h.login()?.key)
        .args(["-p", &port.to_string()])
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "ControlPath=none",
            "-o",
            "ConnectTimeout=20",
        ])
        .args([
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "LogLevel=ERROR",
        ])
        .arg("-o")
        .arg(format!(
            "UserKnownHostsFile={}",
            run_dir.join("known-hosts").display()
        ))
        .arg(format!("root@{HOSTFWD_ADDRESS}"))
        .arg("true")
        .stdin(Stdio::null())
        .status()
        .context("running ssh")?;
    Ok(ssh.success())
}

fn ssh_over_ssh(sys: &mut Sys, h: &Harness, run_dir: &Path) -> Result<()> {
    let port = sys.vm().ssh_port()?;
    let login = Login {
        key: h.login()?.key.clone(),
        user: "root".to_owned(),
    };
    let public = recshuttle::public_key(&login.key)?;
    let guest = sys.console()?;
    sh(
        guest,
        &format!("mkdir -p ~/.ssh && chmod 700 ~/.ssh && printf '%s\\n' {} >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys", shell_quote(&public)),
    )?;
    let mut remote = Remote::new(port, login);
    remote.wait_ready(Budget::SshReady.get())?;
    ensure!(
        new_login(h, port, run_dir)?,
        "a new login over SSH does not work before anything is closed"
    );

    let closed = net::parse(&remote.run(
        "closing SSH over SSH",
        "recfirewall change close 22/tcp --json",
        Budget::Evidence.get(),
    )?)?;
    ensure!(
        closed["changed"] == true
            && closed["message"]
                .as_str()
                .is_some_and(|m| m.contains("sign in")),
        "closing SSH: {closed}"
    );
    ensure!(
        !new_login(h, port, run_dir)?,
        "with 22/tcp closed, a new login over SSH still works"
    );
    let guest = sys.console()?;
    expect(guest, Device::Home, "tcp", 22, false, "with SSH closed")?;
    let opened = remote.run(
        "opening SSH again over the same connection",
        "recfirewall change open 22/tcp --from anywhere --why 'Sign in over SSH' --json",
        Budget::Evidence.get(),
    )?;
    ensure!(
        net::parse(&opened)?["changed"] == true,
        "opening SSH again: {opened}"
    );
    ensure!(
        new_login(h, port, run_dir)?,
        "after opening it again, a new login over SSH does not work"
    );
    Ok(())
}

/// 1,000 openings and one opening with 10,000 addresses. The file as it was
/// comes back after it.
fn large(guest: &mut dyn Guest) -> Result<String> {
    let mut text = String::new();
    for port in 20_000..21_000 {
        text.push_str(&format!(
            "[[open]]\nport = \"{port}/tcp\"\nfrom = \"private\"\nwhy = \"Large\"\n\n"
        ));
    }
    let mut addresses = vec!["\"192.168.77.2\"".to_owned()];
    addresses.extend((0..9_999).map(|n| format!("\"10.20.{}.{}\"", n / 200, n % 200 + 1)));
    text.push_str(&format!(
        "[[open]]\nport = \"30000/tcp\"\nfrom = [{}]\nwhy = \"Large\"\n",
        addresses.join(", ")
    ));
    write_file(guest, &text, &format!("{}/large.toml", net::DIR))?;
    sh(guest, &format!("cp /etc/recfirewall.toml {d}/before.toml && cat {d}/large.toml > /etc/recfirewall.toml", d = net::DIR))?;

    let mut took = Vec::new();
    for (what, arguments) in [
        ("load", "load"),
        ("state", "state"),
        ("change", "change open 8097/tcp --from private --why Large"),
    ] {
        let start = Instant::now();
        let answer = net::recfirewall(guest, arguments)?;
        let secs = start.elapsed().as_secs();
        ensure!(
            secs <= LARGE,
            "`recfirewall {arguments}` with the large file took {secs}s, {LARGE}s at most: {}",
            answer["message"]
        );
        took.push(format!("{what} {secs}s"));
    }
    let now = net::state(guest)?;
    ensure!(
        now["active"] == "matches" && net::openings(&now)?.len() == 1002,
        "with the large file: {}",
        now["message"]
    );
    expect(
        guest,
        Device::Home,
        "tcp",
        20_999,
        true,
        "with 1,000 openings",
    )?;
    expect(
        guest,
        Device::Far,
        "tcp",
        20_999,
        false,
        "with 1,000 openings",
    )?;
    let got = net::get(guest, Device::Home, "tcp", "192.168.77.1", 30000)?;
    ensure!(
        got == "open",
        "the listed address got `{got}` from the opening with 10,000 addresses"
    );
    expect(
        guest,
        Device::Far,
        "tcp",
        30000,
        false,
        "with 10,000 addresses",
    )?;

    sh(
        guest,
        &format!("cat {}/before.toml > /etc/recfirewall.toml", net::DIR),
    )?;
    net::recfirewall(guest, "load")?;
    Ok(format!(
        "1,000 openings and 10,000 addresses: {}",
        took.join(", ")
    ))
}

/// Bridges with `br_netfilter` loaded, which sends what a bridge passes
/// through the rules too.
fn bridges(guest: &mut dyn Guest) -> Result<()> {
    const SCRIPT: &str = r#"set -e
modprobe br_netfilter
sysctl -qw net.bridge.bridge-nf-call-iptables=1 net.bridge.bridge-nf-call-ip6tables=1 net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
ip link add podman0 type bridge
ip addr add 10.88.0.1/24 dev podman0
ip -6 addr add fd88::1/64 dev podman0 nodad
ip link set podman0 up
for n in 2 3; do
    ip netns add fwg$n
    ip link add fwg$n type veth peer name eth0 netns fwg$n
    ip link set fwg$n master podman0 up
    ip -n fwg$n link set lo up
    ip -n fwg$n addr add 10.88.0.$n/24 dev eth0
    ip -n fwg$n -6 addr add fd88::$n/64 dev eth0 nodad
    ip -n fwg$n link set eth0 up
    ip -n fwg$n route add default via 10.88.0.1
    ip -n fwg$n -6 route add default via fd88::1
done
for ns in fwhome fwfar; do
    case $ns in fwhome) v4=192.168.77.1 v6=fd77::1 ;; *) v4=203.0.113.1 v6=2001:db8:77::1 ;; esac
    ip -n $ns route add 10.88.0.0/24 via $v4
    ip -n $ns -6 route add fd88::/64 via $v6
done
for ns in fwg2 fwhome; do
    ip netns exec $ns setsid /var/tmp/fwtest/fwprobe serve tcp:7000 </dev/null >/dev/null 2>&1 &
done
sleep 2
"#;
    write_file(guest, SCRIPT, &format!("{}/bridges.sh", net::DIR))?;
    sh(guest, &format!("sh {}/bridges.sh 2>&1", net::DIR))
        .context("making a bridge with two guests")?;
    for (from, address, wanted, what) in [
        (
            "fwg2",
            "192.168.77.2",
            "open",
            "a guest reaching a device outside",
        ),
        (
            "fwg2",
            "fd77::2",
            "open",
            "a guest reaching a device outside",
        ),
        (
            "fwg3",
            "10.88.0.2",
            "open",
            "a guest reaching the guest beside it",
        ),
        (
            "fwg3",
            "fd88::2",
            "open",
            "a guest reaching the guest beside it",
        ),
        (
            "fwfar",
            "10.88.0.2",
            "refused",
            "a stranger reaching a guest",
        ),
        ("fwfar", "fd88::2", "refused", "a stranger reaching a guest"),
    ] {
        let got = sh(
            guest,
            &format!("ip netns exec {from} {PROBE} get tcp {address} 7000"),
        )?;
        ensure!(
            got == wanted,
            "with br_netfilter loaded, {what}: `{got}` from {address}, `{wanted}` was expected"
        );
    }
    sh(guest, "ip netns del fwg2; ip netns del fwg3; ip link del podman0; sysctl -qw net.ipv4.ip_forward=0 net.ipv6.conf.all.forwarding=0")?;
    Ok(())
}
