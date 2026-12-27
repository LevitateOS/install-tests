//! busybox-reproducible (docs/production-readiness-designs/04-source-and-licence-compliance.md,
//! sections 5 and Verification): the initramfs busybox is reproducible, and a
//! release's source store holds everything it is built from. Local, no VM.
//!
//! 1. Builds `busybox-static` from this checkout in a new Recipe work folder
//!    (`work-1`), with the builder's download store as Recipe's offline cache
//!    as in a normal build.
//! 2. Reads the release run's `sources.json` (written beside the ISO). Its
//!    `busybox` entries (the busybox and musl tarballs) and its `build` entry
//!    (`build--levitate-build-<commit12>.tar`: the os-recipes, with the recipe,
//!    `busybox/config` and `busybox/applets.expected`, at the release's commit)
//!    are downloaded from their mirror URLs in `LevitateOS/sources`. An entry
//!    the release's build only planned (`state: planned`, not yet published)
//!    whose mirror URL answers 404 is taken from the builder's store instead;
//!    the evidence names every such file. Every file must have the entry's
//!    SHA-256 and size.
//! 3. Unpacks the build tar into an empty folder, puts the two tarballs, and
//!    nothing else, into an empty offline cache (`cache/sha256/<hex>`), and
//!    builds `busybox-static` from the unpacked recipe and its config with that
//!    cache in place of the builder's store (`work-bundle`). Recipe takes a
//!    pinned file from the offline cache before the network and prints
//!    `<file> from the offline cache` when it does; the run's log must show
//!    that line for every `SOURCES` file of the unpacked recipe. The build
//!    tools (the `linux-deps` dependency, Rocky RPMs) are not source and come
//!    by their own pins as in any build. The binary must equal step 1's.
//!
//! It passes when the two binaries, built in two clean work folders, are
//! byte-identical. Only when they differ it builds from the checkout once more
//! (`work-2`), to say whether the recipe is not reproducible or the release's
//! sources give another binary. A build takes about 10 minutes, so a pass does
//! not pay for that third one.

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::Harness;
use crate::release_cache::sha256_file;

/// The busybox recipe, relative to the checkout and to the unpacked build tar.
const RECIPE: &str = "distro/builder/os-recipes/busybox-static.rhai";
/// Recipe's detail line for a pinned file taken from the offline cache.
const FROM_CACHE: &str = " from the offline cache";

/// One file of the release's source store that this scenario needs.
struct Stored {
    name: String,
    sha256: String,
    size: u64,
    mirror_url: String,
    parts: u64,
    planned: bool,
    store: PathBuf,
}

