//! update-bridge (docs/production-readiness-designs/02-release-key-and-channel-trust.md,
//! Verification 3 and 5): the old key hands a 1.0 machine to a 1.1 release it does not trust
//! yet, and a 1.1 medium keeps installing after that key is retired and after it is revoked.
//!
//! The input is the newest local release build (the 1.1); the published 1.0 (`<os>-1`) is
//! downloaded from GitHub once into `.artifacts/releases-cache/`, as the `update` scenario does.
//! All keys are throwaway keys made for the run; they stand in for the production keys the
//! published 1.0 base carries and the 1.1 base ships, because the real private keys are not on
//! the build machine. The guest's key folder is `/run/bridge-keys`, which every command below
//! names (`RECUPDATE_KEYS_DIR`); it is recreated after each boot, as the `update` scenario does.
//!
//! For the selected mode:
//!
//! 1. Install the published 1.0 from its ISO, the way a person does.
//! 2. On the 1.0 system, with only the old key trusted: the bridge asset (`bridge.json`, a byte
//!    copy of the release's `release.json` signed by the old key) is readable by the 1.0
//!    recupdate; then the update runs through the normal release asset (`release.json`, signed
//!    by the old key) with `recab update` (A/B) or `recupdate apply` (mutable).
//! 3. The updated 1.1 system boots, records the new serial, and carries the new base's
//!    `/usr/bin/recupdate`. Its key folder now also holds the new key (the 1.1 base ships it),
//!    and a channel signed only by the new key is followed.
//! 4. A fetched release is verified with the network off: mutable resumes a recorded apply from
//!    the cache (`recupdate apply`, the intent's `boot` step, its channel and revocation list
//!    unreachable); A/B verifies the fetched release offline through `fetch-parts --from`, which
//!    has no apply intent to resume (recab re-fetches).
//! 5. The old recab beside the new recupdate (A/B) refuses a channel while the online revocation
//!    list is unreachable, naming `RECUPDATE_SKIP_REVOCATION_CHECK=1`; with the override it gets
//!    past that check and fails at the unreachable archive, changing nothing. On mutable the old
//!    1.0 recupdate accepts the same channel (it knows no revocation, the fail-before), and the
//!    new one refuses and then goes on with the override.
//! 6. A fresh 1.0 install runs the bridge command against `bridge.json` itself, with the old key
//!    alone: it reaches the same release and reboots into it. (Step 2 ran the command against
//!    the release asset.) There the same command a second time finishes the update
//!    (`super::finish_update`), and the system reboots into the complete release.
//! 7. A 1.1 ISO installs with the old key retired (not revoked): the medium's `release.json` is
//!    signed by the old key, and the base still trusts the old, new and root keys together. The
//!    installed base carries the committed key set under `usr/share/levitate/release-keys`.
//! 8. A 1.1 ISO installs after the old key's revocation (the medium re-signed by the new key),
//!    both online and with every part from a local folder and the network off (`--parts-from`);
//!    online `fetch-parts --list` verifies the release with the root-signed list in force.
//!
//! Nothing here signs with the production key or needs it.

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use recinit::live::{INITRAMFS_INSTALLED_ISO_PATH, KERNEL_ISO_PATH, LIVE_MEDIA_DIR};
use recpart::InstallMode;
use recpart::types::{ApplyResult, CONFIRM_TOKEN};
use recqemu::shell_quote;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::guest_shell::{host_address, json as parse_json, ok, run as run_code};
use super::install::{TestSystem, VGA_CONSOLE, SERIAL_CONSOLE};
use super::{
    Harness, INSTALL_DISK_FILENAME, INSTALL_OVMF_VARS_FILENAME, ScenarioId, boot_published_live,
};
use crate::budget::Budget;
use crate::channel::{Served, answer};
use crate::expect;
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::{Console, wait_installed_boot};
use crate::release_cache::{self, Published, Want};

/// Where the scenario puts the keys the guest trusts.
const KEYS: &str = "/run/bridge-keys";
/// Where the offline 1.1 install keeps the release's signed manifest and parts.
const PARTS_FROM: &str = "/run/bridge-parts";
/// The installed release's record: os, version and serial.
const RECORD: &str = "/usr/lib/levitate/release.json";
/// An address nothing answers on: a network that is off for the URL that names it.
const CLOSED: &str = "http://127.0.0.1:1";
/// The `channel` object every served channel carries (the 1.1-era form): issued in the past,
/// valid until the end of the century, so a run never depends on the host's date.
const ISSUED: &str = "2026-12-01T00:00:00Z";
const EXPIRES: &str = "2099-01-01T00:00:00Z";

// ------------------------------------------------------------------ keys

struct TestKey {
    name: &'static str,
    signing: SigningKey,
}

impl TestKey {
    fn new(name: &'static str, seed: u8) -> Self {
        Self {
            name,
            signing: SigningKey::from_bytes(&[seed; 32]),
        }
    }

    fn public(&self) -> String {
        STANDARD.encode(self.signing.verifying_key().to_bytes())
    }

    fn line(&self, bytes: &[u8]) -> String {
        STANDARD.encode(self.signing.sign(bytes).to_bytes())
    }
}

/// One `.sig` body: one base64 line per key, in order.
fn signature(keys: &[&TestKey], bytes: &[u8]) -> Vec<u8> {
    let mut text = String::new();
    for key in keys {
        text.push_str(&key.line(bytes));
        text.push('\n');
    }
    text.into_bytes()
}

/// A root-signed List of withdrawn keys.
fn revocation(serial: u64, entries: &[&TestKey], root: &TestKey) -> (Vec<u8>, Vec<u8>) {
    let list = json!({
        "schema": 1,
        "serial": serial,
        "date": &ISSUED[..10],
        "revoked": entries
            .iter()
            .map(|key| json!({
                "name": key.name,
                "key": key.public(),
                "reason": "update-bridge scenario",
            }))
            .collect::<Vec<_>>(),
    });
    let mut bytes = serde_json::to_vec_pretty(&list).unwrap_or_default();
    bytes.push(b'\n');
    let signature = signature(&[root], &bytes);
    (bytes, signature)
}

