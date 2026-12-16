//! release-1.0-cache-workaround (docs/production-readiness-designs/05-durable-pinned-inputs.md,
//! "Installed 1.0 systems" and Verification 4): the documented workaround for a
//! system group whose 1.0 pins upstream has dropped, on an install of the
//! published 1.0.
//!
//! The input is an install run made from the published 1.0 release medium:
//!
//! ```sh
//! cargo xtask test install acorn --flavour desktop --mode ab --release-run <the 1.0 release run>
//! cargo xtask test release-1.0-cache-workaround acorn --flavour desktop --mode ab --install-run <that install run>
//! ```
//!
//! Before it boots anything, the scenario checks that the install run's
//! release medium is the published 1.0: its `release.json` is serial 1 of
//! this OS and its `release.json.sig` verifies against a committed production
//! key (`distro/keys/release/*.pub`). Only `cargo xtask release publish` signs
//! with that key.
//!
//! On the booted 1.0 system (root on the serial console; it reaches the
//! internet, so the commands run against the real published release and the
//! real upstream):
//!
//! 1. Fail-before: `recipe --system remove printing && recipe --system install
//!    printing` fails, and Recipe names a 404.
//! 2. The workaround, as the note documents it: `recupdate fetch-parts --list`
//!    names the category that holds printing (`[[desktop.categories]]` of the
//!    variant: `system`), `fetch-parts --categories <it>` unpacks that part into
//!    `/var/cache/recipe-parts`, and `RECIPE_CACHE_DIR=/var/cache/recipe-parts
//!    recipe --system install printing` succeeds.
//! 3. Every unpacked file is readable by all and every folder readable and
//!    searchable by all (Recipe's unprivileged worker reads them); the space
//!    the category took is printed.
//! 4. `rm -rf /var/cache/recipe-parts` leaves no folder. The scenario also
//!    reports whether recupdate's record of the unpacked part stays behind.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::Variant;
use distro_contract::runs;
use std::fs;
use std::path::{Path, PathBuf};

use super::guest_shell::{json, ok, run as run_code};
use super::{Harness, InstallRun, ScenarioId, installed_login};
use crate::budget::Budget;

/// The folder the documented commands unpack the part into.
pub(super) const PARTS_CACHE: &str = "/var/cache/recipe-parts";
/// The group the documented commands install.
pub(super) const GROUP: &str = "printing";
/// Where recupdate keeps a record of each part it unpacked, per serial.
const RECUPDATE_PARTS_RECORDS: &str = "/var/cache/recupdate/parts";
/// The committed production release keys, relative to the checkout.
const PRODUCTION_KEYS: &str = "distro/keys/release";

