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
//! 4. `recab --json settings save` names a `saved-<UTC time>` and `recab
//!    status` lists it in `settings_save_points`. The edited file is edited
//!    again; `recab settings restore <it> --yes`; restart: the file is as it
//!    was saved, and `before-<serial>` is still there.
//! 5. `recab settings reset` of the edited file; restart: `/etc` shows the
//!    file the root ships.
//!
//! The account race (in step 2). On AcornOS, whose `passwd` and `adduser` are
//! BusyBox's, BusyBox changes `msacct`'s password and adds users while Recipe
//! adds one system account in each of several changes: those are the tools
//! that take the `<file>+` locks Recipe's account write waits for. The
//! writers' counts of users made and `passwd` runs that worked must grow
//! across each change, and the loop must still be running after the last one:
//! a loop that ended early cannot stand behind the evidence. Once the writers
//! stop, no `/etc/<file>+` is left, every user BusyBox's `adduser` made is
//! still in the running `/etc/passwd`, and every account the changes added is
//! in the running `/etc` and in the other root's own `/etc` with the same uid,
//! gid and a shadow line. One more change declares all of them again: that
//! adds back an account a BusyBox writer wrote over from the copy it read
//! before Recipe renamed the file (the remaining risk stated at
//! `write_running_accounts`, `tools/recipe/src/system.rs`). A system whose
//! `passwd` and `adduser` are not both BusyBox's does not run the race, and
//! the evidence says so.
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
use std::time::{Duration, Instant};

use super::guest_shell::{host_address, json as parse_json, network};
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
pub(super) const ACCOUNT: &str = "msacct";
/// The file the next release ships owned by that account.
pub(super) const OWNED: &str = "usr/share/machine-state/owned";
/// The setting saved between `recab update` and the restart.
pub(super) const LATE: &str = "/etc/machine-state-late";