/// The shell command that recreates the guest's key folder: these `.pub` files, and, when
/// `revoked` is given, that root-signed list as the base floor.
fn keys_setup(keys: &[&TestKey], revoked: Option<(Vec<u8>, Vec<u8>)>) -> String {
    let mut command = format!("rm -rf {KEYS} && mkdir -p {KEYS}");
    for key in keys {
        command.push_str(&format!(
            " && printf '%s\\n' {} > {KEYS}/{}.pub",
            shell_quote(&key.public()),
            key.name
        ));
    }
    if let Some((list, sig)) = revoked {
        command.push_str(&format!(
            " && printf '%s' {} | base64 -d > {KEYS}/revoked.json",
            shell_quote(&STANDARD.encode(&list))
        ));
        command.push_str(&format!(
            " && printf '%s' {} | base64 -d > {KEYS}/revoked.json.sig",
            shell_quote(&STANDARD.encode(&sig))
        ));
    }
    command
}

// ------------------------------------------------------------------ the release served

/// The local release build's manifest with every archive's and part's name, SHA-256 and size,
/// and no URLs (each channel fills them for its own base address).
struct ReleaseSource {
    manifest: Value,
    /// `(served name, file)` for the base, boot and recipes archives and every part.
    assets: Vec<(String, PathBuf)>,
    /// The served part archive names (`parts-*.tar.zst`).
    part_archives: Vec<String>,
    serial: u64,
    version: String,
}

impl ReleaseSource {
    fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("release.json");
        let mut manifest: Value = serde_json::from_slice(
            &fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("{} is not JSON", path.display()))?;
        ensure!(manifest["schema"] == 1, "{} must have \"schema\": 1", path.display());
        let serial = manifest["serial"]
            .as_u64()
            .with_context(|| format!("{} has no serial", path.display()))?;
        let version = manifest["version"].as_str().unwrap_or_default().to_owned();
        let mut assets = Vec::new();
        for name in ["base.tar.zst", "boot.tar.zst", "recipes.tar.zst"] {
            let field = name.trim_end_matches(".tar.zst");
            let file = dir.join(name);
            let (sha256, size) = hash(&file)?;
            manifest[field]["sha256"] = json!(sha256);
            manifest[field]["size"] = json!(size);
            assets.push((name.to_owned(), file));
        }
        let mut part_archives = Vec::new();
        for part in manifest["parts"].as_array_mut().into_iter().flatten() {
            let name = part["name"]
                .as_str()
                .filter(|n| n.starts_with("parts-") && !n.contains(['/', '.']))
                .context("release.json: a part has no name of the form parts-<category>")?
                .to_owned();
            let served = format!("{name}.tar.zst");
            let file = dir.join(&served);
            let (sha256, size) = hash(&file)?;
            part["sha256"] = json!(sha256);
            part["size"] = json!(size);
            assets.push((served.clone(), file));
            part_archives.push(served);
        }
        // What recupdate does not read stays out: the ISO and the source list.
        if let Some(object) = manifest.as_object_mut() {
            object.remove("iso");
            object.remove("sources");
        }
        Ok(Self {
            manifest,
            assets,
            part_archives,
            serial,
            version,
        })
    }

    /// The manifest as `base` serves it: each archive and part URL filled for `base`, the serial
    /// optionally another one, and (a channel copy) the `channel` object.
    fn manifest_bytes(&self, base: &str, serial: Option<u64>, channel: bool) -> Vec<u8> {
        let mut manifest = self.manifest.clone();
        for (name, _) in &self.assets {
            let field = name.trim_end_matches(".tar.zst");
            if let Some(archive) = manifest.get_mut(field).filter(|a| a.is_object()) {
                archive["url"] = json!(format!("{base}{name}"));
            }
        }
        for part in manifest["parts"].as_array_mut().into_iter().flatten() {
            let name = part["name"].as_str().unwrap_or_default().to_owned();
            part["url"] = json!(format!("{base}{name}.tar.zst"));
        }
        if let Some(serial) = serial {
            manifest["serial"] = json!(serial);
        }
        if channel {
            manifest["channel"] = json!({"name": "stable", "issued": ISSUED, "expires": EXPIRES});
        }
        let mut bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }

    /// The served files that do not depend on the base address: the archives themselves.
    fn assets(&self) -> HashMap<String, Served> {
        self.assets
            .iter()
            .map(|(name, file)| (name.clone(), Served::File(file.clone())))
            .collect()
    }
}

fn hash(path: &Path) -> Result<(String, u64)> {
    ensure!(
        path.is_file(),
        "{} is missing; a release build writes it next to release.json",
        path.display()
    );
    let size = fs::metadata(path)?.len();
    Ok((release_cache::sha256_file(path)?, size))
}

// ------------------------------------------------------------------ the local channel

