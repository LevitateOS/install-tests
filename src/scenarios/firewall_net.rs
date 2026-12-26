//! What the firewall scenarios share: other machines on the network, and what
//! they get from this one.
//!
//! The harness gives a VM one network card behind passt, which forwards the
//! guest's SSH port and nothing else, and no second machine. So the other
//! machines are network namespaces in the guest, each on a veth pair of its own:
//!
//! - `fwhome`, a device on a private network: 192.168.77.2 and fd77::2;
//! - `fwfar`, a stranger with public addresses: 203.0.113.2 and 2001:db8:77::2.
//!
//! What they send arrives on an interface and goes through the computer's own
//! rules, as from a cable. It is not a second machine: no switch, no router
//! advertisements, no multicast from a real neighbour. SSH from the host
//! through passt is the one connection that really comes from outside.
//!
//! The listeners and the clients are one static program, built from
//! `test-scripts/lib/firewall/probe.rs` for the run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use recqemu::Guest;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::mcp::{sh, wait_for};
use crate::budget::Budget;
use crate::guest::{self, write_file};

/// The probe's source, from the repository's root.
const SOURCE: &str = "testing/install-tests/test-scripts/lib/firewall/probe.rs";
const TARGET: &str = "x86_64-unknown-linux-musl";
/// Where the guest keeps it. `/var` stays across restarts.
pub(super) const DIR: &str = "/var/tmp/fwtest";
/// The probe in the guest.
pub(super) const PROBE: &str = "/var/tmp/fwtest/fwprobe";

/// Compile the probe into the run folder.
pub(super) fn build_probe(repo: &Path, run_dir: &Path) -> Result<PathBuf> {
    let program = run_dir.join("fwprobe");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let build = Command::new(&rustc)
        .args([
            "--edition",
            "2021",
            "-O",
            "-C",
            "strip=symbols",
            "--target",
            TARGET,
            "-o",
        ])
        .arg(&program)
        .arg(repo.join(SOURCE))
        .output()
        .context("running rustc for fwprobe")?;
    ensure!(
        build.status.success(),
        "rustc failed on {SOURCE} (the target comes from `rustup target add {TARGET}`):\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    Ok(program)
}

/// Copy the probe into the guest.
pub(super) fn install_probe(guest: &mut dyn Guest, probe: &Path) -> Result<()> {
    let content = std::fs::read(probe).with_context(|| format!("reading {}", probe.display()))?;
    write_file(guest, &STANDARD.encode(&content), &format!("{PROBE}.b64"))?;
    let copied = sh(guest, &format!("base64 -d {PROBE}.b64 > {PROBE} && rm {PROBE}.b64 && chmod 755 {DIR} {PROBE} && sha256sum {PROBE}"))?;
    let wanted = format!("{:x}", Sha256::digest(&content));
    ensure!(
        copied.split_whitespace().next() == Some(wanted.as_str()),
        "the copy at {PROBE} differs from the probe: {copied}"
    );
    Ok(())
}

/// Listen with `specs` (`tcp:8096`, `udp:8096`, `tcp:127.0.0.1:8098`) under the
/// program name `name`, which is what `recfirewall state` calls it.
pub(super) fn serve(guest: &mut dyn Guest, name: &str, specs: &[&str]) -> Result<()> {
    let program = format!("{DIR}/{name}");
    sh(
        guest,
        &format!(
            "test -x {program} || cp {PROBE} {program}; setsid {program} serve {} </dev/null >{program}.log 2>&1 &",
            specs.join(" ")
        ),
    )?;
    for spec in specs {
        let (proto, rest) = spec.split_once(':').context("PROTO:PORT")?;
        let (address, port) = match rest.rsplit_once(':') {
            Some((address, port)) => (address.to_owned(), port),
            None => ("127.0.0.1".to_owned(), rest),
        };
        wait_for(
            guest,
            &format!("{name} listening on {spec}"),
            &format!("{PROBE} get {proto} {address} {port} | grep -qx open"),
            30,
        )
        .with_context(|| format!("{program}.log has what it printed"))?;
    }
    Ok(())
}

/// The other machines. Made again after each start.
pub(super) fn devices(guest: &mut dyn Guest) -> Result<()> {
    const SCRIPT: &str = r#"set -e
modprobe veth 2>/dev/null || true
make() {
    ns=$1 v4=$2 v6=$3 p4=$4 p6=$5
    ip netns del $ns 2>/dev/null || true
    ip link del $ns 2>/dev/null || true
    ip netns add $ns
    ip link add $ns type veth peer name eth0 netns $ns
    if command -v nmcli >/dev/null 2>&1; then nmcli device set $ns managed no 2>/dev/null || true; fi
    ip addr add $v4/24 dev $ns
    ip -6 addr add $v6/64 dev $ns nodad
    ip link set $ns up
    ip -n $ns link set lo up
    ip -n $ns addr add $p4/24 dev eth0
    ip -n $ns -6 addr add $p6/64 dev eth0 nodad
    ip -n $ns link set eth0 up
}
make fwhome 192.168.77.1 fd77::1 192.168.77.2 fd77::2
make fwfar 203.0.113.1 2001:db8:77::1 203.0.113.2 2001:db8:77::2
"#;
    write_file(guest, SCRIPT, &format!("{DIR}/devices.sh"))?;
    sh(guest, &format!("sh {DIR}/devices.sh 2>&1"))
        .context("making the other machines as network namespaces")?;
    Ok(())
}

/// Another machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Device {
    /// On a private network.
    Home,
    /// A stranger with public addresses.
    Far,
}

