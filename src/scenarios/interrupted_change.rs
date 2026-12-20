//! interrupted-change (docs/production-readiness-designs/09-recipe-root-safety.md,
//! section 4, "Verification"): on a mutable install, `recipe --system install`
//! of a catalog program loses its power at three points of its journalled
//! change, and after the restart Recipe reports it and puts the root back in
//! order.
//!
//! On the install run's disk (a disposable overlay), booted again and again:
//!
//! 1. `recipe --system recover` on a clean root has nothing to recover. The
//!    program is installed once without interruption: the root's listing then
//!    is the "after" state; it is removed again.
//! 2. For each point, the install starts in its own process group and a
//!    guest-side loop watches the journal (`/usr/lib/recipe/change.json`) and
//!    the staged receipt (`system.json.new`) with shell builtins only, then
//!    stops the group (SIGSTOP) at the point:
//!    - early staging: the journal exists and the receipt is not staged yet;
//!    - mid committing: the journal says `committing` and the staged receipt
//!      is still there;
//!    - late: the staged receipt was renamed into place and the journal is
//!      still there.
//!
//!    With the group stopped the VM is destroyed (`virsh destroy`: the power
//!    is cut). A point the loop missed (the change ended, or it stopped at
//!    another point) is let finish, the program removed, and the point tried
//!    again, three times at most.
//! 3. After the restart `recipe --system installed --json` reports the change
//!    as interrupted (`system_change`), `recipe --system recover` undoes it
//!    (staging) or finishes it (committing; the late point is done or
//!    finished, depending on what of the rename reached the disk before the
//!    power went), the journal is gone, the root's listing equals the state
//!    before (undone) or after (finished), the receipt names the program or
//!    not to match, and the init system reports nothing failed.
//! 4. The rescue: the change is cut mid committing once more, the install
//!    medium boots with the disk, the root is mounted at `/mnt`, and
//!    `recipe --system --root /mnt installed --json` and `recipe --system
//!    --root /mnt recover` report and finish it there.
//!
//! The root's listing covers `/usr` and `/opt`: every directory, every
//! symbolic link with its target and every file with its SHA-256, so a temp
//! (`.recipe-write-*`, `.recipe-old-*`) left behind is a difference. The
//! receipt itself is compared by what it names, not its bytes (it records
//! when the program was installed).

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::InitSystem;
use recqemu::shell_quote;
use serde_json::Value;
use std::path::Path;

use super::machine_state::{Machine, Sys, require_mode};
use super::{
    Harness, INSTALL_DISK_FILENAME, InstallMode, InstallRun, ScenarioId, boot_live,
};
use crate::budget::Budget;

/// The catalog program the change installs.
const PROGRAM: &str = "jq";
/// The change journal and the staged receipt, in the root.
const JOURNAL: &str = "usr/lib/recipe/change.json";
const STAGED_RECEIPT: &str = "usr/lib/recipe/system.json.new";
/// What the install printed, kept on the root's disk for a failure.
const INSTALL_LOG: &str = "/var/tmp/interrupted-change.log";
/// The root's listings, kept on its disk for a diff.
const LISTINGS: &str = "/var/tmp/interrupted-change";
/// Tries per point before the scenario gives up on catching it.
const TRIES: usize = 3;
/// The UEFI variable store of the rescue boot (the install's stays as it is).
const RESCUE_VARS: &str = "rescue-ovmf-vars.fd";

/// Where the power is cut.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Point {
    Staging,
    Committing,
    Late,
}