/// A local http server of named files, for a guest that reaches the host at `gateway`.
struct BridgeServer {
    base: String,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl BridgeServer {
    /// Bind a port, then let `files` build what it serves with the base address just bound.
    fn start(
        gateway: &str,
        files: impl FnOnce(&str) -> Result<HashMap<String, Served>>,
    ) -> Result<Self> {
        let gateway: Ipv4Addr = gateway
            .trim()
            .parse()
            .with_context(|| format!("the guest's default gateway {gateway:?} is not an IPv4 address; it needs a default route to reach the host"))?;
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding the host's local channel")?;
        let port = listener.local_addr()?.port();
        let base = format!("http://{gateway}:{port}/");
        let served = Arc::new(files(&base)?);
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let served = served.clone();
                            std::thread::spawn(move || {
                                let _ = answer(stream, &served);
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Ok(Self {
            base,
            stop,
            server: Some(server),
        })
    }

    fn url(&self, name: &str) -> String {
        format!("{}{name}", self.base)
    }

    /// The served manifest-and-signature pair of a channel, by the keys that sign it.
    fn put_channel(
        files: &mut HashMap<String, Served>,
        path: &str,
        bytes: &[u8],
        keys: &[&TestKey],
    ) {
        files.insert(path.to_owned(), Served::Bytes(bytes.to_vec()));
        files.insert(
            format!("{path}.sig"),
            Served::Bytes(signature(keys, bytes)),
        );
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

// ------------------------------------------------------------------ the installed system

/// One installed disk and its firmware variables, booted more than once.
struct Machine<'a> {
    h: &'a Harness,
    disk: PathBuf,
    vars: PathBuf,
    dir: PathBuf,
    boots: usize,
}

impl Machine<'_> {
    fn boot(&mut self) -> Result<session::Vm> {
        self.boots += 1;
        let log = self.dir.join(format!("boot-{:02}.serial.log", self.boots));
        let mut vm = session::spawn(VmSpec {
            disk: Some(&self.disk),
            flavour: distro_contract::profile::Flavour::Desktop,
            vars: Vars::Existing(&self.vars),
            serial_log: Some(&log),
            ..VmSpec::new(&self.h.variant, ScenarioId::UpdateBridge)
        })?;
        wait_installed_boot(vm.console()?, &self.h.variant)?;
        crate::qemu::login(vm.console()?, "root", expect::root_password(&self.h.variant))?;
        Ok(vm)
    }
}

/// Install the published release `from` onto a new disk in `dir`, with its own tools.
fn install_published(
    h: &Harness,
    from: &Published,
    mode: InstallMode,
    dir: &Path,
) -> Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(dir)?;
    let disk = dir.join(INSTALL_DISK_FILENAME);
    let vars = dir.join(INSTALL_OVMF_VARS_FILENAME);
    recqemu::create_disk(
        &disk,
        match mode {
            InstallMode::Ab => "96G",
            InstallMode::Mutable => "40G",
        },
    )?;
    let iso = from.iso()?;
    eprintln!(
        "    -> Install {}-{} ({}) from its published ISO, {mode}",
        from.os, from.serial, from.version
    );
    let mut live = boot_published_live(h, ScenarioId::UpdateBridge, &iso, Some((&disk, &vars)))?;
    let system = TestSystem {
        mode,
        root_password: expect::root_password(&h.variant),
        flavour: distro_contract::profile::Flavour::Desktop,
        release_dir: Some(&from.dir),
        before_setup: None,
    };
    let (target, _) = super::install::install(&mut live.remote, &h.variant, &system)?;
    live.remote
        .run("flushing installed filesystem writes", "sync", Budget::Stage.get())?;
    live.remote.run(
        "unmounting the install target",
        &format!("umount -R {}", shell_quote(&target)),
        Budget::Unmount.get(),
    )?;
    live.vm.shutdown_from_guest("poweroff")?;
    Ok((disk, vars))
}

/// The serial the booted system records.
fn booted_serial(console: &mut Console) -> Result<u64> {
    let command = format!("cat {RECORD}");
    let record = parse_json(&command, &ok(console, &command, Budget::Command)?)?;
    record["serial"]
        .as_u64()
        .with_context(|| format!("`{command}` names no serial: {record}"))
}

/// Run the bridge command on a fresh 1.0 install: apply the release served at `url` with the
/// old key alone, reboot, check the recorded serial, and finish the update from the same `url`
/// with the keys the new base ships and the root-signed list of withdrawn keys at `withdrawn`. The release asset and `bridge.json` are
/// byte-identical manifests with a one-line old-key signature; both must reach the update.
fn apply_bridge_on_fresh_1_0(
    h: &Harness,
    from: &Published,
    mode: InstallMode,
    dir: &Path,
    source: &ReleaseSource,
    [old, new, root]: [&TestKey; 3],
    [url, withdrawn]: [&str; 2],
) -> Result<()> {
    let (disk, vars) = install_published(h, from, mode, dir)?;
    let mut machine = Machine {
        h,
        disk,
        vars,
        dir: dir.to_path_buf(),
        boots: 0,
    };
    let mut vm = machine.boot()?;
    let console = vm.console()?;
    ok(console, &keys_setup(&[old], None), Budget::Command)?;
    let env = format!(
        "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={KEYS}",
        shell_quote(url)
    );
    let command = match mode {
        InstallMode::Ab => format!("env {env} recab update --json 2>&1"),
        InstallMode::Mutable => format!("env {env} recupdate apply --json 2>&1"),
    };
    let (code, output) = run_code(console, &command, Budget::Setup)?;
    fs::write(dir.join("bridge-update.log"), &output)?;
    ensure!(
        code == 0,
        "the bridge command against {url} on a fresh 1.0 install exited {code}; it printed:\n{output}"
    );
    vm.shutdown_from_guest("reboot")?;
    drop(vm);
    let mut sys = machine.boot()?;
    let serial = booted_serial(sys.console()?)?;
    ensure!(
        serial == source.serial,
        "after the bridge command against {url}, the system records serial {serial}; the update was to {}",
        source.serial
    );
    let console = sys.console()?;
    let setup = keys_setup(&[old, new, root], None);
    ok(console, &setup, Budget::Command)?;
    let env = format!("{env} RECUPDATE_REVOCATION_URL={}", shell_quote(withdrawn));
    let output = super::finish_update::finish(console, &env, mode, source.serial)?;
    fs::write(dir.join("bridge-finish.log"), &output)?;
    sys.shutdown_from_guest("reboot")?;
    drop(sys);
    let mut sys = machine.boot()?;
    let console = sys.console()?;
    ok(console, &setup, Budget::Command)?;
    super::finish_update::complete(console, &env, source.serial)?;
    sys.shutdown_from_guest("poweroff")
}

/// The `.pub` names the 1.1 base must ship under `usr/share/levitate/release-keys`:
/// every key committed in `distro/keys/release/`.
fn expected_base_keys(h: &Harness) -> Result<Vec<String>> {
    let dir = h.variant.repo_root.join("distro/keys/release");
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "pub") {
            names.push(
                path.file_name()
                    .and_then(|name| name.to_str())
                    .with_context(|| format!("{} has no file name", path.display()))?
                    .to_owned(),
            );
        }
    }
    names.sort();
    ensure!(!names.is_empty(), "no public key in {}", dir.display());
    Ok(names)
}

