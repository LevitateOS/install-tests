//! firewall-update (docs/recfirewall.md, section 10, and section 11, point 5):
//! a published release with firewalld, with ports opened in it, updates to
//! this build, on two roots (`--mode ab`) and on one (`--mode mutable`). No port
//! that was closed before is open at any moment, and what was open stays.
//!
//! The release updated from is the one the public channel names (1.3), or
//! `--from-release <os>-<serial>`; this build's serial must be above it. Its
//! published ISO is installed by its own tools; the other machines are network
//! namespaces (see `firewall_net`).
//!
//! 1. On the old system, with firewalld's own commands: 8096/tcp and 8096/udp
//!    in the zone `public`, a service of its own for 8097/tcp, SSH only by a
//!    rich rule, and a block of ping, which recfirewall has nothing for. 9999
//!    listens and stays closed, as does 9090, the web console's port.
//! 2. The update through a signed channel, watched: the other machines try 9999
//!    over and over until the restart, and never get in. At the first start of
//!    the new system the witness sees the rules loaded before the network.
//! 3. The new system has no firewalld. The zone's ports and the service are in
//!    recfirewall's file, with why; SSH stays open, so that nobody who could
//!    sign in is locked out; the block of ping is listed as not taken over. The
//!    files of firewalld in /etc are as they were.
//! 4. Two roots: 8098 is opened, the older root is started
//!    (`recab boot-other --older`): firewalld runs with its own settings, which
//!    know neither. Coming forward, recfirewall has its own again, and takes
//!    nothing over a second time.
//! 5. With `DefaultZone=block`, taken over once more (the markers removed and
//!    the shipped file back, the one way short of a second install): nothing the
//!    old zone did not open stays open, SSH neither.
//!
//! Not here: an update of a 1.3 system whose `DefaultZone` is block, as a whole
//! (step 5 runs the same taking over on the updated system).

use std::fs;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use distro_contract::profile::{Flavour, InitSystem};
use recpart::InstallMode;
use recqemu::Guest;
use serde_json::Value;

use super::firewall_net::{self as net, expect, Device, DIR, PROBE};
use super::guest_shell;
use super::machine_state::{Machine, Sys};
use super::mcp::{sh, wait_for};
use super::uefi::{self, served_build, Tools};
use super::{Harness, ScenarioId, Skipped};
use crate::budget::Budget;
use crate::guest::write_file;
use crate::release_cache::{self, Want};

