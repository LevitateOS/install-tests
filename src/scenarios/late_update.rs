//! late-update-from-1.0 (docs/production-readiness-designs/05-durable-pinned-inputs.md,
//! "Installed 1.0 systems", Verification 4b and D13): a 1.0 A/B system that
//! updates after upstream dropped a file the new release pins.
//!
//! Inputs: an A/B install of the published 1.0 (the install run
//! release-1.0-cache-workaround takes, checked the same way) and the newest
//! local release build, the release it updates to (its serial must be above 1):
//!
//! ```sh
//! cargo xtask test late-update-from-1.0 acorn --flavour desktop --mode ab --install-run <the 1.0 install run>
//! ```
//!
//! The served release. In a folder of the run, the scenario makes the release
//! changed in one way: printing's recipe (`printing.rhai`, one comment line
//! more) and the first pin of the OS's section of `printing.pins`, whose URL
//! gets the suffix `.levitate-missing`, a path upstream answers 404 for; the
//! digest stays, so the release's own parts still hold the file. The change
//! goes into both copies of the release recipes: `recipes.tar.zst` and
//! `usr/lib/recipe/release-recipes/` in `base.tar.zst` (the copy
//! `apply-release` reads). The manifest is filled for a local address, signed
//! with a throwaway key and served from the host as the channel file
//! (`stable.json`) and as `release.json`, with the base, boot, recipes and
//! parts files. The guest trusts only that key (`RECUPDATE_KEYS_DIR`) and reads
//! the channel through `RECUPDATE_CHANNEL_URL`. Nothing else differs from a
//! real update: the 1.0 recab, recupdate and Recipe run it.
//!
//! 1. Fail-before: `recab update` stops at step 3 of 5 (the 1.0 Recipe has no
//!    mirror and printing's pin answers 404). The booted root, its entry, the
//!    boot default and the one-time pick are unchanged.
//! 2. The D13 commands, with the parts taken from the host instead of
//!    GitHub, by the same `curl -fL -o` (or `wget -O`) command the release
//!    notes give (a 1.0 base has no `gh`): the parts go into `/var/cache/recupdate/<serial>`
//!    next to the `release.json` the failed update's fetch wrote;
//!    `fetch-parts --from` that folder unpacks them into
//!    `/var/cache/recipe-parts`; `RECIPE_CACHE_DIR=/var/cache/recipe-parts
//!    recab update` finishes all five steps; the folder is removed.
//!    `fetch-parts --from` accepts only a manifest of the serial the system
//!    records, and a 1.0 system records serial 1, so the command also sets
//!    `RECUPDATE_RELEASE_FILE` to the new `release.json` (1.0's recupdate reads
//!    that variable). The release notes need the same variable.
//! 3. The other root boots once: it records the new serial, and its
//!    `/usr/bin/recipe` is the one in the served `base.tar.zst`.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use recqemu::shell_quote;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::group_mirror_fallback::pins_section;
use super::guest_shell::{host_address, json as parse_json, ok, run as run_code};
use super::release_1_0::{GROUP, PARTS_CACHE, booted_serial, require_published_1_0};
use super::{Harness, InstallRun, ScenarioId, Skipped, overlay_install};
use crate::budget::Budget;
use crate::channel::{MEDIUM_RELEASE_RECORD, Served, answer};
use crate::qemu::session::{self, Vars, VmSpec};
use crate::qemu::{Console, wait_installed_boot};

/// What the rewritten pin URL ends in.
const SUFFIX: &str = ".levitate-missing";
/// The release recipes inside `base.tar.zst`.
const BASE_RECIPES: &str = "usr/lib/recipe/release-recipes";
/// The Recipe program inside `base.tar.zst`.
const BASE_RECIPE_BIN: &str = "usr/bin/recipe";
/// Where the throwaway public key goes in the guest.
const GUEST_KEYS_DIR: &str = "/run/scenario-release-keys";
/// Where `recupdate fetch` keeps a release, one folder per serial.
const RECUPDATE_CACHE: &str = "/var/cache/recupdate";

/// The release the 1.0 system updates to, changed and ready to serve.
struct Prepared {
    serial: u64,
    /// The unsigned manifest of the build.
    manifest: Value,
    /// Served name → file.
    files: Vec<(String, PathBuf)>,
    /// The part names (`parts-<category>`), as the manifest lists them.
    parts: Vec<String>,
    /// SHA-256 of `usr/bin/recipe` in the served base.
    recipe_sha256: String,
    /// The pin whose URL now answers 404: its name and new URL.
    dead_pin: (String, String),
}

/// Run a host program; its standard output, or the facts when it fails.
fn host(program: &str, args: &[&str], stdout: Option<&Path>) -> Result<Vec<u8>> {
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

fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut file, &mut hash)?;
    Ok((format!("{:x}", hash.finalize()), size))
}

