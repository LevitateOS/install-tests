//! Preflight: before a VM boots a release ISO, check the release against the
//! variant's contract, the same way for every variant. Every artifact the
//! contract declares for the product must be in the release's run directory
//! (the ISO the run manifest names, the rootfs and overlay images, the live
//! initramfs, the installed system's initramfs, and for a live-session product its overlay and rootfs trees), and
//! the contract's runtime checks must pass
//! (`distro_contract::validate_build_runtime`, `validate_live_runtime`).
//!
//! A test-release ISO must have been built from the same parts as a release
//! ISO: the newest successful release run whose rootfs image, live overlay
//! image and release set have the same SHA-256 ([`paired_release`]). That
//! run also serves the update release (`release.json`, the parts), which only
//! the release product writes.
//!
//! It reads files only: the builder verifies the kernel recipe's output and
//! each producer its own artifacts when it builds them.

use anyhow::{Context, Result, bail};
use distro_builder::kernel::{KERNEL_IMAGE_PATH, KERNEL_MODULES_DIR, KERNEL_RELEASE_PATH};
use distro_contract::runs;
use distro_contract::{
    BuildRuntimeArtifacts, LiveRuntimeArtifacts, ProductId, Variant, Violation,
    validate_build_runtime, validate_live_runtime,
};
use std::path::Path;