/// The SHA-256 of `member` in the release's `base.tar.zst`, extracted under `work`.
fn base_member_sha(source: &ReleaseSource, member: &str, work: &Path) -> Result<String> {
    let base = source
        .assets
        .iter()
        .find(|(name, _)| name == "base.tar.zst")
        .map(|(_, file)| file.clone())
        .context("the release source has no base.tar.zst")?;
    fs::create_dir_all(work)?;
    let listing = std::process::Command::new("tar")
        .arg("--zstd")
        .arg("-tf")
        .arg(&base)
        .output()
        .with_context(|| format!("listing {}", base.display()))?;
    ensure!(
        listing.status.success(),
        "tar could not list {}:\n{}",
        base.display(),
        String::from_utf8_lossy(&listing.stderr)
    );
    let entry = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .find(|line| line.trim_start_matches("./") == member)
        .map(str::to_owned)
        .with_context(|| format!("{} has no {member}", base.display()))?;
    let status = std::process::Command::new("tar")
        .arg("--zstd")
        .arg("-xf")
        .arg(&base)
        .arg("-C")
        .arg(work)
        .arg(&entry)
        .status()
        .with_context(|| format!("running tar on {}", base.display()))?;
    ensure!(
        status.success(),
        "tar could not extract {member} from {}",
        base.display()
    );
    release_cache::sha256_file(&work.join(member))
}

/// A 1.1 install from the release ISO: the medium's `release.json` signed by `signer`, and the
/// live system trusting exactly `keys` (with `revoked` as its base floor); the installed base
/// must also carry the keys committed in `distro/keys/release/`. `offline` takes the manifest and
/// every part from a folder with the network off (`--parts-from`).
#[allow(clippy::too_many_arguments)]
fn install_release(
    h: &Harness,
    iso: &Path,
    mode: InstallMode,
    dir: &Path,
    source: &ReleaseSource,
    signer: &TestKey,
    keys: &[&TestKey],
    revoked: Option<(Vec<u8>, Vec<u8>)>,
    offline: bool,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    let disk = dir.join(INSTALL_DISK_FILENAME);
    let vars = dir.join(INSTALL_OVMF_VARS_FILENAME);
    recqemu::create_disk(
        &disk,
        match mode {
            InstallMode::Ab => "96G",
            InstallMode::Mutable => "40G",
        },
    )?;
    eprintln!("    -> Install {} {} from the release ISO, {mode}", source.version, source.serial);
    let mut live = boot_published_live(h, ScenarioId::UpdateBridge, iso, Some((&disk, &vars)))?;
    let gateway = host_address(live.vm.console()?)?;
    let floor = revoked.clone();
    let server = BridgeServer::start(&gateway, move |base| {
        let mut files = source.assets();
        let bytes = source.manifest_bytes(base, None, false);
        BridgeServer::put_channel(&mut files, "release.json", &bytes, &[signer]);
        if let Some((list, sig)) = floor {
            // Online, the withdrawal list is read from the same host.
            files.insert("revoked.json".into(), Served::Bytes(list));
            files.insert("revoked.json.sig".into(), Served::Bytes(sig));
        }
        Ok(files)
    })?;
    live.remote.run(
        "trusting the release's keys in the live session",
        &keys_setup(keys, revoked.clone()),
        Budget::Command.get(),
    )?;
    let online_env = format!(
        "RECUPDATE_KEYS_DIR={KEYS} RECUPDATE_RELEASE_BASE_URL={} RECUPDATE_REVOCATION_URL={} ",
        shell_quote(&server.base),
        shell_quote(&server.url("revoked.json"))
    );
    let env = if offline {
        format!("RECUPDATE_KEYS_DIR={KEYS} ")
    } else {
        online_env.clone()
    };
    if revoked.is_some() {
        // The release is re-signed by the trusted key (`release resign`), so the revoked old
        // key is in the list while nothing on offer needs it. Prove the online parts path
        // verifies the release with the list in force before the network is closed.
        let command = format!("env {online_env}recupdate fetch-parts --list 2>&1");
        let (code, output) = run_code(live.vm.console()?, &command, Budget::Stage)?;
        ensure!(
            code == 0,
            "ran `recupdate fetch-parts --list` on the re-signed release with the old key revoked; it exited {code}. It printed:\n{output}"
        );
    }
    let parts_from = if offline {
        let mut names = vec!["release.json".to_owned(), "release.json.sig".to_owned()];
        names.extend(source.part_archives.iter().cloned());
        let download = format!(
            "rm -rf {PARTS_FROM} && mkdir -p {PARTS_FROM} && for n in {}; do curl -fsS -o {PARTS_FROM}/$n {}$n || exit 1; done",
            names.join(" "),
            server.base
        );
        live.remote.run(
            "fetching the signed manifest and parts into a local folder",
            &download,
            Budget::Stage.get(),
        )?;
        Some(PARTS_FROM)
    } else {
        None
    };
    // Offline, nothing on the network is needed or available: close it before the install.
    if offline {
        drop(server);
    }

    let target = install_steps(&mut live.remote, h, mode, &env, parts_from)?;
    let installed_serial = live.remote.run(
        "reading the installed release record",
        &format!("cat {}{RECORD}", shell_quote(&target)),
        Budget::Command.get(),
    )?;
    let record: Value = serde_json::from_str(installed_serial.trim())
        .with_context(|| format!("{target}{RECORD} is not JSON: {}", installed_serial.trim()))?;
    ensure!(
        record["serial"].as_u64() == Some(source.serial),
        "the installed system records serial {}; the release is serial {}",
        record["serial"],
        source.serial
    );
    let wanted = base_member_sha(source, "usr/bin/recupdate", &dir.join("base-check"))?;
    let got = live.remote.run(
        "checking the installed recupdate",
        &format!("sha256sum {}/usr/bin/recupdate | awk '{{print $1}}'", shell_quote(&target)),
        Budget::Command.get(),
    )?;
    ensure!(
        got.trim() == wanted,
        "the installed system's /usr/bin/recupdate has SHA-256 {}; the release base's has {wanted}",
        got.trim()
    );
    let installed_keys = live.remote.run(
        "listing the installed release keys",
        &format!(
            "cd {}/usr/share/levitate/release-keys && for f in *.pub; do [ -e \"$f\" ] && echo \"$f\"; done | sort",
            shell_quote(&target)
        ),
        Budget::Command.get(),
    )?;
    let expected = expected_base_keys(h)?;
    ensure!(
        installed_keys.trim() == expected.join("\n"),
        "the installed 1.1 base ships the keys {:?} under usr/share/levitate/release-keys; the committed set is {:?}",
        installed_keys.lines().collect::<Vec<_>>(),
        expected
    );
    live.remote
        .run("flushing installed filesystem writes", "sync", Budget::Stage.get())?;
    live.remote.run(
        "unmounting the install target",
        &format!("umount -R {}", shell_quote(&target)),
        Budget::Unmount.get(),
    )?;
    live.vm.shutdown_from_guest("poweroff")?;
    Ok(())
}

