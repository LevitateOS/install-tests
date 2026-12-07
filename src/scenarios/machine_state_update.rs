//! machine-state-update (docs/production-readiness-designs/01-per-machine-state.md,
//! "Verification"): settings across an update on an A/B install.
//!
//! Inputs: an A/B install (`--mode ab`) and the newest local release build.
//!
//! The served release N+1. In a folder of the run, the scenario makes the
//! release build into the next release: its serial (in `release.json` and in
//! the base's `usr/lib/levitate/release.json`) is one above the booted
//! root's, the base's `etc/passwd` and `etc/group` gain a system account
//! `msacct` (an id free in the base, below 1000), the base gains
//! `usr/share/machine-state/owned`, owned by that account by name, and two
//! shipped `/etc` files get one comment line more: the first two of
//! `etc/protocols`, `etc/services`, `etc/inputrc`, `etc/motd`, `etc/shells`
//! that the base has. The first is left alone on the running system, the
//! second is edited there. The manifest is filled for a local address, signed
//! with a throwaway key and served from the host as the channel file
//! (`stable.json`) and as `release.json`, with the base, boot, recipes and
//! parts files; the guest trusts only that key.
//!
//! 1. Root A: the settings of machine-state are made, and the second file is
//!    edited. `recab --json update` against the channel finishes; its
//!    `hidden_settings` event names the edited file; `done` says
//!    `up_to_date: false`. A setting saved after the update and before the
//!    restart (`/etc/machine-state-late`).
//! 2. The restart boots the new root (the new serial): every setting is
//!    there, the late one too; `msacct` is in the running `/etc/passwd` and in
//!    the root's own `etc/passwd` (`/run/recab/booted/etc/passwd`) with the
//!    same id, and `usr/share/machine-state/owned` is owned by that id; the
//!    untouched file is the release's; the edited one is the user's, and
//!    `recab compare --json` lists it in `hidden_settings`. The retired
//!    drop-ins (systemd) or the `# recab immutable clock` block (OpenRC) are
//!    not in this root's own `/etc`.
//! 3. `before-<serial>` exists and `recab status` names it. The edited file
//!    is edited again; `recab settings restore before-<serial> --yes`;
//!    restart: the file has the first edit, the late setting is gone (it was
//!    saved after the copy was made), and the newer upper is in
//!    `set-aside/<boot id>/upper` with `upper` in `.recab-moved`.
//! 4. `recab settings reset` of the edited file; restart: `/etc` shows the
//!    file the root ships.
//!
//! This module also holds the local release channel the other update
//! scenarios of topic 01 serve.

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use recqemu::shell_quote;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::guest_shell::host_address;
use super::machine_state::{BOOTED, Machine, SETTINGS_DIR, Settings, Sys, require_mode, retired_present};
use super::release_1_0::booted_serial;
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;
use crate::channel::{Served, answer};

/// Where the throwaway public key goes in the guest.
const GUEST_KEYS_DIR: &str = "/run/scenario-release-keys";
/// The base's record of the release it is.
const BASE_RELEASE_RECORD: &str = "usr/lib/levitate/release.json";
/// The shipped `/etc` files the next release may change, in order of choice.
const CHANGEABLE: [&str; 5] = ["etc/protocols", "etc/services", "etc/inputrc", "etc/motd", "etc/shells"];
/// The system account the next release adds.
const ACCOUNT: &str = "msacct";
/// The file the next release ships owned by that account.
const OWNED: &str = "usr/share/machine-state/owned";
/// The setting saved between `recab update` and the restart.
const LATE: &str = "/etc/machine-state-late";