/// The recipe changed: one comment line more.
fn change_recipe(text: &str) -> String {
    format!("{text}\n// late-update-from-1.0: the served release changed this recipe.\n")
}

/// The pins with the first pin of `section` pointing at a 404 path; that
/// pin's name and new URL.
fn kill_first_pin(text: &str, section: &str) -> Result<(String, (String, String))> {
    let mut on = false;
    let mut done = None;
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            on = trimmed == section;
        }
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if on && done.is_none() && fields.len() >= 5 && !trimmed.starts_with('#') && fields[4].starts_with("http") {
            let url = format!("{}{SUFFIX}", fields[4]);
            out.push_str(&line.replacen(fields[4], &url, 1));
            done = Some((fields[0].to_owned(), url));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    let done = done.with_context(|| format!("{GROUP}.pins has no pin with a URL in the section {section}"))?;
    Ok((out, done))
}

/// Copy `archive` (a tar.zst) to `dest` with `{prefix}{GROUP}.rhai` and
/// `.pins` changed. With `want_recipe`, also the SHA-256 of `BASE_RECIPE_BIN`.
fn change_archive(
    archive: &Path,
    dest: &Path,
    prefix: &str,
    section: &str,
    want_recipe: bool,
) -> Result<((String, String), Option<String>)> {
    let work = dest.with_extension("work");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    let tar = dest.with_extension("tar");
    let tar_s = tar.display().to_string();
    host("zstd", &["-d", "-q", "-c", &archive.display().to_string()], Some(&tar))?;
    let listing = String::from_utf8(host("tar", &["-tf", &tar_s], None)?)?;
    let entry = |rel: &str| -> Result<String> {
        listing
            .lines()
            .find(|e| e.trim_start_matches("./") == rel)
            .map(str::to_owned)
            .with_context(|| format!("{} holds no {rel}", archive.display()))
    };
    let rhai = entry(&format!("{prefix}{GROUP}.rhai"))?;
    let pins = entry(&format!("{prefix}{GROUP}.pins"))?;
    let recipe_sha = if want_recipe {
        let bin = entry(BASE_RECIPE_BIN)?;
        Some(format!("{:x}", Sha256::digest(host("tar", &["-xOf", &tar_s, &bin], None)?)))
    } else {
        None
    };
    let work_s = work.display().to_string();
    host("tar", &["-xf", &tar_s, "-C", &work_s, &rhai, &pins], None)?;
    let rhai_path = work.join(&rhai);
    let pins_path = work.join(&pins);
    fs::write(&rhai_path, change_recipe(&fs::read_to_string(&rhai_path)?))?;
    let (new_pins, dead) = kill_first_pin(&fs::read_to_string(&pins_path)?, section)?;
    fs::write(&pins_path, new_pins)?;
    host("tar", &["--delete", "-f", &tar_s, &rhai, &pins], None)?;
    host(
        "tar",
        &["-rf", &tar_s, "-C", &work_s, "--owner=0", "--group=0", "--numeric-owner", "--mode=0644", &rhai, &pins],
        None,
    )?;
    host("zstd", &["-q", "-T0", "-f", &tar_s, "-o", &dest.display().to_string()], None)?;
    fs::remove_file(&tar)?;
    fs::remove_dir_all(&work)?;
    Ok((dead, recipe_sha))
}

