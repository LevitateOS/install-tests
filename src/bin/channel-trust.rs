//! Host scenarios of the release key and channel trust design
//! (docs/production-readiness-designs/02-release-key-and-channel-trust.md, Verification 1 and 2).
//! No VM and no root: each runs a recupdate binary against a local HTTP server, with throwaway
//! keys and the test overrides of docs/release-engineering.md section 10.
//!
//! ```text
//! cargo run -p install-tests --bin channel-trust -- trust [--recupdate PATH] [--recipe PATH] [--old-recupdate PATH]
//! cargo run -p install-tests --bin channel-trust -- compat-1.0 [--os levitateos|acornos|emberos|all]
//! ```
//!
//! `trust` (scenario `channel-trust`) runs every case of Verification 1 against the new recupdate
//! (`--recupdate`, default `<target>/debug/recupdate`; build it with `cargo build -p recupdate`).
//! Its fail-before step runs the revoked-key and bad-signature cases against the published 1.0
//! recupdate (`--old-recupdate`, default: `usr/bin/recupdate` of the published `levitateos-1`
//! base, downloaded once into `.artifacts/releases-cache/`) and requires the old behaviour:
//! the channel signed by a withdrawn key is accepted, and `notice` records no channel error.
//!
//! After them come the states (tools/recupdate/docs/states.md): the five words of the channel, those
//! of this computer, and a channel that still carries program updates, which recupdate accepts
//! and does not read.
//!
//! Last come the signed updates of programs (`channel_trust/programs.rs`), which Recipe
//! (`--recipe`, default `<target>/debug/recipe`; build it with `cargo build -p levitate-recipe`)
//! writes into small roots made for each case.
//!
//! `compat-1.0` (scenario `channel-compat-1.0`) runs the 1.0 recupdate of each published `<os>-1`
//! base against channels written the new way: with `channel`, `app_updates`, `keys` and `source`, a
//! `revoked.json` in its key folder, must report the update; a two-line `.sig` must be refused
//! (why publish keeps one line until the cut-off); a `bridge.json` address must report the
//! update. Then, with no throwaway key, the keys of that base must verify the current public
//! channel and its release's own `release.json`: the real 1.0 trust path.
//!
//! A case that needs root (a resumed `apply`) is not here; it runs in the VM scenarios.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use install_tests::release_cache;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "channel_trust/programs.rs"]
mod programs;

const DAY: i64 = 86_400;
/// An address nothing listens on: the network is "off" for the URL that names it.
const CLOSED: &str = "http://127.0.0.1:1";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("trust") => trust(&args[1..]),
        Some("compat-1.0") => compat(&args[1..]),
        _ => Err(anyhow::anyhow!(
            "usage: channel-trust trust [--recupdate PATH] [--recipe PATH] [--old-recupdate PATH]\n       \
             channel-trust compat-1.0 [--os levitateos|acornos|emberos|all]"
        )),
    };
    if let Err(error) = result {
        eprintln!("[FAIL] {error:#}");
        std::process::exit(1);
    }
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

// ------------------------------------------------------------------ time

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// RFC 3339 in UTC, `YYYY-MM-DDTHH:MM:SSZ`.
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(DAY);
    let rest = secs.rem_euclid(DAY);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

// ------------------------------------------------------------------ keys and files

struct Key {
    name: &'static str,
    signing: SigningKey,
}

impl Key {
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

fn sig(keys: &[&Key], bytes: &[u8]) -> Vec<u8> {
    let mut text = String::new();
    for key in keys {
        text.push_str(&key.line(bytes));
        text.push('\n');
    }
    text.into_bytes()
}

fn write_pub(dir: &Path, key: &Key) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join(format!("{}.pub", key.name)), format!("{}\n", key.public()))?;
    Ok(())
}

/// A list of withdrawn keys, `entries` named and keyed, signed by `signer`.
fn revoked(serial: u64, entries: &[&Key], signer: &Key) -> (Vec<u8>, Vec<u8>) {
    let list = json!({
        "kind": "revoked",
        "schema": 1,
        "serial": serial,
        "date": rfc3339(now())[..10].to_owned(),
        "revoked": entries.iter().map(|k| json!({"name": k.name, "key": k.public(), "reason": "scenario"})).collect::<Vec<_>>(),
    });
    let mut bytes = serde_json::to_vec_pretty(&list).unwrap_or_default();
    bytes.push(b'\n');
    let signature = sig(&[signer], &bytes);
    (bytes, signature)
}

fn host_os() -> Result<String> {
    let text = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .context("reading this host's os-release")?;
    text.lines()
        .find_map(|l| l.strip_prefix("ID="))
        .map(|v| v.trim().trim_matches('"').to_owned())
        .context("this host's os-release has no ID")
}

// ------------------------------------------------------------------ HTTP

/// A local HTTP server of named files; a missing name answers 404.
struct Server {
    port: u16,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl Server {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("binding a local port")?;
        let port = listener.local_addr()?.port();
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let served = Arc::clone(&files);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = Arc::clone(&served);
                std::thread::spawn(move || {
                    let _ = answer(stream, &served);
                });
            }
        });
        Ok(Self { port, files })
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}/{path}", self.port)
    }

    fn put(&self, path: &str, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(path.to_owned(), bytes);
    }

    fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }
}