impl Stored {
    fn of(entry: &Value, repo: &Path) -> Result<Self> {
        let text = |key: &str| -> Result<String> {
            entry
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("a sources.json entry has no string `{key}`: {entry}"))
        };
        let number = |key: &str| -> Result<u64> {
            entry
                .get(key)
                .and_then(Value::as_u64)
                .with_context(|| format!("a sources.json entry has no number `{key}`: {entry}"))
        };
        Ok(Self {
            name: format!("{} {}", text("name")?, text("version")?),
            sha256: text("sha256")?,
            size: number("size")?,
            mirror_url: text("mirror_url")?,
            parts: number("parts")?,
            planned: text("state")? == "planned",
            store: repo.join(text("store")?),
        })
    }

    /// The URLs the file is stored at: one, or one per part of a split file.
    fn urls(&self) -> Vec<String> {
        if self.parts == 0 {
            vec![self.mirror_url.clone()]
        } else {
            (1..=self.parts)
                .map(|part| format!("{}.part-{part:02}", self.mirror_url))
                .collect()
        }
    }

    /// Fetch the file into `dest`, from the mirror, or from the store when
    /// the release only planned it and the mirror does not have it yet.
    /// True when it came from the store.
    fn fetch(&self, dest: &Path) -> Result<bool> {
        let mut from_store = false;
        let mut joined = Vec::new();
        for url in self.urls() {
            let part = dest.with_extension("part");
            let output = Command::new("curl")
                .args(["-sSL", "--retry", "3", "-o"])
                .arg(&part)
                .args(["-w", "%{http_code}"])
                .arg(&url)
                .output()
                .context("running curl (the builder's host tools include it)")?;
            let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if code == "404" && self.planned {
                from_store = true;
                break;
            }
            if !output.status.success() || code != "200" {
                bail!(
                    "downloading {} ({}) from {url} failed: HTTP {code}, {}. Way forward: publish the release's sources \
                     (cargo xtask release sources <distro>), or check the network",
                    self.name,
                    self.sha256,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            joined.extend(fs::read(&part).with_context(|| format!("reading {}", part.display()))?);
            fs::remove_file(&part)?;
        }
        if from_store {
            ensure!(
                self.store.is_file(),
                "{} ({}) is planned for {} and not published there yet, and the store has no {}. \
                 Way forward: collect the sources again (cargo xtask release sources <distro> --plan, then a build), \
                 or publish them (cargo xtask release sources <distro>)",
                self.name,
                self.sha256,
                self.mirror_url,
                self.store.display()
            );
            fs::copy(&self.store, dest)
                .with_context(|| format!("copying {} to {}", self.store.display(), dest.display()))?;
        } else {
            fs::write(dest, joined).with_context(|| format!("writing {}", dest.display()))?;
        }
        let size = fs::metadata(dest)?.len();
        let sha256 = sha256_file(dest)?;
        ensure!(
            size == self.size && sha256 == self.sha256,
            "{} from {} is {size} bytes with SHA-256 {sha256}; sources.json pins {} bytes and {}",
            self.name,
            if from_store { self.store.display().to_string() } else { self.mirror_url.clone() },
            self.size,
            self.sha256
        );
        Ok(from_store)
    }
}

/// Build busybox-static from the scripts under `tree` in the new work folder
/// `run_dir/<name>`, copy the binary to `run_dir/<name>.busybox`, remove the
/// work folder, and return the binary's SHA-256.
fn build(h: &Harness, tree: &Path, run_dir: &Path, name: &str, cache: Option<&Path>) -> Result<(String, PathBuf)> {
    let repo = &h.variant.repo_root;
    let work = run_dir.join(name);
    if work.exists() {
        fs::remove_dir_all(&work).with_context(|| format!("removing {}", work.display()))?;
    }
    let log = run_dir.join(format!("{name}.log"));
    let kept = run_dir.join(format!("{name}.busybox"));
    if kept.exists() {
        fs::remove_file(&kept).with_context(|| format!("removing {}", kept.display()))?;
    }
    let builder = std::env::var_os("RECIPE_TEST_BUILDER")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("distro-builder")))
        })
        .context("locating distro-builder: set RECIPE_TEST_BUILDER")?;
    ensure!(
        builder.is_file(),
        "distro-builder is missing at {}; build it or set RECIPE_TEST_BUILDER",
        builder.display()
    );
    let mut command = if unsafe { libc::geteuid() } == 0 {
        Command::new(&builder)
    } else {
        let mut command = Command::new("sudo");
        command.args(["-n", "env"]);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let user_dir = |var: &str, default: &str| -> std::ffi::OsString {
            std::env::var_os(var)
                .or_else(|| home.as_ref().map(|home| home.join(default).into_os_string()))
                .unwrap_or_default()
        };
        let mut set = |name: &str, value: &std::ffi::OsStr| {
            let mut pair = std::ffi::OsString::from(format!("{name}="));
            pair.push(value);
            command.arg(pair);
        };
        set("PATH", &std::env::var_os("PATH").unwrap_or_default());
        set("CARGO_HOME", &user_dir("CARGO_HOME", ".cargo"));
        set("RUSTUP_HOME", &user_dir("RUSTUP_HOME", ".rustup"));
        set("CARGO_NET_OFFLINE", "true".as_ref());
        set(
            "CARGO_TARGET_DIR",
            repo.join(".artifacts/work/iso-runtime-fixes/cargo-host").as_os_str(),
        );
        for name in [
            "RUSTUP_TOOLCHAIN",
            "RECIPE_IMAGE",
            "RECIPE_IMAGE_LAYOUT",
            "RECIPE_MINIMAL_IMAGE",
            "RECIPE_MINIMAL_IMAGE_LAYOUT",
            "RECIPE_BIN",
            "RECIPE_OUTPUT_TIMEOUT_SECS",
            "RECIPE_GINUX_STATE_ROOT",
            "RECIPE_GINUX_RUN_ROOT",
        ] {
            if let Some(value) = std::env::var_os(name) {
                set(name, &value);
            }
        }
        command.arg(&builder);
        command
    };
    command
        .arg("--repo-root")
        .arg(repo)
        .args(["busybox", "build"])
        .arg(tree)
        .arg(&work)
        .arg(&kept);
    if let Some(cache) = cache {
        command.arg("--cache").arg(cache);
    }
    command.arg("--log").arg(&log);
    let output = command
        .output()
        .with_context(|| format!("starting distro-builder {} through sudo -n", builder.display()))?;
    if !output.status.success() {
        bail!(
            "building busybox-static from {} (its log: {}) failed with {}. It printed:\n{}{}",
            tree.display(),
            log.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
    }
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    ensure!(
        kept.is_file(),
        "distro-builder built busybox-static but wrote no {}",
        kept.display()
    );
    if let Err(err) = fs::remove_dir_all(&work) {
        eprintln!("  note: could not remove the work folder {}: {err}", work.display());
    }
    Ok((sha256_file(&kept)?, log))
}