/// The newest release build, changed as the module says, in `run_dir/served`.
fn prepare(h: &Harness, to_iso: &Path, run_dir: &Path) -> Result<Prepared> {
    let to_dir = to_iso.parent().context("the release ISO has no folder")?;
    let path = to_dir.join("release.json");
    let manifest: Value = serde_json::from_slice(&fs::read(&path).with_context(|| {
        format!("reading {}; `cargo xtask build release {}` writes it next to the ISO", path.display(), h.variant.id)
    })?)
    .with_context(|| format!("{} is not JSON", path.display()))?;
    let serial = manifest["serial"].as_u64().with_context(|| format!("{} has no serial", path.display()))?;
    if serial <= 1 {
        return Err(Skipped(format!(
            "the newest release build ({}) is serial {serial}, not above the published 1.0 (serial 1); raise release_serial in distro/variants/{}/distro.toml and build the release",
            to_dir.display(),
            h.variant.id
        ))
        .into());
    }
    let section = pins_section(h.variant.contract.profile.libc);
    let served = run_dir.join("served");
    fs::create_dir_all(&served)?;
    eprintln!("    -> Change {GROUP} in the release's recipes and base (unpacks and packs the base once)");
    let (dead_recipes, _) = change_archive(
        &to_dir.join("recipes.tar.zst"),
        &served.join("recipes.tar.zst"),
        "",
        section,
        false,
    )?;
    let (dead_base, recipe_sha) = change_archive(
        &to_dir.join("base.tar.zst"),
        &served.join("base.tar.zst"),
        &format!("{BASE_RECIPES}/"),
        section,
        true,
    )?;
    ensure!(
        dead_recipes == dead_base,
        "the release's two copies of {GROUP}.pins differ (recipes.tar.zst: {dead_recipes:?}, base.tar.zst: {dead_base:?}); the release build writes both from the same file"
    );
    let mut files = vec![
        ("base.tar.zst".to_owned(), served.join("base.tar.zst")),
        ("recipes.tar.zst".to_owned(), served.join("recipes.tar.zst")),
        ("boot.tar.zst".to_owned(), to_dir.join("boot.tar.zst")),
    ];
    let mut parts = Vec::new();
    for part in manifest["parts"].as_array().with_context(|| format!("{} lists no parts", path.display()))? {
        let name = part["name"]
            .as_str()
            .filter(|n| n.starts_with("parts-") && !n.contains(['/', '.']))
            .with_context(|| format!("{}: a part has no name of the form parts-<category>", path.display()))?;
        files.push((format!("{name}.tar.zst"), to_dir.join(format!("{name}.tar.zst"))));
        parts.push(name.to_owned());
    }
    for (name, file) in &files {
        ensure!(file.is_file(), "{} is missing; the release build writes {name} next to release.json", file.display());
    }
    Ok(Prepared {
        serial,
        manifest,
        files,
        parts,
        recipe_sha256: recipe_sha.context("no recipe hash from the base")?,
        dead_pin: dead_base,
    })
}