const SHIPPED: &str = "tools/recfirewall/data/recfirewall.toml";
const TAKEN_OVER: &str = "Taken over from firewalld";
/// The ports firewalld opens before the update that recfirewall keeps.
const KEPT: [u16; 2] = [8096, 8097];
const FIREWALLD_FILES: &str = "/etc/firewalld/zones/public.xml /etc/firewalld/services/fwmedia.xml";

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let mode = h.install_mode;
    let os_id = h.variant.contract.identity.os_id.clone();
    let repo = &h.variant.repo_root;
    ensure!(
        h.variant.contract.profile.init == InitSystem::Systemd,
        "AcornOS updates are supported from 1.2 on, and no AcornOS release of 1.2 or later has firewalld"
    );
    let from_serial = match h.selection.from_release {
        Some(serial) => serial,
        None => release_cache::channel_serial(repo, &os_id)
            .with_context(|| format!("reading the public channel of {os_id}; --from-release {os_id}-<serial> names a release without it"))?,
    };
    let (release, serial) = served_build(h, iso, &run_dir.join("served"), None, None)?;
    if from_serial >= serial {
        return Err(Skipped(format!(
            "this release build is serial {serial}, and {os_id}-{from_serial} is not below it; raise release_serial and build the release"
        ))
        .into());
    }
    let probe = net::build_probe(repo, run_dir)?;
    let shipped =
        fs::read_to_string(repo.join(SHIPPED)).with_context(|| format!("reading {SHIPPED}"))?;
    let from = release_cache::fetch(
        repo,
        &os_id,
        from_serial,
        Want {
            install: true,
            base: false,
        },
    )
    .with_context(|| format!("downloading the published {os_id}-{from_serial}"))?;
    let installed = uefi::install_published(
        h,
        ScenarioId::FirewallUpdate,
        &from,
        mode,
        &run_dir.join("installed"),
    )?;
    let mut machine = Machine::on_disk(
        h,
        ScenarioId::FirewallUpdate,
        Flavour::Desktop,
        installed.disk.clone(),
        installed.vars.clone(),
        run_dir,
    );

    // 1.
    let mut sys = machine.boot()?;
    let old_root = match mode {
        InstallMode::Ab => Some(sys.booted()?),
        InstallMode::Mutable => None,
    };
    if mode == InstallMode::Ab {
        uefi::wait_default(sys.console()?)?;
    }
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    net::install_probe(guest, &probe)?;
    write_file(guest, &shipped, &format!("{DIR}/shipped.toml"))?;
    net::sshd(guest, false)?;
    listeners(guest)?;
    net::devices(guest)?;
    net::witness(guest, false)?;
    wait_for(guest, "firewalld", "firewall-cmd --state", 120)?;
    // One kind of change in each call, as firewall-cmd takes them.
    sh(
        guest,
        "firewall-cmd --permanent --add-port=8096/tcp --add-port=8096/udp \
         && firewall-cmd --permanent --new-service=fwmedia \
         && firewall-cmd --permanent --service=fwmedia --add-port=8097/tcp \
         && firewall-cmd --permanent --add-service=fwmedia \
         && firewall-cmd --permanent --remove-service=ssh \
         && firewall-cmd --permanent --add-rich-rule='rule service name=\"ssh\" accept' \
         && firewall-cmd --permanent --add-icmp-block=echo-request \
         && firewall-cmd --reload",
    )
    .context("opening ports in firewalld as a person does")?;
    before_update(guest)?;
    let files = sh(guest, &format!("sha256sum {FIREWALLD_FILES}"))?;

    // 2.
    watch(guest)?;
    let output = uefi::update(guest, &release, serial, mode, Tools::Current)?;
    fs::write(run_dir.join("update.log"), &output)?;
    watched(guest)?;
    sh(guest, "sync")?;
    sys.reboot()?;

    // 3.
    let mut sys = machine.boot()?;
    let new_root = match mode {
        InstallMode::Ab => {
            let new = sys.booted()?;
            ensure!(
                Some(new) != old_root,
                "after the update the old root {new} booted"
            );
            uefi::wait_default(sys.console()?)?;
            Some(new)
        }
        InstallMode::Mutable => None,
    };
    ensure!(
        uefi::booted_serial(sys.console()?)? == serial,
        "the updated system does not record serial {serial}"
    );
    arrive(&mut sys)?;
    let guest = sys.console()?;
    let early = net::witnessed(guest)?;
    let early = net::openings(&early)?;
    ensure!(
        !early.contains_key("9999/tcp")
            && early.contains_key("22/tcp")
            && early.contains_key("8096/tcp"),
        "before the network: {early:?}"
    );
    sh(guest, "! command -v firewall-cmd && ! pidof -x firewalld")
        .context("firewalld is still on the updated system")?;
    ensure!(
        sh(guest, &format!("sha256sum {FIREWALLD_FILES}"))? == files,
        "the update changed the files of firewalld in /etc"
    );
    let now = taken_over(guest)?;
    let left = now["left_from_firewalld"].to_string();
    ensure!(
        left.contains("echo-request"),
        "`state` does not list the block of ping as not taken over: {now}"
    );
    after_update(guest, "after the update")?;

    // 4.
    let mut went = String::from("; one root, so there is no older root to go back to");
    if let (Some(old), Some(new)) = (old_root, new_root) {
        net::recfirewall(
            guest,
            "change open 8098/tcp --from anywhere --why 'Opened after the update'",
        )?;
        let opened = net::openings(&net::state(guest)?)?;
        sh(guest, "recab boot-other --older 2>&1 && sync")?;
        sys.reboot()?;

        let mut sys = machine.boot()?;
        sys.expect_booted(old, "after `recab boot-other --older`")?;
        uefi::wait_default(sys.console()?)?;
        arrive(&mut sys)?;
        let guest = sys.console()?;
        wait_for(
            guest,
            "firewalld in the older root",
            "firewall-cmd --state",
            120,
        )?;
        for device in [Device::Home, Device::Far] {
            for port in [22, 8096, 8097] {
                expect(guest, device, "tcp", port, true, "in the older root")?;
            }
            expect(guest, device, "udp", 8096, true, "in the older root")?;
            expect(
                guest,
                device,
                "tcp",
                8098,
                false,
                "in the older root, which does not know what was opened since",
            )?;
            expect(guest, device, "tcp", 9090, false, "in the older root")?;
            expect(guest, device, "tcp", 9999, false, "in the older root")?;
        }
        sh(guest, "recab boot-other 2>&1 && sync")?;
        sys.reboot()?;

        let mut sys = machine.boot()?;
        sys.expect_booted(new, "coming forward again")?;
        arrive(&mut sys)?;
        let guest = sys.console()?;
        sh(guest, "! pidof -x firewalld").context("firewalld runs in the newer root")?;
        let back = net::openings(&net::state(guest)?)?;
        ensure!(back == opened, "coming forward, recfirewall does not open what it opened before: {back:?}, {opened:?} was expected");
        for port in [22, 8096, 8097, 8098] {
            expect(guest, Device::Far, "tcp", port, true, "coming forward")?;
        }
        for port in [9090, 9999] {
            expect(guest, Device::Far, "tcp", port, false, "coming forward")?;
        }
        block(guest)?;
        went = "; the older root ran firewalld with its own settings and coming forward kept recfirewall's".to_owned();
    } else {
        block(guest)?;
    }

    Ok(format!(
        "{os_id}-{from_serial} to serial {serial}, {mode}: the zone's ports and a service of its own were taken over, SSH by a rich rule \
         stayed open, the block of ping was listed, 9999 never answered during the update, the rules were in force before the network{went}; \
         with DefaultZone=block taken over again, nothing else stayed open"
    ))
}

