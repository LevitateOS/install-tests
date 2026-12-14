//! Published releases, downloaded once into `.artifacts/releases-cache/<os>-<serial>/` and
//! checked against their signed manifest with the committed production keys
//! (`distro/keys/release/*.pub`).
//!
//! A published release is the GitHub release `<os>-<serial>` of `LevitateOS/releases`: its
//! `release.json` and `release.json.sig`, and the files the manifest names (the ISO, `base`,
//! `boot`, `recipes`, the category parts), each with its URL, SHA-256 and size. The public
//! channel `channels/<os>/stable.json` (+ `.sig`) in the same repository is the manifest of
//! the newest one. Nothing here trusts a file before its signature verified: the manifest is
//! checked against the keys, every other file against the manifest.
//!
//! The `update` scenario installs releases from here; `cargo xtask release publish`'s trust-path
//! check reads each one's own release keys from its `base.tar.zst` here. Files are kept, so a
//! release is downloaded once per checkout. Downloads use the host's `curl`.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The repository whose releases and channel the published releases are.
pub const RELEASES_REPO: &str = "LevitateOS/releases";
/// Where the cache lives, relative to the checkout.
pub const CACHE_DIR: &str = ".artifacts/releases-cache";
/// The committed production public keys, relative to the checkout.
pub const KEYS_DIR: &str = "distro/keys/release";
/// The manifest and its signature, in a release folder.
pub const MANIFEST: &str = "release.json";
pub const SIGNATURE: &str = "release.json.sig";

/// What to download beside the manifest.
#[derive(Debug, Clone, Copy, Default)]
pub struct Want {
    /// The ISO and the category parts: what installing the release needs.
    pub install: bool,
    /// `base.tar.zst`: what the trust-path check reads the release's own keys from.
    pub base: bool,
}

/// One published release in the cache.
#[derive(Debug, Clone)]
pub struct Published {
    pub os: String,
    pub serial: u64,
    pub version: String,
    /// `.artifacts/releases-cache/<os>-<serial>/`.
    pub dir: PathBuf,
    /// The verified manifest.
    pub manifest: Value,
}

impl Published {
    /// The local file of the manifest member `field` (`iso`, `base`, ...).
    pub fn file(&self, field: &str) -> Result<PathBuf> {
        let url = self.manifest[field]["url"]
            .as_str()
            .with_context(|| format!("the manifest of {}-{} has no {field}.url", self.os, self.serial))?;
        Ok(self.dir.join(file_name(url)?))
    }

    /// The ISO the release was published with.
    pub fn iso(&self) -> Result<PathBuf> {
        self.file("iso")
    }
}

/// The serial the public channel of `os` names now, from its signed channel file.
pub fn channel_serial(repo: &Path, os: &str) -> Result<u64> {
    let url = format!("https://raw.githubusercontent.com/{RELEASES_REPO}/main/channels/{os}/stable.json");
    let bytes = get(&url)?;
    let signature = get(&format!("{url}.sig"))?;
    verify(repo, &bytes, &signature).with_context(|| format!("the channel file {url}"))?;
    let manifest: Value = serde_json::from_slice(&bytes).with_context(|| format!("{url} is not JSON"))?;
    ensure!(manifest["os"] == os, "the channel file {url} is for {}, not {os}", manifest["os"]);
    manifest["serial"].as_u64().with_context(|| format!("the channel file {url} has no serial"))
}

/// The serial the public channel of `os` names now, or `None` when the repository has no
/// channel file for `os` (the answer 404): no release of `os` was published.
pub fn published_serial(repo: &Path, os: &str) -> Result<Option<u64>> {
    let url = format!("https://raw.githubusercontent.com/{RELEASES_REPO}/main/channels/{os}/stable.json");
    let output = Command::new("curl")
        .args(["-sSL", "--retry", "3", "--connect-timeout", "30", "-o", "/dev/null", "-w", "%{http_code}"])
        .arg(&url)
        .output()
        .context("running curl (the host needs it to read the public channel)")?;
    ensure!(
        output.status.success(),
        "reaching {url} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    if String::from_utf8_lossy(&output.stdout).trim() == "404" {
        return Ok(None);
    }
    channel_serial(repo, os).map(Some)
}

/// Downloads the ISO of `release` (its manifest verified already) into its folder, unless a
/// file of the manifest's size and SHA-256 is there.
pub fn fetch_iso(release: &Published) -> Result<()> {
    download(&release.dir, &release.manifest["iso"])
        .with_context(|| format!("the ISO of the published release {}-{}", release.os, release.serial))
}

