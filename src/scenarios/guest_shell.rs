//! Plain commands on a booted system's serial shell, for the scenarios that
//! check with commands rather than a guest-side script. Every failure says
//! what was run, how it ended and what it printed.

use anyhow::{Context, Result, bail};
use recqemu::{Guest, Outcome};

use crate::budget::Budget;
use crate::qemu::Console;

/// Run `command` and return its exit code and what it printed (add `2>&1`
/// to see its errors too). Only a command that outlives `budget` is an error.
pub(super) fn run(console: &mut Console, command: &str, budget: Budget) -> Result<(i32, String)> {
    match console.exec(command, budget.get())? {
        Outcome::Exited { code, output, .. } => Ok((code, output)),
        outcome => bail!(
            "ran `{command}`; it was still running after {}s. It printed:\n{}",
            budget.get().as_secs(),
            outcome.output()
        ),
    }
}

/// Run `command`, which must exit 0, and return what it printed, trimmed.
pub(super) fn ok(console: &mut Console, command: &str, budget: Budget) -> Result<String> {
    let (code, output) = run(console, command, budget)?;
    if code != 0 {
        bail!("ran `{command}`; it exited {code}, 0 was expected. It printed:\n{output}");
    }
    Ok(output.trim().to_owned())
}

/// The JSON document a command printed, from its first `{`: the serial
/// console can put a stray line before it.
pub(super) fn json(command: &str, output: &str) -> Result<serde_json::Value> {
    let Some(start) = output.find('{') else {
        bail!("ran `{command}`; it printed no JSON:\n{output}");
    };
    serde_json::from_str(output[start..].trim())
        .map_err(|e| anyhow::anyhow!("ran `{command}`; its output is not JSON ({e}):\n{output}"))
}

/// Give the guest its network. NetworkManager is in the group `network`, which
/// the base install does not have, so nothing there brings the interface up:
/// it then gets, by hand and for this boot, what passt would hand out by DHCP
/// (the host's own address, gateway and name servers). A system that has
/// NetworkManager must bring the route up itself.
pub(super) fn network(console: &mut Console) -> Result<()> {
    let (managed, _) = run(console, "command -v NetworkManager", Budget::Command)?;
    if managed == 0 {
        ok(
            console,
            "(i=0; while [ $i -lt 60 ]; do ip -4 route show default | grep -q . && exit 0; i=$((i+1)); sleep 1; done; ip addr; exit 1)",
            Budget::Started,
        )
        .context("NetworkManager brought up no default route within a minute")?;
        return Ok(());
    }
    let host = HostNetwork::read()?;
    let mut servers = String::new();
    for server in &host.name_servers {
        servers.push_str(&format!("nameserver {server}\n"));
    }
    ok(
        console,
        &format!(
            "n=$(ls /sys/class/net | grep -vx lo | head -n 1) && ip link set \"$n\" up && ip addr replace {}/{} dev \"$n\" && ip route replace default via {} dev \"$n\" onlink && printf '%s' {} > /etc/resolv.conf",
            host.address,
            host.prefix,
            host.gateway,
            recqemu::shell_quote(&servers)
        ),
        Budget::Command,
    )
    .context("bringing up the network of a system without NetworkManager")?;
    Ok(())
}

/// The host's IPv4 network, which passt gives to its guests.
struct HostNetwork {
    address: String,
    prefix: u64,
    gateway: String,
    name_servers: Vec<String>,
}

impl HostNetwork {
    fn read() -> Result<Self> {
        let routes = host_ip(&["route", "show", "default"])?;
        let field = |value: &serde_json::Value, name: &str| value[name].as_str().map(str::to_owned);
        let gateway = field(&routes[0], "gateway").context("the host has no IPv4 default gateway")?;
        let device = field(&routes[0], "dev").context("the host's default route names no interface")?;
        let links = host_ip(&["addr", "show", "dev", &device])?;
        let address = links[0]["addr_info"]
            .as_array()
            .and_then(|list| list.iter().find(|a| a["scope"] == "global"))
            .with_context(|| format!("the host's interface {device} has no IPv4 address"))?;
        // passt answers for a name server on the host's loopback at the gateway.
        let name_servers = std::fs::read_to_string("/etc/resolv.conf")
            .context("reading the host's /etc/resolv.conf")?
            .lines()
            .filter_map(|line| line.trim().strip_prefix("nameserver"))
            .filter_map(|server| server.trim().parse::<std::net::Ipv4Addr>().ok())
            .map(|server| if server.is_loopback() { gateway.clone() } else { server.to_string() })
            .collect::<Vec<_>>();
        if name_servers.is_empty() {
            bail!("the host's /etc/resolv.conf names no IPv4 name server");
        }
        Ok(Self {
            address: field(address, "local").context("the host's address has no 'local' field")?,
            prefix: address["prefixlen"].as_u64().context("the host's address has no prefix length")?,
            gateway,
            name_servers,
        })
    }
}

/// `ip -j -4 <args>` on the host.
fn host_ip(args: &[&str]) -> Result<serde_json::Value> {
    let output = std::process::Command::new("ip")
        .args(["-j", "-4"])
        .args(args)
        .output()
        .context("running ip on the host")?;
    if !output.status.success() {
        bail!("`ip -j -4 {}` failed on the host:\n{}", args.join(" "), String::from_utf8_lossy(&output.stderr));
    }
    serde_json::from_slice(&output.stdout).context("parsing the JSON of ip on the host")
}

/// The address of the host as the guest reaches it: its default gateway,
/// which the VM network (passt) maps to the host's loopback.
pub(super) fn host_address(console: &mut Console) -> Result<String> {
    let command = "ip -4 route show default | awk '{print $3; exit}'";
    let gateway = ok(console, command, Budget::Command)?;
    if gateway.is_empty() {
        bail!(
            "ran `{command}`; it printed nothing, so the guest has no default route and cannot reach the host. \
             Check that the installed system's network service brought up its interface (`ip addr`)."
        );
    }
    Ok(gateway)
}