fn answer(mut stream: TcpStream, files: &Mutex<HashMap<String, Vec<u8>>>) -> Result<()> {
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&request);
    let path = text.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
    let body = files.lock().unwrap().get(&path).cloned();
    match body {
        Some(body) => {
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
            stream.write_all(&body)?;
        }
        None => write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?,
    }
    Ok(())
}

// ------------------------------------------------------------------ the release served

const ARCHIVES: [&str; 3] = ["base", "boot", "recipes"];

fn archive_bytes(name: &str) -> Vec<u8> {
    format!("the {name} archive of the channel-trust scenario\n").into_bytes()
}

fn archive(server: &Server, name: &str) -> Value {
    let bytes = archive_bytes(name);
    json!({
        "url": server.url(&format!("files/{name}.tar.zst")),
        "sha256": format!("{:x}", Sha256::digest(&bytes)),
        "size": bytes.len(),
        "revision": "0000000000000000000000000000000000000000",
    })
}

/// The ISO and the source list, which publish records like the archives but recupdate never
/// downloads.
fn asset(server: &Server, name: &str, file: &str) -> Value {
    let bytes = archive_bytes(name);
    json!({
        "url": server.url(&format!("files/{file}")),
        "sha256": format!("{:x}", Sha256::digest(&bytes)),
        "size": bytes.len(),
    })
}

/// A manifest written the way `release publish` writes the channel copy now.
fn manifest(server: &Server, os: &str, serial: u64, channel: Option<(i64, i64)>, keys: &[&Key]) -> Vec<u8> {
    let mut m = json!({
        "schema": 1,
        "os": os,
        "version": format!("1.{serial}.0"),
        "serial": serial,
        "date": rfc3339(now())[..10].to_owned(),
        "base": archive(server, "base"),
        "boot": archive(server, "boot"),
        "recipes": archive(server, "recipes"),
        "iso": asset(server, "iso", &format!("{os}-1.{serial}.iso")),
        "sources": asset(server, "sources", "SOURCES.txt"),
        "notes": "https://levitateos.org/releases/",
        "parts": [],
        "keys": keys
            .iter()
            .map(|k| json!({
                "name": k.name,
                "role": if k.name.ends_with(".root") { "root" } else { "release" },
                "key": k.public(),
            }))
            .collect::<Vec<_>>(),
        "source": {"commit": "0000000000000000000000000000000000000000", "dirty": false, "submodules": {}},
    });
    if let Some((issued, expires)) = channel {
        m["channel"] = json!({"name": "stable", "issued": rfc3339(issued), "expires": rfc3339(expires)});
    }
    let mut bytes = serde_json::to_vec_pretty(&m).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

// ------------------------------------------------------------------ running recupdate

/// One recupdate binary with its own folders under `dir`.
struct Machine {
    bin: PathBuf,
    dir: PathBuf,
    env: Vec<(String, String)>,
}

impl Machine {
    fn new(bin: &Path, dir: PathBuf, channel_url: &str, revocation_url: &str, os: &str) -> Result<Self> {
        for sub in ["keys", "state", "cache", "recipe-cache"] {
            fs::create_dir_all(dir.join(sub))?;
        }
        let record = json!({"schema": 1, "os": os, "version": "1.0", "serial": 3});
        fs::write(dir.join("release.json"), serde_json::to_vec(&record)?)?;
        let path = |p: &str| dir.join(p).display().to_string();
        let env = vec![
            ("RECUPDATE_CHANNEL_URL".to_owned(), channel_url.to_owned()),
            ("RECUPDATE_REVOCATION_URL".to_owned(), revocation_url.to_owned()),
            ("RECUPDATE_KEYS_DIR".to_owned(), path("keys")),
            ("RECUPDATE_RELEASE_FILE".to_owned(), path("release.json")),
            ("RECUPDATE_STATE_DIR".to_owned(), path("state")),
            ("RECUPDATE_CACHE_DIR".to_owned(), path("cache")),
            ("RECUPDATE_RECIPE_CACHE_DIR".to_owned(), path("recipe-cache")),
            ("RECUPDATE_APPLY_LOCK".to_owned(), path("apply.lock")),
        ];
        Ok(Self {
            bin: bin.to_owned(),
            dir,
            env,
        })
    }

    fn set(&mut self, name: &str, value: &str) {
        self.env.retain(|(n, _)| n != name);
        self.env.push((name.to_owned(), value.to_owned()));
    }

    fn keys(&self) -> PathBuf {
        self.dir.join("keys")
    }

    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Result<Output> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args)
            .env_remove("RECUPDATE_SKIP_REVOCATION_CHECK")
            .env_remove("RECUPDATE_TRUST_REVOKED_KEY")
            .envs(self.env.iter().map(|(n, v)| (n.as_str(), v.as_str())))
            .envs(extra.iter().copied());
        cmd.output().with_context(|| format!("running {}", self.bin.display()))
    }

    fn check(&self, extra: &[(&str, &str)]) -> Result<(Output, Value)> {
        let out = self.run(&["check", "--json"], extra)?;
        let report = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        Ok((out, report))
    }

    fn available_json(&self) -> Option<Value> {
        fs::read(self.dir.join("state/available.json")).ok().and_then(|b| serde_json::from_slice(&b).ok())
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ok(out: &Output, what: &str) -> Result<()> {
    ensure!(out.status.success(), "{what} failed ({}): {}", out.status, stderr(out).trim());
    Ok(())
}

fn refused(out: &Output, what: &str, words: &str) -> Result<()> {
    ensure!(!out.status.success(), "{what} succeeded; it must refuse");
    ensure!(stderr(out).contains(words), "{what} refused without naming `{words}`: {}", stderr(out).trim());
    Ok(())
}

fn stale_reason(report: &Value) -> Option<String> {
    report["channel"]["stale"]["reason"].as_str().map(str::to_owned)
}

// ------------------------------------------------------------------ channel-trust

struct World {
    server: Server,
    os: String,
    old: Key,
    new: Key,
    root: Key,
    rogue: Key,
    spare: Key,
    scratch: tempfile::TempDir,
    count: std::cell::Cell<u32>,
}

impl World {
    fn new() -> Result<Self> {
        let server = Server::start()?;
        for name in ARCHIVES {
            server.put(&format!("files/{name}.tar.zst"), archive_bytes(name));
        }
        Ok(Self {
            server,
            os: host_os()?,
            old: Key::new("old", 1),
            new: Key::new("new", 2),
            root: Key::new("main.root", 3),
            rogue: Key::new("rogue", 4),
            spare: Key::new("spare", 5),
            scratch: tempfile::tempdir()?,
            count: std::cell::Cell::new(0),
        })
    }

    /// A new machine trusting old, new and the root key, with no floor.
    fn machine(&self, bin: &Path) -> Result<Machine> {
        self.count.set(self.count.get() + 1);
        let dir = self.scratch.path().join(format!("m{}", self.count.get()));
        let m = Machine::new(bin, dir, &self.server.url("channel/stable.json"), &self.server.url("revoked.json"), &self.os)?;
        for key in [&self.old, &self.new, &self.root] {
            write_pub(&m.keys(), key)?;
        }
        Ok(m)
    }

    fn serve_channel(&self, channel: Option<(i64, i64)>, signers: &[&Key]) {
        let bytes = manifest(&self.server, &self.os, 4, channel, &[&self.old, &self.new, &self.root]);
        self.server.put("channel/stable.json.sig", sig(signers, &bytes));
        self.server.put("channel/stable.json", bytes);
    }

    fn serve_list(&self, serial: u64, entries: &[&Key], signer: &Key) {
        let (bytes, signature) = revoked(serial, entries, signer);
        self.server.put("revoked.json", bytes);
        self.server.put("revoked.json.sig", signature);
    }

    fn floor(&self, m: &Machine, serial: u64, entries: &[&Key]) -> Result<()> {
        let (bytes, signature) = revoked(serial, entries, &self.root);
        fs::write(m.keys().join("revoked.json"), bytes)?;
        fs::write(m.keys().join("revoked.json.sig"), signature)?;
        Ok(())
    }

    fn fresh(&self) -> Option<(i64, i64)> {
        Some((now() - DAY, now() + 44 * DAY))
    }
}

fn built(program: &str, package: &str) -> Result<PathBuf> {
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| repo().join("target"));
    let bin = target.join("debug").join(program);
    ensure!(
        bin.is_file(),
        "{} does not exist; build it with `cargo build -p {package}` or pass --{program} PATH",
        bin.display()
    );
    Ok(bin)
}