/// Check `product`'s release ISO at `iso` and the artifacts beside it; fails
/// listing every violation. Returns what was checked.
pub fn require_preflight(iso: &Path, product: ProductId, variant: &Variant) -> Result<String> {
    let run_dir = iso
        .parent()
        .with_context(|| format!("'{}' has no parent directory", iso.display()))?;
    let manifest = runs::read(run_dir).map_err(anyhow::Error::msg)?;
    let mut violations = Vec::new();
    if manifest.product() != Some(product) {
        violations.push(Violation::new(
            run_dir.display().to_string(),
            format!("the run built '{}', not {product}", manifest.target_name),
        ));
    }
    if manifest.iso_path.as_deref() != Some(iso) || !iso.is_file() {
        violations.push(Violation::new(
            iso.display().to_string(),
            "the run manifest's ISO is missing",
        ));
    }

    let artifacts = &variant.contract.artifacts;
    let build = distro_builder::product::build(product);
    let kernel = runs::kernel_dir(&variant.repo_root, variant.kernel_variant_id());
    let mut checked = vec!["run manifest", "ISO", "build runtime"];
    if run_dir.join(distro_contract::release::MANIFEST).is_file() {
        // A selected historical release owns its kernel and module tree. Do not
        // substitute today's kernel build directory for those exact artifacts.
        let raw = std::fs::read(run_dir.join(distro_contract::release::MANIFEST))?;
        let release = distro_contract::release::ReleaseManifest::parse(&raw)?;
        let prepared = distro_builder::PreparedProduct::read(run_dir)?.rootfs_source(run_dir);
        if release.identity.distro != variant.contract.identity.os_id
            || release.identity.init != variant.contract.profile.init
            || release.identity.libc != variant.contract.profile.libc
        {
            violations.push(Violation::new(
                distro_contract::release::MANIFEST,
                "selected release does not match distro/product/profile",
            ));
        }
        for artifact in release.artifacts.all() {
            use sha2::{Digest, Sha256};
            let path = run_dir.join(&artifact.path);
            let valid = (|| -> Result<bool> {
                let mut file = std::fs::File::open(&path)?;
                let mut hash = Sha256::new();
                let n = std::io::copy(&mut file, &mut hash)?;
                Ok(n == artifact.size && format!("{:x}", hash.finalize()) == artifact.sha256)
            })();
            if !matches!(valid, Ok(true)) {
                violations.push(Violation::new(
                    path.display().to_string(),
                    "artifact differs from selected canonical release",
                ));
            }
        }
        let modules = prepared
            .join("usr/lib/modules")
            .join(&release.kernel.release);
        if recinit::installed::modules_digest(&modules).ok().as_deref()
            != Some(release.kernel.modules_sha256.as_str())
        {
            violations.push(Violation::new(
                modules.display().to_string(),
                "selected release module tree does not match its bound kernel",
            ));
        }
        for path in [
            run_dir.join(&artifacts.initramfs_live),
            run_dir.join(&artifacts.overlay),
        ] {
            if !path.is_file() {
                violations.push(Violation::new(
                    path.display().to_string(),
                    "selected live boot artifact is missing",
                ));
            }
        }
        // Every product's rootfs is the base system; the release medium's
        // overlay carries the default software set, a test medium's none.
        let overlay = distro_builder::PreparedProduct::read(run_dir)?.overlay(run_dir);
        let list = overlay.join(install_tools::DEFAULT_SET_DIR.trim_start_matches('/')).join("list");
        if list.is_file() != (product.flavour() == distro_contract::profile::Flavour::Desktop) {
            violations.push(Violation::new(
                list.display().to_string(),
                "the overlay's default software set differs from the selected product",
            ));
        }
        checked.push("canonical release payload hashes and bound kernel/modules");
    } else {
        violations.extend(validate_build_runtime(
            variant,
            &BuildRuntimeArtifacts {
                rootfs_image: run_dir.join(&artifacts.rootfs),
                initramfs_live: run_dir.join(&artifacts.initramfs_live),
                overlay_image: run_dir.join(&artifacts.overlay),
                kernel_release: kernel.join(KERNEL_RELEASE_PATH),
                kernel_image: kernel.join(KERNEL_IMAGE_PATH),
                kernel_modules: kernel.join(KERNEL_MODULES_DIR),
            },
        ));
    }
    checked.push("installed initramfs");
    if !run_dir.join(&artifacts.initramfs_installed).is_file() {
        violations.push(Violation::new(
            run_dir
                .join(&artifacts.initramfs_installed)
                .display()
                .to_string(),
            "the installed system's initramfs is missing",
        ));
    }
    if build.live_session {
        checked.push("live runtime");
        violations.extend(validate_live_runtime(
            &variant.contract,
            &LiveRuntimeArtifacts {
                rootfs_image: run_dir.join(&artifacts.rootfs),
                initramfs_live: run_dir.join(&artifacts.initramfs_live),
                overlay_image: run_dir.join(&artifacts.overlay),
                live_overlay_dir: run_dir.join(build.overlay_dir),
                rootfs_source_dir: distro_builder::PreparedProduct::read(run_dir)?
                    .rootfs_source(run_dir),
                test_hooks_dir: (product != ProductId::Release)
                    .then(|| run_dir.join("test-hooks")),
            },
        ));
    }

    let mut parts_dir = run_dir.to_path_buf();
    if product == ProductId::TestRelease {
        checked.push("same rootfs, overlay and release set as a release build");
        match paired_release(run_dir, variant) {
            Ok(release) => parts_dir = release,
            Err(err) => violations.push(Violation::new(run_dir.display().to_string(), format!("{err:#}"))),
        }
    }
    if product.flavour() == distro_contract::profile::Flavour::Desktop {
        checked.push("release.json and the category parts");
        check_parts(&parts_dir, variant, &mut violations);
    }

    if !violations.is_empty() {
        let list: Vec<String> = violations.iter().map(|v| format!("  - {v}")).collect();
        bail!(
            "preflight: the {product} release of {} in '{}' breaks its contract ({} violations); rebuild the {product} release:\n{}",
            variant.id,
            run_dir.display(),
            violations.len(),
            list.join("\n")
        );
    }
    eprintln!(
        "  preflight: {product} release {} matches the contract",
        manifest.run_id
    );
    Ok(format!(
        "the {product} release {} passes preflight ({})",
        manifest.run_id,
        checked.join(", ")
    ))
}