fn listeners(guest: &mut dyn Guest) -> Result<()> {
    net::serve(guest, "mediaserver", &["tcp:8096", "udp:8096"])?;
    net::serve(
        guest,
        "fwothers",
        &["tcp:8097", "tcp:8098", "tcp:9999", "udp:9999"],
    )?;
    // recweb's socket holds 9090 where the web console is installed; elsewhere
    // a listener of the test's own does.
    sh(
        guest,
        &format!(
            "systemctl is-active --quiet recweb.socket || {{ setsid {PROBE} serve tcp:9090 </dev/null >/dev/null 2>&1 & }}"
        ),
    )?;
    // recweb waits for the client to speak first, so the probe says `silent` there.
    wait_for(
        guest,
        "a listener on tcp:9090",
        &format!("{PROBE} get tcp 127.0.0.1 9090 | grep -qvx refused"),
        30,
    )
}

/// After each start: the network, the other machines and the listeners.
fn arrive(sys: &mut Sys) -> Result<()> {
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    net::devices(guest)?;
    listeners(guest)
}

/// What firewalld lets in before the update.
fn before_update(guest: &mut dyn Guest) -> Result<()> {
    for device in [Device::Home, Device::Far] {
        for port in [22, 8096, 8097] {
            expect(guest, device, "tcp", port, true, "before the update")?;
        }
        expect(guest, device, "udp", 8096, true, "before the update")?;
        expect(guest, device, "tcp", 8098, false, "before the update")?;
        expect(guest, device, "tcp", 9090, false, "before the update")?;
        expect(guest, device, "tcp", 9999, false, "before the update")?;
        expect(guest, device, "udp", 9999, false, "before the update")?;
    }
    Ok(())
}

