//! A whole release served as a local signed channel: what the `update` scenario points an
//! installed system at (`RECUPDATE_CHANNEL_URL`, `RECUPDATE_KEYS_DIR`, docs/release-engineering.md
//! section 10), the way `channel.rs` serves the category parts to the installer.
//!
//! - [`PreparedRelease`] reads a release run directory once: the unsigned `release.json`, and the
//!   url, SHA-256 and size of `base.tar.zst`, `boot.tar.zst`, `recipes.tar.zst` and every
//!   `parts-<category>.tar.zst` (the fill `cargo xtask release publish` does for GitHub);
//! - [`ReleaseChannel::start`] signs that manifest with a throwaway Ed25519 key made for the
//!   channel and serves manifest, signature and archives from the host. For the scenario's
//!   negative checks it can name another serial or flip one byte of `base.tar.zst` as served,
//!   while the manifest keeps the true SHA-256;
//! - the guest trusts only the throwaway key and reaches the host through its default gateway,
//!   which the VM network (passt) maps to the host's loopback;
//! - `PUT /upload/<name>` stores a file the guest sends (`curl -T`) in a host folder: how the
//!   scenario reads a guest file too large for the serial console (Recipe's receipt).
//!
//! The archives are served from the run directory itself; nothing is copied.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use recqemu::shell_quote;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The archives every release has, by manifest field and file name.
const ARCHIVES: &[(&str, &str)] = &[
    ("base", "base.tar.zst"),
    ("boot", "boot.tar.zst"),
    ("recipes", "recipes.tar.zst"),
];
/// Where the guest keeps the throwaway public key.
pub const GUEST_KEYS_DIR: &str = "/run/scenario-update-keys";

/// A release run directory, hashed once.
pub struct PreparedRelease {
    /// The unsigned manifest with every archive's and part's `sha256` and `size` filled; the
    /// `url`s are filled per channel.
    manifest: Value,
    /// The served files by name.
    files: Vec<(String, PathBuf)>,
    pub serial: u64,
    pub version: String,
}

impl PreparedRelease {
    pub fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("release.json");
        let mut manifest: Value = serde_json::from_slice(
            &fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("{} is not JSON", path.display()))?;
        ensure!(manifest["schema"] == 1, "{} must have \"schema\": 1", path.display());
        let serial = manifest["serial"].as_u64().with_context(|| format!("{} has no serial", path.display()))?;
        let version = manifest["version"].as_str().unwrap_or_default().to_owned();
        let mut files = Vec::new();
        for (field, name) in ARCHIVES {
            let file = dir.join(name);
            let (sha256, size) = hash(&file)?;
            manifest[*field]["sha256"] = json!(sha256);
            manifest[*field]["size"] = json!(size);
            files.push(((*name).to_owned(), file));
        }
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
            files.push((served, file));
        }
        // What recupdate does not read stays out: the ISO and the source list are not served.
        if let Some(object) = manifest.as_object_mut() {
            object.remove("iso");
            object.remove("sources");
        }
        Ok(Self {
            manifest,
            files,
            serial,
            version,
        })
    }
}

/// How one channel differs from the release as built.
#[derive(Debug, Clone, Copy, Default)]
pub struct Variation {
    /// The serial the manifest names instead of the release's.
    pub serial: Option<u64>,
    /// Serve `base.tar.zst` with one byte changed (the manifest keeps the true SHA-256).
    pub damaged_base: bool,
}

/// What the server hands out under one name.
enum Served {
    Bytes(Vec<u8>),
    /// A file, with the byte at this offset changed when given.
    File(PathBuf, Option<u64>),
}