/// The shipped tools in the order the live install docs give them; returns the target.
fn install_steps(
    remote: &mut recshuttle::Remote,
    h: &Harness,
    mode: InstallMode,
    env: &str,
    parts_from: Option<&str>,
) -> Result<String> {
    let disk = remote.run(
        "listing the disks",
        "recpart list-disks --json",
        Budget::Stage.get(),
    )?;
    let disks: recpart::types::DiskListResult =
        serde_json::from_str(&disk).context("parsing recpart list-disks JSON")?;
    let disk = disks
        .disks
        .iter()
        .find(|d| !d.read_only && !d.install_medium)
        .context("recpart lists no writable disk to install to")?
        .target
        .path
        .display()
        .to_string();
    let applied: ApplyResult = serde_json::from_str(&remote.run(
        "partitioning, formatting and mounting (recpart)",
        &format!(
            "recpart apply --disk {} --mode {mode} --confirm {CONFIRM_TOKEN} --json",
            shell_quote(&disk)
        ),
        Budget::Stage.get(),
    )?)
    .context("parsing recpart apply JSON")?;
    let target = applied.handoff.install_target.clone();
    let t = shell_quote(&target);
    remote.run("extracting the rootfs (recstrap)", &format!("recstrap --force {t}"), Budget::Stage.get())?;
    remote.run(
        "generating fstab (recfstab)",
        &format!("recfstab {t} >> {}/etc/fstab", shell_quote(&target)),
        Budget::Stage.get(),
    )?;
    let mut setup = format!(
        "recsetup apply --root {t} --hostname {} --root-password --passwords-stdin --machine-id --boot {mode} --kernel {} --options {} --initrd {}",
        shell_quote(&h.variant.contract.identity.default_hostname),
        shell_quote(&format!("{LIVE_MEDIA_DIR}/{KERNEL_ISO_PATH}")),
        shell_quote(&format!("{VGA_CONSOLE} {SERIAL_CONSOLE}")),
        shell_quote(&format!("{LIVE_MEDIA_DIR}/{INITRAMFS_INSTALLED_ISO_PATH}")),
    );
    match mode {
        InstallMode::Ab => {
            let slots = &applied.handoff.mode_context;
            let a = slots
                .slot_a_device
                .as_ref()
                .context("recpart reported no root A device")?;
            let b = slots
                .slot_b_device
                .as_ref()
                .context("recpart reported no root B device")?;
            setup.push_str(&format!(" --slot-a {} --slot-b {}", shell_quote(a), shell_quote(b)));
        }
        InstallMode::Mutable => {
            let device = &applied
                .handoff
                .mount_map
                .iter()
                .find(|m| m.path == target)
                .context("recpart mounted no root filesystem")?
                .device;
            setup.push_str(&format!(" --root-device {}", shell_quote(device)));
        }
    }
    if let Some(folder) = parts_from {
        setup.push_str(&format!(" --parts-from {}", shell_quote(folder)));
    }
    let passwords = format!(
        "printf '%s\\n' {}",
        shell_quote(&format!("root:{}", expect::root_password(&h.variant)))
    );
    remote.run(
        "configuring and booting the installed system (recsetup)",
        &format!("{passwords} | {env}{setup}"),
        Budget::Setup.get(),
    )?;
    Ok(target)
}

// ------------------------------------------------------------------ the checks

/// `recupdate check --json` with `env`, which must exit 0; the report.
fn check(console: &mut Console, env: &str, what: &str) -> Result<Value> {
    let command = format!("env {env} recupdate check --json 2>&1");
    let output = ok(console, &command, Budget::Stage)
        .with_context(|| format!("{what}: `{command}`"))?;
    parse_json(&command, &output).with_context(|| format!("{what}: `{command}`"))
}

