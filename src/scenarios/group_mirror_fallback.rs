//! group-mirror-fallback (docs/production-readiness-designs/05-durable-pinned-inputs.md,
//! Verification 3): on an installed system built from this checkout, a system
//! group whose every pinned URL is dead still installs, each package from the
//! LevitateOS mirror.
//!
//! 1. The root's release recipes (`usr/lib/recipe/system-recipes`, which hold
//!    printing and the groups it depends on) are copied into a recipe folder in
//!    `/root`.
//! 2. Every pin URL of the copied `printing.pins` gets the suffix
//!    `.levitate-missing` on its file name, a path the real upstream answers 404
//!    for. Digests, sizes and every other field stay.
//! 3. A printing the system already holds is removed, then
//!    `recipe --system --recipes-path <folder> install printing` runs with the
//!    built-in mirror list (`RECIPE_MIRRORS` unset). An explicit
//!    `--recipes-path` is Recipe's isolated collection: the root's release
//!    source is not consulted, so the copied printing is the one that runs.
//!
//! It passes when the install succeeds and Recipe printed one mirror detail
//! line (`<file> from the LevitateOS mirror <host> (<upstream host> answered 404
//! Not Found)`) per pin of the section this OS installs from: `[musl apk]` on
//! musl, `[glibc rpm]` on glibc.

use anyhow::{Result, bail, ensure};
use distro_contract::profile::Libc;

use super::guest_shell::{network, ok, run as run_code};
use super::{Harness, InstallRun, ScenarioId, installed_login};
use crate::budget::Budget;

/// The recipe folder the scenario installs printing from.
const FOLDER: &str = "/root/group-mirror-fallback";
/// What every rewritten pin URL ends in.
const SUFFIX: &str = ".levitate-missing";
/// The words of Recipe's detail line for a file taken from the mirror.
const MIRROR_LINE: &str = " from the LevitateOS mirror ";
const UPSTREAM_404: &str = "answered 404 Not Found";

/// The `.pins` section this OS's packages are pinned in.
pub(super) fn pins_section(libc: Libc) -> &'static str {
    match libc {
        Libc::Musl => "[musl apk]",
        Libc::Glibc => "[glibc rpm]",
    }
}

/// A shell line that prints the number of pin lines of `section` in `file`
/// whose fifth field (the URL) satisfies the awk condition `url_test`.
fn count_pins(section: &str, file: &str, url_test: &str) -> String {
    format!(
        "awk -v s={section} '$0==s{{on=1;next}} /^\\[/{{on=0}} on && NF && $1 !~ /^#/ && ({url_test}){{n++}} END{{print n+0}}' {file}",
        section = recqemu::shell_quote(section),
    )
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &std::path::Path) -> Result<String> {
    let variant = &h.variant;
    let section = pins_section(variant.contract.profile.libc);
    let mut vm = installed_login(h, install, ScenarioId::GroupMirrorFallback, run_dir)?;
    let console = vm.console()?;
    network(console)?;
    let release = format!("/{}", levitate_recipe::sources::RELEASE_RECIPES);
    let pins = format!("{FOLDER}/printing.pins");

    // 1. The release recipes, printing and its dependencies, in a folder of our own.
    ok(
        console,
        &format!(
            "test -f {release}/printing.rhai && test -f {release}/printing.pins \
             && rm -rf {FOLDER} && mkdir -p {FOLDER} && cp -a {release}/. {FOLDER}/"
        ),
        Budget::Command,
    )
    .map_err(|e| {
        e.context(format!(
            "copying the release recipes from {release}: this root must carry printing.rhai and printing.pins there (a base built from this checkout does)"
        ))
    })?;

    // 2. Every pin URL to a path upstream answers 404 for; nothing else changes.
    let pinned: usize = ok(console, &count_pins(section, &pins, "1"), Budget::Command)?
        .parse()
        .unwrap_or(0);
    ensure!(
        pinned > 0,
        "{pins} has no pin in the section {section}, which this OS installs from; printing must pin its packages there (cargo xtask base groups {})",
        variant.id
    );
    ok(
        console,
        &format!(
            "sed -i -E 's#^([^#[ ][^ ]* [0-9a-f]{{64}} [0-9]+ [^ ]+ https?://[^ ]+)#\\1{SUFFIX}#' {pins}"
        ),
        Budget::Command,
    )?;
    let rewritten: usize = ok(
        console,
        &count_pins(section, &pins, &format!("$5 ~ /^https?:\\/\\/.*\\{SUFFIX}$/")),
        Budget::Command,
    )?
    .parse()
    .unwrap_or(0);
    if rewritten != pinned {
        let shown = run_code(console, &format!("cat {pins}"), Budget::Command)?.1;
        bail!(
            "rewrote {rewritten} of the {pinned} pin URLs in the section {section} of {pins}; every pin line must be `name sha256 size flag url licence`. The file now reads:\n{shown}"
        );
    }

    // 3. Reinstall printing from the folder with the built-in mirror list.
    let receipt = levitate_recipe::system::RECEIPT;
    ok(
        console,
        &format!(
            "if grep -q '\"printing\"' /{receipt}; then recipe --system remove printing 2>&1; fi"
        ),
        Budget::Stage,
    )
    .map_err(|e| e.context("removing the printing the system already holds, so the install below downloads its packages"))?;
    let command = format!("env -u RECIPE_MIRRORS recipe --system --recipes-path {FOLDER} install printing 2>&1");
    let (code, output) = run_code(console, &command, Budget::Stage)?;
    let mirrored = output
        .lines()
        .filter(|line| line.contains(MIRROR_LINE) && line.contains(UPSTREAM_404))
        .count();
    if code != 0 || mirrored != pinned {
        bail!(
            "ran `{command}` with every one of the {pinned} pin URLs of {section} in {pins} answering 404 upstream. \
             Expected: exit 0 and {pinned} lines `<file>{MIRROR_LINE}<host> (<upstream host> {UPSTREAM_404})`. \
             Got: exit {code} and {mirrored} such lines. It printed:\n{output}\n\
             Way forward: `cargo xtask mirror check --upstream` says which of these digests the mirror lacks; \
             `cargo xtask mirror sync` uploads them. A missing detail line with exit 0 means a file came from somewhere else (a cache Recipe kept): \
             the output above names where."
        );
    }
    vm.shutdown_from_guest("poweroff")?;
    Ok(format!(
        "printing installed with all {pinned} pins of {section} pointing at 404 paths; Recipe took each of the {mirrored} files from the LevitateOS mirror"
    ))
}
