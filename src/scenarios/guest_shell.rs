//! Plain commands on a booted system's serial shell, for the scenarios that
//! check with commands rather than a guest-side script. Every failure says
//! what was run, how it ended and what it printed.

use anyhow::{Result, bail};
use recqemu::{Guest, Outcome};

use crate::budget::Budget;
use crate::qemu::Console;

/// Run `command` and return its exit code and what it printed (add `2>&1`
/// to see its errors too). Only a command that outlives `budget` is an error.
pub(super) fn run(console: &mut Console, command: &str, budget: Budget) -> Result<(i32, String)> {
    match console.exec(command, budget.get())? {
        Outcome::Exited { code, output, .. } => Ok((code, output)),
        outcome => bail!(
            "ran `{command}`; it was still running after {}s. It printed:\n{}",
            budget.get().as_secs(),
            outcome.output()
        ),
    }
}

/// Run `command`, which must exit 0, and return what it printed, trimmed.
pub(super) fn ok(console: &mut Console, command: &str, budget: Budget) -> Result<String> {
    let (code, output) = run(console, command, budget)?;
    if code != 0 {
        bail!("ran `{command}`; it exited {code}, 0 was expected. It printed:\n{output}");
    }
    Ok(output.trim().to_owned())
}

/// The JSON document a command printed, from its first `{`: the serial
/// console can put a stray line before it.
pub(super) fn json(command: &str, output: &str) -> Result<serde_json::Value> {
    let Some(start) = output.find('{') else {
        bail!("ran `{command}`; it printed no JSON:\n{output}");
    };
    serde_json::from_str(output[start..].trim())
        .map_err(|e| anyhow::anyhow!("ran `{command}`; its output is not JSON ({e}):\n{output}"))
}

/// The address of the host as the guest reaches it: its default gateway,
/// which the VM network (passt) maps to the host's loopback.
pub(super) fn host_address(console: &mut Console) -> Result<String> {
    let command = "ip -4 route show default | awk '{print $3; exit}'";
    let gateway = ok(console, command, Budget::Command)?;
    if gateway.is_empty() {
        bail!(
            "ran `{command}`; it printed nothing, so the guest has no default route and cannot reach the host. \
             Check that the installed system's network service brought up its interface (`ip addr`)."
        );
    }
    Ok(gateway)
}