fn after_update(guest: &mut dyn Guest, when: &str) -> Result<()> {
    for device in [Device::Home, Device::Far] {
        for port in KEPT {
            expect(guest, device, "tcp", port, true, when)?;
        }
        expect(guest, device, "udp", 8096, true, when)?;
        expect(guest, device, "tcp", 22, true, when)?;
        for port in [8098, 9090, 9999] {
            expect(guest, device, "tcp", port, false, when)?;
        }
        expect(guest, device, "udp", 9999, false, when)?;
    }
    Ok(())
}

/// recfirewall's openings after the taking over.
fn taken_over(guest: &mut dyn Guest) -> Result<Value> {
    let now = net::in_force(
        guest,
        &["22/tcp", "5353/udp", "8096/tcp", "8096/udp", "8097/tcp"],
        "after the update",
    )?;
    for one in now["open"].as_array().into_iter().flatten() {
        // What the shipped file already opens keeps its own line.
        if one["port"] == "22/tcp" {
            ensure!(
                one["from"] == "anywhere",
                "SSH is narrower than it was: {one}"
            );
        } else if one["port"] != "5353/udp" {
            ensure!(
                one["from"] == "anywhere" && one["why"] == TAKEN_OVER,
                "not taken over as it was open: {one}"
            );
        }
    }
    Ok(now)
}

/// Try 9999 from the other machines until [`watched`].
fn watch(guest: &mut dyn Guest) -> Result<()> {
    let script = format!(
        "rm -f {DIR}/stop\nwhile [ ! -e {DIR}/stop ]; do\n\
         for proto in tcp udp; do\n\
         ip netns exec fwhome {PROBE} get $proto 192.168.77.1 9999\n\
         ip netns exec fwhome {PROBE} get $proto fd77::1 9999\n\
         ip netns exec fwfar {PROBE} get $proto 203.0.113.1 9999\n\
         ip netns exec fwfar {PROBE} get $proto 2001:db8:77::1 9999\n\
         done\nsleep 0.2\ndone > {DIR}/watch 2>&1\n"
    );
    write_file(guest, &script, &format!("{DIR}/watch.sh"))?;
    sh(
        guest,
        &format!("setsid sh {DIR}/watch.sh </dev/null >/dev/null 2>&1 &"),
    )?;
    Ok(())
}

fn watched(guest: &mut dyn Guest) -> Result<()> {
    sh(guest, &format!("touch {DIR}/stop && sleep 15"))?;
    // A line that is neither is a try that reached nothing, as when a namespace is gone.
    let said = crate::guest::run(
        guest,
        "reading what the watch saw",
        &format!("sort {DIR}/watch | uniq -c"),
        Budget::Evidence,
    )?;
    let count = |word: &str| {
        said.lines()
            .filter_map(|line| line.trim().split_once(' '))
            .filter(|(_, seen)| *seen == word)
            .filter_map(|(n, _)| n.parse::<u64>().ok())
            .sum::<u64>()
    };
    ensure!(
        count("open") == 0,
        "during the update 9999, which was closed before, answered:\n{said}"
    );
    ensure!(
        count("refused") >= 16,
        "the watch during the update hardly tried 9999:\n{said}"
    );
    Ok(())
}

/// Step 5.
fn block(guest: &mut dyn Guest) -> Result<()> {
    sh(
        guest,
        &format!(
            "printf 'DefaultZone=block\\n' > /etc/firewalld/firewalld.conf && cat {DIR}/shipped.toml > /etc/recfirewall.toml \
             && rm /var/lib/recfirewall/left-from-firewalld.txt /etc/recfirewall.firewalld-taken-over && systemctl restart recfirewall.service"
        ),
    )?;
    let now = net::in_force(guest, &[], "with DefaultZone=block")?;
    for port in [22, 8096, 8097, 9999] {
        expect(
            guest,
            Device::Home,
            "tcp",
            port,
            false,
            "with DefaultZone=block",
        )?;
    }
    ensure!(
        now["open"].as_array().is_some_and(Vec::is_empty),
        "with DefaultZone=block: {now}"
    );
    Ok(())
}
