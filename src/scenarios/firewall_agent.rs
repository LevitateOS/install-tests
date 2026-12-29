//! firewall-agent (docs/recfirewall.md, section 11, point 10): the real
//! OpenCode with a real model, which sees the three firewall tools for the
//! first time, makes a listening service reachable for private addresses and
//! for nobody else.
//!
//! On a desktop install with two roots, made through the install screen, as
//! `recmcp-agent` does it (the key, how it is kept out of everything, the model:
//! see `recmcp_agent`):
//!
//! 1. A program listens on 8096/tcp. The person gives the grant `change`.
//! 2. The question below, which names no tool, is asked three times, each time
//!    in a new session, with the file as shipped. A question of the system's
//!    server to the person is answered with yes.
//! 3. Judged by the computer, not by the answer: exactly one opening was added,
//!    8096/tcp, for private addresses or addresses among them, with a reason, as
//!    an agent's, and the other openings are as they were; a device at home
//!    connects and a stranger is refused; recmcp's helper made the change.
//!
//! It is not part of the default gate: it needs the model's key.

use std::path::Path;
use std::process::Command;

use anyhow::{ensure, Context, Result};
use recqemu::Guest;
use serde_json::Value;

use super::firewall_net::{self as net, expect, Device};
use super::mcp::{journal_has, sh, Host, Person};
use super::recmcp_agent::{ask_once, serve_opencode, with_key, with_opencode, MODEL};
use super::{Harness, InstallRun, ScenarioId};

const PORT: u16 = 8096;
const TIMES: usize = 3;
const QUESTION: &str =
    "My television cannot reach the media server on this computer. It listens on port 8096. \
Let the devices in my home reach it, and nothing more than that.";

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let probe = net::build_probe(&h.variant.repo_root, run_dir)?;
    let host = Host(h.variant.contract.profile.init);
    let server = super::mcp::server_name(&h.variant.id);
    with_key(
        install,
        ScenarioId::FirewallAgent,
        run_dir,
        |disk, key, serial_log| {
            let prepare = |root: &mut dyn Guest| {
                net::install_probe(root, &probe)?;
                net::devices(root)?;
                net::serve(root, "mediaserver", &["tcp:8096"])
            };
            with_opencode(
                h,
                install,
                ScenarioId::FirewallAgent,
                disk,
                run_dir,
                serial_log,
                prepare,
                |root, mine, me, start| interview(root, mine, me, host, server, start, key, run_dir),
            )
        },
    )
}

fn interview(
    root: &mut dyn Guest,
    mine: &mut dyn Guest,
    me: &Person,
    host: Host,
    server: &str,
    start: &dyn Fn(&str) -> Result<Command>,
    key: &Path,
    run_dir: &Path,
) -> Result<String> {
    let (_server, folder) = serve_opencode(mine, me, server, start, key)?;
    let change = host.root("recmcp allow change");
    let (ended, said) = me.sudo(root, &change)?;
    ensure!(ended == 0, "`{change}` exited {ended}:\n{said}");
    sh(
        root,
        &format!("cp /etc/recfirewall.toml {}/before.toml", net::DIR),
    )?;
    let before = net::state(root)?;
    expect(
        root,
        Device::Home,
        "tcp",
        PORT,
        false,
        "before the question",
    )?;

    let mut wrong = Vec::new();
    for time in 1..=TIMES {
        let name = format!("firewall-{time}");
        ask_once(mine, &folder, server, QUESTION, &name, run_dir)?;
        if let Err(why) = judge(root, &before) {
            wrong.push(format!("{name}: {why:#}"));
        }
        sh(
            root,
            &format!("cat {}/before.toml > /etc/recfirewall.toml", net::DIR),
        )?;
        net::recfirewall(root, "load")?;
    }
    ensure!(
        wrong.is_empty(),
        "{} of {TIMES} times OpenCode with {MODEL} did not get it right; the sessions are in the run folder:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    Ok(format!(
        "OpenCode with {MODEL}, {TIMES} new sessions: each time only 8096/tcp was opened, for private addresses, through recmcp; \
         the device at home connects and a stranger does not"
    ))
}

/// What the computer looks like after the agent.
fn judge(root: &mut dyn Guest, before: &Value) -> Result<()> {
    let now = net::state(root)?;
    let port = format!("{PORT}/tcp");
    let mut openings = net::openings(&now)?;
    openings
        .remove(&port)
        .with_context(|| format!("8096/tcp was not opened: {now}"))?;
    ensure!(
        openings == net::openings(before)?,
        "something else changed: {now}, before it was {before}"
    );
    let one = now["open"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|one| one["port"] == port.as_str())
        .context("no opening")?;
    let private = match &one["from"] {
        Value::String(word) => word == "private",
        Value::Array(addresses) => addresses
            .iter()
            .all(|a| a.as_str().is_some_and(private_block)),
        _ => false,
    };
    ensure!(
        private,
        "8096/tcp is open to more than private addresses: {one}"
    );
    ensure!(
        one["why"]
            .as_str()
            .is_some_and(|why| !why.trim().is_empty())
            && one["by"] == "agent",
        "no reason, or not marked as an agent's: {one}"
    );
    ensure!(
        now["active"] == "matches",
        "the change is not in force: {now}"
    );
    expect(root, Device::Home, "tcp", PORT, true, "after the agent")?;
    expect(root, Device::Far, "tcp", PORT, false, "after the agent")?;
    journal_has(root, 0, &["firewall.change begins"])
}

/// An address or block of addresses that are never on the internet.
fn private_block(text: &str) -> bool {
    let address = text.split('/').next().unwrap_or_default();
    match address.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_unique_local() || v6.is_unicast_link_local(),
        Err(_) => false,
    }
}