/// The published release `<os>-<serial>`, with what `want` names downloaded and verified.
pub fn fetch(repo: &Path, os: &str, serial: u64, want: Want) -> Result<Published> {
    let dir = repo.join(CACHE_DIR).join(format!("{os}-{serial}"));
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let base_url = format!("https://github.com/{RELEASES_REPO}/releases/download/{os}-{serial}");
    let manifest_path = dir.join(MANIFEST);
    let signature_path = dir.join(SIGNATURE);
    // The manifest is fetched again unless the kept copy still verifies.
    let kept = fs::read(&manifest_path)
        .ok()
        .zip(fs::read(&signature_path).ok())
        .filter(|(bytes, signature)| verify(repo, bytes, signature).is_ok());
    let bytes = match kept {
        Some((bytes, _)) => bytes,
        None => {
            let bytes = get(&format!("{base_url}/{MANIFEST}"))?;
            let signature = get(&format!("{base_url}/{SIGNATURE}"))?;
            verify(repo, &bytes, &signature)
                .with_context(|| format!("the manifest of the published release {os}-{serial}"))?;
            fs::write(&manifest_path, &bytes)?;
            fs::write(&signature_path, &signature)?;
            bytes
        }
    };
    let manifest: Value =
        serde_json::from_slice(&bytes).with_context(|| format!("{} is not JSON", manifest_path.display()))?;
    ensure!(
        manifest["os"] == os && manifest["serial"].as_u64() == Some(serial),
        "the published release {os}-{serial} carries the manifest of {} {}",
        manifest["os"],
        manifest["serial"]
    );
    let version = manifest["version"].as_str().unwrap_or_default().to_owned();
    let release = Published {
        os: os.to_owned(),
        serial,
        version,
        dir,
        manifest,
    };
    let mut members: Vec<&Value> = Vec::new();
    if want.install {
        members.push(&release.manifest["iso"]);
        members.extend(release.manifest["parts"].as_array().into_iter().flatten());
    }
    if want.base {
        members.push(&release.manifest["base"]);
    }
    for member in members {
        download(&release.dir, member).with_context(|| format!("the published release {os}-{serial}"))?;
    }
    Ok(release)
}

/// The keys of `distro/keys/release/*.pub` (each the base64 of a raw 32-byte Ed25519 key).
pub fn production_keys(repo: &Path) -> Result<Vec<VerifyingKey>> {
    keys_in(&repo.join(KEYS_DIR))
}

/// The Ed25519 keys of the `*.pub` files in `dir`.
pub fn keys_in(dir: &Path) -> Result<Vec<VerifyingKey>> {
    let mut keys = Vec::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading the key folder {}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|e| e == "pub"))
        .collect();
    paths.sort();
    for path in paths {
        let raw = STANDARD
            .decode(fs::read_to_string(&path)?.trim())
            .with_context(|| format!("{} is not base64", path.display()))?;
        let bytes: [u8; 32] = raw
            .try_into()
            .map_err(|_| anyhow::anyhow!("{} is not a 32-byte Ed25519 key", path.display()))?;
        keys.push(VerifyingKey::from_bytes(&bytes).with_context(|| format!("{} is no Ed25519 key", path.display()))?);
    }
    ensure!(!keys.is_empty(), "no release key (*.pub) in {}", dir.display());
    Ok(keys)
}

/// Whether one of `keys` signed `bytes` with the base64 signature line `signature`.
pub fn signed_by(keys: &[VerifyingKey], bytes: &[u8], signature: &[u8]) -> Result<bool> {
    let raw = STANDARD
        .decode(String::from_utf8_lossy(signature).trim())
        .context("the signature is not base64")?;
    let signature = Signature::from_slice(&raw).context("the signature is not 64 bytes")?;
    Ok(keys.iter().any(|key| key.verify_strict(bytes, &signature).is_ok()))
}

fn verify(repo: &Path, bytes: &[u8], signature: &[u8]) -> Result<()> {
    let keys = production_keys(repo)?;
    ensure!(
        signed_by(&keys, bytes, signature)?,
        "its signature does not verify against any key in {KEYS_DIR}"
    );
    Ok(())
}

/// The last path segment of `url`: the name a member is kept under.
fn file_name(url: &str) -> Result<&str> {
    url.rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && *name != ".." && *name != ".")
        .with_context(|| format!("the URL {url} names no file"))
}

/// Downloads the manifest member `member` (`{url, sha256, size}`) into `dir` unless a file of
/// that size and SHA-256 is already there; resumes a partial download.
fn download(dir: &Path, member: &Value) -> Result<()> {
    let url = member["url"].as_str().filter(|u| u.starts_with("https://")).context("a member has no https url")?;
    let sha256 = member["sha256"].as_str().filter(|s| s.len() == 64).context("a member has no sha256")?;
    let size = member["size"].as_u64().context("a member has no size")?;
    let path = dir.join(file_name(url)?);
    if fs::metadata(&path).is_ok_and(|m| m.len() == size) && sha256_file(&path)? == sha256 {
        return Ok(());
    }
    let partial = path.with_extension("part");
    eprintln!("    -> downloading {url} ({:.1} MiB)", size as f64 / 1048576.0);
    let status = Command::new("curl")
        .args(["-fL", "--retry", "3", "--connect-timeout", "30", "-C", "-", "-o"])
        .arg(&partial)
        .arg(url)
        .status()
        .context("running curl (the host needs it to download published releases)")?;
    if !status.success() {
        // A partial file that cannot be resumed is dropped, so the next run starts again.
        let _ = fs::remove_file(&partial);
        bail!("downloading {url} failed ({status})");
    }
    let got = fs::metadata(&partial)?.len();
    let digest = sha256_file(&partial)?;
    if got != size || digest != sha256 {
        let _ = fs::remove_file(&partial);
        bail!("{url} is {got} bytes with SHA-256 {digest}; its signed manifest says {size} bytes, {sha256}");
    }
    fs::rename(&partial, &path).with_context(|| format!("keeping {}", path.display()))?;
    Ok(())
}

/// A small file's bytes over https.
fn get(url: &str) -> Result<Vec<u8>> {
    let output = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "--connect-timeout", "30", url])
        .output()
        .context("running curl (the host needs it to download published releases)")?;
    ensure!(
        output.status.success(),
        "fetching {url} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// The SHA-256 of a file, in lower-case hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).with_context(|| format!("reading {}", path.display()))?;
    Ok(format!("{:x}", hash.finalize()))
}