/// Run a host program; its standard output, or the facts when it fails.
pub(super) fn host(program: &str, args: &[&str], stdout: Option<&Path>) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command.args(args).stderr(Stdio::piped());
    if let Some(path) = stdout {
        command.stdout(fs::File::create(path).with_context(|| format!("creating {}", path.display()))?);
    } else {
        command.stdout(Stdio::piped());
    }
    let shown = format!("{program} {}", args.join(" "));
    let out = command
        .output()
        .with_context(|| format!("starting `{shown}` on the host; the scenario needs {program} on PATH"))?;
    ensure!(
        out.status.success(),
        "ran `{shown}` on the host; it ended with {}. It printed:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

/// The release build next to `iso`: its folder and unsigned manifest.
pub(super) fn read_build(h: &Harness, iso: &Path) -> Result<(PathBuf, Value)> {
    let dir = iso.parent().context("the release ISO has no folder")?.to_path_buf();
    let path = dir.join("release.json");
    let manifest: Value = serde_json::from_slice(&fs::read(&path).with_context(|| {
        format!("reading {}; `cargo xtask build release {}` writes it next to the ISO", path.display(), h.variant.id)
    })?)
    .with_context(|| format!("{} is not JSON", path.display()))?;
    Ok((dir, manifest))
}

/// The files of the build in `dir` a channel serves: base, boot, recipes and
/// every part the manifest lists, by the name they are served under.
pub(super) fn build_files(dir: &Path, manifest: &Value) -> Result<Vec<(String, PathBuf)>> {
    let mut files: Vec<(String, PathBuf)> = ["base", "boot", "recipes"]
        .iter()
        .map(|k| (format!("{k}.tar.zst"), dir.join(format!("{k}.tar.zst"))))
        .collect();
    for part in manifest["parts"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let name = part["name"]
            .as_str()
            .filter(|n| n.starts_with("parts-") && !n.contains(['/', '.']))
            .context("release.json: a part has no name of the form parts-<category>")?;
        files.push((format!("{name}.tar.zst"), dir.join(format!("{name}.tar.zst"))));
    }
    for (name, file) in &files {
        ensure!(file.is_file(), "{} is missing; the release build writes {name} next to release.json", file.display());
    }
    Ok(files)
}

/// The part names a manifest lists.
pub(super) fn part_names(manifest: &Value) -> Vec<String> {
    manifest["parts"]
        .as_array()
        .map(|parts| parts.iter().filter_map(|p| p["name"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// A base archive unpacked to a plain tar in the run, to read and change.
pub(super) struct BaseTar {
    pub tar: PathBuf,
    listing: Vec<String>,
}

impl BaseTar {
    pub fn open(archive: &Path, tar: PathBuf) -> Result<Self> {
        host("zstd", &["-d", "-q", "-f", "-c", &archive.display().to_string()], Some(&tar))?;
        let listing = String::from_utf8(host("tar", &["-tf", &tar.display().to_string()], None)?)?
            .lines()
            .map(str::to_owned)
            .collect();
        Ok(Self { tar, listing })
    }

    /// The archive's entry for `rel`, as the archive spells it (with or
    /// without `./`).
    pub fn entry(&self, rel: &str) -> Option<String> {
        self.listing
            .iter()
            .find(|e| e.trim_start_matches("./").trim_end_matches('/') == rel)
            .cloned()
    }

    /// Whether the archive names its entries with `./`.
    fn dot(&self) -> bool {
        self.listing.iter().any(|e| e.starts_with("./"))
    }

    pub fn read(&self, rel: &str) -> Result<Vec<u8>> {
        let entry = self.entry(rel).with_context(|| format!("the base holds no {rel}"))?;
        host("tar", &["-xOf", &self.tar.display().to_string(), &entry], None)
    }

    pub fn sha256(&self, rel: &str) -> Result<Option<String>> {
        if self.entry(rel).is_none() {
            return Ok(None);
        }
        Ok(Some(format!("{:x}", Sha256::digest(self.read(rel)?))))
    }

    pub fn remove(self) -> Result<()> {
        fs::remove_file(&self.tar).with_context(|| format!("removing {}", self.tar.display()))
    }
}

/// A release ready to serve: its manifest (urls, digests and sizes are
/// filled when served) and its files by served name.
pub(super) struct ServedRelease {
    pub manifest: Value,
    pub files: Vec<(String, PathBuf)>,
}

fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut file, &mut hash)?;
    Ok((format!("{:x}", hash.finalize()), size))
}

/// A release served from the host as a channel, signed with a throwaway key.
pub(super) struct Channel {
    pub base: String,
    public_key: String,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl Channel {
    pub fn start(release: &ServedRelease, gateway: &str) -> Result<Self> {
        let gateway: Ipv4Addr = gateway
            .trim()
            .parse()
            .with_context(|| format!("the guest's default gateway {gateway:?} is not an IPv4 address"))?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding the host's local release channel")?;
        let base = format!("http://{gateway}:{}/", listener.local_addr()?.port());
        let mut manifest = release.manifest.clone();
        let mut served: HashMap<String, Served> = HashMap::new();
        for (name, file) in &release.files {
            let (sha256, size) = sha256_file(file)?;
            let fill = |entry: &mut Value| {
                entry["url"] = json!(format!("{base}{name}"));
                entry["sha256"] = json!(sha256);
                entry["size"] = json!(size);
            };
            match name.strip_suffix(".tar.zst") {
                Some(key @ ("base" | "boot" | "recipes")) => fill(&mut manifest[key]),
                Some(part) => {
                    if let Some(entry) = manifest["parts"]
                        .as_array_mut()
                        .and_then(|parts| parts.iter_mut().find(|p| p["name"] == part))
                    {
                        fill(entry);
                    }
                }
                None => {}
            }
            served.insert(name.clone(), Served::File(file.clone()));
        }
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        let mut seed = [0u8; 32];
        fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
        let key = SigningKey::from_bytes(&seed);
        let signature = format!("{}\n", STANDARD.encode(key.sign(&bytes).to_bytes()));
        for name in ["stable.json", "release.json"] {
            served.insert(name.into(), Served::Bytes(bytes.clone()));
            served.insert(format!("{name}.sig"), Served::Bytes(signature.clone().into_bytes()));
        }
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(served);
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
            public_key: STANDARD.encode(key.verifying_key().to_bytes()),
            stop,
            server: Some(server),
        })
    }

    /// Start the channel for the booted guest and put its key in the guest.
    pub fn start_for(release: &ServedRelease, sys: &mut Sys) -> Result<Self> {
        let gateway = host_address(sys.console()?)?;
        let channel = Self::start(release, &gateway)?;
        sys.sh(&channel.guest_setup())?;
        Ok(channel)
    }

    /// The guest command that puts this channel's key where [`Self::env`]
    /// points recupdate.
    pub fn guest_setup(&self) -> String {
        format!(
            "mkdir -p {GUEST_KEYS_DIR} && printf '%s\\n' {} > {GUEST_KEYS_DIR}/scenario.pub",
            shell_quote(&self.public_key)
        )
    }

    /// The environment that points recupdate (and recab, which hands it on)
    /// at this channel and the throwaway key alone.
    pub fn env(&self) -> String {
        format!(
            "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={GUEST_KEYS_DIR}",
            shell_quote(&format!("{}stable.json", self.base))
        )
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// The JSON lines a `recab --json` run printed.
pub(super) fn json_lines(output: &str) -> Vec<Value> {
    output
        .lines()
        .filter_map(|l| l.find('{').map(|i| &l[i..]))
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .collect()
}

/// The next release, made from the build as the module comment says.
struct NextRelease {
    serial: u64,
    served: ServedRelease,
    untouched: String,
    edited: String,
    account_id: u32,
    marker: String,
}

/// The ids a passwd or group text uses.
fn ids(text: &str) -> BTreeSet<u32> {
    text.lines()
        .filter_map(|l| l.split(':').nth(2)?.parse().ok())
        .collect()
}

fn prepare_next(h: &Harness, iso: &Path, run_dir: &Path, serial: u64) -> Result<NextRelease> {
    let (dir, mut manifest) = read_build(h, iso)?;
    manifest["serial"] = json!(serial);
    let mut files = build_files(&dir, &manifest)?;
    let served = run_dir.join("served");
    fs::create_dir_all(&served)?;
    eprintln!("    -> Make release serial {serial} from the build (unpacks and packs the base once)");
    let base = BaseTar::open(&dir.join("base.tar.zst"), served.join("base.tar"))?;
    let tar = base.tar.display().to_string();
    let passwd = String::from_utf8(base.read("etc/passwd")?)?;
    let group = String::from_utf8(base.read("etc/group")?)?;
    ensure!(
        !passwd.lines().any(|l| l.starts_with(&format!("{ACCOUNT}:"))),
        "the base already has an account {ACCOUNT}"
    );
    let taken: BTreeSet<u32> = ids(&passwd).union(&ids(&group)).copied().collect();
    let account_id = (800..1000)
        .find(|id| !taken.contains(id))
        .context("the base has no id free between 800 and 999 for the new system account")?;
    let picked: Vec<&str> = CHANGEABLE.iter().copied().filter(|p| base.entry(p).is_some()).take(2).collect();
    ensure!(
        picked.len() == 2,
        "the base ships fewer than two of {}; the scenario changes two of them",
        CHANGEABLE.join(", ")
    );
    let marker = format!("# machine-state-update: release {serial} changed this file");

    let work = served.join("work");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let dot = if base.dot() { "./" } else { "" };
    let mut changed: Vec<(String, Vec<u8>)> = vec![
        (
            "etc/passwd".into(),
            format!("{}{ACCOUNT}:x:{account_id}:{account_id}:machine-state-update account:/:/sbin/nologin\n", ensure_newline(&passwd)).into_bytes(),
        ),
        ("etc/group".into(), format!("{}{ACCOUNT}:x:{account_id}:\n", ensure_newline(&group)).into_bytes()),
    ];
    for path in &picked {
        let text = String::from_utf8_lossy(&base.read(path)?).into_owned();
        changed.push(((*path).to_owned(), format!("{}{marker}\n", ensure_newline(&text)).into_bytes()));
    }
    let mut record: Value = serde_json::from_slice(&base.read(BASE_RELEASE_RECORD)?)
        .with_context(|| format!("the base's {BASE_RELEASE_RECORD} is not JSON"))?;
    record["serial"] = json!(serial);
    changed.push((BASE_RELEASE_RECORD.into(), serde_json::to_vec_pretty(&record)?));

    let mut delete = vec!["--delete".to_owned(), "-f".to_owned(), tar.clone()];
    let mut add = vec![];
    for (rel, bytes) in &changed {
        let entry = base.entry(rel).with_context(|| format!("the base holds no {rel}"))?;
        delete.push(entry);
        let path = work.join(rel);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, bytes)?;
        add.push(format!("{dot}{rel}"));
    }
    let args: Vec<&str> = delete.iter().map(String::as_str).collect();
    host("tar", &args, None)?;
    let work_s = work.display().to_string();
    let mut args = vec!["-rf", &tar, "-C", &work_s, "--owner=0", "--group=0", "--numeric-owner", "--mode=0644"];
    args.extend(add.iter().map(String::as_str));
    host("tar", &args, None)?;
    // The owned file, with its folder; owned by the account's name.
    let owned_dir = Path::new(OWNED).parent().unwrap().display().to_string();
    fs::create_dir_all(work.join(&owned_dir))?;
    fs::write(work.join(OWNED), b"owned by the account release N+1 adds\n")?;
    if base.entry(&owned_dir).is_none() {
        host(
            "tar",
            &["-rf", &tar, "-C", &work_s, "--no-recursion", "--owner=0", "--group=0", "--numeric-owner", "--mode=0755", &format!("{dot}{owned_dir}")],
            None,
        )?;
    }
    let owner = format!("--owner={ACCOUNT}:{account_id}");
    let grp = format!("--group={ACCOUNT}:{account_id}");
    host("tar", &["-rf", &tar, "-C", &work_s, &owner, &grp, "--mode=0644", &format!("{dot}{OWNED}")], None)?;
    let out = served.join("base.tar.zst");
    host("zstd", &["-q", "-T0", "-f", &tar, "-o", &out.display().to_string()], None)?;
    base.remove()?;
    fs::remove_dir_all(&work)?;
    for (name, file) in files.iter_mut() {
        if name == "base.tar.zst" {
            *file = out.clone();
        }
    }
    Ok(NextRelease {
        serial,
        served: ServedRelease { manifest, files },
        untouched: picked[0].to_owned(),
        edited: picked[1].to_owned(),
        account_id,
        marker,
    })
}

fn ensure_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

/// The paths a `hidden_settings` list names.
fn hidden_paths(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|entries| entries.iter().filter_map(|e| e["path"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::MachineStateUpdate)?;
    let mut machine = Machine::new(h, install, ScenarioId::MachineStateUpdate, run_dir)?;
    let init = machine.init();
    let settings = Settings::new(&h.variant);
    let root_password = machine.root_password.clone();
    let user_edit = "# machine-state-update: the user's edit";
    let second_edit = "# machine-state-update: the user's second edit";

    // 1. Release N with the settings; the update.
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    sys.expect_settings("shared", "before any change")?;
    let installed = booted_serial(sys.console()?)?;
    let next = prepare_next(h, iso, run_dir, installed + 1)?;
    let edited = format!("/{}", next.edited);
    let untouched = format!("/{}", next.untouched);
    let edited_rel = next.edited.trim_start_matches("etc/").to_owned();
    let applied = settings.apply(&mut sys, init)?;
    sys.sh(&format!("printf '%s\\n' {} >> {edited}", shell_quote(user_edit)))
        .with_context(|| format!("editing {edited} on the running system"))?;
    let channel = Channel::start_for(&next.served, &mut sys)?;
    let update = format!("env {} recab --json update 2>&1", channel.env());
    let output = sys.ok(&update, Budget::Setup)?;
    let events = json_lines(&output);
    let hidden: Vec<String> = events
        .iter()
        .filter(|e| e["event"] == "hidden_settings")
        .flat_map(|e| hidden_paths(&e["entries"]))
        .collect();
    ensure!(
        hidden.iter().any(|p| p == &edited),
        "ran `{update}`; its hidden_settings event does not name {edited}, which the user edited and release {} changes. It printed:\n{output}",
        next.serial
    );
    ensure!(
        events.iter().any(|e| e["event"] == "done" && e["up_to_date"] == json!(false)),
        "ran `{update}`; it printed no done event with \"up_to_date\": false:\n{output}"
    );
    drop(channel);
    sys.sh(&format!("printf 'saved after the update\\n' > {LATE}"))
        .context("saving a setting between recab update and the restart")?;
    let picked = sys.status()?;
    ensure!(
        picked["next_boot_once"].as_str() == Some(&first.other().to_string()),
        "after recab update root {} is not picked for the next boot: {picked}",
        first.other()
    );
    sys.reboot()?;

    // 2. The new root.
    let mut sys = machine.boot()?;
    sys.expect_booted(first.other(), "after the update")?;
    // Fail-before: recab before topic 14 has no startup or new_failures in its status.
    super::ab_trial::clean_listing(sys.console()?, "the updated root's first start")?;
    let serial = booted_serial(sys.console()?)?;
    ensure!(serial == next.serial, "the updated root records serial {serial}, release {} was served", next.serial);
    sys.expect_settings("shared", "after the update")?;
    settings.check(&mut sys, applied, &root_password, "after the update")?;
    let late = sys.probe(&format!("cat {LATE}"))?;
    ensure!(late == "saved after the update", "the setting saved between recab update and the restart is gone ({LATE}: '{late}')");
    let running = sys.probe(&format!("grep '^{ACCOUNT}:' /etc/passwd | cut -d: -f3"))?;
    let own = sys.probe(&format!("grep '^{ACCOUNT}:' {BOOTED}/etc/passwd | cut -d: -f3"))?;
    ensure!(
        !running.is_empty() && running == own,
        "the new system account {ACCOUNT} has id '{running}' in the running /etc/passwd and '{own}' in the root's own {BOOTED}/etc/passwd; both must hold it with the same id"
    );
    let owner = sys.probe(&format!("stat -c %u /{OWNED}"))?;
    ensure!(
        owner == running,
        "/{OWNED} is owned by uid {owner}; {ACCOUNT} has id {running} (the base asked for {})",
        next.account_id
    );
    let text = sys.probe(&format!("cat {untouched}"))?;
    ensure!(text.contains(&next.marker), "{untouched}, which the user never touched, is not the file release {} ships", next.serial);
    let text = sys.probe(&format!("cat {edited}"))?;
    ensure!(
        text.contains(user_edit) && !text.contains(&next.marker),
        "{edited} is not the user's edited file after the update:\n{text}"
    );
    let shipped = sys.probe(&format!("cat {BOOTED}{edited}"))?;
    ensure!(shipped.contains(&next.marker), "the new root's own {edited} is not the file release {} ships", next.serial);
    let compared = sys.json("recab --json compare")?;
    ensure!(
        hidden_paths(&compared["hidden_settings"]).iter().any(|p| p == &edited),
        "recab compare does not list {edited} in hidden_settings: {}",
        compared["hidden_settings"]
    );
    let left = retired_present(&mut sys, &format!("{BOOTED}/etc"), init)?;
    ensure!(left.is_empty(), "the root this update made still holds retired policy: {}", left.join(", "));

    // 3. Restore the settings saved before the update.
    let saved = format!("before-{}", next.serial);
    sys.sh(&format!("test -d {SETTINGS_DIR}/{saved}"))
        .with_context(|| format!("recab update saved no {SETTINGS_DIR}/{saved}"))?;
    let status = sys.status()?;
    ensure!(
        status["settings_saved"]
            .as_array()
            .is_some_and(|list| list.iter().any(|s| s["name"] == saved.as_str())),
        "recab status does not name the saved settings {saved}: {}",
        status["settings_saved"]
    );
    sys.sh(&format!(
        "grep -v -x {} {edited} > /run/ms-edited && printf '%s\\n' {} >> /run/ms-edited && cat /run/ms-edited > {edited}",
        shell_quote(user_edit),
        shell_quote(second_edit)
    ))?;
    sys.ok(&format!("recab settings restore {saved} --yes 2>&1"), Budget::Command)?;
    let requests = sys.probe(&format!("cat {SETTINGS_DIR}/requests"))?;
    ensure!(
        requests.lines().any(|l| l.trim() == format!("restore {saved}")),
        "recab settings restore wrote no 'restore {saved}' line into {SETTINGS_DIR}/requests:\n{requests}"
    );
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let boot_id = sys.boot_id()?;
    let text = sys.probe(&format!("cat {edited}"))?;
    ensure!(
        text.contains(user_edit) && !text.contains(second_edit),
        "after recab settings restore {saved}, {edited} is not the one saved before the update:\n{text}"
    );
    let late = sys.probe(&format!("cat {LATE} 2>/dev/null"))?;
    ensure!(late.is_empty(), "after restoring {saved}, {LATE} (saved after it) is still there");
    let aside = format!("{SETTINGS_DIR}/set-aside/{boot_id}");
    let newer = sys.probe(&format!("cat {aside}/upper/{edited_rel}"))?;
    ensure!(
        newer.contains(second_edit),
        "the newer settings are not in {aside}/upper ({aside}/upper/{edited_rel}: '{newer}')"
    );
    let moved = sys.probe(&format!("cat {aside}/.recab-moved"))?;
    ensure!(moved.lines().any(|l| l.trim() == "upper"), "{aside}/.recab-moved does not list upper:\n{moved}");

    // 4. Reset the edited file.
    sys.ok(&format!("recab settings reset {edited} 2>&1"), Budget::Command)?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let (code, diff) = sys.code(&format!("cmp {edited} {BOOTED}{edited} 2>&1"), Budget::Command)?;
    ensure!(code == 0, "after recab settings reset {edited} and a restart, /etc does not show the file the root ships: {diff}");
    sys.poweroff()?;

    Ok(format!(
        "{} boots, /var clean at each: release {} (from {installed}) kept the settings ({}) and one saved after recab update; {ACCOUNT} has id {running} in the running and the root's own passwd and owns /{OWNED}; untouched {untouched} is the release's, edited {edited} the user's and listed by update and compare; no retired policy in the new root; restoring {saved} brought back the earlier settings and set the newer upper aside; reset showed the shipped file",
        machine.boots,
        next.serial,
        settings.describe(applied)
    ))
}
