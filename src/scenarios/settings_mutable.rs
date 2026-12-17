//! machine-state-mutable (docs/production-readiness-designs/01-per-machine-state.md,
//! "Verification", section 11): the same setting changes as machine-state, on
//! a mutable install, to show both layouts behave alike for the user.
//!
//! 1. `recab` is installed (D8: the base carries it) and `recab status` says
//!    this is not an A/B system.
//! 2. The settings of machine-state are changed and checked, the user logs in
//!    with its changed password.
//! 3. After a restart everything is still there.

use anyhow::{Context, Result, ensure};
use std::path::Path;

use super::machine_state::{Machine, Settings, require_mode};
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Mutable, ScenarioId::MachineStateMutable)?;
    let mut machine = Machine::new(h, install, ScenarioId::MachineStateMutable, run_dir)?;
    let init = machine.init();
    let settings = Settings::new(&h.variant);
    let root_password = machine.root_password.clone();

    let mut sys = machine.boot()?;
    let path = sys
        .sh("command -v recab")
        .context("a mutable install has no recab; the base should carry it (D8)")?;
    let (code, text) = sys.code("recab status 2>&1", Budget::Command)?;
    let lower = text.to_ascii_lowercase();
    ensure!(
        lower.contains("a/b") && lower.contains("not"),
        "`recab status` on a mutable install (exit {code}) does not say this is not an A/B system:\n{text}"
    );
    let applied = settings.apply(&mut sys, init)?;
    settings.check(&mut sys, applied, &root_password, "right after the changes")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    settings.check(&mut sys, applied, &root_password, "after a restart")?;
    super::machine_state::check_journal(&mut sys, init, "after a restart")?;
    sys.poweroff()?;

    Ok(format!(
        "{} boots: {path} is installed and recab status says the system is not A/B; {} kept across a restart",
        machine.boots,
        settings.describe(applied)
    ))
}