impl Point {
    fn word(self) -> &'static str {
        match self {
            Self::Staging => "staging",
            Self::Committing => "committing",
            Self::Late => "late",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Staging => "early in staging",
            Self::Committing => "mid committing",
            Self::Late => "after the receipt was renamed into place",
        }
    }

    /// What `recover` may answer after a cut at this point.
    fn recovered(self) -> &'static [&'static str] {
        match self {
            Self::Staging => &["undone"],
            Self::Committing => &["finished"],
            // The rename of the receipt may not have reached the disk.
            Self::Late => &["done", "finished"],
        }
    }

    /// The shell test (builtins only) that is true at this point. `$J` is the
    /// journal, `$N` the staged receipt, `$seen` is 1 once `$N` existed.
    fn condition(self) -> &'static str {
        match self {
            Self::Staging => "[ -e \"$J\" ] && [ ! -e \"$N\" ] && [ \"$seen\" = 0 ]",
            Self::Committing => {
                "[ -e \"$N\" ] && { line=; { IFS= read -r line < \"$J\"; } 2>/dev/null; case \"$line\" in *'\"phase\":\"committing\"'*) true;; *) false;; esac; }"
            }
            Self::Late => "[ \"$seen\" = 1 ] && [ ! -e \"$N\" ] && [ -e \"$J\" ]",
        }
    }
}

/// The shell function that writes the listing of the root at `$1` to `$2`
/// and prints its SHA-256.
const LISTING_FN: &str = "listing() { ( cd \"$1\" && { \
     find ./usr ./opt -xdev -type d 2>/dev/null | LC_ALL=C sort; \
     find ./usr ./opt -xdev -type l -exec stat -c '%N' {} + 2>/dev/null | LC_ALL=C sort; \
     find ./usr ./opt -xdev -type f ! -path ./usr/lib/recipe/system.json -exec sha256sum {} + 2>/dev/null | LC_ALL=C sort -k2; \
     } ) > \"$2\" && sha256sum < \"$2\" | cut -d' ' -f1; }";

fn listing_command(root: &str, name: &str) -> String {
    format!("mkdir -p {LISTINGS} && {LISTING_FN}; listing {root} {LISTINGS}/{name}.list && sync")
}

/// The listing of the running root, saved as `name`; its SHA-256.
fn listing(sys: &mut Sys, name: &str) -> Result<String> {
    sys.ok(&listing_command("/", name), Budget::Stage)
        .with_context(|| format!("listing /usr and /opt ({name})"))
}

/// What differs between two saved listings, for a failure.
fn listing_diff(sys: &mut Sys, a: &str, b: &str) -> String {
    sys.probe(&format!("diff {LISTINGS}/{a}.list {LISTINGS}/{b}.list 2>&1 | head -40"))
        .unwrap_or_else(|err| format!("(no diff: {err:#})"))
}

/// Whether the receipt in `report` (`installed --json`) names the program.
fn names_program(report: &Value) -> bool {
    report["packages"]
        .as_array()
        .is_some_and(|packages| packages.iter().any(|p| p["name"].as_str() == Some(PROGRAM)))
}

fn installed(sys: &mut Sys) -> Result<Value> {
    sys.json("recipe --system installed --json 2>/dev/null")
}

/// Remove the program when the receipt names it.
fn remove_program(sys: &mut Sys) -> Result<()> {
    if names_program(&installed(sys)?) {
        sys.ok(&format!("recipe --system remove {PROGRAM} 2>&1"), Budget::Stage)
            .with_context(|| format!("removing {PROGRAM}"))?;
    }
    Ok(())
}