/// `usr/bin/recupdate` and the key folder of the published `<os>-1` base.
struct Published10 {
    bin: PathBuf,
    keys: PathBuf,
}

fn published_1_0(os: &str) -> Result<Published10> {
    let repo = repo();
    let release = release_cache::fetch(&repo, os, 1, release_cache::Want { install: false, base: true })?;
    let base = release.file("base")?;
    let out = release.dir.join("extracted");
    let bin = out.join("usr/bin/recupdate");
    let keys = out.join("usr/share/levitate/release-keys");
    if !bin.is_file() || !keys.is_dir() {
        fs::create_dir_all(&out)?;
        let status = Command::new("tar")
            .arg("--zstd")
            .arg("-xf")
            .arg(&base)
            .arg("-C")
            .arg(&out)
            .args(["--wildcards", "--no-anchored", "usr/bin/recupdate", "usr/share/levitate/release-keys/*"])
            .status()
            .context("running tar")?;
        ensure!(status.success(), "tar could not extract recupdate and the keys from {}", base.display());
    }
    ensure!(bin.is_file(), "{} holds no usr/bin/recupdate", base.display());
    Ok(Published10 { bin, keys })
}

type Case<'a> = (&'static str, Box<dyn Fn() -> Result<()> + 'a>);

fn run_cases(title: &str, cases: Vec<Case<'_>>) -> Result<()> {
    let mut failed = Vec::new();
    for (name, case) in &cases {
        match case() {
            Ok(()) => println!("[PASS] {name}"),
            Err(error) => {
                println!("[FAIL] {name}: {error:#}");
                failed.push(*name);
            }
        }
    }
    if !failed.is_empty() {
        bail!("{title}: {} of {} case(s) failed: {}", failed.len(), cases.len(), failed.join("; "));
    }
    println!("{} PASSED ({} cases)", title.to_ascii_uppercase(), cases.len());
    Ok(())
}