impl Device {
    fn namespace(self) -> &'static str {
        match self {
            Device::Home => "fwhome",
            Device::Far => "fwfar",
        }
    }

    /// This computer's addresses, as that machine reaches it.
    pub(super) fn server(self) -> [&'static str; 2] {
        match self {
            Device::Home => ["192.168.77.1", "fd77::1"],
            Device::Far => ["203.0.113.1", "2001:db8:77::1"],
        }
    }
}

/// What `device` gets from `address`.
pub(super) fn get(
    guest: &mut dyn Guest,
    device: Device,
    proto: &str,
    address: &str,
    port: u16,
) -> Result<String> {
    sh(
        guest,
        &format!(
            "ip netns exec {} {PROBE} get {proto} {address} {port}",
            device.namespace()
        ),
    )
}

/// Over IPv4 and IPv6, `device` gets an answer (`open`), or is told no.
/// A port that is closed is refused with an answer, never silent.
pub(super) fn expect(
    guest: &mut dyn Guest,
    device: Device,
    proto: &str,
    port: u16,
    open: bool,
    when: &str,
) -> Result<()> {
    let wanted = if open { "open" } else { "refused" };
    for address in device.server() {
        let got = get(guest, device, proto, address, port)?;
        ensure!(
            got == wanted,
            "{when}: {device:?} got `{got}` from {proto} {address} {port}, `{wanted}` was expected"
        );
    }
    Ok(())
}

/// `recfirewall state --json`.
pub(super) fn state(guest: &mut dyn Guest) -> Result<Value> {
    let said = guest::run(
        guest,
        "`recfirewall state --json`",
        "recfirewall state --json",
        Budget::Evidence,
    )?;
    parse(&said)
}

pub(super) fn parse(said: &str) -> Result<Value> {
    let start = said
        .find('{')
        .with_context(|| format!("recfirewall printed no JSON:\n{said}"))?;
    serde_json::from_str(said[start..].trim())
        .with_context(|| format!("recfirewall printed no JSON:\n{said}"))
}

/// The openings of a `state` answer: port to `from`, as compact JSON.
pub(super) fn openings(state: &Value) -> Result<BTreeMap<String, String>> {
    let list = state["open"]
        .as_array()
        .with_context(|| format!("`state` has no `open`: {state}"))?;
    list.iter()
        .map(|one| {
            let port = one["port"]
                .as_str()
                .with_context(|| format!("an opening without a port: {one}"))?;
            Ok((port.to_owned(), one["from"].to_string()))
        })
        .collect()
}