/// Start the install and stop its process group at `point`: `Ok(true)`
/// when it is stopped there, `Ok(false)` when the loop missed the point and
/// the install was let finish.
fn stop_at(sys: &mut Sys, point: Point) -> Result<bool> {
    let command = format!("exec recipe --system install {PROGRAM}");
    let script = format!(
        "J=/{JOURNAL}; N=/{STAGED_RECEIPT}; sync; \
         set -m; sh -c {command} > {INSTALL_LOG} 2>&1 < /dev/null & pid=$!; \
         seen=0; line=; hit=0; \
         while kill -0 $pid 2>/dev/null; do \
           if {condition}; then kill -STOP -- -$pid 2>/dev/null || kill -STOP $pid; hit=1; break; fi; \
           [ -e \"$N\" ] && seen=1; \
         done; \
         if [ $hit = 1 ]; then \
           line=; {{ IFS= read -r line < \"$J\"; }} 2>/dev/null; \
           case \"$line\" in *'\"phase\":\"staging\"'*) phase=staging;; *'\"phase\":\"committing\"'*) phase=committing;; *) phase=none;; esac; \
           if [ $phase = staging ] && [ ! -e \"$N\" ]; then at=staging; \
           elif [ $phase = committing ] && [ -e \"$N\" ]; then at=committing; \
           elif [ $phase = committing ]; then at=late; \
           else at=none; fi; \
           if [ $at = {want} ]; then echo \"stopped $at\"; \
           else kill -CONT -- -$pid 2>/dev/null || kill -CONT $pid; wait $pid; echo \"missed $at, exit $?\"; fi; \
         else wait $pid; echo \"missed ended, exit $?\"; fi",
        command = shell_quote(&command),
        condition = point.condition(),
        want = point.word(),
    );
    let out = sys.ok(&script, Budget::Setup)?;
    if out.lines().any(|l| l.trim() == format!("stopped {}", point.word())) {
        return Ok(true);
    }
    let log = sys.probe(&format!("tail -20 {INSTALL_LOG}"))?;
    ensure!(
        out.contains("exit 0"),
        "`recipe --system install {PROGRAM}` failed while it was watched for the point {} ({}):\n{log}",
        point.word(),
        out.trim()
    );
    eprintln!("    -> missed the point {} ({}); the install finished, trying again", point.word(), out.trim());
    remove_program(sys)?;
    Ok(false)
}

/// Install with the power cut at `point`; the next boot. Fails after
/// [`TRIES`] misses.
fn cut_at<'a>(machine: &mut Machine<'a>, mut sys: Sys, point: Point) -> Result<(Sys, String)> {
    for attempt in 1..=TRIES {
        let before = listing(&mut sys, &format!("before-{}", point.word()))?;
        eprintln!(
            "    -> Install {PROGRAM} and cut the power {} (try {attempt} of {TRIES})",
            point.describe()
        );
        if stop_at(&mut sys, point)? {
            // Dropping the VM destroys the domain: the power is cut.
            drop(sys);
            let mut next = machine.boot()?;
            super::guest_shell::network(next.console()?)?;
            return Ok((next, before));
        }
    }
    bail!(
        "the watch loop did not catch `recipe --system install {PROGRAM}` {} in {TRIES} tries; \
         the window is short on a fast disk: run the scenario again",
        point.describe()
    )
}

/// The report and the recovery after a cut at `point`, on the running root:
/// what `recover` answered.
fn recover_after(sys: &mut Sys, point: Point, before: &str, after: &str) -> Result<String> {
    let report = installed(sys)?;
    let change = &report["system_change"];
    ensure!(
        change["state"].as_str() == Some("interrupted"),
        "after the power was cut {}, `recipe --system installed --json` does not report an interrupted change; system_change is {change}",
        point.describe()
    );
    let operation = change["operation"].as_str().unwrap_or_default();
    ensure!(
        operation.contains(&format!("install {PROGRAM}")),
        "the interrupted change is reported as ({operation}); the command was install {PROGRAM}"
    );
    let line = change["message"].as_str().unwrap_or_default();
    ensure!(
        line.contains("was interrupted") && line.contains("recover"),
        "the report's line about the interrupted change does not say it was interrupted and name recover: {line:?}"
    );

    let recovered = sys.json("recipe --system --json recover 2>/dev/null")?;
    let word = recovered["recovered"].as_str().unwrap_or_default().to_owned();
    ensure!(
        point.recovered().contains(&word.as_str()),
        "after the power was cut {}, `recipe --system recover` answered {recovered}; {} was expected",
        point.describe(),
        point.recovered().join(" or ")
    );
    let journal = sys.probe(&format!("ls -l /{JOURNAL} /{STAGED_RECEIPT} 2>/dev/null"))?;
    ensure!(journal.is_empty(), "after `recipe --system recover` the root still holds:\n{journal}");
    let again = sys.json("recipe --system --json recover 2>/dev/null")?;
    ensure!(
        again["recovered"].as_str() == Some("none"),
        "a second `recipe --system recover` answered {again}; nothing was left to recover"
    );

    let name = format!("recovered-{}", point.word());
    let now = listing(sys, &name)?;
    let has = names_program(&installed(sys)?);
    if word == "undone" {
        ensure!(
            now == before,
            "the change was undone but /usr and /opt differ from before it:\n{}",
            listing_diff(sys, &format!("before-{}", point.word()), &name)
        );
        ensure!(!has, "the change was undone but the receipt names {PROGRAM}");
    } else {
        ensure!(
            now == after,
            "the change was {word} but /usr and /opt differ from an install that was not interrupted:\n{}",
            listing_diff(sys, "after", &name)
        );
        ensure!(has, "the change was {word} but the receipt does not name {PROGRAM}");
    }
    Ok(word)
}