/// A signed local channel being served.
pub struct ReleaseChannel {
    base: String,
    public_key: String,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl ReleaseChannel {
    /// Sign and serve `release`, changed by `variation`, for a guest that reaches the host at
    /// `gateway`; files the guest uploads go into `uploads`.
    pub fn start(release: &PreparedRelease, gateway: &str, uploads: &Path, variation: Variation) -> Result<Self> {
        let gateway: Ipv4Addr = gateway
            .trim()
            .parse()
            .with_context(|| format!("the guest's default gateway {gateway:?} is not an IPv4 address; it needs a default route to reach the host"))?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("binding the host's local release channel")?;
        let port = listener.local_addr()?.port();
        let base = format!("http://{gateway}:{port}/");

        let mut seed = [0u8; 32];
        fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
        let key = SigningKey::from_bytes(&seed);
        let mut manifest = release.manifest.clone();
        for (field, name) in ARCHIVES {
            manifest[*field]["url"] = json!(format!("{base}{name}"));
        }
        for part in manifest["parts"].as_array_mut().into_iter().flatten() {
            let name = part["name"].as_str().unwrap_or_default().to_owned();
            part["url"] = json!(format!("{base}{name}.tar.zst"));
        }
        if let Some(serial) = variation.serial {
            manifest["serial"] = json!(serial);
        }
        let mut bytes = serde_json::to_vec_pretty(&manifest)?;
        bytes.push(b'\n');
        let signature = format!("{}\n", STANDARD.encode(key.sign(&bytes).to_bytes()));

        let mut served: HashMap<String, Served> = HashMap::new();
        for (name, path) in &release.files {
            let flip = (variation.damaged_base && name == "base.tar.zst")
                .then(|| fs::metadata(path).map(|m| m.len() / 2))
                .transpose()?;
            served.insert(name.clone(), Served::File(path.clone(), flip));
        }
        served.insert("release.json".into(), Served::Bytes(bytes));
        served.insert("release.json.sig".into(), Served::Bytes(signature.into_bytes()));

        fs::create_dir_all(uploads).with_context(|| format!("creating {}", uploads.display()))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(served);
        let uploads = Arc::new(uploads.to_path_buf());
        let server = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (served, uploads) = (served.clone(), uploads.clone());
                            std::thread::spawn(move || {
                                let _ = answer(stream, &served, &uploads);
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

    /// The shell command that makes the throwaway public key the only key in the guest's
    /// [`GUEST_KEYS_DIR`].
    pub fn guest_setup(&self) -> String {
        format!(
            "rm -rf {GUEST_KEYS_DIR} && mkdir -p {GUEST_KEYS_DIR} && printf '%s\\n' {} > {GUEST_KEYS_DIR}/scenario.pub",
            shell_quote(&self.public_key)
        )
    }

    /// The environment that points recupdate (and recab, which hands its environment on) at
    /// this channel and at the throwaway key alone. The online list of withdrawn keys is not
    /// asked: this channel's key is on no list.
    pub fn guest_env(&self) -> String {
        format!(
            "RECUPDATE_CHANNEL_URL={} RECUPDATE_KEYS_DIR={GUEST_KEYS_DIR} RECUPDATE_SKIP_REVOCATION_CHECK=1",
            shell_quote(&format!("{}release.json", self.base))
        )
    }

    /// The guest command that sends `guest_path` to the host as `name` (into `uploads`).
    pub fn upload_command(&self, guest_path: &str, name: &str) -> String {
        format!(
            "curl -fsS -T {} {}",
            shell_quote(guest_path),
            shell_quote(&format!("{}upload/{name}", self.base))
        )
    }
}

impl Drop for ReleaseChannel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// The SHA-256 and size of a file.
fn hash(path: &Path) -> Result<(String, u64)> {
    ensure!(
        path.is_file(),
        "{} is missing; a release build writes it next to release.json",
        path.display()
    );
    let size = fs::metadata(path)?.len();
    Ok((crate::release_cache::sha256_file(path)?, size))
}

/// A reader that changes the byte at absolute offset `flip` of what it passes on, reading from
/// absolute offset `at`.
struct Flipped<R> {
    inner: R,
    at: u64,
    flip: Option<u64>,
}

impl<R: Read> Read for Flipped<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if let Some(flip) = self.flip.filter(|flip| *flip >= self.at && *flip < self.at + n as u64) {
            buf[(flip - self.at) as usize] ^= 0xff;
        }
        self.at += n as u64;
        Ok(n)
    }
}

/// Answer one request: GET and HEAD of a served name (with `Range: bytes=N-`), or
/// `PUT /upload/<name>`.
fn answer(mut stream: TcpStream, served: &HashMap<String, Served>, uploads: &Path) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(120)))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        ensure!(head.len() < 16 * 1024, "request head too large");
        if stream.read(&mut byte)? == 0 {
            bail!("connection closed inside the request head");
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.lines();
    let mut request = lines.next().unwrap_or_default().split_whitespace();
    let (method, target) = (request.next().unwrap_or_default(), request.next().unwrap_or_default());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let header = |name: &str| headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let respond = |stream: &mut TcpStream, status: &str, extra: &str, length: u64| {
        write!(stream, "HTTP/1.1 {status}\r\n{extra}Content-Length: {length}\r\nConnection: close\r\n\r\n")
    };
    let name = target.trim_start_matches('/');

    if method == "PUT" {
        let Some(upload) = name
            .strip_prefix("upload/")
            .filter(|n| !n.is_empty() && !n.contains('/') && !n.starts_with('.'))
        else {
            respond(&mut stream, "403 Forbidden", "", 0)?;
            return Ok(());
        };
        let length: u64 = header("content-length")
            .and_then(|v| v.parse().ok())
            .context("an upload without Content-Length")?;
        if header("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) {
            write!(stream, "HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let path = uploads.join(upload);
        let mut file = fs::File::create(&path)?;
        let copied = std::io::copy(&mut (&mut stream).take(length), &mut file)?;
        ensure!(copied == length, "the upload of {upload} ended after {copied} of {length} bytes");
        respond(&mut stream, "201 Created", "", 0)?;
        return Ok(());
    }

    let (Some(item), true) = (served.get(name), method == "GET" || method == "HEAD") else {
        respond(&mut stream, "404 Not Found", "", 0)?;
        return Ok(());
    };
    let start = header("range").and_then(|value| value.strip_prefix("bytes=")?.strip_suffix('-')?.parse::<u64>().ok());
    let total = match item {
        Served::Bytes(bytes) => bytes.len() as u64,
        Served::File(path, _) => fs::metadata(path)?.len(),
    };
    let from = start.unwrap_or(0);
    if from > total {
        respond(&mut stream, "416 Range Not Satisfiable", &format!("Content-Range: bytes */{total}\r\n"), 0)?;
        return Ok(());
    }
    let mut body: Box<dyn Read> = match item {
        Served::Bytes(bytes) => Box::new(std::io::Cursor::new(bytes[from as usize..].to_vec())),
        Served::File(path, flip) => {
            let mut file = fs::File::open(path)?;
            file.seek(SeekFrom::Start(from))?;
            Box::new(Flipped {
                inner: file,
                at: from,
                flip: *flip,
            })
        }
    };
    if start.is_some() {
        respond(
            &mut stream,
            "206 Partial Content",
            &format!("Content-Range: bytes {from}-{}/{total}\r\n", total.saturating_sub(1)),
            total - from,
        )?;
    } else {
        respond(&mut stream, "200 OK", "", total)?;
    }
    if method == "GET" {
        std::io::copy(&mut body, &mut stream)?;
    }
    stream.flush()?;
    Ok(())
}