fn trust(args: &[String]) -> Result<()> {
    let bin = match option(args, "--recupdate") {
        Some(path) => PathBuf::from(path),
        None => built("recupdate", "recupdate")?,
    };
    let recipe = match option(args, "--recipe") {
        Some(path) => PathBuf::from(path),
        None => built("recipe", "levitate-recipe")?,
    };
    let old_bin = match option(args, "--old-recupdate") {
        Some(path) => PathBuf::from(path),
        None => published_1_0("levitateos")?.bin,
    };
    let w = World::new()?;
    let w = &w;
    let bin = bin.as_path();
    let old_bin = old_bin.as_path();

    // Fail-before: the published 1.0 recupdate has no revocation and no channel error.
    let before = run_cases(
        "channel trust fail-before",
        vec![
            (
                "1.0 accepts a channel signed only by a withdrawn key",
                Box::new(move || {
                    let m = w.machine(old_bin)?;
                    w.serve_list(1, &[&w.old], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "the 1.0 check")?;
                    ensure!(report["available"]["serial"] == 4, "the 1.0 check did not report serial 4: {report}");
                    Ok(())
                }),
            ),
            (
                "1.0 notice records no channel error for a bad signature",
                Box::new(move || {
                    let m = w.machine(old_bin)?;
                    w.serve_channel(w.fresh(), &[&w.rogue]);
                    let _ = m.run(&["notice"], &[])?;
                    let report = m.available_json();
                    ensure!(
                        report.as_ref().is_none_or(|r| r["channel"]["error"].is_null()),
                        "the 1.0 notice wrote a channel error: {report:?}"
                    );
                    Ok(())
                }),
            ),
        ],
    );

    let after = run_cases(
        "channel trust",
        vec![
            (
                "fresh channel: accepted, not stale",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(report["available"]["serial"] == 4, "no update reported: {report}");
                    ensure!(report["channel"]["stale"].is_null(), "stale: {report}");
                    ensure!(report["revocations"] == "checked", "revocations: {report}");
                    Ok(())
                }),
            ),
            (
                "expired channel: accepted, stale names the date, notice exits 0",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    let expires = now() - 5 * DAY;
                    w.serve_channel(Some((now() - 50 * DAY, expires)), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    let reason = stale_reason(&report).context("not stale")?;
                    ensure!(reason.contains(&rfc3339(expires)), "the reason names no date: {reason}");
                    ok(&m.run(&["notice"], &[])?, "notice")?;
                    let saved = m.available_json().context("notice wrote no available.json")?;
                    ensure!(stale_reason(&saved).is_some(), "available.json is not stale: {saved}");
                    Ok(())
                }),
            ),
            (
                "channel issued before one already seen: stale",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    ok(&m.check(&[])?.0, "first check")?;
                    w.serve_channel(Some((now() - 10 * DAY, now() + 35 * DAY)), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "second check")?;
                    let reason = stale_reason(&report).context("not stale")?;
                    ensure!(reason.contains("newer channel"), "reason: {reason}");
                    Ok(())
                }),
            ),
            (
                "channel issued in the future: stale for the clock, not remembered",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(Some((now() + 5 * DAY, now() + 50 * DAY)), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    let reason = stale_reason(&report).context("not stale")?;
                    ensure!(reason.contains("clock"), "reason: {reason}");
                    w.serve_channel(w.fresh(), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check of the genuine channel")?;
                    ensure!(report["channel"]["stale"].is_null(), "the genuine channel is stale: {report}");
                    Ok(())
                }),
            ),
            (
                "remembered date of a key withdrawn later: dropped",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    ok(&m.check(&[])?.0, "first check")?;
                    w.serve_list(2, &[&w.old], &w.root);
                    w.serve_channel(Some((now() - 3 * DAY, now() + 42 * DAY)), &[&w.new]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(report["channel"]["stale"].is_null(), "still compared with the withdrawn key's date: {report}");
                    Ok(())
                }),
            ),
            (
                "channel without a channel object: stale",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(None, &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    let reason = stale_reason(&report).context("not stale")?;
                    ensure!(reason.contains("no expiry"), "reason: {reason}");
                    Ok(())
                }),
            ),
            (
                "channel signed only by a withdrawn key: refused; accepted with either override and a warning",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[&w.old], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    refused(&m.check(&[])?.0, "check", "old")?;
                    let out = m.run(&["--trust-revoked-key", "old", "check", "--json"], &[])?;
                    ok(&out, "check --trust-revoked-key old")?;
                    ensure!(stderr(&out).contains("warning"), "no warning: {}", stderr(&out));
                    let (out, _) = m.check(&[("RECUPDATE_TRUST_REVOKED_KEY", "old")])?;
                    ok(&out, "check with RECUPDATE_TRUST_REVOKED_KEY=old")?;
                    ensure!(stderr(&out).contains("warning"), "no warning: {}", stderr(&out));
                    Ok(())
                }),
            ),
            (
                "two-line .sig, one withdrawn and one good key: accepted",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[&w.old], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old, &w.new]);
                    ok(&m.check(&[])?.0, "check")
                }),
            ),
            (
                "list signed by a release key: ignored and reported",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[&w.new], &w.old);
                    w.serve_channel(w.fresh(), &[&w.new]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(
                        report["revocation_list"]["notes"].as_array().is_some_and(|n| !n.is_empty()),
                        "the ignored list is not reported: {report}"
                    );
                    Ok(())
                }),
            ),
            (
                "list with a lower serial than remembered: ignored",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(3, &[&w.spare], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    ok(&m.check(&[])?.0, "first check")?;
                    w.serve_list(2, &[], &w.root);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(
                        report["revocation_list"]["notes"].as_array().is_some_and(|n| !n.is_empty()),
                        "the lower list is not reported as ignored: {report}"
                    );
                    Ok(())
                }),
            ),
            (
                "list naming a root key: entry ignored",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[&w.root], &w.root);
                    w.serve_channel(w.fresh(), &[&w.root]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check of a channel signed by the root key the list names")?;
                    ensure!(
                        report["revocation_list"]["notes"].as_array().is_some_and(|n| !n.is_empty()),
                        "the ignored entry is not reported: {report}"
                    );
                    Ok(())
                }),
            ),
            (
                "release signed by a root key: accepted",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(w.fresh(), &[&w.root]);
                    ok(&m.check(&[])?.0, "check")
                }),
            ),
            (
                "list unreachable: check unchecked, fetch refuses, both overrides go on",
                Box::new(move || {
                    let mut m = w.machine(bin)?;
                    m.set("RECUPDATE_REVOCATION_URL", &format!("{CLOSED}/revoked.json"));
                    w.serve_channel(w.fresh(), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(report["revocations"] == "unchecked", "revocations: {report}");
                    refused(&m.run(&["fetch"], &[])?, "fetch", "withdrawn release keys")?;
                    ok(&m.run(&["--skip-revocation-check", "fetch"], &[])?, "fetch --skip-revocation-check")?;
                    fs::remove_dir_all(m.dir.join("cache"))?;
                    ok(
                        &m.run(&["fetch"], &[("RECUPDATE_SKIP_REVOCATION_CHECK", "1")])?,
                        "fetch with RECUPDATE_SKIP_REVOCATION_CHECK=1",
                    )
                }),
            ),
            (
                "base with no root key: check says no-root-key and a published list blocks nothing",
                Box::new(move || {
                    let m = w.machine(bin)?;
                    fs::remove_file(m.keys().join(format!("{}.pub", w.root.name)))?;
                    w.serve_list(1, &[&w.spare], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(report["revocations"] == "no-root-key", "revocations: {report}");
                    ensure!(
                        report["revocation_list"]["notes"]
                            .as_array()
                            .is_some_and(|n| n.iter().any(|t| t.as_str().is_some_and(|t| t.contains("no root key")))),
                        "the report does not say that no list can apply: {report}"
                    );
                    ok(&m.run(&["fetch"], &[])?, "fetch on a base with no root key")
                }),
            ),
            (
                "list 404: check unchecked, fetch refuses even with a floor",
                Box::new(move || {
                    w.server.remove("revoked.json");
                    w.server.remove("revoked.json.sig");
                    w.serve_channel(w.fresh(), &[&w.old]);
                    let m = w.machine(bin)?;
                    let (out, report) = m.check(&[])?;
                    ok(&out, "check")?;
                    ensure!(report["revocations"] == "unchecked", "revocations: {report}");
                    refused(&m.run(&["fetch"], &[])?, "fetch with no floor", "published list must exist")?;
                    let m = w.machine(bin)?;
                    w.floor(&m, 1, &[])?;
                    refused(&m.run(&["fetch"], &[])?, "fetch with a floor", "published list must exist")
                }),
            ),
            (
                "fetch-parts --from with the network off: uses the floor and prints its date",
                Box::new(move || {
                    let mut m = w.machine(bin)?;
                    m.set("RECUPDATE_REVOCATION_URL", &format!("{CLOSED}/revoked.json"));
                    m.set("RECUPDATE_CHANNEL_URL", &format!("{CLOSED}/channel/stable.json"));
                    w.floor(&m, 1, &[&w.spare])?;
                    let medium = m.dir.join("medium");
                    fs::create_dir_all(&medium)?;
                    let bytes = manifest(&w.server, &w.os, 3, None, &[&w.old, &w.new, &w.root]);
                    fs::write(medium.join("release.json.sig"), sig(&[&w.old], &bytes))?;
                    fs::write(medium.join("release.json"), bytes)?;
                    let out = m.run(&["fetch-parts", "--from", &medium.display().to_string(), "--list"], &[])?;
                    ok(&out, "fetch-parts --from --list")?;
                    let date = &rfc3339(now())[..10];
                    ensure!(
                        stderr(&out).contains("withdrawn release keys dated") && stderr(&out).contains(date),
                        "the list's date is not printed: {}",
                        stderr(&out)
                    );
                    Ok(())
                }),
            ),
            (
                "notice: bad signature writes channel.error; network off keeps the old report",
                Box::new(move || {
                    let mut m = w.machine(bin)?;
                    w.serve_list(1, &[], &w.root);
                    w.serve_channel(w.fresh(), &[&w.old]);
                    ok(&m.run(&["notice"], &[])?, "notice")?;
                    let good = m.available_json().context("no available.json")?;
                    ensure!(good["channel"]["error"].is_null(), "error on a good channel: {good}");
                    m.set("RECUPDATE_CHANNEL_URL", &format!("{CLOSED}/channel/stable.json"));
                    let _ = m.run(&["notice"], &[])?;
                    let kept = m.available_json().context("available.json is gone")?;
                    ensure!(kept["channel"]["error"].is_null(), "network off wrote an error: {kept}");
                    ensure!(kept["attempted_at"].is_string(), "no attempted_at: {kept}");
                    ensure!(kept["available"] == good["available"], "the old report was not kept: {kept}");
                    m.set("RECUPDATE_CHANNEL_URL", &w.server.url("channel/stable.json"));
                    w.serve_channel(w.fresh(), &[&w.rogue]);
                    let _ = m.run(&["notice"], &[])?;
                    let bad = m.available_json().context("available.json is gone")?;
                    ensure!(bad["channel"]["error"].is_string(), "no channel.error: {bad}");
                    Ok(())
                }),
            ),
        ],
    );
    let states = run_cases("states", state_cases(w, bin));
    let updates = run_cases("program updates", programs::cases(w, &recipe, bin));
    before.and(after).and(states).and(updates)
}