/// The folder under `dir` that holds `RECIPE`: `dir` itself, or its one top folder.
fn build_tree(dir: &Path) -> Result<PathBuf> {
    if dir.join(RECIPE).is_file() {
        return Ok(dir.to_path_buf());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.join(RECIPE).is_file() {
            return Ok(path);
        }
    }
    bail!("the release's build tar, unpacked in {}, has no {RECIPE}", dir.display())
}

/// The file names of the recipe's `SOURCES` URLs (the last part of each `url:`).
fn source_files(recipe: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(recipe).with_context(|| format!("reading {}", recipe.display()))?;
    let files: Vec<String> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("url: \""))
        .filter_map(|rest| rest.split('"').next())
        .filter_map(|url| url.rsplit('/').next())
        .map(str::to_owned)
        .collect();
    ensure!(!files.is_empty(), "{} declares no SOURCES url", recipe.display());
    Ok(files)
}

pub(super) fn run(h: &Harness, iso: &Path, run_dir: &Path) -> Result<String> {
    let repo = h.variant.repo_root.clone();

    // 1. From the checkout, in a clean work folder.
    let (first, _) = build(h, &repo, run_dir, "work-1", None)?;

    // 2. The release's source files for busybox.
    let release_dir = iso.parent().context("the release ISO has no folder")?;
    let sources_path = release_dir.join("sources.json");
    let sources: Value = serde_json::from_slice(
        &fs::read(&sources_path).with_context(|| {
            format!("reading {}: the release build writes it beside the ISO; rebuild the release", sources_path.display())
        })?,
    )
    .with_context(|| format!("parsing {}", sources_path.display()))?;
    if sources.get("skipped").and_then(Value::as_bool) == Some(true) {
        bail!(
            "{} says this release was built with --no-sources, so it has no source store to build from. \
             Way forward: build the release without --no-sources",
            sources_path.display()
        );
    }
    let entries = sources
        .get("entries")
        .and_then(Value::as_array)
        .with_context(|| format!("{} has no entries list", sources_path.display()))?;
    let world = |name: &str| -> Result<Vec<Stored>> {
        entries
            .iter()
            .filter(|entry| entry.get("world").and_then(Value::as_str) == Some(name))
            .map(|entry| Stored::of(entry, &repo))
            .collect()
    };
    let tarballs = world("busybox")?;
    let build_tars = world("build")?;
    ensure!(
        !tarballs.is_empty(),
        "{} lists no `busybox` entry (the busybox and musl tarballs of the initramfs-busybox group)",
        sources_path.display()
    );
    ensure!(
        build_tars.len() == 1,
        "{} lists {} `build` entries; a release has one levitate-build-<commit12>.tar",
        sources_path.display(),
        build_tars.len()
    );

    let bundle = run_dir.join("bundle");
    if bundle.exists() {
        fs::remove_dir_all(&bundle)?;
    }
    let cache = bundle.join("cache");
    let cache_files = cache.join("sha256");
    let unpacked = bundle.join("tree");
    fs::create_dir_all(&cache_files)?;
    fs::create_dir_all(&unpacked)?;
    let mut from_store = Vec::new();
    for tarball in &tarballs {
        if tarball.fetch(&cache_files.join(&tarball.sha256))? {
            from_store.push(tarball.name.clone());
        }
    }
    let build_tar = &build_tars[0];
    let tar_file = bundle.join("build.tar");
    if build_tar.fetch(&tar_file)? {
        from_store.push(build_tar.name.clone());
    }
    // Recipe runs read the offline cache as an identity of their own.
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&bundle, &cache, &cache_files] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
        for entry in fs::read_dir(&cache_files)? {
            fs::set_permissions(entry?.path(), fs::Permissions::from_mode(0o644))?;
        }
    }

    // 3. Build from the unpacked build tar, with the tarballs as the only cache.
    let status = Command::new("tar")
        .arg("-xf")
        .arg(&tar_file)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .context("running tar")?;
    ensure!(status.success(), "unpacking {} into {} failed", tar_file.display(), unpacked.display());
    let tree = build_tree(&unpacked)?;
    let (from_bundle, log) = build(h, &tree, run_dir, "work-bundle", Some(&cache))?;
    let log_text = fs::read_to_string(&log).with_context(|| format!("reading {}", log.display()))?;
    let mut not_cached = Vec::new();
    for file in source_files(&tree.join(RECIPE))? {
        let line = format!("{file}{FROM_CACHE}");
        if !log_text.lines().any(|l| l.contains(&line)) {
            not_cached.push(file);
        }
    }
    ensure!(
        not_cached.is_empty(),
        "the build from the release's sources did not take {} from the offline cache that held only the release's busybox \
         tarballs (no `<file>{FROM_CACHE}` line in {}): the release's source store lacks a file the recipe at its commit pins",
        not_cached.join(", "),
        log.display()
    );
    if from_bundle != first {
        // A second build from the checkout tells the two causes apart.
        let (second, _) = build(h, &repo, run_dir, "work-2", None)?;
        ensure!(
            first == second,
            "busybox-static is not reproducible: two builds from this checkout in clean work folders gave {first} and {second} \
             (work-1.busybox and work-2.busybox in {}). Way forward: compare them (diffoscope), and fix what busybox-static.rhai \
             leaves to the build's time, path or environment",
            run_dir.display()
        );
        bail!(
            "the build from the release's sources alone gave {from_bundle}, the checkout's two builds {first} \
             (work-bundle.busybox and work-1.busybox in {}). If busybox-static.rhai or busybox/ changed since the release's commit, \
             that is expected: run this against a release built from this checkout. Otherwise the source store does not reproduce \
             the release's busybox",
            run_dir.display()
        );
    }

    let stored = if from_store.is_empty() {
        "every file from its mirror URL".to_string()
    } else {
        format!("from the store, not yet published: {}", from_store.join(", "))
    };
    Ok(format!(
        "busybox-static built twice in clean work folders with SHA-256 {first}: once from this checkout, and once from \
         the release's {} source files and build tar alone ({stored}), with Recipe taking each pinned source from the offline cache",
        tarballs.len()
    ))
}