/// The release medium carries no package cache: the installer fetches it as category parts,
/// which the scenario serves from this run directory. `release.json` must list one part
/// per `[[desktop.categories]]` entry of the variant, and each `parts-<category>.tar.zst`
/// must be next to it.
fn check_parts(run_dir: &Path, variant: &Variant, violations: &mut Vec<Violation>) {
    let rebuild = format!(
        "rebuild the release (`cargo xtask build release {}`): it writes release.json with one entry per category of \
         [[desktop.categories]] and one parts-<category>.tar.zst per category beside the ISO",
        variant.id
    );
    let path = run_dir.join("release.json");
    let manifest: Option<serde_json::Value> = std::fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok());
    let Some(manifest) = manifest else {
        violations.push(Violation::new(
            path.display().to_string(),
            format!("the release's update manifest is missing or not JSON; {rebuild}"),
        ));
        return;
    };
    let listed: Vec<&str> = manifest["parts"]
        .as_array()
        .map(|parts| parts.iter().filter_map(|p| p["category"].as_str()).collect())
        .unwrap_or_default();
    for category in &variant.contract.desktop.categories {
        if !listed.contains(&category.name.as_str()) {
            violations.push(Violation::new(
                path.display().to_string(),
                format!("release.json lists no part for the category '{}'; {rebuild}", category.name),
            ));
        }
        let file = run_dir.join(format!("parts-{}.tar.zst", category.name));
        if !file.is_file() {
            violations.push(Violation::new(
                file.display().to_string(),
                format!("the category '{}' has no part file; {rebuild}", category.name),
            ));
        }
    }
}

/// The payloads a test-release must share with its release, by their run
/// directory names: the rootfs image, the live overlay image, the release set.
fn shared_payloads(variant: &Variant) -> [String; 3] {
    let artifacts = &variant.contract.artifacts;
    [
        artifacts.rootfs.clone(),
        artifacts.overlay.clone(),
        distro_contract::release::MANIFEST.to_string(),
    ]
}

/// Whether `a` and `b` hold the same bytes: the same file (the parts are
/// hard-linked into each run), else the same SHA-256.
fn same_file(a: &Path, b: &Path) -> Result<bool> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let (ma, mb) = (std::fs::metadata(a)?, std::fs::metadata(b)?);
    if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
        return Ok(true);
    }
    if ma.len() != mb.len() {
        return Ok(false);
    }
    let digest = |path: &Path| -> Result<Vec<u8>> {
        let mut hash = Sha256::new();
        std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
        Ok(hash.finalize().to_vec())
    };
    Ok(digest(a)? == digest(b)?)
}

/// The release run a test-release run in `run_dir` was built with: the newest
/// successful release run whose rootfs image, overlay image and release set
/// equal the test-release's. So the tested medium differs from the shipped
/// one only in the live initramfs and the UKIs that embed it.
pub fn paired_release(run_dir: &Path, variant: &Variant) -> Result<std::path::PathBuf> {
    let payloads = shared_payloads(variant);
    for name in &payloads {
        if !run_dir.join(name).is_file() {
            bail!("the test-release run has no {name}");
        }
    }
    let releases = runs::release_dir(&variant.repo_root, &variant.id, ProductId::Release);
    for run in runs::list(&releases)? {
        if !matches!(&run.manifest, Ok(m) if m.status == runs::RunStatus::Success) {
            continue;
        }
        let mut same = true;
        for name in &payloads {
            let theirs = run.dir.join(name);
            if !theirs.is_file() || !same_file(&run_dir.join(name), &theirs)? {
                same = false;
                break;
            }
        }
        if same {
            return Ok(run.dir);
        }
    }
    bail!(
        "no successful release run of {} has the same {} as this test-release, so it does not test what ships; \
         build both from the same parts with `cargo xtask build release {}` (it builds release, then test-release)",
        variant.id,
        payloads.join(", "),
        variant.id
    )
}

/// The folder whose update release (`release.json`, `parts-*.tar.zst`) the
/// install scenarios serve for the ISO at `iso`: its own run directory, or
/// for a test-release the paired release run's ([`paired_release`]).
pub fn update_release_dir(iso: &Path, variant: &Variant) -> Result<std::path::PathBuf> {
    let run_dir = iso
        .parent()
        .with_context(|| format!("'{}' has no parent directory", iso.display()))?;
    let manifest = runs::read(run_dir).map_err(anyhow::Error::msg)?;
    if manifest.product() == Some(ProductId::TestRelease) {
        paired_release(run_dir, variant)
    } else {
        Ok(run_dir.to_path_buf())
    }
}
