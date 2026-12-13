//! The second step of an update from the published 1.0 (docs/release-engineering.md,
//! section 6): 1.0's Recipe writes the new release's base alone, and the updated system
//! updates the groups with its own Recipe. The scenarios that start from 1.0 share it.

use anyhow::{Context, Result, ensure};
use recpart::InstallMode;
use serde_json::Value;

use super::guest_shell::{json as parse_json, ok, run as run_code};
use crate::budget::Budget;
use crate::qemu::Console;

/// Programs whose files carry the set-user-ID bit, in the base or in a group.
const SET_USER_ID: &[&str] = &[
    "/usr/bin/pkexec",
    "/usr/bin/su",
    "/usr/bin/sudo",
    "/usr/bin/doas",
    "/usr/libexec/Xorg.wrap",
];

/// What the booted system's Recipe says of its release.
fn release_state(console: &mut Console, serial: u64) -> Result<Value> {
    let command = "recipe --system release-state --json";
    let state = parse_json(command, &ok(console, command, Budget::Command)?)?;
    ensure!(state["serial"].as_u64() == Some(serial), "`{command}` was to speak of serial {serial}: {state}");
    Ok(state)
}

/// Each of [`SET_USER_ID`] that is there has the bit.
fn set_user_id(console: &mut Console, when: &str) -> Result<()> {
    let files = SET_USER_ID.join(" ");
    let without = ok(
        console,
        &format!("for f in {files}; do if [ -f $f ] && [ ! -L $f ] && [ ! -u $f ]; then ls -l $f; fi; done"),
        Budget::Command,
    )?;
    ensure!(without.is_empty(), "{when}, these files have no set-user-ID bit:\n{without}");
    Ok(())
}

/// On the system the 1.0 tools updated to `serial`: its release is only partly installed,
/// `recupdate check` says so, the set-user-ID bits 1.0 lost are back, and the same update
/// command, without `--reinstall`, updates the rest. `env` names the channel of that release.
/// What the update printed; the caller restarts and calls [`complete`].
pub(super) fn finish(console: &mut Console, env: &str, mode: InstallMode, serial: u64) -> Result<String> {
    let state = release_state(console, serial)?;
    ensure!(
        state["complete"] == false && state["unfinished"].as_array().is_some_and(|names| !names.is_empty()),
        "after an update with the 1.0 tools the groups were to be left for the new Recipe: {state}"
    );
    set_user_id(console, "after the update with the 1.0 tools")?;
    if mode == InstallMode::Ab {
        // recab writes the other root only from one that is the boot default.
        super::uefi::wait_default(console)?;
    }
    let check = format!("env {env} recupdate check --json 2>/dev/null");
    let report = parse_json(&check, &ok(console, &check, Budget::Stage)?)?;
    ensure!(
        report["available"]["serial"].as_u64() == Some(serial) && report["available"]["unfinished"] == state["unfinished"],
        "ran `{check}`; it was to offer serial {serial} again and name {}: {report}",
        state["unfinished"]
    );
    let update = match mode {
        InstallMode::Ab => format!("env {env} recab update --json 2>&1"),
        InstallMode::Mutable => format!("env {env} recupdate apply --json 2>&1"),
    };
    eprintln!("    -> Finish the update to serial {serial} with its own tools ({update})");
    let (code, output) = run_code(console, &update, Budget::Setup)?;
    ensure!(code == 0, "the second step of the update, `{update}`, exited {code}. It printed:\n{output}");
    Ok(output)
}

/// After [`finish`] and a restart: the release is complete, its set-user-ID files have their
/// bit, and `recupdate check` offers nothing more.
pub(super) fn complete(console: &mut Console, env: &str, serial: u64) -> Result<()> {
    let state = release_state(console, serial)?;
    ensure!(state["complete"] == true, "the second step of the update left the release incomplete: {state}");
    set_user_id(console, "after the second step of the update")?;
    let check = format!("env {env} recupdate check --json 2>/dev/null");
    let report = parse_json(&check, &ok(console, &check, Budget::Stage)?)
        .context("the check after the second step of the update")?;
    ensure!(report["available"].is_null(), "ran `{check}` on the finished system; it still offers a release: {report}");
    Ok(())
}