/// The init system reports nothing failed.
fn services_clean(sys: &mut Sys, init: InitSystem, when: &str) -> Result<()> {
    match init {
        InitSystem::Openrc => {
            // rc-status --crashed exits 1 when it lists none, 0 when it lists some.
            let (code, crashed) = sys.code("rc-status --crashed 2>&1", Budget::Command)?;
            ensure!(
                code == 1 && crashed.trim().is_empty(),
                "{when}: OpenRC reports crashed services (rc-status exited {code}):\n{crashed}"
            );
        }
        InitSystem::Systemd => {
            let (_, state) = sys.code("systemctl is-system-running --wait 2>&1", Budget::Started)?;
            if state.trim() != "running" {
                let failed = sys.probe("systemctl --failed --no-legend 2>&1")?;
                bail!("{when}: systemd reports the system {}; failed units:\n{failed}", state.trim());
            }
        }
    }
    Ok(())
}

pub(super) fn run(h: &Harness, install: &InstallRun, iso: &Path, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Mutable, ScenarioId::InterruptedChange)?;
    let mut machine = Machine::new(h, install, ScenarioId::InterruptedChange, run_dir)?;
    let init = machine.init();

    let mut sys = machine.boot()?;
    super::guest_shell::network(sys.console()?)?;
    let nothing = sys
        .json("recipe --system --json recover 2>/dev/null")
        .context("this Recipe has no `recipe --system recover`")?;
    ensure!(
        nothing["recovered"].as_str() == Some("none"),
        "`recipe --system recover` on a root no change was cut in answered {nothing}"
    );
    remove_program(&mut sys)?;
    eprintln!("    -> Install {PROGRAM} once without interruption (the state after)");
    sys.ok(&format!("recipe --system install {PROGRAM} 2>&1"), Budget::Setup)
        .with_context(|| format!("installing {PROGRAM}"))?;
    let after = listing(&mut sys, "after")?;
    remove_program(&mut sys)?;

    let mut answers = Vec::new();
    for point in [Point::Staging, Point::Committing, Point::Late] {
        let (next, before) = cut_at(&mut machine, sys, point)?;
        sys = next;
        let word = recover_after(&mut sys, point, &before, &after)?;
        services_clean(&mut sys, init, &format!("after the cut {} and recover", point.describe()))?;
        answers.push(format!("{}: {word}", point.word()));
        remove_program(&mut sys)?;
    }

    // The rescue: cut mid committing, recover from the install medium.
    for attempt in 1..=TRIES {
        eprintln!("    -> Install {PROGRAM} and cut the power mid committing, for the rescue (try {attempt} of {TRIES})");
        if stop_at(&mut sys, Point::Committing)? {
            break;
        }
        ensure!(
            attempt < TRIES,
            "the watch loop did not catch `recipe --system install {PROGRAM}` mid committing in {TRIES} tries; run the scenario again"
        );
    }
    drop(sys);
    let rescue = rescue(h, iso, run_dir, &after)?;

    Ok(format!(
        "{} boots of the installed disk: recipe --system install {PROGRAM} cut early in staging, mid committing and after the receipt was renamed was reported interrupted and recovered ({}), each time the root equalled the state before or after and the init system reported nothing failed; from the install medium, recipe --system --root /mnt recover {rescue}",
        machine.boots,
        answers.join(", ")
    ))
}