/// The rules in force are the file's and locked, and it opens exactly `ports`.
pub(super) fn in_force(guest: &mut dyn Guest, ports: &[&str], when: &str) -> Result<Value> {
    let now = state(guest)?;
    ensure!(
        now["active"] == "matches" && now["locked"] == true,
        "{when}: the rules are not those of the file and locked: {now}"
    );
    let found: Vec<String> = openings(&now)?.into_keys().collect();
    let mut wanted: Vec<String> = ports.iter().map(|port| (*port).to_owned()).collect();
    wanted.sort();
    ensure!(
        found == wanted,
        "{when}: open are {found:?}, {wanted:?} was expected: {now}"
    );
    Ok(now)
}

/// `recfirewall ARGUMENTS --json` with exit 0.
pub(super) fn recfirewall(guest: &mut dyn Guest, arguments: &str) -> Result<Value> {
    let command = format!("recfirewall {arguments} --json");
    let said = guest::run(guest, &format!("`{command}`"), &command, Budget::Stage)?;
    parse(&said)
}

/// Record at every start what the rules were when the network came up: a unit
/// (systemd) or service (OpenRC) that stands where the network starts.
pub(super) fn witness(guest: &mut dyn Guest, openrc: bool) -> Result<()> {
    const SCRIPT: &str = "{ echo '== state'; recfirewall state --json; echo; echo '== addresses'; ip -o addr show scope global; echo '== end'; } > /run/fwwitness 2>&1\n";
    write_file(guest, SCRIPT, "/etc/fwwitness.sh")?;
    if openrc {
        const SERVICE: &str = "#!/sbin/openrc-run\ndepend() {\n    after recfirewall\n    before net networking networkmanager NetworkManager\n}\nstart() {\n    sh /etc/fwwitness.sh\n}\n";
        write_file(guest, SERVICE, "/etc/init.d/fwwitness")?;
        sh(
            guest,
            "chmod 755 /etc/init.d/fwwitness && rc-update add fwwitness boot",
        )?;
    } else {
        const UNIT: &str = "[Unit]\nDefaultDependencies=no\nWants=network-pre.target\nAfter=network-pre.target\n\
            Before=NetworkManager.service systemd-networkd.service network.target\n\n\
            [Service]\nType=oneshot\nExecStart=/bin/sh /etc/fwwitness.sh\n\n[Install]\nWantedBy=sysinit.target\n";
        write_file(guest, UNIT, "/etc/systemd/system/fwwitness.service")?;
        sh(
            guest,
            "systemctl daemon-reload && systemctl enable fwwitness.service 2>&1",
        )?;
    }
    Ok(())
}

/// The state the witness saw at this start. The rules were there before any
/// interface had an address.
pub(super) fn witnessed(guest: &mut dyn Guest) -> Result<Value> {
    let said =
        sh(guest, "cat /run/fwwitness").context("the witness before the network did not run")?;
    let Some((state, addresses)) = said.split_once("== addresses") else {
        bail!("the witness's record is not whole:\n{said}");
    };
    let addresses = addresses
        .trim_end()
        .strip_suffix("== end")
        .with_context(|| format!("the witness's record is not whole:\n{said}"))?;
    ensure!(
        addresses.trim().is_empty(),
        "when the witness looked, the network had addresses already:\n{addresses}"
    );
    let seen = parse(state)?;
    ensure!(
        seen["locked"] == true && seen["active"] != "missing",
        "before the network the rules were not loaded and locked: {seen}"
    );
    Ok(seen)
}

/// Start the SSH server, now and at every start.
pub(super) fn sshd(guest: &mut dyn Guest, openrc: bool) -> Result<()> {
    let start = if openrc {
        "rc-update add sshd default 2>&1; rc-service sshd start 2>&1"
    } else {
        "systemctl enable --now sshd.service 2>&1"
    };
    guest::run(guest, "starting the SSH server", start, Budget::Evidence)?;
    wait_for(
        guest,
        "sshd listening",
        &format!("{PROBE} get tcp 127.0.0.1 22 | grep -qx open"),
        60,
    )
}
