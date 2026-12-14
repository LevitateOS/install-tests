//! settings-fallback (docs/production-readiness-designs/01-per-machine-state.md,
//! "Verification", sections 3, 4 and 9a): the ways back when the shared
//! settings are wrong, on an A/B install.
//!
//! 1. Root A: a user is added and its password changed, and root's password
//!    is changed, all after install. Then a broken login file is written: a
//!    first line in `/etc/pam.d/login` that refuses every account but root
//!    (`auth requisite pam_succeed_if.so user = root`); a system whose console
//!    login has no `/etc/pam.d/login` gets an `/etc/profile` line that ends
//!    every login shell but root's. root keeps its login so the scenario keeps
//!    its shell; every other login fails. It fails on root A, and after
//!    `recab boot-other` on root B.
//! 2. The shipped-settings entry of the booted root
//!    (`<os>-b-shipped.conf`, picked once through `LoaderEntryOneShot`; recab
//!    never picks it): `/run/recab/settings` says `temporary`; root's
//!    install-time password is refused; the user created after install logs
//!    in with its changed password. The broken file is removed from the
//!    stored upper (`/var/lib/recab/etc/upper`), and after a normal restart
//!    the user logs in again.
//! 3. The stored `shadow` is emptied (through `/etc/shadow`, so the upper's
//!    copy is empty). The shipped-settings entry warns (a line in its kernel log
//!    and the second line of `/run/recab/settings` name `shadow`) and uses the
//!    root's own file: root logs in with the install-time password. The saved
//!    `shadow` is put back into the upper.
//! 4. The upper is replaced by a file, so the overlay mount fails: the normal
//!    boot starts with `settings: locked`, a reason in `/run/recab/settings`
//!    and `recab status`, root's install-time password, and `/etc` refuses a
//!    write. The upper is put back and the next boot is `shared`.
//! 5. `ld.so.cache`, `fstab` and the generated CA bundle are written through
//!    `/etc`, so they are in the upper. After a restart the first and third
//!    are gone from the upper, `fstab` is in `set-aside/<boot id>/` (and
//!    `/etc/fstab` is the root's again), and `recab status` prints the fstab
//!    notice and names the file in `settings_set_aside`.
//! 6. LevitateOS (where `/etc/pki/ca-trust/source/anchors` exists): a CA made
//!    on the host with `openssl` is put into the anchors; after a restart the
//!    TLS bundle holds the shipped bundle's certificates and this one.

use anyhow::{Context, Result, bail, ensure};
use recab::Slot;
use recqemu::shell_quote;
use std::fs;
use std::path::Path;

use super::machine_state::{BOOTED, Machine, SETTINGS_DIR, Settings, Sys, UPPER, pick_entry_once, require_mode, shipped_entry};
use super::machine_state_update::host;
use super::{Harness, InstallMode, InstallRun, ScenarioId};
use crate::budget::Budget;

/// The line that breaks every login but root's in `/etc/pam.d/login`.
const PAM_LINE: &str = "auth requisite pam_succeed_if.so user = root";
/// The line that ends every login shell but root's in `/etc/profile`.
const PROFILE_LINE: &str = "[ \"$(id -u)\" = 0 ] || exit 1";
/// Where the scenario keeps the stored `shadow` while it is emptied.
const SAVED_SHADOW: &str = "/var/lib/ms-shadow.saved";
/// The upper, moved aside while a file stands in its place.
const SAVED_UPPER: &str = "/var/lib/recab/etc/upper.ms-saved";
/// The generated CA bundles, by OS.
const LEVITATE_BUNDLE: &str = "pki/ca-trust/extracted/pem/tls-ca-bundle.pem";
const ACORN_BUNDLE: &str = "ssl/certs/ca-certificates.crt";
const LEVITATE_ANCHORS: &str = "/etc/pki/ca-trust/source/anchors";