/// The account race's files in the guest (step 2).
const RACE_DIR: &str = "/run/ms-race";
const RACE_STOP: &str = "/run/ms-race.stop";
const RACE_DONE: &str = "/run/ms-race.done";
const RACE_ADDED: &str = "/run/ms-race.added";
const RACE_PASSED: &str = "/run/ms-race.passed";
const RACE_LOG: &str = "/run/ms-race.log";
/// The password the BusyBox `passwd` runs give the Recipe-created account.
const RACE_PASSWORD: &str = "ms-race-pass-1";
/// The changes that run with the BusyBox writers going (versions 1.0 to
/// `1.<n-1>`, adding `msrace0` to `msrace<n-1>`), and then the one that
/// declares every account again.
const RACE_ROUNDS: usize = 4;
/// The most users the BusyBox writers add: enough to keep them changing the
/// account files for about 40 s, and small enough that the files stay small.
const RACE_USERS: u32 = 800;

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
        Self::start_changed(release, gateway, None)
    }

    /// Like [`start`](Self::start), with the first text of `change` replaced by
    /// the second in the served manifest after it was signed.
    pub fn start_changed(release: &ServedRelease, gateway: &str, change: Option<(&str, &str)>) -> Result<Self> {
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
        let bytes = match change {
            None => bytes,
            Some((from, to)) => {
                let text = String::from_utf8(bytes)?;
                ensure!(text.contains(from), "the channel does not contain the text to change: {from}");
                text.replace(from, to).into_bytes()
            }
        };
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
        network(sys.console()?)?;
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
pub(super) struct NextRelease {
    pub serial: u64,
    pub served: ServedRelease,
    pub untouched: String,
    pub edited: String,
    pub account_id: u32,
    pub marker: String,
}

/// The ids a passwd or group text uses.
fn ids(text: &str) -> BTreeSet<u32> {
    text.lines()
        .filter_map(|l| l.split(':').nth(2)?.parse().ok())
        .collect()
}

/// What [`make_next`] decided, kept beside the packed base in the cache.
struct NextMeta {
    account_id: u32,
    untouched: String,
    edited: String,
    marker: String,
    /// The SHA-256 of the packed base next to it.
    base_sha256: String,
}

impl NextMeta {
    fn to_json(&self) -> Value {
        json!({
            "account_id": self.account_id,
            "untouched": self.untouched,
            "edited": self.edited,
            "marker": self.marker,
            "base_sha256": self.base_sha256,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            account_id: u32::try_from(v["account_id"].as_u64()?).ok()?,
            untouched: v["untouched"].as_str()?.to_owned(),
            edited: v["edited"].as_str()?.to_owned(),
            marker: v["marker"].as_str()?.to_owned(),
            base_sha256: v["base_sha256"].as_str()?.to_owned(),
        })
    }
}

/// Where the made base is kept, so the tests that need the same next release make it once.
/// Tests only read from it; [`prepare_next`] alone writes and prunes it.
const NEXT_CACHE: &str = ".artifacts/work/next-release";

/// The next release for `serial`, made from the build next to `iso`. Its packed base (the
/// 4.5 minutes of unpacking and packing) is kept in [`NEXT_CACHE`] under a key of the build's
/// base archive, the serial and this source file, so a change to any of them makes a new one.
pub(super) fn prepare_next(h: &Harness, iso: &Path, serial: u64) -> Result<NextRelease> {
    let (dir, mut manifest) = read_build(h, iso)?;
    manifest["serial"] = json!(serial);
    let mut files = build_files(&dir, &manifest)?;
    let (build_sha, _) = sha256_file(&dir.join("base.tar.zst"))?;
    let source_sha = format!("{:x}", Sha256::digest(include_bytes!("machine_state_update.rs")));
    let key = format!("{:x}", Sha256::digest(format!("{build_sha}\0{serial}\0{source_sha}").as_bytes()))[..32].to_owned();
    let cache = h.variant.repo_root.join(NEXT_CACHE);
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    // One run at a time makes or prunes; the lock goes with the file when this returns.
    let lock = fs::File::create(cache.join(".lock"))?;
    ensure!(
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) } == 0,
        "locking {}: {}",
        cache.join(".lock").display(),
        std::io::Error::last_os_error()
    );
    let entry = cache.join(&key);
    let packed = entry.join("base.tar.zst");
    let reused = fs::read(entry.join("next.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| NextMeta::from_json(&v))
        .filter(|m| sha256_file(&packed).is_ok_and(|(sha, _)| sha == m.base_sha256));
    let meta = match reused {
        Some(meta) => {
            eprintln!("    -> Next release serial {serial}: reused from {}", entry.display());
            meta
        }
        None => {
            eprintln!("    -> Next release serial {serial}: making it from the build (unpacks and packs the base once)");
            let _ = fs::remove_dir_all(&entry);
            let tmp = cache.join(format!(".making-{key}"));
            let _ = fs::remove_dir_all(&tmp);
            fs::create_dir_all(&tmp)?;
            let meta = make_next(&dir, serial, &tmp)?;
            fs::write(tmp.join("next.json"), serde_json::to_vec_pretty(&meta.to_json())?)?;
            fs::rename(&tmp, &entry).with_context(|| format!("moving {} into place as {}", tmp.display(), entry.display()))?;
            eprintln!("    -> Next release serial {serial}: made, kept as {}", entry.display());
            // Only the newest key stays; nothing else of the cache folder but this folder.
            for old in fs::read_dir(&cache)?.flatten() {
                let path = old.path();
                if path != entry && old.file_name() != ".lock" {
                    let _ = fs::remove_dir_all(&path);
                }
            }
            meta
        }
    };
    for (name, file) in files.iter_mut() {
        if name == "base.tar.zst" {
            *file = packed.clone();
        }
    }
    Ok(NextRelease {
        serial,
        served: ServedRelease { manifest, files },
        untouched: meta.untouched,
        edited: meta.edited,
        account_id: meta.account_id,
        marker: meta.marker,
    })
}

/// Unpack the build's base in `tmp`, change it as the module comment says and pack it as
/// `tmp/base.tar.zst`.
fn make_next(dir: &Path, serial: u64, tmp: &Path) -> Result<NextMeta> {
    let served = tmp;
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
    let (base_sha256, _) = sha256_file(&out)?;
    Ok(NextMeta {
        untouched: picked[0].to_owned(),
        edited: picked[1].to_owned(),
        account_id,
        marker,
        base_sha256,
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

/// Whether this system's `passwd` and `adduser` both resolve into BusyBox.
/// Those two are the account tools that take the `<file>+` locks Recipe's
/// account write waits for (AcornOS); LevitateOS's shadow-utils take
/// `/etc/.pwd.lock` instead, so the race means nothing there.
fn busybox_accounts(sys: &mut Sys) -> Result<bool> {
    let found = sys.probe(
        "for t in passwd adduser; do p=$(command -v \"$t\" 2>/dev/null) || continue; readlink -f \"$p\" 2>/dev/null; done | grep -c busybox",
    )?;
    Ok(found.trim() == "2")
}

/// The BusyBox writers of the account race: `adduser` makes one user (with
/// the uid it names) and `passwd` changes the Recipe-created account's
/// password, one after the other, until `RACE_STOP` exists, with 50 ms
/// between rounds so they keep running through the Recipe changes. It writes
/// the users it made, the `passwd` runs that worked, and its count into
/// `RACE_ADDED`, `RACE_PASSED` and `RACE_DONE`.
fn race_script() -> String {
    format!(
        r#"#!/bin/sh
pw='{RACE_PASSWORD}'
i=0
while [ ! -e {RACE_STOP} ] && [ "$i" -lt {RACE_USERS} ]; do
    i=$((i+1))
    if adduser -D -H -u $((2000 + i)) -s /bin/sh "msracer$i" >/dev/null 2>&1; then
        echo "msracer$i" >> {RACE_ADDED}
        if printf '%s\n%s\n' "$pw" "$pw" | passwd {ACCOUNT} >/dev/null 2>&1; then
            echo "msracer$i" >> {RACE_PASSED}
        fi
    fi
    sleep 0.05
done
echo "$i" > {RACE_DONE}
"#
    )
}

/// The race's Recipe: a system tree whose `usr/lib/sysusers.d` file declares
/// `names` (one account each), at `version`.
fn race_recipe(version: &str, names: &[String]) -> String {
    let lines: String = names
        .iter()
        .map(|name| format!("u {name} - machine-state-race / /sbin/nologin\\n"))
        .collect();
    format!(
        "const RECIPE_API = 1;\n\
         const NEEDS = #{{ outputs: #{{ system: \"directory\" }} }};\n\
         const PACKAGE = #{{ name: \"msrace\", version: \"{version}\", description: \"machine-state-update account race fixture\" }};\n\
         fn build(src, out) {{\n\
             mkdir(out + \"/usr/lib/sysusers.d\");\n\
             write_file(out + \"/usr/lib/sysusers.d/msrace.conf\", \"{lines}\");\n\
         }}\n"
    )
}

/// Write `text` to `path` in the guest, as is.
fn write_guest(sys: &mut Sys, path: &str, text: &str) -> Result<()> {
    sys.sh(&format!(
        "printf '%s' {} | base64 -d > {path}",
        shell_quote(&STANDARD.encode(text))
    ))
    .with_context(|| format!("writing {path} in the guest"))?;
    Ok(())
}

/// Wait (until `within` has passed on this host) for `path` to exist in the
/// guest. The deadline, not a count of probes, bounds the wait: each probe may
/// take its whole [`Budget::Command`], so counting probes would let one slow
/// probe stretch the wait far past the time the message names.
fn wait_for_file(sys: &mut Sys, path: &str, within: Duration) -> Result<bool> {
    let deadline = Instant::now() + within;
    loop {
        if !sys.probe(&format!("test -e {path} && echo yes"))?.is_empty() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Lines in the race's two record files (`RACE_ADDED`, `RACE_PASSED`), 0 while
/// a file is not there yet.
fn race_counts(sys: &mut Sys) -> Result<(u32, u32)> {
    let count = |sys: &mut Sys, path: &str| -> Result<u32> {
        let out = sys.probe(&format!("wc -l < {path} 2>/dev/null"))?;
        Ok(out.trim().parse::<u32>().unwrap_or(0))
    };
    Ok((count(sys, RACE_ADDED)?, count(sys, RACE_PASSED)?))
}

/// The `uid:gid` of `name`'s line in the account file `file`, or nothing.
fn passwd_ids(sys: &mut Sys, file: &str, name: &str) -> Result<String> {
    sys.probe(&format!("grep '^{name}:' {file} | cut -d: -f3,4"))
}

/// Step 2's account race: BusyBox's `passwd` and `adduser` against Recipe's
/// write of system accounts, on the AcornOS BusyBox path. Returns what it
/// found, for the evidence.
fn account_race(sys: &mut Sys) -> Result<String> {
    let other = recab::OTHER_MOUNT;
    let recipe = format!("{RACE_DIR}/msrace.rhai");
    sys.sh(&format!(
        "rm -rf {RACE_DIR} {RACE_STOP} {RACE_DONE} {RACE_ADDED} {RACE_PASSED} {RACE_LOG} && mkdir -p {RACE_DIR} && command -v base64 >/dev/null"
    ))
    .context("preparing the account race's folder (the scenario writes its files with base64)")?;
    write_guest(sys, &format!("{RACE_DIR}/race.sh"), &race_script())?;
    sys.sh(&format!("chmod 0755 {RACE_DIR}/race.sh"))?;
    sys.sh(&format!(
        "setsid sh {RACE_DIR}/race.sh </dev/null >{RACE_LOG} 2>&1 &"
    ))
    .context("starting the BusyBox account writers")?;

    // Each change adds one more account while the writers change the files.
    // For the evidence to say the changes ran against live writers, the
    // writers' output must grow across every round, not merely exist by the
    // end: a loop that ended early would leave the last changes unraced.
    let mut seen = race_counts(sys)?;
    for round in 0..RACE_ROUNDS {
        let names: Vec<String> = (0..=round).map(|k| format!("msrace{k}")).collect();
        write_guest(sys, &recipe, &race_recipe(&format!("1.{round}"), &names))?;
        let verb = if round == 0 { "install" } else { "update" };
        sys.ok(&format!("recipe --system --recipes-path {RACE_DIR} {verb} msrace 2>&1"), Budget::Stage)
            .with_context(|| {
                format!("the account race's `recipe --system {verb} msrace` (round {round})")
            })?;
        let now = race_counts(sys)?;
        ensure!(
            now.0 > seen.0,
            "the BusyBox adduser loop made no user while round {round}'s system change ran ({} users recorded before it, {} after), so that change ran without a live BusyBox writer (watch {RACE_LOG})",
            seen.0,
            now.0
        );
        ensure!(
            now.1 > seen.1,
            "no BusyBox `passwd {ACCOUNT}` run worked while round {round}'s system change ran ({} recorded before it, {} after), so that change ran without a live BusyBox writer (watch {RACE_LOG})",
            seen.1,
            now.1
        );
        seen = now;
    }
    ensure!(
        sys.probe(&format!("test -e {RACE_DONE} && echo yes"))?.is_empty(),
        "the BusyBox account writers stopped on their own before the last of the {RACE_ROUNDS} system changes ended ({RACE_DONE} exists, and only {RACE_STOP} may end the loop), so not every change ran against a live writer (watch {RACE_LOG})"
    );
    sys.sh(&format!("touch {RACE_STOP}"))?;
    ensure!(
        wait_for_file(sys, RACE_DONE, Duration::from_secs(120))?,
        "the BusyBox account writers did not stop within 2 minutes of {RACE_STOP} (watch {RACE_LOG})"
    );

    // Every account these changes made, in the change that makes them again:
    // one BusyBox writer may have written over an account line with the copy
    // it read before Recipe renamed the file (write_running_accounts states
    // that risk); this change adds it back.
    let mut all = vec![ACCOUNT.to_owned()];
    all.extend((0..RACE_ROUNDS).map(|k| format!("msrace{k}")));
    write_guest(sys, &recipe, &race_recipe("2.0", &all))?;
    sys.ok(&format!("recipe --system --recipes-path {RACE_DIR} update msrace 2>&1"), Budget::Stage)
        .context("the account race's change that declares every account again")?;

    // No stale BusyBox lock.
    let locks = sys.probe("ls -1 /etc/passwd+ /etc/group+ /etc/shadow+ /etc/gshadow+ 2>/dev/null")?;
    ensure!(
        locks.is_empty(),
        "after the account race, stale BusyBox account locks are left in /etc: {locks}. A passwd or adduser that ended badly, or a system change, left them, and nothing removes them; if no passwd or adduser is running, remove them and rerun"
    );

    // No user BusyBox made was lost.
    let added = sys.probe(&format!("cat {RACE_ADDED}"))?;
    let users: Vec<&str> = added.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    ensure!(
        !users.is_empty(),
        "the BusyBox adduser loop added no user while the system changes ran, so the race was not exercised (watch {RACE_LOG})"
    );
    let passed = sys.probe(&format!("wc -l < {RACE_PASSED}"))?;
    ensure!(
        passed.trim().parse::<u32>().unwrap_or(0) > 0,
        "no BusyBox `passwd {ACCOUNT}` run succeeded during the race, so that half was not exercised (watch {RACE_LOG})"
    );
    let lost = sys.probe(&format!(
        "while IFS= read -r u; do grep -q \"^$u:\" /etc/passwd || echo \"$u\"; done < {RACE_ADDED}"
    ))?;
    ensure!(
        lost.trim().is_empty(),
        "the account race lost these users BusyBox adduser made, which are not in the running /etc/passwd any more: {}. A user adduser reported as made stays in the account files",
        lost.split_whitespace().collect::<Vec<_>>().join(", ")
    );

    // Every account the changes added is in both places with one id.
    for name in &all {
        let running = passwd_ids(sys, "/etc/passwd", name)?;
        ensure!(
            !running.is_empty(),
            "after the account race and the change that declares every account again, {name} is missing from the running /etc/passwd"
        );
        let own = passwd_ids(sys, &format!("{other}/etc/passwd"), name)?;
        ensure!(
            running == own,
            "{name} is uid:gid {running} in the running /etc/passwd and {own} in the other root's own {other}/etc/passwd; a system change gives an account the same id in both"
        );
        let group = sys.probe(&format!("grep '^{name}:' /etc/group | cut -d: -f3"))?;
        let own_group = sys.probe(&format!("grep '^{name}:' {other}/etc/group | cut -d: -f3"))?;
        ensure!(
            !group.is_empty() && group == own_group,
            "the group {name} has gid {group} in the running /etc/group and {own_group} in {other}/etc/group; a system change gives an account the same group id in both"
        );
        let shadow = sys.probe(&format!("grep -c '^{name}:' /etc/shadow"))?;
        let own_shadow = sys.probe(&format!("grep -c '^{name}:' {other}/etc/shadow"))?;
        ensure!(
            shadow.trim() == "1" && own_shadow.trim() == "1",
            "{name} has shadow lines {shadow} in the running /etc/shadow and {own_shadow} in {other}/etc/shadow; an account a change makes has one in both files"
        );
    }

    Ok(format!(
        "BusyBox adduser made {} users and {passed} `passwd {ACCOUNT}` runs worked while {RACE_ROUNDS} system changes each added an account; no user was lost, no /etc/<file>+ was left, and {} have the same uid, gid and a shadow line in the running and the other root's own account files",
        users.len(),
        all.join(", ")
    ))
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::MachineStateUpdate)?;
    let mut machine = Machine::new(h, install, ScenarioId::MachineStateUpdate, run_dir)?;
    let init = machine.init();
    let settings = Settings::new(&h.variant);
    let root_password = machine.root_password.clone();
    let user_edit = "# machine-state-update: the user's edit";
    let second_edit = "# machine-state-update: the user's second edit";
    let third_edit = "# machine-state-update: the user's edit after a save point";

    // 1. Release N with the settings; the update.
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    sys.expect_settings("shared", "before any change")?;
    let installed = booted_serial(sys.console()?)?;
    let next = prepare_next(h, iso, installed + 1)?;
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
    // The account race: BusyBox changes accounts while four changes add one
    // each (AcornOS's account tools).
    let race = if busybox_accounts(&mut sys)? {
        Some(account_race(&mut sys)?)
    } else {
        None
    };
    let race_note = race.map_or_else(
        || ". This system's passwd and adduser are not both BusyBox's, so the BusyBox account race did not run".to_owned(),
        |race| format!("; the BusyBox account race: {race}"),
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
    let command = "recab --json compare";
    let compared = parse_json(command, &sys.ok(command, Budget::Stage)?)?;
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

    // 4. A save point, and back to it.
    let command = "recab --json settings save";
    let answer = parse_json(command, &sys.ok(command, Budget::Command)?)?;
    let point = answer["name"]
        .as_str()
        .filter(|name| name.starts_with("saved-"))
        .with_context(|| format!("`{command}` names no saved-<UTC time>: {answer}"))?
        .to_owned();
    let status = sys.status()?;
    ensure!(
        status["settings_save_points"]
            .as_array()
            .is_some_and(|list| list.iter().any(|s| s["name"] == point.as_str())),
        "recab status does not name the save point {point}: {}",
        status["settings_save_points"]
    );
    sys.sh(&format!("printf '%s\\n' {} >> {edited}", shell_quote(third_edit)))
        .with_context(|| format!("editing {edited} after recab settings save"))?;
    sys.ok(&format!("recab settings restore {point} --yes 2>&1"), Budget::Command)?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let text = sys.probe(&format!("cat {edited}"))?;
    ensure!(
        text.contains(user_edit) && !text.contains(third_edit),
        "after recab settings restore {point}, {edited} is not as it was saved:\n{text}"
    );
    sys.sh(&format!("test -d {SETTINGS_DIR}/{saved}"))
        .with_context(|| format!("{SETTINGS_DIR}/{saved} is gone after a settings save and restore"))?;

    // 5. Reset the edited file.
    sys.ok(&format!("recab settings reset {edited} 2>&1"), Budget::Command)?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let (code, diff) = sys.code(&format!("cmp {edited} {BOOTED}{edited} 2>&1"), Budget::Command)?;
    ensure!(code == 0, "after recab settings reset {edited} and a restart, /etc does not show the file the root ships: {diff}");
    sys.poweroff()?;

    Ok(format!(
        "{} boots, /var clean at each: release {} (from {installed}) kept the settings ({}) and one saved after recab update; {ACCOUNT} has id {running} in the running and the root's own passwd and owns /{OWNED}; untouched {untouched} is the release's, edited {edited} the user's and listed by update and compare; no retired policy in the new root; restoring {saved} brought back the earlier settings and set the newer upper aside; restoring {point} brought back what recab settings save kept; reset showed the shipped file{race_note}",
        machine.boots,
        next.serial,
        settings.describe(applied)
    ))
}