// ------------------------------------------------------------------ states

/// The pins file of the scenario's Firefox; only its version line is read here.
fn pins(version: &str) -> String {
    format!("# scenario\nversion {version}\n\n[glibc rpm]\n")
}

/// One app update as `release app-update` writes it.
fn app(name: &str, app_version: &str, version: &str) -> Value {
    json!({
        "name": name, "app_version": app_version, "date": "2026-12-21", "notes": "",
        "files": [
            {"path": format!("{name}.rhai"), "text": format!("// {name} {app_version}\n")},
            {"path": format!("{name}.pins"), "text": pins(version)},
        ],
    })
}

/// `bytes`, a channel file, with `app_updates`.
fn with_app_updates(bytes: &[u8], section: Value) -> Vec<u8> {
    let mut m: Value = serde_json::from_slice(bytes).unwrap_or_default();
    m["app_updates"] = section;
    serde_json::to_vec_pretty(&m).unwrap_or_default()
}

impl World {
    /// Serve the channel of release `serial` (3 is the installed one).
    fn serve_release(&self, serial: u64, signer: &Key) {
        let bytes = manifest(&self.server, &self.os, serial, self.fresh(), &[&self.old, &self.new, &self.root]);
        self.server.put("channel/stable.json.sig", sig(&[signer], &bytes));
        self.server.put("channel/stable.json", bytes);
    }