/// The release run directory of `install`'s medium, after checking that it is
/// the published 1.0 of this OS: `release.json` serial 1, signed with a
/// committed production key.
pub(super) fn require_published_1_0(variant: &Variant, install: &InstallRun) -> Result<PathBuf> {
    let install_dir = install
        .disk_path
        .parent()
        .context("the install run's disk has no folder")?;
    let way_forward = format!(
        "Install the published 1.0 first: cargo xtask test install {id} --flavour desktop --mode ab --release-run <the release run of the published 1.0>, \
         then pass that install run with --install-run.",
        id = variant.id
    );
    let manifest = runs::read(install_dir).map_err(anyhow::Error::msg)?;
    let Some(release_dir) = manifest.release_input else {
        bail!(
            "the install run {} records no release medium, so nothing says it is the published 1.0. {way_forward}",
            install_dir.display()
        );
    };
    let manifest_path = release_dir.join("release.json");
    let sig_path = release_dir.join("release.json.sig");
    let bytes = fs::read(&manifest_path).with_context(|| {
        format!(
            "reading {}, the release record of the medium the install run {} was installed from. {way_forward}",
            manifest_path.display(),
            install_dir.display()
        )
    })?;
    let record: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not JSON", manifest_path.display()))?;
    let os_id = &variant.contract.identity.os_id;
    ensure!(
        record["os"].as_str() == Some(os_id.as_str()) && record["serial"].as_u64() == Some(1),
        "the install run {} was installed from {} serial {} ({}); this scenario needs {os_id} serial 1, the published 1.0. {way_forward}",
        install_dir.display(),
        record["os"],
        record["serial"],
        release_dir.display()
    );
    let signature = fs::read_to_string(&sig_path).with_context(|| {
        format!(
            "reading {}: a published release carries the signature `cargo xtask release publish` wrote; an unpublished build has none. {way_forward}",
            sig_path.display()
        )
    })?;
    let signature: [u8; 64] = STANDARD
        .decode(signature.trim())
        .ok()
        .and_then(|raw| raw.try_into().ok())
        .with_context(|| format!("{} is not a base64 Ed25519 signature", sig_path.display()))?;
    let signature = ed25519_dalek::Signature::from_bytes(&signature);
    let keys_dir = variant.repo_root.join(PRODUCTION_KEYS);
    let mut tried = Vec::new();
    for entry in fs::read_dir(&keys_dir).with_context(|| format!("reading {}", keys_dir.display()))? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "pub") {
            continue;
        }
        let key: Option<[u8; 32]> = fs::read_to_string(&path)
            .ok()
            .and_then(|text| STANDARD.decode(text.trim()).ok())
            .and_then(|raw| raw.try_into().ok());
        let verified = key
            .and_then(|key| ed25519_dalek::VerifyingKey::from_bytes(&key).ok())
            .is_some_and(|key| key.verify_strict(&bytes, &signature).is_ok());
        if verified {
            return Ok(release_dir);
        }
        tried.push(path.display().to_string());
    }
    bail!(
        "{} does not verify against any production key ({}): the medium the install run {} came from is not the published 1.0. {way_forward}",
        sig_path.display(),
        if tried.is_empty() { format!("none in {}", keys_dir.display()) } else { tried.join(", ") },
        install_dir.display()
    )
}

/// The category of the release parts whose recipes include `GROUP`
/// (`[[desktop.categories]]` of the variant).
pub(super) fn group_category(variant: &Variant) -> Result<String> {
    variant
        .contract
        .desktop
        .categories
        .iter()
        .find(|category| category.recipes.iter().any(|r| r == GROUP))
        .map(|category| category.name.clone())
        .with_context(|| {
            format!(
                "no [[desktop.categories]] of distro/variants/{}/distro.toml lists {GROUP}, so no release part holds its packages",
                variant.id
            )
        })
}