/// A command that must fail and name `words`.
fn refused(console: &mut Console, command: &str, words: &[&str], what: &str) -> Result<String> {
    let (code, output) = run_code(console, command, Budget::Stage)?;
    ensure!(code != 0, "{what}: `{command}` exited 0; it was to refuse. It printed:\n{output}");
    for word in words {
        ensure!(
            output.contains(word),
            "{what}: `{command}` refused without naming {word:?}. It printed:\n{output}"
        );
    }
    Ok(output)
}

/// Every process that keeps recab's lock open.
fn lock_holders(console: &mut Console) -> Result<String> {
    let command = "for p in /proc/[0-9]*; do ls -l $p/fd 2>/dev/null | grep -q /run/lock/recab.lock && echo \"$p $(cat $p/comm 2>/dev/null)\"; done";
    Ok(run_code(console, command, Budget::Command)?.1.trim().to_owned())
}

/// What the mutable system applies offline: the release the update fetched, then a recorded
/// apply whose boot step remains. The channel and the withdrawal list are unreachable.
fn resume_offline(console: &mut Console, source: &ReleaseSource) -> Result<()> {
    let folder = format!("/var/cache/recupdate/{}", source.serial);
    ok(console, &format!("test -f {folder}/release.json"), Budget::Command).with_context(|| {
        format!(
            "the update left no fetched release in {folder}; `recupdate apply` fetches before it writes, so the cache must hold it"
        )
    })?;
    let intent = json!({
        "schema": 1,
        "version": source.version,
        "serial": source.serial,
        "folder": folder,
        "step": "boot",
    })
    .to_string();
    ok(
        console,
        &format!(
            "mkdir -p /var/lib/recupdate && printf '%s\\n' {} > /var/lib/recupdate/applying.json",
            shell_quote(&intent)
        ),
        Budget::Command,
    )?;
    let apply = format!(
        "env RECUPDATE_KEYS_DIR={KEYS} RECUPDATE_CHANNEL_URL={}/release.json RECUPDATE_REVOCATION_URL={}/revoked.json recupdate apply 2>&1",
        CLOSED, CLOSED
    );
    let (code, output) = run_code(console, &apply, Budget::Setup)?;
    ensure!(
        code == 0 && output.contains("Checking the downloaded release of the interrupted update"),
        "the recorded apply did not continue from the fetched release with the network off (exit {code}):\n{output}"
    );
    ok(console, "test ! -e /var/lib/recupdate/applying.json", Budget::Command)
        .context("the resumed apply left its record in /var/lib/recupdate/applying.json")?;
    Ok(())
}

/// What the A/B system verifies offline: the release the update fetched, from its cache, with
/// `fetch-parts --from` (there is no apply intent to resume; recab re-fetches).
fn verify_fetched_offline(console: &mut Console, source: &ReleaseSource) -> Result<()> {
    let folder = format!("/var/cache/recupdate/{}", source.serial);
    ok(console, &format!("test -f {folder}/release.json"), Budget::Command).with_context(|| {
        format!(
            "the update left no fetched release in {folder}; `recab update` fetches into that cache before it writes"
        )
    })?;
    let command = format!(
        "env RECUPDATE_KEYS_DIR={KEYS} RECUPDATE_REVOCATION_URL={}/revoked.json recupdate fetch-parts --from {folder} --list 2>&1",
        CLOSED
    );
    let (code, output) = run_code(console, &command, Budget::Stage)?;
    ensure!(
        code == 0 && output.contains("\"parts\""),
        "the fetched release was not verified with the network off (`{command}`, exit {code}):\n{output}"
    );
    ensure!(
        output.contains("checked against the list of withdrawn release keys"),
        "the offline check did not say which withdrawal list it used:\n{output}"
    );
    Ok(())
}