    /// A machine whose Recipe says that `unfinished` is left of the installed release.
    fn machine_with_recipe(&self, bin: &Path, unfinished: &[&str]) -> Result<Machine> {
        use std::os::unix::fs::PermissionsExt;
        let mut m = self.machine(bin)?;
        let tools = m.dir.join("bin");
        fs::create_dir_all(&tools)?;
        let state = json!({"schema_version": 1, "serial": 3, "unfinished": unfinished, "complete": unfinished.is_empty()});
        let recipe = tools.join("recipe");
        fs::write(&recipe, format!("#!/bin/sh\necho '{state}'\n"))?;
        fs::set_permissions(&recipe, fs::Permissions::from_mode(0o755))?;
        let path = std::env::var("PATH").unwrap_or_default();
        m.set("PATH", &format!("{}:{path}", tools.display()));
        self.serve_list(1, &[], &self.root);
        Ok(m)
    }
}

/// `check --offline --json`, which must say `computer` and `channel`.
fn says(m: &Machine, computer: &str, channel: &str) -> Result<Value> {
    let out = m.run(&["check", "--offline", "--json"], &[])?;
    ok(&out, "check --offline")?;
    let report: Value = serde_json::from_slice(&out.stdout).context("check --offline printed no JSON")?;
    ensure!(
        report["computer_state"] == computer && report["channel_state"] == channel,
        "expected {computer} and {channel}: {report}"
    );
    Ok(report)
}

/// The record of an update to release 4 that has begun.
fn begun(m: &Machine, step: &str) -> Result<()> {
    let record = json!({"schema": 1, "version": "1.4.0", "serial": 4, "folder": m.dir.join("cache/4"), "step": step, "reinstall": false});
    fs::write(m.dir.join("state/applying.json"), serde_json::to_vec(&record)?)?;
    Ok(())
}