/// Boot the install medium with the installed disk, mount its root at
/// `/mnt` and recover there; what recover answered.
fn rescue(h: &Harness, iso: &Path, run_dir: &Path, after: &str) -> Result<String> {
    eprintln!("    -> Boot the install medium with the disk and recover the root at /mnt");
    let disk = run_dir.join(INSTALL_DISK_FILENAME);
    let vars = run_dir.join(RESCUE_VARS);
    let mut live = boot_live(h, ScenarioId::InterruptedChange, iso, Some((&disk, &vars)))?;
    let r = &mut live.remote;
    r.run(
        "Find Recipe on the install medium",
        "command -v recipe",
        Budget::Command.get(),
    )
    .context("the install medium has no recipe, so it cannot recover a root")?;
    let partition = r.run(
        "Mount the installed root at /mnt",
        "mkdir -p /mnt; for p in $(lsblk -lnpo NAME,TYPE /dev/vda | awk '$2==\"part\"{print $1}'); do \
           mount \"$p\" /mnt 2>/dev/null || continue; \
           if [ -e /mnt/usr/lib/recipe/system.json ]; then echo \"$p\"; exit 0; fi; umount /mnt; done; \
         echo 'no partition of /dev/vda holds usr/lib/recipe/system.json' >&2; exit 1",
        Budget::Command.get(),
    )?;
    let report = r.run(
        "Report the root at /mnt",
        "recipe --system --root /mnt --json installed 2>/dev/null",
        Budget::Stage.get(),
    )?;
    let report = super::guest_shell::json("recipe --system --root /mnt --json installed", &report)?;
    ensure!(
        report["system_change"]["state"].as_str() == Some("interrupted"),
        "from the install medium, `recipe --system --root /mnt installed` does not report the interrupted change; system_change is {}",
        report["system_change"]
    );
    let answer = r.run(
        "Recover the root at /mnt",
        "recipe --system --root /mnt --json recover 2>/dev/null",
        Budget::Stage.get(),
    )?;
    let answer = super::guest_shell::json("recipe --system --root /mnt --json recover", &answer)?;
    let word = answer["recovered"].as_str().unwrap_or_default().to_owned();
    ensure!(
        word == "finished",
        "from the install medium, `recipe --system --root /mnt recover` answered {answer}; finished was expected"
    );
    let left = r.run(
        "Look for the journal at /mnt",
        &format!("ls -l /mnt/{JOURNAL} /mnt/{STAGED_RECEIPT} 2>/dev/null; true"),
        Budget::Command.get(),
    )?;
    ensure!(left.trim().is_empty(), "after the rescue the root at /mnt still holds:\n{left}");
    let now = r.run(
        "List /usr and /opt at /mnt",
        &listing_command("/mnt", "rescued"),
        Budget::Stage.get(),
    )?;
    if now.trim() != after {
        let diff = r
            .run(
                "Diff the listings",
                &format!("diff /mnt{LISTINGS}/after.list {LISTINGS}/rescued.list 2>&1 | head -40; true"),
                Budget::Command.get(),
            )
            .unwrap_or_default();
        bail!("after the rescue, /usr and /opt at /mnt differ from an install that was not interrupted:\n{diff}");
    }
    r.run("Unmount /mnt", "umount /mnt && sync", Budget::Command.get())?;
    Ok(format!(
        "reported and finished the change cut mid committing on {} (the root then equalled the state after)",
        partition.trim()
    ))
}