/// The release this booted system runs, from its `/usr/lib/levitate/release.json`.
pub(super) fn booted_serial(console: &mut crate::qemu::Console) -> Result<u64> {
    // The JSON file ends without a newline; `echo` keeps the closing line from
    // sharing the serial console's done-marker line.
    let command = format!("cat {} && echo", crate::channel::MEDIUM_RELEASE_RECORD);
    let record = json(&command, &ok(console, &command, Budget::Command)?)?;
    record["serial"]
        .as_u64()
        .with_context(|| format!("ran `{command}`; the record has no serial: {record}"))
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    require_published_1_0(variant, install)?;
    let category = group_category(variant)?;
    let mut vm = installed_login(h, install, ScenarioId::Release10CacheWorkaround, run_dir)?;
    let console = vm.console()?;
    let serial = booted_serial(console)?;
    ensure!(
        serial == 1,
        "the booted system runs serial {serial}, not the published 1.0 (serial 1) its install run came from"
    );

    // 1. Fail-before: the 1.0 Recipe has no mirror, and printing's 1.0 pins include a dead one.
    let command = format!("recipe --system remove {GROUP} 2>&1 && recipe --system install {GROUP} 2>&1");
    let (code, output) = run_code(console, &command, Budget::Stage)?;
    if code == 0 || !output.contains("404") {
        bail!(
            "fail-before: ran `{command}` on the published 1.0. Expected: a failure that names a 404 (a pin upstream dropped). \
             Got: exit {code}. It printed:\n{output}\n\
             If it installed, every 1.0 pin of {GROUP} still answers upstream and this run cannot show the workaround; \
             if it failed otherwise, the output says why."
        );
    }

    // 2. The documented commands.
    let list = "recupdate fetch-parts --list";
    let parts = json(list, &ok(console, list, Budget::Stage)?)?;
    let size = parts["parts"]
        .as_array()
        .and_then(|parts| parts.iter().find(|p| p["category"].as_str() == Some(category.as_str())))
        .and_then(|p| p["size"].as_u64())
        .with_context(|| {
            format!("ran `{list}`; it lists no part of the category {category}, which holds {GROUP}: {parts}")
        })?;
    ok(
        console,
        &format!(
            "RECUPDATE_RECIPE_CACHE_DIR={PARTS_CACHE} recupdate fetch-parts --categories {category} 2>&1"
        ),
        Budget::Stage,
    )?;
    let files = ok(console, &format!("find {PARTS_CACHE} -type f | wc -l"), Budget::Command)?;
    if files.trim() == "0" {
        let records = run_code(console, &format!("ls -l {RECUPDATE_PARTS_RECORDS}/{serial}/ 2>&1"), Budget::Command)?.1;
        bail!(
            "recupdate fetch-parts --categories {category} unpacked no file into {PARTS_CACHE}. \
             It skips a part whose record says it is unpacked already; the records are:\n{records}\n\
             Way forward: remove {RECUPDATE_PARTS_RECORDS}/{serial}/parts-{category}.done and run it again."
        );
    }
    // 3. Readable by Recipe's unprivileged worker; the space taken.
    let unreadable = ok(
        console,
        &format!(
            "find {PARTS_CACHE} \\( -type f ! -perm -0444 \\) -o \\( -type d ! -perm -0555 \\) | head -n 20"
        ),
        Budget::Command,
    )?;
    ensure!(
        unreadable.is_empty(),
        "these unpacked files or folders are not readable by all, so Recipe's unprivileged worker cannot read them:\n{unreadable}\n\
         Way forward: the note adds `chmod -R a+rX {PARTS_CACHE}` before the install, and the builder writes the parts with modes 0644 and 0755"
    );
    let used = ok(
        console,
        &format!(
            "if du -sb {PARTS_CACHE} >/dev/null 2>&1; then du -sb {PARTS_CACHE} | awk '{{print $1\" bytes\"}}'; else du -sk {PARTS_CACHE} | awk '{{print $1\" KiB\"}}'; fi"
        ),
        Budget::Command,
    )?;
    eprintln!("    -> the {category} part ({size} bytes to download) takes {used} unpacked in {PARTS_CACHE}");
    ok(
        console,
        &format!("RECIPE_CACHE_DIR={PARTS_CACHE} recipe --system install {GROUP} 2>&1"),
        Budget::Stage,
    )?;
    // 4. Nothing stays behind.
    ok(console, &format!("rm -rf {PARTS_CACHE} && test ! -e {PARTS_CACHE}"), Budget::Command)
        .with_context(|| format!("{PARTS_CACHE} is still there after rm -rf"))?;
    let record = format!("{RECUPDATE_PARTS_RECORDS}/{serial}/parts-{category}.done");
    let (left, _) = run_code(console, &format!("test -e {record}"), Budget::Command)?;
    let record_note = if left == 0 {
        format!("; recupdate's record {record} stays, so running the workaround again skips the part until that file is removed")
    } else {
        String::new()
    };
    vm.shutdown_from_guest("poweroff")?;
    Ok(format!(
        "on the published 1.0, reinstalling {GROUP} failed on a 404; fetch-parts --categories {category} ({size} bytes downloaded, {used} unpacked, all readable by all) let it install, and {PARTS_CACHE} was gone after rm -rf{record_note}"
    ))
}