// The release record of a machine here is younger than the start of this computer, so without
// anything that matters more its state is `restart_due`, never `settled`.
fn state_cases<'a>(w: &'a World, bin: &'a Path) -> Vec<Case<'a>> {
    vec![
        (
            "the channel's five words, in check and in the kept report",
            Box::new(move || {
                let mut m = w.machine_with_recipe(bin, &[])?;
                says(&m, "restart_due", "not_checked")?;
                w.serve_release(3, &w.old);
                let (out, report) = m.check(&[])?;
                ok(&out, "check")?;
                ensure!(report["channel_state"] == "nothing_newer", "nothing newer: {report}");
                ok(&m.run(&["notice"], &[])?, "notice")?;
                says(&m, "restart_due", "nothing_newer")?;
                w.serve_release(4, &w.old);
                let (_, report) = m.check(&[])?;
                ensure!(report["channel_state"] == "newer" && report["available"]["serial"] == 4, "newer: {report}");
                ok(&m.run(&["notice"], &[])?, "notice of the newer release")?;
                says(&m, "restart_due", "newer")?;
                m.set("RECUPDATE_CHANNEL_URL", &format!("{CLOSED}/channel/stable.json"));
                let (out, report) = m.check(&[])?;
                ensure!(!out.status.success(), "check without a network succeeded");
                ensure!(report["channel_state"] == "not_reached", "not reached: {report}");
                let _ = m.run(&["notice"], &[])?;
                let report = says(&m, "restart_due", "not_reached")?;
                ensure!(report["available"]["serial"] == 4, "what was known before is gone: {report}");
                m.set("RECUPDATE_CHANNEL_URL", &w.server.url("channel/stable.json"));
                w.serve_release(3, &w.rogue);
                let (out, report) = m.check(&[])?;
                ensure!(!out.status.success(), "check of a refused channel succeeded");
                ensure!(report["channel_state"] == "refused" && report["available"].is_null(), "refused: {report}");
                let _ = m.run(&["notice"], &[])?;
                says(&m, "restart_due", "refused")?;
                let kept = m.available_json().context("no available.json")?;
                ensure!(kept["channel_state"] == "refused", "available.json: {kept}");
                let out = m.run(&["check", "--offline"], &[])?;
                let said = String::from_utf8_lossy(&out.stdout).into_owned();
                ensure!(!said.contains("up to date") && said.contains("refused"), "a refused channel reads: {said}");
                Ok(())
            }),
        ),
        (
            "this computer: installing, cut off in the files and at the boot entry, partly installed",
            Box::new(move || {
                let m = w.machine_with_recipe(bin, &[])?;
                w.serve_release(3, &w.old);
                begun(&m, "apply-release")?;
                let lock = fs::File::create(m.dir.join("apply.lock"))?;
                lock.lock()?;
                ok(&m.run(&["notice"], &[])?, "notice")?;
                let report = says(&m, "installing", "nothing_newer")?;
                ensure!(report["interrupted"].is_null(), "a running update reads as interrupted: {report}");
                let kept = m.available_json().context("no available.json")?;
                ensure!(kept["computer_state"] == "cut_off_files", "the kept report: {kept}");
                drop(lock);
                says(&m, "cut_off_files", "nothing_newer")?;
                begun(&m, "boot")?;
                says(&m, "cut_off_boot", "nothing_newer")?;
                let out = m.run(&["check"], &[])?;
                ok(&out, "check")?;
                let said = String::from_utf8_lossy(&out.stdout).into_owned();
                ensure!(!said.contains("up to date") && said.contains("recupdate apply"), "cut off at the boot entry reads: {said}");
                fs::write(m.dir.join("state/applying.json"), "{")?;
                says(&m, "cut_off_files", "nothing_newer")?;
                let m = w.machine_with_recipe(bin, &["firefox"])?;
                let report = says(&m, "partly_installed", "not_checked")?;
                ensure!(report["available"]["unfinished"] == json!(["firefox"]), "what is left is not named: {report}");
                Ok(())
            }),
        ),
        (
            "a channel with program updates: accepted, not read, nothing kept; `app-updates` names recipe refresh",
            Box::new(move || {
                let m = w.machine_with_recipe(bin, &[])?;
                let bytes = manifest(&w.server, &w.os, 3, w.fresh(), &[&w.old, &w.new, &w.root]);
                let bytes = with_app_updates(&bytes, json!({"number": 1, "apps": [app("firefox", "162.0.2", "2026.12.21")]}));
                w.server.put("channel/stable.json.sig", sig(&[&w.old], &bytes));
                w.server.put("channel/stable.json", bytes);
                ok(&m.run(&["notice"], &[])?, "notice")?;
                let report = says(&m, "restart_due", "nothing_newer")?;
                ensure!(report.get("app_updates").is_none(), "program updates are in the report: {report}");
                ensure!(!m.dir.join("state/app-updates").exists(), "a program update was kept");
                refused(&m.run(&["app-updates", "--json"], &[])?, "app-updates", "recipe refresh")
            }),
        ),
        (
            "channel larger than 64 KiB: refused",
            Box::new(move || {
                let m = w.machine_with_recipe(bin, &[])?;
                let bytes = manifest(&w.server, &w.os, 4, w.fresh(), &[&w.old, &w.new, &w.root]);
                let bytes = with_app_updates(&bytes, json!({"padding": "x".repeat(70 * 1024)}));
                w.server.put("channel/stable.json.sig", sig(&[&w.old], &bytes));
                w.server.put("channel/stable.json", bytes);
                let (out, report) = m.check(&[])?;
                ensure!(!out.status.success() && report["available"].is_null(), "check accepted it: {report}");
                Ok(())
            }),
        ),
    ]
}

// ------------------------------------------------------------------ channel-compat-1.0