// ------------------------------------------------------------------ the scenario

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    let os_id = variant.contract.identity.os_id.clone();
    let mode = h.install_mode;
    let release_dir = iso.parent().context("the release ISO has no folder")?;
    let source = ReleaseSource::read(release_dir).with_context(|| {
        format!(
            "reading the release build {}; `cargo xtask build release {}` writes it",
            release_dir.display(),
            variant.id
        )
    })?;
    let published = release_cache::fetch(&variant.repo_root, &os_id, 1, Want { install: true, base: false })?;
    ensure!(
        source.serial > published.serial,
        "the local release build is serial {}; it must be above the published {}-{} it updates",
        source.serial,
        published.os,
        published.serial
    );
    let work = run_dir.join("bridge");
    fs::create_dir_all(&work)?;

    let old = TestKey::new("old", 1);
    let new = TestKey::new("new", 2);
    let root = TestKey::new("main.root", 3);
    let (revoked_old, revoked_old_sig) = revocation(1, &[&old], &root);
    // The 1.1-era story before the cut-off: the old key is still trusted and not withdrawn.
    let (empty_revocation, empty_revocation_sig) = revocation(1, &[], &root);

    // 1. Install the published 1.0 and boot it.
    let (disk, vars) = install_published(h, &published, mode, &work.join("from-1.0"))?;
    let mut machine = Machine {
        h,
        disk,
        vars,
        dir: work.join("from-1.0"),
        boots: 0,
    };
    let mut vm = machine.boot()?;
    let console = vm.console()?;
    let gateway = host_address(console)?;
    let serial = booted_serial(console)?;
    ensure!(
        serial == published.serial,
        "the system installed from {}-{} records serial {serial}",
        published.os,
        published.serial
    );
    // The 1.0 tools stay reachable after the update, which keeps the old recab (recab is not
    // in the 1.0 base) and the old recupdate for the checks below. They live under /var: a base
    // owns /root and may replace it, while /var/lib/update-bridge is the scenario's own folder.
    ok(
        console,
        "mkdir -p /var/lib/update-bridge && cp /usr/bin/recab /var/lib/update-bridge/recab-1.0 && cp /usr/bin/recupdate /var/lib/update-bridge/recupdate-1.0",
        Budget::Command,
    )?;

    // 2. The channel: the 1.1 release signed by the old key (also as the bridge asset), a
    // channel signed only by the new key, an empty root-signed withdrawal list for the
    // pre-cut-off story, the list that withdraws the old key for the refusal, and a manifest
    // whose archives are unreachable (to prove the revocation override was passed).
    let server = BridgeServer::start(&gateway, |base| {
        let mut files = source.assets();
        let bytes = source.manifest_bytes(base, None, true);
        BridgeServer::put_channel(&mut files, "release.json", &bytes, &[&old]);
        BridgeServer::put_channel(&mut files, "bridge.json", &bytes, &[&old]);
        let next = source.manifest_bytes(base, Some(source.serial + 1), true);
        BridgeServer::put_channel(&mut files, "new.json", &next, &[&new]);
        let unreachable = source.manifest_bytes(&format!("{CLOSED}/"), Some(source.serial + 1), true);
        BridgeServer::put_channel(&mut files, "unreachable.json", &unreachable, &[&new]);
        files.insert("empty.json".into(), Served::Bytes(empty_revocation.clone()));
        files.insert(
            "empty.json.sig".into(),
            Served::Bytes(empty_revocation_sig.clone()),
        );
        files.insert("revoked.json".into(), Served::Bytes(revoked_old.clone()));
        files.insert(
            "revoked.json.sig".into(),
            Served::Bytes(revoked_old_sig.clone()),
        );
        Ok(files)
    })?;

    // 3. The 1.0 system trusts the old key alone and can read the bridge asset.
    ok(console, &keys_setup(&[&old], None), Budget::Command)?;
    let bridge = format!(
        "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={KEYS}",
        shell_quote(&server.url("bridge.json"))
    );
    let report = check(
        console,
        &bridge,
        "the 1.0 recupdate reading the bridge asset",
    )?;
    ensure!(
        report["available"]["serial"].as_u64() == Some(source.serial),
        "the 1.0 recupdate did not report the bridge release (serial {}): {report}",
        source.serial
    );

    // 4. The update through the normal channel, with the old key alone.
    let env = format!(
        "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={KEYS}",
        shell_quote(&server.url("release.json"))
    );
    let update = match mode {
        InstallMode::Ab => format!("env {env} recab update --json 2>&1"),
        InstallMode::Mutable => format!("env {env} recupdate apply --json 2>&1"),
    };
    eprintln!("    -> Update {}-{} to serial {} ({update})", published.os, published.serial, source.serial);
    let (code, output) = run_code(console, &update, Budget::Setup)?;
    fs::write(work.join("update.log"), &output)?;
    ensure!(code == 0, "ran `{update}`; it exited {code}. It printed:\n{output}");
    vm.shutdown_from_guest("reboot")?;
    drop(vm);

    // 5. The updated 1.1 system.
    let mut sys = machine.boot()?;
    let console = sys.console()?;
    let serial = booted_serial(console)?;
    ensure!(
        serial == source.serial,
        "after the update and a reboot the system records serial {serial}; the update was to {}",
        source.serial
    );
    let wanted = base_member_sha(&source, "usr/bin/recupdate", &work.join("base-check"))?;
    let got = ok(
        console,
        "sha256sum /usr/bin/recupdate | awk '{print $1}'",
        Budget::Command,
    )?;
    ensure!(
        got == wanted,
        "the updated system's /usr/bin/recupdate has SHA-256 {got}; the new base's has {wanted}"
    );
    if mode == InstallMode::Ab {
        // recab's write rule needs the updated root to be the boot default before the checks
        // below run `recab update` again.
        let command = "recab --json status";
        let status = parse_json(command, &ok(console, command, Budget::Command)?)?;
        let booted = status["booted"]
            .as_str()
            .context("recab status names no booted root")?
            .to_owned();
        let wanted = shell_quote(&format!("\"boot_default\": *\"{booted}\""));
        ok(
            console,
            &format!(
                "(i=0; while [ $i -lt 100 ]; do recab --json status | grep -Eq {wanted} && exit 0; i=$((i+1)); sleep 2; done; exit 1)"
            ),
            Budget::Started,
        )
        .with_context(|| {
            format!("root {booted} did not become the boot default after the update started it (recab-started)")
        })?;
    }
    // The 1.1 base ships the new key (and the root key); the old key stays until the cut-off.
    ok(console, &keys_setup(&[&old, &new, &root], None), Budget::Command)?;
    // A channel signed only by the new key is followed. Before the cut-off the old key has not
    // been withdrawn yet, so this uses the empty root-signed list; `check` remembers it, and
    // step 6's offline resume must still accept the cached release signed by the old key.
    let new_only = format!(
        "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={KEYS} RECUPDATE_REVOCATION_URL={}",
        shell_quote(&server.url("new.json")),
        shell_quote(&server.url("empty.json"))
    );
    let report = check(console, &new_only, "the updated system following the new key")?;
    ensure!(
        report["available"]["serial"].as_u64() == Some(source.serial + 1),
        "the updated system did not report the channel signed only by the new key (serial {}): {report}",
        source.serial + 1
    );
    ensure!(
        report["revocations"] == "checked",
        "the updated system did not check the withdrawal list: {report}"
    );

    // 6. A fetched release is verified with the network off.
    match mode {
        InstallMode::Ab => verify_fetched_offline(console, &source)?,
        InstallMode::Mutable => resume_offline(console, &source)?,
    }

    // 7. Old recab (A/B) or the old 1.0 recupdate (mutable) beside the new recupdate: the new
    // code refuses an unchecked withdrawal list, and the override lets it go on. The old key is
    // now retired and withdrawn: only the new and root keys are trusted, with the floor.
    ok(
        console,
        &keys_setup(&[&new, &root], Some((revoked_old.clone(), revoked_old_sig.clone()))),
        Budget::Command,
    )?;
    let closed = format!(
        "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={KEYS} RECUPDATE_REVOCATION_URL={}/revoked.json",
        shell_quote(&server.url("unreachable.json")),
        CLOSED
    );
    match mode {
        InstallMode::Ab => {
            let command = format!("env {closed} /var/lib/update-bridge/recab-1.0 update --json 2>&1");
            refused(
                console,
                &command,
                &["withdrawn release keys", "RECUPDATE_SKIP_REVOCATION_CHECK=1"],
                "the 1.0 recab with the new recupdate, the withdrawal list unreachable",
            )?;
            let with_override = format!("env {closed} RECUPDATE_SKIP_REVOCATION_CHECK=1 /var/lib/update-bridge/recab-1.0 update --json 2>&1");
            let (code, output) = run_code(console, &with_override, Budget::Stage)?;
            ensure!(
                code != 0
                    && !output.contains("connect to the network and run this again")
                    && !output.contains("pass --skip-revocation-check"),
                "with RECUPDATE_SKIP_REVOCATION_CHECK=1 the 1.0 recab still refused at the withdrawal list (exit {code}):\n{output}"
            );
            ensure!(
                output.contains("going on with the list this computer last saw"),
                "with RECUPDATE_SKIP_REVOCATION_CHECK=1 the 1.0 recab did not pass recupdate's override warning on; it printed:\n{output}"
            );
        }
        InstallMode::Mutable => {
            // Fail-before: the 1.0 recupdate knows no withdrawal list and goes on to the
            // archive, which proves the new recupdate's check is what refuses below.
            let command = format!("env {closed} /var/lib/update-bridge/recupdate-1.0 fetch 2>&1");
            let (code, output) = run_code(console, &command, Budget::Stage)?;
            ensure!(
                code != 0 && !output.contains("withdrawn release keys"),
                "the 1.0 recupdate refused at a withdrawal list it does not know (exit {code}):\n{output}"
            );
            let command = format!("env {closed} /usr/bin/recupdate fetch 2>&1");
            refused(
                console,
                &command,
                &["withdrawn release keys", "RECUPDATE_SKIP_REVOCATION_CHECK=1"],
                "the new recupdate, the withdrawal list unreachable",
            )?;
            let with_override = format!("env {closed} RECUPDATE_SKIP_REVOCATION_CHECK=1 /usr/bin/recupdate fetch 2>&1");
            let (code, output) = run_code(console, &with_override, Budget::Stage)?;
            ensure!(
                code != 0
                    && !output.contains("connect to the network and run this again")
                    && !output.contains("pass --skip-revocation-check"),
                "with RECUPDATE_SKIP_REVOCATION_CHECK=1 the new recupdate still refused at the withdrawal list (exit {code}):\n{output}"
            );
            ensure!(
                output.contains("going on with the list this computer last saw"),
                "with RECUPDATE_SKIP_REVOCATION_CHECK=1 the new recupdate did not print the override warning; it printed:\n{output}"
            );
        }
    }
    let holders = lock_holders(console)?;
    ensure!(
        holders.is_empty(),
        "after the update, processes still hold recab's lock open:\n{holders}"
    );
    sys.shutdown_from_guest("poweroff")?;

    // 8. The bridge command against `bridge.json` on a fresh 1.0 install. Step 4 already ran it
    // against the release asset itself; `bridge.json` is the byte copy with the old key's
    // one-line signature that a 1.0 machine is told to apply after the cut-off.
    apply_bridge_on_fresh_1_0(
        h,
        &published,
        mode,
        &work.join("bridge-asset"),
        &source,
        [&old, &new, &root],
        [&server.url("bridge.json"), &server.url("empty.json")],
    )
    .context("the bridge command against bridge.json on a fresh 1.0 install")?;
    drop(server);

    // 9. A 1.1 install with the old key retired (not revoked): the medium's release.json is
    // signed by the old key, and the 1.1 base still trusts it together with the new and root
    // keys. The next base drops the old key and signs the channel with the new one; that is
    // what step 10's revocation then has to survive.
    install_release(
        h,
        iso,
        mode,
        &work.join("retired"),
        &source,
        &old,
        &[&old, &new, &root],
        None,
        false,
    )
    .context("a 1.1 install with the old key retired")?;

    // 10. A 1.1 install after the old key's revocation: the medium is re-signed by the new key,
    // the list withdraws the old one, and the install succeeds online and with every part from
    // a local folder and the network off.
    install_release(
        h,
        iso,
        mode,
        &work.join("revoked-online"),
        &source,
        &new,
        &[&new, &root],
        Some((revoked_old.clone(), revoked_old_sig.clone())),
        false,
    )
    .context("a 1.1 install online after the old key's revocation")?;
    install_release(
        h,
        iso,
        mode,
        &work.join("revoked"),
        &source,
        &new,
        &[&new, &root],
        Some((revoked_old, revoked_old_sig)),
        true,
    )
    .context("a 1.1 install after the old key's revocation")?;

    Ok(format!(
        "{}-{} ({mode}) updated to {} (serial {}) through a release asset signed by the old key, a fresh 1.0 install did the same through bridge.json and finished with a second update, the 1.1 system followed a channel signed only by the new key, a fetched release was verified with the network off, the old recab (A/B) or the 1.0 recupdate (mutable) beside the new one refused an unchecked withdrawal list and went on with RECUPDATE_SKIP_REVOCATION_CHECK=1, a 1.1 ISO installed with the old key retired and its base carrying the committed keys, and again after its revocation online and with the parts from a local folder",
        published.os, published.version, source.version, source.serial
    ))
}
