//! AcornOCI: the `container` product archive, verified and run on the host.
//!
//! No VM: the OCI layout tar must match its recorded manifest digest, load in
//! Podman to that digest, and run the container system the AcornOS contract
//! describes (os-release, recmcp, Recipe, the acorn account). Another has a disk that fills up, and repairs
//! it. A third, made as
//! docs/ai-accounts.md section 15 says, runs the probes of agent-mark without systemd.

use super::agent_mark::{WITHOUT_SYSTEMD, build_doors, judge};
use super::{ContainerRun, Harness, NotRunHere};
use anyhow::{Context, Result, bail, ensure};
use colored::Colorize;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const DIGEST_FILE: &str = "acornoci.oci.tar.digest";

/// Run podman with `args`, returning its standard output; on failure the error
/// has both streams.
fn podman(args: &[&str], what: &str) -> Result<String> {
    let output = Command::new("podman")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running podman {what}"))?;
    if !output.status.success() {
        bail!(
            "podman {what} failed ({}):\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

struct RemoveContainer(String);

impl Drop for RemoveContainer {
    fn drop(&mut self) {
        let _ = Command::new("podman")
            .args(["rm", "-f", &self.0])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn send(stdin: &mut impl Write, message: &Value) -> Result<()> {
    writeln!(stdin, "{}", serde_json::to_string(message)?)?;
    stdin.flush()?;
    Ok(())
}

fn answer(rx: &Receiver<String>, id: u64, timeout: Duration) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .with_context(|| format!("recmcp did not answer request {id} within {timeout:?}"))?;
        let line = rx
            .recv_timeout(left)
            .map_err(|_| anyhow::anyhow!("recmcp did not answer request {id} within {timeout:?}"))?;
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(message);
        }
    }
}

/// Speak MCP to the container's recmcp: initialize, then list tools.
fn probe_recmcp(container: &str) -> Result<usize> {
    let mut child: Child = Command::new("podman")
        .args(["exec", "-i", container, "recmcp", "--host-asks"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting recmcp in the AcornOCI container")?;
    let stdout = child.stdout.take().context("recmcp has no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let result = (|| -> Result<usize> {
        let mut stdin = child.stdin.take().context("recmcp has no stdin")?;
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "acornoci-container-scenario", "version": "1"}
                }
            }),
        )?;
        let init = answer(&rx, 1, Duration::from_secs(20))?;
        ensure!(
            init.get("error").is_none(),
            "recmcp initialize failed: {init}"
        );
        ensure!(
            init["result"]["protocolVersion"].as_str().is_some_and(|v| !v.is_empty()),
            "recmcp initialize returned no protocolVersion: {init}"
        );
        send(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
        )?;
        send(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        )?;
        let list = answer(&rx, 2, Duration::from_secs(20))?;
        ensure!(
            list.get("error").is_none(),
            "recmcp tools/list failed: {list}"
        );
        let tools = list["result"]["tools"]
            .as_array()
            .context("recmcp tools/list returned no tools array")?;
        ensure!(
            tools.iter().any(|t| t["name"] == "container"),
            "recmcp tools/list has no `container` tool: {list}"
        );
        ensure!(
            tools.len() >= 5,
            "recmcp tools/list returned only {} tools",
            tools.len()
        );
        Ok(tools.len())
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// A command in the container is what it is on any base image: process 1, as root, in `/`, with its own exit status.
fn probe_base(image: &str) -> Result<()> {
    let script = "test $$ = 1 && test $(id -u) = 0 && test \"$(pwd)\" = / && echo | awk '{ print \"works\" }' && wget -qO /dev/null https://github.com && exit 7";
    let output = Command::new("podman")
        .args(["run", "--rm", image, "sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .context("running a command in the AcornOCI container")?;
    ensure!(
        output.status.code() == Some(7) && output.stdout == b"works\n",
        "a command does not run as on a base image ({}):\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// A disk fills up, and the agent program in the container is started without anybody and repairs it. The agent is a
/// stand-in, and so is `recmcp events`, which tells of real disks alone and looks once a minute.
fn probe_repair(image: &str, run_dir: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    const AGENT: &str = "#!/bin/sh\ngrep -q 'disk at /data' && test $(id -u) = 0 && : > /data/app.log && echo emptied\n";
    const EVENTS: &str = "#!/bin/sh\nuntil [ $(df /data | awk 'END { print $5 + 0 }') -ge 90 ]; do sleep 1; done\n\
        echo '{\"event\":\"disk_nearly_full\",\"at\":1,\"data\":{\"mount\":\"/data\",\"percent\":95,\"size_bytes\":1,\"free_bytes\":1}}'\nsleep 600\n";
    let name = format!("acornoci-repair-{}", std::process::id());
    let _guard = RemoveContainer(name.clone());
    let fill = "head -c 19m /dev/zero > /data/app.log; sleep 600";
    podman(&["create", "--name", &name, "--tmpfs", "/data:size=20m", image, "sh", "-c", fill], "making the container whose disk fills up")?;
    for (file, text, to) in [("repair-agent", AGENT, "usr/local/bin/claude"), ("repair-events", EVENTS, "usr/bin/recmcp")] {
        let from = run_dir.join(file);
        fs::write(&from, text)?;
        fs::set_permissions(&from, fs::Permissions::from_mode(0o755))?;
        podman(&["cp", &from.to_string_lossy(), &format!("{name}:/{to}")], "copying a stand-in")?;
    }
    podman(&["start", &name], "starting the container whose disk fills up")?;
    std::thread::sleep(Duration::from_secs(10));
    let log = Command::new("podman").args(["logs", &name]).stdin(Stdio::null()).output().context("reading the log of the repair")?;
    let log = String::from_utf8_lossy(&log.stderr).into_owned();
    let done = log.lines().find(|line| line.starts_with("recagent: claude is done. The disk at /data is 0% full"));
    done.map(str::to_owned).with_context(|| format!("the container did not repair its full disk:\n{log}"))
}

/// recagent in a container that can make marks: the report of agent-mark's script, judged.
fn probe_recagent(repo: &Path, image: &str, run_dir: &Path) -> Result<String> {
    const FOLDER: &str = "/run/scenario-tests";
    const LOG: &str = "/run/podman-logs";
    let name = format!("acornoci-recagent-{}", std::process::id());
    let _guard = RemoveContainer(name.clone());
    podman(&["run", "-d", "--systemd=always", "--name", &name, image, "recagent", "serve"], "starting the AcornOCI container with recagent")?;
    podman(
        &["exec", &name, "sh", "-c", &format!("mkdir -p {FOLDER}/lib/agent-mark && adduser -D markother && touch {LOG}")],
        "preparing the container for the recagent probes",
    )?;
    let doors = build_doors(repo, run_dir)?;
    let scripts = repo.join("testing/install-tests/test-scripts");
    let files = WITHOUT_SYSTEMD.map(|file| (scripts.join(file), format!("{name}:{FOLDER}/{file}")));
    for (from, to) in files.into_iter().chain([(doors, format!("{name}:{FOLDER}/look-doors"))]) {
        podman(&["cp", &from.to_string_lossy(), &to], "copying the recagent probes")?;
    }
    podman(&["exec", &name, "chmod", "755", FOLDER, &format!("{FOLDER}/look-doors")], "preparing the recagent probes")?;

    // The script reads there what `podman logs` says.
    let mut logs = Command::new("sh")
        .args(["-c", "podman logs -f \"$1\" 2>&1 | podman exec -i \"$1\" sh -c \"cat >>$2\"", "sh", &name, LOG])
        .stdin(Stdio::null())
        .spawn()
        .context("following the log of the container")?;
    let log = format!("MARK_LOG={LOG}");
    let look = format!("MARK_DOORS={FOLDER}/look-doors");
    let script = format!("{FOLDER}/{}", WITHOUT_SYSTEMD[0]);
    let ended = podman(
        &[
            "exec", "-e", "SCENARIO_INIT=container", "-e", "MARK_PERSON=acorn", "-e", "MARK_OTHER=markother", "-e", "MARK_PASSWORD=none",
            "-e", &log, "-e", &look, &name, "timeout", "1500", "sh", &script,
        ],
        "running the recagent probes",
    );
    let report = podman(&["exec", &name, "cat", "/run/agent-mark/report"], "reading the report of the recagent probes");
    drop(_guard);
    let _ = logs.wait();
    let report = report?;
    fs::write(run_dir.join("agent-mark-report.txt"), &report)?;
    let summary = judge(None, &report)?;
    ended?;
    Ok(summary)
}

pub(super) fn run(h: &Harness, input: &ContainerRun, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    ensure!(
        variant.id == "acorn",
        "the container product is built from acorn, not {}",
        variant.id
    );
    let tar = &input.tar;
    let digest = distro_builder::container::oci_manifest_digest(tar)
        .with_context(|| format!("verifying {}", tar.display()))?;
    let sidecar_path = tar
        .parent()
        .context("the container archive has no parent folder")?
        .join(DIGEST_FILE);
    let sidecar = fs::read_to_string(&sidecar_path)
        .with_context(|| format!("reading {}", sidecar_path.display()))?
        .trim()
        .trim_start_matches("sha256:")
        .to_ascii_lowercase();
    let computed = digest
        .strip_prefix("sha256:")
        .context("the OCI manifest digest has no sha256: prefix")?;
    ensure!(
        sidecar == computed,
        "{} says sha256:{sidecar}, but the archive manifest hashes to {digest}",
        sidecar_path.display()
    );

    let podman_version = match Command::new("podman").arg("--version").output() {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
        Ok(out) => bail!(
            "podman --version failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(NotRunHere(
                "the container scenario needs Podman on the host".to_string(),
            )
            .into());
        }
        Err(e) => return Err(e).context("running podman --version"),
    };

    eprintln!("{} loading {} into Podman", ">>".cyan(), tar.display());
    let tar_arg = tar.to_string_lossy().into_owned();
    let loaded_output = podman(&["load", "-i", &tar_arg], "loading the AcornOCI archive")?;
    let loaded = loaded_output
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("Loaded image:").map(str::trim))
        .filter(|s| !s.is_empty())
        .with_context(|| format!("podman load printed no 'Loaded image:' line:\n{loaded_output}"))?
        .to_string();
    let inspected = podman(
        &["inspect", "--format", "{{.Digest}}", &loaded],
        "inspecting the loaded AcornOCI image",
    )?
    .trim()
    .to_string();
    ensure!(
        inspected == digest,
        "Podman loaded image digest {inspected}, but the archive's manifest is {digest}"
    );

    let name = format!("acornoci-scenario-{}", std::process::id());
    let _ = Command::new("podman")
        .args(["rm", "-f", &name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    podman(
        &["run", "-d", "--init", "--name", &name, &loaded, "sleep", "infinity"],
        "starting the AcornOCI container",
    )?;
    let _guard = RemoveContainer(name.clone());

    let os_release = podman(&["exec", &name, "cat", "/etc/os-release"], "reading /etc/os-release")?;
    let field = |key: &str| -> Option<String> {
        os_release.lines().find_map(|line| {
            line.strip_prefix(&format!("{key}="))
                .map(|v| v.trim().trim_matches('"').to_string())
        })
    };
    let identity = &variant.contract.identity;
    ensure!(
        field("NAME").as_deref() == Some(distro_builder::container::NAME),
        "/etc/os-release NAME is {:?}, expected {:?}\n{os_release}",
        field("NAME"),
        distro_builder::container::NAME
    );
    ensure!(
        field("ID").as_deref() == Some(identity.os_id.as_str()),
        "/etc/os-release ID is {:?}, expected {:?}\n{os_release}",
        field("ID"),
        identity.os_id
    );
    ensure!(
        field("VERSION_ID").as_deref() == Some(identity.os_version.as_str()),
        "/etc/os-release VERSION_ID is {:?}, expected {:?}\n{os_release}",
        field("VERSION_ID"),
        identity.os_version
    );

    let tools = podman(
        &[
            "exec",
            &name,
            "sh",
            "-c",
            "test -x /usr/bin/recipe && test -x /usr/bin/recmcp && recipe --version | head -1 && recmcp --version | head -1",
        ],
        "checking recipe and recmcp in the container",
    )?;
    ensure!(
        tools.lines().any(|l| l.contains("recipe")) && tools.lines().any(|l| l.starts_with("recmcp ")),
        "the container's recipe/recmcp versions are unexpected:\n{tools}"
    );

    let account = podman(
        &[
            "exec",
            "-u",
            "acorn",
            "-e",
            "HOME=/var/home/acorn",
            &name,
            "sh",
            "-c",
            "id -un; test -w /var/home/acorn && echo home-writable; recipe install jq >/dev/null && ~/.local/share/recipe/profile/bin/jq --version",
        ],
        "checking the acorn account in the container",
    )?;
    let lines: Vec<&str> = account.lines().map(str::trim).collect();
    ensure!(
        lines.contains(&"acorn") && lines.contains(&"home-writable") && lines.iter().any(|line| line.starts_with("jq-")),
        "the acorn account, its home or a program it installs is wrong:\n{account}"
    );

    probe_base(&loaded)?;
    let repair = probe_repair(&loaded, run_dir)?;
    let tool_count = probe_recmcp(&name)?;
    let recagent = probe_recagent(&variant.repo_root, &loaded, run_dir)?;
    let evidence = format!(
        "AcornOCI {} manifest {digest} (tar SHA-256 {}), loaded by {podman_version} with the same digest; \
         /etc/os-release is NAME={} ID={} VERSION_ID={}, the image carries recipe and recmcp, \
         BusyBox and HTTPS work, the command is process 1 and keeps its exit status, acorn installs jq, {repair}, and recmcp answers initialize and tools/list ({tool_count} tools); recagent: {recagent}",
        identity.os_version,
        crate::release_cache::sha256_file(tar)?,
        distro_builder::container::NAME,
        identity.os_id,
        identity.os_version,
    );
    fs::write(run_dir.join("evidence.txt"), format!("{evidence}\n"))
        .with_context(|| format!("writing {}/evidence.txt", run_dir.display()))?;
    Ok(evidence)
}