fn compat(args: &[String]) -> Result<()> {
    let oses: Vec<&str> = match option(args, "--os").unwrap_or("all") {
        "all" => vec!["levitateos", "acornos"], // emberos has no published 1.0 to be compatible with
        "levitateos" => vec!["levitateos"],
        "acornos" => vec!["acornos"],
        "emberos" => vec!["emberos"],
        other => bail!("--os is levitateos, acornos, emberos or all, not {other}"),
    };
    let w = World::new()?;
    let w = &w;
    let mut cases: Vec<Case<'_>> = Vec::new();
    for os in oses {
        let published = published_1_0(os)?;
        let bin = published.bin.clone();
        let keys = published.keys.clone();
        let probe = Command::new(&bin).arg("--version").output();
        if let Err(error) = &probe {
            bail!(
                "the {os} 1.0 recupdate {} cannot run on this host ({error}); it is a static musl \
                 program, so a glibc host is not the problem. Check the --version error (wrong \
                 architecture or a damaged binary), or pass --os for the other OS",
                bin.display()
            );
        }
        let scenario_key = Key::new("scenario", 9);
        let machine = move |name: &str| -> Result<Machine> {
            let dir = w.scratch.path().join(format!("{os}-{name}"));
            let m = Machine::new(&bin, dir, &w.server.url(&format!("{os}/channel/stable.json")), &w.server.url("revoked.json"), &w.os)?;
            write_pub(&m.keys(), &Key::new("scenario", 9))?;
            let (list, list_sig) = revoked(1, &[], &w.root);
            fs::write(m.keys().join("revoked.json"), list)?;
            fs::write(m.keys().join("revoked.json.sig"), list_sig)?;
            Ok(m)
        };
        let bytes = manifest(&w.server, &w.os, 4, w.fresh(), &[&scenario_key]);
        let bytes = with_app_updates(&bytes, json!({"number": 1, "apps": [app("firefox", "162.0.2", "2026.12.21")]}));
        w.server.put(&format!("{os}/channel/stable.json"), bytes.clone());
        w.server.put(&format!("{os}/bridge/bridge.json"), bytes.clone());
        w.server.put(&format!("{os}/bridge/bridge.json.sig"), sig(&[&scenario_key], &bytes));
        let one_line = sig(&[&scenario_key], &bytes);
        let two_lines = sig(&[&scenario_key, &scenario_key], &bytes);
        let machine = std::rc::Rc::new(machine);
        {
            let machine = std::rc::Rc::clone(&machine);
            let one_line = one_line.clone();
            let label: &'static str = Box::leak(format!("{os}: 1.0 reports a channel written the new way").into_boxed_str());
            cases.push((
                label,
                Box::new(move || {
                    w.server.put(&format!("{os}/channel/stable.json.sig"), one_line.clone());
                    let m = machine("new-format")?;
                    let (out, report) = m.check(&[])?;
                    ok(&out, "the 1.0 check")?;
                    ensure!(report["available"]["serial"] == 4, "no update reported: {report}");
                    Ok(())
                }),
            ));
        }
        {
            let machine = std::rc::Rc::clone(&machine);
            let label: &'static str = Box::leak(format!("{os}: 1.0 refuses a two-line .sig").into_boxed_str());
            cases.push((
                label,
                Box::new(move || {
                    w.server.put(&format!("{os}/channel/stable.json.sig"), two_lines.clone());
                    let m = machine("two-lines")?;
                    let (out, _) = m.check(&[])?;
                    ensure!(
                        !out.status.success(),
                        "the 1.0 check accepted a two-line .sig; the one-line rule before the cut-off is then not needed"
                    );
                    Ok(())
                }),
            ));
        }
        {
            let machine = std::rc::Rc::clone(&machine);
            let label: &'static str = Box::leak(format!("{os}: 1.0 follows a bridge.json address").into_boxed_str());
            cases.push((
                label,
                Box::new(move || {
                    let mut m = machine("bridge")?;
                    m.set("RECUPDATE_CHANNEL_URL", &w.server.url(&format!("{os}/bridge/bridge.json")));
                    let (out, report) = m.check(&[])?;
                    ok(&out, "the 1.0 check of bridge.json")?;
                    ensure!(report["available"]["serial"] == 4, "no update reported: {report}");
                    Ok(())
                }),
            ));
        }
        {
            let label: &'static str =
                Box::leak(format!("{os}: the keys of the 1.0 base verify the public channel and its release").into_boxed_str());
            cases.push((
                label,
                Box::new(move || {
                    let base_keys = release_cache::keys_in(&keys)?;
                    let serial = release_cache::channel_serial(&repo(), os)?;
                    let channel = format!(
                        "https://raw.githubusercontent.com/{}/main/channels/{os}/stable.json",
                        release_cache::RELEASES_REPO
                    );
                    let asset = format!(
                        "https://github.com/{}/releases/download/{os}-{serial}/release.json",
                        release_cache::RELEASES_REPO
                    );
                    for url in [channel, asset] {
                        let bytes = curl(&url)?;
                        let signature = curl(&format!("{url}.sig"))?;
                        ensure!(
                            release_cache::signed_by(&base_keys, &bytes, &signature)?,
                            "{url} does not verify with the keys of the published {os}-1 base; 1.0 systems \
                             would refuse it"
                        );
                    }
                    Ok(())
                }),
            ));
        }
    }
    run_cases("channel compat 1.0", cases)
}

fn curl(url: &str) -> Result<Vec<u8>> {
    let out = Command::new("curl").args(["-fsSL", "--max-time", "60", url]).output().context("running curl")?;
    ensure!(out.status.success(), "curl {url}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(out.stdout)
}