/// The broken login file this system's console login reads, relative to `/etc`,
/// and its new text.
fn break_login(sys: &mut Sys) -> Result<String> {
    if sys.code("test -f /etc/pam.d/login", Budget::Command)?.0 == 0 {
        sys.sh(&format!(
            "{{ printf '%s\\n' {}; cat /etc/pam.d/login; }} > /run/ms-login && cat /run/ms-login > /etc/pam.d/login",
            shell_quote(PAM_LINE)
        ))?;
        Ok("pam.d/login".into())
    } else {
        sys.sh(&format!("printf '%s\\n' {} >> /etc/profile", shell_quote(PROFILE_LINE)))?;
        Ok("profile".into())
    }
}

/// Reboot into `slot`'s shipped-settings entry once.
fn pick_shipped(sys: &mut Sys, os_id: &str, slot: Slot) -> Result<()> {
    pick_entry_once(sys, &shipped_entry(os_id, slot))
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::SettingsFallback)?;
    let mut machine = Machine::new(h, install, ScenarioId::SettingsFallback, run_dir)?;
    let os_id = machine.os_id().to_owned();
    let install_password = machine.root_password.clone();
    let new_root_password = "ms-root-changed".to_owned();
    let settings = Settings::new(&h.variant);
    let user = settings.user.clone();

    // 1. Accounts changed after install; the broken login file.
    let mut sys = machine.boot()?;
    let first = sys.booted()?;
    sys.expect_settings("shared", "before any change")?;
    settings.add_user(&mut sys)?;
    sys.sh(&format!(
        "printf '%s\\n' {} | chpasswd 2>&1",
        shell_quote(&format!("root:{new_root_password}"))
    ))?;
    machine.root_password = new_root_password.clone();
    sys.login_user(&user, &settings.password)
        .context("before the login file was broken")?;
    sys.login_root(&new_root_password)?;
    let broken = break_login(&mut sys)?;
    sys.login_fails(&user, &settings.password, &format!("root {first} with the broken /etc/{broken}"))?;
    sys.login_root(&new_root_password)
        .with_context(|| format!("root's login after the failed login of {user}"))?;
    sys.sh("recab boot-other 2>&1")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let second = first.other();
    sys.expect_booted(second, "after recab boot-other")?;
    sys.login_fails(&user, &settings.password, &format!("root {second} with the broken /etc/{broken}"))?;
    sys.login_root(&new_root_password)?;

    // 2. The shipped-settings entry.
    pick_shipped(&mut sys, &os_id, second)?;
    sys.reboot()?;
    let mut sys = machine.boot_to_prompt()?;
    sys.login_refused("root", &install_password, "root's install-time password in the shipped-settings boot")?;
    sys.login_user(&user, &settings.password)
        .context("the user created after install, in the shipped-settings boot")?;
    sys.login_root(&new_root_password)
        .context("root with its changed password, in the shipped-settings boot")?;
    sys.check_var_clean()?;
    sys.expect_booted(second, "the shipped-settings entry")?;
    sys.expect_settings("temporary", "the shipped-settings boot")?;
    sys.sh(&format!("test -e {UPPER}/{broken} && rm -f {UPPER}/{broken}"))
        .with_context(|| format!("removing the broken {broken} from the stored upper {UPPER}"))?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_settings("shared", "after the repair")?;
    sys.login_user(&user, &settings.password)
        .with_context(|| format!("after {broken} was removed from the upper"))?;
    sys.login_root(&new_root_password)?;

    // 3. An empty stored shadow.
    sys.sh(&format!("cp -p /etc/shadow {SAVED_SHADOW} && : > /etc/shadow && test ! -s {UPPER}/shadow"))
        .context("emptying the stored shadow")?;
    let slot = sys.booted()?;
    pick_shipped(&mut sys, &os_id, slot)?;
    sys.reboot()?;
    let mut sys = machine.boot_with(&install_password)
        .context("the shipped-settings boot with an empty stored shadow uses the root's own shadow, which holds root's install-time password")?;
    let (word, notes) = sys.expect_settings("temporary", "the shipped-settings boot with an empty shadow")?;
    ensure!(
        notes.contains("shadow"),
        "the shipped-settings boot left the empty shadow out, but the second line of /run/recab/settings does not say so ('{word}' / '{notes}')"
    );
    // The warning goes to the kernel log; the entry's loglevel=3 keeps it off the consoles.
    let warning = "initramfs: WARNING: the stored /etc/shadow is left out";
    sys.sh(&format!("dmesg | grep -F {}", shell_quote(warning)))
        .with_context(|| format!("the shipped-settings boot's kernel log has no '{warning}'"))?;
    sys.sh(&format!("cp -p {SAVED_SHADOW} {UPPER}/shadow && rm -f {SAVED_SHADOW}"))
        .context("putting the saved shadow back into the upper")?;

    // 4. A damaged upper: locked.
    sys.sh(&format!("mv {UPPER} {SAVED_UPPER} && : > {UPPER}"))
        .context("replacing the upper by a file")?;
    sys.reboot()?;
    let mut sys = machine.boot_with(&install_password)
        .context("a locked boot uses the root's own accounts, so root's install-time password")?;
    let (_, reason) = sys.expect_settings("locked", "with the upper replaced by a file")?;
    ensure!(!reason.is_empty(), "the locked boot gave no reason in /run/recab/settings");
    let status = sys.status()?;
    ensure!(
        status["settings_reason"].as_str().is_some_and(|r| !r.is_empty()),
        "recab --json status gives no settings_reason for the locked boot: {status}"
    );
    let text = sys.probe("recab status 2>&1")?;
    ensure!(text.contains("locked: "), "recab status does not say 'locked: <reason>':\n{text}");
    let (code, _) = sys.code("touch /etc/.ms-locked-write 2>&1", Budget::Command)?;
    ensure!(code != 0, "the locked boot took a write into /etc");
    sys.sh(&format!("rm -f {UPPER} && mv {SAVED_UPPER} {UPPER}"))
        .context("putting the upper back")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    sys.expect_settings("shared", "after the upper was put back")?;

    // 5. Paths that always come from the root.
    let bundle = [LEVITATE_BUNDLE, ACORN_BUNDLE]
        .into_iter()
        .find(|b| sys.code(&format!("test -f /etc/{b}"), Budget::Command).is_ok_and(|(c, _)| c == 0))
        .with_context(|| format!("the system has neither /etc/{LEVITATE_BUNDLE} nor /etc/{ACORN_BUNDLE}"))?;
    let fstab_line = "# settings-fallback: a line the user added";
    sys.sh(
        "if [ -e /etc/ld.so.cache ]; then cat /etc/ld.so.cache > /run/ms-cache && cat /run/ms-cache > /etc/ld.so.cache; else : > /etc/ld.so.cache; fi",
    )?;
    sys.sh(&format!("printf '%s\\n' {} >> /etc/fstab", shell_quote(fstab_line)))?;
    sys.sh(&format!("printf '# settings-fallback: rewritten\\n' >> /etc/{bundle}"))?;
    sys.sh(&format!("test -e {UPPER}/ld.so.cache && test -e {UPPER}/fstab && test -e {UPPER}/{bundle}"))
        .context("the writes through /etc did not land in the upper")?;
    sys.reboot()?;
    let mut sys = machine.boot()?;
    let boot_id = sys.boot_id()?;
    let aside = format!("{SETTINGS_DIR}/set-aside/{boot_id}");
    for (path, what) in [("ld.so.cache", "removed"), (bundle, "removed"), ("fstab", "set aside")] {
        let (code, _) = sys.code(&format!("test -e {UPPER}/{path} -o -L {UPPER}/{path}"), Budget::Command)?;
        ensure!(code != 0, "{UPPER}/{path} is still in the upper after a restart; the boot should have {what} it");
    }
    let kept = sys.probe(&format!("cat {aside}/fstab"))?;
    ensure!(kept.contains(fstab_line), "the user's fstab is not in {aside}/fstab");
    let fstab = sys.probe("cat /etc/fstab")?;
    ensure!(!fstab.contains(fstab_line), "/etc/fstab still holds the user's line after it was set aside");
    let (code, out) = sys.code(&format!("cmp /etc/{bundle} {BOOTED}/etc/{bundle} 2>&1"), Budget::Command)?;
    ensure!(code == 0, "/etc/{bundle} is not the bundle the root ships after the restart: {out}");
    let notice = format!("Your change to /etc/fstab was set aside at this boot: {aside}/fstab.");
    let text = sys.probe("recab status 2>&1")?;
    ensure!(text.contains(&notice), "recab status does not print the fstab notice '{notice}':\n{text}");
    let status = sys.status()?;
    let set_aside = &status["settings_set_aside"];
    ensure!(
        set_aside["fstab"].as_str() == Some(&format!("{aside}/fstab")) && set_aside["this_boot"] == true,
        "recab --json status's settings_set_aside does not name {aside}/fstab for this boot: {set_aside}"
    );

    // 6. LevitateOS: a local CA.
    let mut anchor_note = "no local CA store in /etc on this OS".to_owned();
    if sys.code(&format!("test -d {LEVITATE_ANCHORS}"), Budget::Command)?.0 == 0 {
        let key = run_dir.join("ms-anchor.key");
        let cert = run_dir.join("ms-anchor.pem");
        host(
            "openssl",
            &[
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "30", "-subj", "/CN=settings-fallback anchor",
                "-keyout", &key.display().to_string(), "-out", &cert.display().to_string(),
            ],
            None,
        )?;
        let pem = fs::read_to_string(&cert)?;
        let probe_line = pem
            .lines()
            .nth(2)
            .context("the CA openssl made has fewer than three lines")?
            .to_owned();
        sys.sh(&format!(
            "printf '%s' {} > {LEVITATE_ANCHORS}/settings-fallback.pem",
            shell_quote(&pem)
        ))?;
        sys.reboot()?;
        let mut next = machine.boot()?;
        let shipped = next.sh(&format!("grep -c 'BEGIN CERTIFICATE' {BOOTED}/etc/{LEVITATE_BUNDLE}"))?;
        let now = next.sh(&format!("grep -c 'BEGIN CERTIFICATE' /etc/{LEVITATE_BUNDLE}"))?;
        let has_anchor = next.code(&format!("grep -qxF {} /etc/{LEVITATE_BUNDLE}", shell_quote(&probe_line)), Budget::Command)?.0 == 0;
        let (shipped_n, now_n): (u64, u64) = (shipped.parse()?, now.parse()?);
        if !has_anchor || now_n != shipped_n + 1 {
            bail!(
                "after a restart /etc/{LEVITATE_BUNDLE} holds {now_n} certificates, the shipped bundle {shipped_n}; the anchor is {}in it. Expected the shipped bundle and the one anchor",
                if has_anchor { "" } else { "not " }
            );
        }
        anchor_note = format!("a local CA in {LEVITATE_ANCHORS} was in the TLS bundle after a restart, with all {shipped_n} shipped certificates");
        sys = next;
    }
    sys.poweroff()?;

    Ok(format!(
        "{} boots, /var clean at each: a broken /etc/{broken} refused logins on root {first} and root {second}; the shipped-settings entry refused root's install-time password and let {user} in with its changed password, and the repair in the upper worked; with an empty stored shadow it warned and used the root's file; a damaged upper booted locked with a reason; ld.so.cache and the CA bundle were removed from the upper, fstab set aside with recab status's notice; {anchor_note}",
        machine.boots
    ))
}