/// The prepared release, filled for a local address, signed and served.
struct Channel {
    base: String,
    public_key: String,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl Channel {
    fn start(release: &Prepared, gateway: &str) -> Result<Self> {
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

    /// The environment that points recupdate (and recab, which hands it on)
    /// at this channel and the throwaway key alone.
    fn env(&self) -> String {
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

/// The install run's disk and UEFI variables, booted more than once.
struct Machine<'a> {
    h: &'a Harness,
    install: &'a InstallRun,
    disk: PathBuf,
    vars: PathBuf,
    run_dir: &'a Path,
    boots: usize,
}

impl Machine<'_> {
    /// Boot to the login prompt and log in as root on the serial console.
    fn boot(&mut self) -> Result<session::Vm> {
        self.boots += 1;
        let log = self.run_dir.join(format!("boot-{:02}.serial.log", self.boots));
        let variant = &self.h.variant;
        let mut vm = session::spawn(VmSpec {
            disk: Some(&self.disk),
            flavour: self.install.flavour,
            vars: Vars::Existing(&self.vars),
            serial_log: Some(&log),
            ..VmSpec::new(variant, ScenarioId::LateUpdateFrom10)
        })?;
        wait_installed_boot(vm.console()?, variant)?;
        crate::qemu::login(vm.console()?, "root", crate::expect::root_password(variant))?;
        Ok(vm)
    }
}

/// `recab --json status`.
fn status(console: &mut Console) -> Result<Value> {
    let command = "recab --json status";
    parse_json(command, &ok(console, command, Budget::Command)?)
}

/// What the failed update must leave as it was: the booted root, the boot
/// default, the one-time pick, and the booted root's release record, Recipe
/// and boot entry.
fn booted_state(console: &mut Console, os_id: &str) -> Result<String> {
    let s = status(console)?;
    let booted = s["booted"].as_str().unwrap_or_default().to_owned();
    let slot = match booted.to_ascii_lowercase().as_str() {
        "a" => recab::Slot::A,
        "b" => recab::Slot::B,
        _ => bail!("recab status names no booted root A or B: {s}"),
    };
    let hashes = ok(
        console,
        &format!(
            "sha256sum {MEDIUM_RELEASE_RECORD} /usr/bin/recipe {esp}/{entries}/{entry}",
            esp = recpart::policy::ESP_MOUNT,
            entries = recab::ENTRIES_DIR,
            entry = recab::entry_name(os_id, slot)
        ),
        Budget::Command,
    )?;
    Ok(format!(
        "booted {booted}, boot default {}, next boot once {}\n{hashes}",
        s["boot_default"], s["next_boot_once"]
    ))
}

pub(super) fn run(h: &Harness, install: &InstallRun, to_iso: &Path, run_dir: &Path) -> Result<String> {
    let variant = &h.variant;
    ensure!(
        install.mode == recpart::InstallMode::Ab,
        "late-update-from-1.0 updates an A/B install with recab update; the selected install run is {}. Pass --mode ab and an A/B install of the published 1.0 with --install-run",
        install.mode
    );
    require_published_1_0(variant, install)?;
    let release = prepare(h, to_iso, run_dir)?;
    let os_id = variant.contract.identity.os_id.clone();
    let (disk, vars) = overlay_install(install, run_dir)?;
    let mut machine = Machine { h, install, disk, vars, run_dir, boots: 0 };

    let mut vm = machine.boot()?;
    let console = vm.console()?;
    ensure!(
        booted_serial(console)? == 1,
        "the booted system is not the published 1.0 (serial 1) its install run came from"
    );
    let gateway = host_address(console)?;
    let channel = Channel::start(&release, &gateway)?;
    ok(
        console,
        &format!(
            "mkdir -p {GUEST_KEYS_DIR} && printf '%s\\n' {} > {GUEST_KEYS_DIR}/scenario.pub",
            shell_quote(&channel.public_key)
        ),
        Budget::Command,
    )?;
    let env = channel.env();

    // 1. Fail-before: step 3 stops on the dead pin; the booted root is untouched.
    let before = booted_state(console, &os_id)?;
    let update = format!("env {env} recab update 2>&1");
    let (code, output) = run_code(console, &update, Budget::Setup)?;
    if code == 0 || !output.contains("Step 3 of 5") || output.contains("Step 4 of 5") || !output.contains("404") {
        bail!(
            "fail-before: ran `{update}` on the published 1.0 against a release whose {GROUP} pin {} points at {} (404 upstream). \
             Expected: a failure in step 3 of 5 that names a 404. Got: exit {code}. It printed:\n{output}",
            release.dead_pin.0,
            release.dead_pin.1
        );
    }
    let after = booted_state(console, &os_id)?;
    ensure!(
        before == after,
        "the failed recab update changed the booted root or the boot choice:\nbefore:\n{before}\nafter:\n{after}"
    );

    // 2. D13, with the parts from the host.
    let folder = format!("{RECUPDATE_CACHE}/{}", release.serial);
    ok(console, &format!("test -f {folder}/release.json && test -f {folder}/release.json.sig"), Budget::Command)
        .with_context(|| format!("the failed update's recupdate fetch left no signed release.json in {folder}"))?;
    for part in &release.parts {
        ok(
            console,
            &format!(
                "f={folder}/{part}.tar.zst; u={}{part}.tar.zst; if command -v curl >/dev/null 2>&1; then curl -fL -o \"$f\" \"$u\"; else wget -O \"$f\" \"$u\"; fi",
                channel.base
            ),
            Budget::Stage,
        )
        .with_context(|| format!("copying {part}.tar.zst from the host into {folder}"))?;
    }
    ok(
        console,
        &format!(
            "env {env} RECUPDATE_RELEASE_FILE={folder}/release.json RECUPDATE_RECIPE_CACHE_DIR={PARTS_CACHE} recupdate fetch-parts --from {folder} 2>&1"
        ),
        Budget::Setup,
    )?;
    let update = format!("env {env} RECIPE_CACHE_DIR={PARTS_CACHE} recab update 2>&1");
    let done = ok(console, &update, Budget::Setup)?;
    ensure!(
        done.contains("Step 5 of 5"),
        "ran `{update}`; it exited 0 without reaching step 5 of 5. It printed:\n{done}"
    );
    ok(console, &format!("rm -rf {PARTS_CACHE} && test ! -e {PARTS_CACHE}"), Budget::Command)?;
    let picked = status(console)?;
    let other = picked["other"].clone();
    ensure!(
        picked["next_boot_once"] == other,
        "after recab update the other root is not picked for the next boot: {picked}"
    );
    vm.shutdown_from_guest("reboot")?;
    drop(vm);
    drop(channel);

    // 3. The updated root boots with the new Recipe.
    let mut vm = machine.boot()?;
    let console = vm.console()?;
    let now = status(console)?;
    ensure!(now["booted"] == other, "after the reboot root {other} was expected to boot: {now}");
    // Fail-before: recab before topic 14 has no startup or new_failures in its status.
    super::ab_trial::clean_listing(console, "the updated root's first start")?;
    let serial = booted_serial(console)?;
    ensure!(
        serial == release.serial,
        "the updated root records serial {serial}, the served release is serial {}",
        release.serial
    );
    let recipe = ok(console, "sha256sum /usr/bin/recipe | awk '{print $1}'", Budget::Command)?;
    ensure!(
        recipe == release.recipe_sha256,
        "/usr/bin/recipe in the updated root has SHA-256 {recipe}; the served base.tar.zst has {}",
        release.recipe_sha256
    );
    vm.shutdown_from_guest("poweroff")?;
    Ok(format!(
        "{} boots: on the published 1.0, recab update stopped at step 3 on {}'s dead pin {} and changed nothing; with serial {}'s parts from the host as RECIPE_CACHE_DIR it finished, and root {other} booted serial {} with the new Recipe",
        machine.boots, GROUP, release.dead_pin.0, release.serial, release.serial
    ))
}
