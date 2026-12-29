//! guest-session (docs/production-readiness-designs/10-guest-and-login-security.md,
//! "Verification", section 2): the first run of reclogin's guest (stage 7)
//! and of its automatic login (stage 6), on a desktop install of either
//! layout (on A/B, `/etc` is the writable shared settings since topic 01).
//!
//! 1. `/usr/libexec/recipe-system-setup guest on` writes `guest = on` into
//!    `/etc/reclogin.conf` and keeps the other lines; `autologin = guest` is
//!    added. Restart.
//! 2. A guest session starts by itself: logind/elogind list it as active and
//!    not remote, and `/run/reclogin/guest` is a tmpfs of mode 0700 owned by
//!    60600.
//! 3. `pkcheck` as root for a process of the guest's session and, on
//!    LevitateOS, for one of its `systemd --user` (D-Bus services and most of
//!    Plasma run there, outside the session's scope): the system actions
//!    are refused (system network settings, time zone, time, lingering,
//!    Recipe's system change, and KDE's clock on LevitateOS), network
//!    control and mounting a drive are allowed. An action the install has
//!    not registered is named in the evidence; refusing it proves nothing.
//! 4. `loginctl terminate-user guest`: no process of uid 60600 is left,
//!    `/run/reclogin/guest` is gone and the cleanup logged "clean".
//! 5. The rule-order guard at start: `/etc/polkit-1/rules.d/00-aaa.rules` (a
//!    rule that answers nothing), the login screen restarted with its
//!    once-per-boot automatic-login mark removed: the log says "Guest is
//!    off: polkit reads ..." and no guest session starts. With
//!    `guest_rules_check = off` and the same restart, the guest starts again
//!    (ended as in 4); the key is removed.
//! 6. The guard at login: the guest lock is held from the shell, the login
//!    screen restarted (the guard passes at its start), the automatic guest
//!    login waits for the lock; `00-aaa.rules` is dropped and the lock let
//!    go. The worker refuses the login right before PAM with the log line,
//!    and no guest session starts.
//! 7. A changed copy of the guest's rule as
//!    `/etc/polkit-1/rules.d/00-reclogin-guest.rules`: after the restart the
//!    log says it "replaces the shipped guest rule and differs from it", and
//!    no guest session starts.
//!
//! On an install of the published 1.0 (it ships the rule as
//! `50-reclogin-guest.rules`, and the guest is on without a line) only steps
//! 1 to 3 run, as the fail-before: system network settings and the time zone
//! must come back allowed for the guest there (LEV-02, ACO-08). The 1.0
//! install must be mutable: 1.0's A/B `/etc` is read-only.
//!
//! A failure in steps 2 to 4 on a current install is a bug in the guest code
//! (it never ran before this scenario); record it in `docs/v1.0.0-issues.md`.

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::{Flavour, InitSystem};
use std::path::Path;

use super::machine_state::{Machine, Sys};
use super::{Harness, InstallMode, InstallRun, ScenarioId, Skipped};
use crate::budget::Budget;

const RECLOGIND: &str = "/usr/bin/reclogind";
const CONF: &str = "/etc/reclogin.conf";
const SETUP: &str = "/usr/libexec/recipe-system-setup";
const HOME: &str = "/run/reclogin/guest";
const LOCK: &str = "/run/reclogin/guest.lock";
/// reclogind's once-per-boot mark for automatic login: removed before each
/// restart so the restarted login screen logs the guest in again.
const AUTOLOGIN_MARK: &str = "/run/reclogin/autologin-done";
const OLD_RULE: &str = "/usr/share/polkit-1/rules.d/50-reclogin-guest.rules";
const SHIPPED_RULE: &str = "/usr/share/polkit-1/rules.d/00-reclogin-guest.rules";
const EARLY_RULE: &str = "/etc/polkit-1/rules.d/00-aaa.rules";
const SHADOW_RULE: &str = "/etc/polkit-1/rules.d/00-reclogin-guest.rules";
/// The holder of the guest lock in step 6, found again by its command line.
const HOLDER_SLEEP: &str = "317";

/// Refused for the guest; the first two are the hole of 1.0.
const REFUSED: [&str; 5] = [
    "org.freedesktop.NetworkManager.settings.modify.system",
    "org.freedesktop.timedate1.set-timezone",
    "org.freedesktop.timedate1.set-time",
    "org.freedesktop.login1.set-user-linger",
    "org.levitateos.recipe.change",
];
const REFUSED_PLASMA: &str = "org.kde.kcontrol.kcmclock.save";
const ALLOWED: [&str; 2] = [
    "org.freedesktop.NetworkManager.network-control",
    "org.freedesktop.udisks2.filesystem-mount",
];

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    if install.flavour != Flavour::Desktop {
        return Err(Skipped(format!(
            "{} checks the login screen's guest, which only a desktop install has; the selected install run is a base install (pass --flavour desktop)",
            ScenarioId::GuestSession
        ))
        .into());
    }
    let mut machine = Machine::new(h, install, ScenarioId::GuestSession, run_dir)?;
    let init = machine.init();
    let levitate = matches!(machine.os_id(), "levitateos" | "bloodloss");

    let mut sys = machine.boot()?;
    if sys.code(&format!("test -x {RECLOGIND}"), Budget::Command)?.0 != 0 {
        bail!("this desktop install has no {RECLOGIND}: the login-screen group of the default set is not installed");
    }
    let old = sys.code(&format!("test -e {OLD_RULE} && test ! -e {SHIPPED_RULE}"), Budget::Command)?.0 == 0;
    if old && install.mode != InstallMode::Mutable {
        return Err(Skipped(format!(
            "this is a 1.0 install (the guest's rule is {OLD_RULE}); its fail-before needs a mutable 1.0 install, since 1.0's A/B /etc is read-only (pass --mode mutable)"
        ))
        .into());
    }

    // 1. The guest on, and logged in at boot.
    if old {
        // 1.0: the guest is on without a line, and its setup program has no
        // guest action.
        sys.sh(&format!("sed -i '/^[[:space:]]*autologin/d' {CONF} && echo 'autologin = guest' >> {CONF}"))?;
    } else {
        let before = sys.sh(&format!("grep -v '^[[:space:]]*#' {CONF} | grep -v '^[[:space:]]*$' | grep -v '^[[:space:]]*guest[[:space:]]*=' || true"))?;
        sys.sh(&format!("{SETUP} guest on"))?;
        let after = sys.sh(&format!("cat {CONF}"))?;
        ensure!(
            after.lines().any(|l| l.trim() == "guest = on"),
            "`{SETUP} guest on` did not write `guest = on` into {CONF}:\n{after}"
        );
        for line in before.lines().filter(|l| !l.trim().is_empty()) {
            ensure!(
                after.lines().any(|l| l == line),
                "`{SETUP} guest on` dropped the line {line:?} of {CONF}:\n{after}"
            );
        }
        sys.sh(&format!("sed -i '/^[[:space:]]*autologin/d' {CONF} && echo 'autologin = guest' >> {CONF}"))?;
    }
    sys.reboot()?;

    // 2. The guest session.
    let mut sys = machine.boot()?;
    let session = wait_guest_session(&mut sys, init, "after the restart with guest = on and autologin = guest")?;
    check_session(&mut sys, &session)?;

    // 3. polkit's answers for the guest.
    let pids = guest_pids(&mut sys, init, &session)?;
    let mut refused = REFUSED.to_vec();
    if levitate {
        refused.push(REFUSED_PLASMA);
    }
    let mut missing = Vec::new();
    let mut answers = Vec::new();
    for action in refused.iter().chain(ALLOWED.iter()) {
        if !registered(&mut sys, action)? {
            missing.push(*action);
            continue;
        }
        for who in &pids {
            let (code, out) = sys.code(&format!("pkcheck --action-id {action} --process {} 2>&1", who.pid), Budget::Command)?;
            answers.push((*action, who, code, out.trim().to_owned()));
        }
    }
    // One answer per kind of process.
    let answers_to = |action: &'static str| answers.iter().filter(move |(a, ..)| *a == action);

    if old {
        let mut seen = Vec::new();
        for action in &REFUSED[..2] {
            let (_, who, code, out) = answers_to(action).next().with_context(|| {
                format!("the 1.0 install has no polkit action {action}, so the fail-before cannot see the hole")
            })?;
            ensure!(
                *code == 0,
                "fail-before on 1.0: pkcheck refused {action} for {who} (exit {code}: {out}); the hole LEV-02/ACO-08 was expected to let it through, so this scenario would not see it"
            );
            seen.push(*action);
        }
        sys.poweroff()?;
        return Ok(format!(
            "fail-before on the published 1.0 ({OLD_RULE}): the guest session is allowed {}; the guest rule is read too late there",
            seen.join(" and ")
        ));
    }

    for action in &refused {
        for (_, who, code, out) in answers_to(action) {
            ensure!(*code != 0, "pkcheck allowed {action} for {who}; it must be refused:\n{out}");
        }
    }
    for action in &ALLOWED {
        for (_, who, code, out) in answers_to(action) {
            ensure!(*code == 0, "pkcheck refused {action} for {who} (exit {code}); it must be allowed:\n{out}");
        }
    }

    // 4. Ending the guest.
    end_guest(&mut sys, init)?;

    // 5. The guard at start, and its override.
    sys.sh(&format!(
        "mkdir -p /etc/polkit-1/rules.d && printf '%s\\n' '// guest-session: a rule that answers nothing' 'polkit.addRule(function (action, subject) {{ }});' > {EARLY_RULE}"
    ))?;
    let mark = restart_login_screen(&mut sys, init)?;
    wait_log(&mut sys, init, mark, &format!("Guest is off: polkit reads {EARLY_RULE}"), "with an earlier polkit rule at start")?;
    no_guest(&mut sys, "with an earlier polkit rule at start")?;
    sys.sh(&format!("echo 'guest_rules_check = off' >> {CONF}"))?;
    let mark = restart_login_screen(&mut sys, init)?;
    wait_log(&mut sys, init, mark, "guest_rules_check = off", "with guest_rules_check = off")?;
    wait_guest_session(&mut sys, init, "with guest_rules_check = off")?;
    end_guest(&mut sys, init)?;
    sys.sh(&format!("sed -i '/^[[:space:]]*guest_rules_check/d' {CONF} && rm -f {EARLY_RULE}"))?;

    // 6. The guard at login: a rule dropped after the start.
    sys.sh(&format!("flock {LOCK} sleep {HOLDER_SLEEP} </dev/null >/dev/null 2>&1 &"))?;
    let mark = restart_login_screen(&mut sys, init)?;
    wait_log(&mut sys, init, mark, "for guest, without a password", "with the guest lock held")?;
    no_guest(&mut sys, "while the guest lock is held")?;
    sys.sh(&format!(
        "printf '%s\\n' '// guest-session: a rule that answers nothing' 'polkit.addRule(function (action, subject) {{ }});' > {EARLY_RULE}"
    ))?;
    // Let the lock go: end flock and its sleep (found by its command line).
    sys.sh(&format!(
        "for d in /proc/[0-9]*; do c=$(tr '\\0' '#' < $d/cmdline 2>/dev/null); case \"$c\" in 'flock#{LOCK}#sleep#{HOLDER_SLEEP}#'|'sleep#{HOLDER_SLEEP}#') kill ${{d#/proc/}} 2>/dev/null ;; esac; done; true"
    ))
    .context("letting the guest lock go")?;
    wait_log(&mut sys, init, mark, &format!("Guest is off: polkit reads {EARLY_RULE}"), "at the guest login after the rule was dropped")?;
    no_guest(&mut sys, "at the guest login after the rule was dropped")?;
    sys.sh(&format!("rm -f {EARLY_RULE}"))?;

    // 7. A changed copy of the guest's rule in /etc.
    sys.sh(&format!("cp {SHIPPED_RULE} {SHADOW_RULE} && echo '// changed by guest-session' >> {SHADOW_RULE}"))?;
    let mark = restart_login_screen(&mut sys, init)?;
    wait_log(
        &mut sys,
        init,
        mark,
        &format!("Guest is off: {SHADOW_RULE} replaces the shipped guest rule and differs from it"),
        "with a changed copy of the guest's rule in /etc",
    )?;
    no_guest(&mut sys, "with a changed copy of the guest's rule in /etc")?;
    sys.sh(&format!("rm -f {SHADOW_RULE}"))?;
    sys.poweroff()?;

    let mut evidence = format!(
        "{} boots: guest session {session} active and local on a 0700 tmpfs of 60600; polkit refuses {} and allows {} for {}; ending it leaves nothing of 60600; an earlier rule turns the guest off at start and at the next guest login, a changed /etc copy of its rule too, guest_rules_check = off offers it again",
        machine.boots,
        refused.iter().filter(|a| !missing.contains(a)).copied().collect::<Vec<_>>().join(", "),
        ALLOWED.iter().filter(|a| !missing.contains(a)).copied().collect::<Vec<_>>().join(", "),
        pids.iter().map(Subject::to_string).collect::<Vec<_>>().join(" and "),
    );
    if !missing.is_empty() {
        evidence.push_str(&format!("; not registered on this install, not checked: {}", missing.join(", ")));
    }
    Ok(evidence)
}

/// What reclogind wrote this boot. On systemd by its name, not by
/// `-u reclogin.service`: the guest's worker moves into the session's scope
/// when PAM opens the session, and the journal files its lines (the cleanup
/// after the logout) under that scope.
fn log_command(init: InitSystem) -> &'static str {
    match init {
        InitSystem::Systemd => "journalctl -b -t reclogind -o cat --no-pager 2>/dev/null",
        InitSystem::Openrc => "{ logread 2>/dev/null || cat /var/log/messages 2>/dev/null; } | grep 'reclogind'",
    }
}

/// Wait (up to `seconds`) for the shell condition `cond`.
fn wait_for(sys: &mut Sys, cond: &str, seconds: u32) -> Result<bool> {
    let command = format!(
        "( i=0; while [ $i -lt {seconds} ]; do if {{ {cond}; }} >/dev/null 2>&1; then exit 0; fi; sleep 1; i=$((i+1)); done; exit 1 )"
    );
    Ok(sys.code(&command, Budget::Stage)?.0 == 0)
}

/// The guest's session id, once logind/elogind lists one (the automatic
/// login waits for the start's cleanup, up to 110 seconds). logind lists the
/// guest's `systemd --user` as a session too (class `manager-early`, always
/// active, no seat and no process in a scope of its own), often first; only
/// the session of class `user` is the login.
fn wait_guest_session(sys: &mut Sys, init: InitSystem, when: &str) -> Result<String> {
    let list = "for s in $(loginctl list-sessions --no-legend 2>/dev/null | awk '$3 == \"guest\" { print $1 }'); do \
         if loginctl show-session $s -p Class 2>/dev/null | grep -qx Class=user; then echo $s; break; fi; done";
    if !wait_for(sys, &format!("[ -n \"$({list})\" ]"), 240)? {
        let log = sys.probe(&format!("{} | tail -n 30", log_command(init)))?;
        bail!("{when}: no guest session started within 240 seconds. reclogind's log:\n{log}");
    }
    sys.sh(list)
}

fn check_session(sys: &mut Sys, session: &str) -> Result<()> {
    let props = sys.sh(&format!("loginctl show-session {session} -p Active -p Remote"))?;
    ensure!(
        props.lines().any(|l| l.trim() == "Active=yes") && props.lines().any(|l| l.trim() == "Remote=no"),
        "the guest session {session} is not active and local:\n{props}"
    );
    let fstype = sys.sh(&format!("findmnt -n -o FSTYPE {HOME}"))?;
    ensure!(fstype == "tmpfs", "{HOME} is {fstype:?}, not a tmpfs");
    let mode = sys.sh(&format!("stat -c '%a %u' {HOME}"))?;
    ensure!(mode == "700 60600", "{HOME} has mode and owner {mode:?}, not 700 60600");
    Ok(())
}

/// A process of the guest that polkit is asked about.
struct Subject {
    pid: String,
    place: &'static str,
}

impl std::fmt::Display for Subject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the guest's {} (pid {})", self.place, self.pid)
    }
}

/// A process of the guest's session `session` and, on systemd, one of its
/// `systemd --user`. polkit finds the first one's session from its
/// `/proc/PID/cgroup` (systemd: `.../session-<id>.scope`; elogind: a path
/// segment `<id>`). The second is in no session: polkit takes the user's
/// display session for it.
fn guest_pids(sys: &mut Sys, init: InitSystem, session: &str) -> Result<Vec<Subject>> {
    let scope = format!("session-{session}.scope");
    let mut pids = vec![Subject { pid: guest_pid(sys, &[session, &scope])?, place: "session" }];
    if init == InitSystem::Systemd {
        pids.push(Subject { pid: guest_pid(sys, &["user@60600.service"])?, place: "systemd --user" });
    }
    Ok(pids)
}

/// The lowest pid whose real uid is 60600 and whose `/proc/PID/cgroup` has one
/// of `segments` in its path.
fn guest_pid(sys: &mut Sys, segments: &[&str]) -> Result<String> {
    let wanted = recqemu::shell_quote(&format!("/{}/", segments.join("/")));
    let pid = sys.sh(&format!(
        "for d in /proc/[0-9]*; do \
           [ \"$(awk '/^Uid:/ {{ print $2 }}' $d/status 2>/dev/null)\" = 60600 ] || continue; \
           awk -F: -v wanted={wanted} '{{ p = substr($0, length($1) + length($2) + 3); n = split(p, s, \"/\"); \
             for (i = 1; i <= n; i++) if (s[i] != \"\" && index(wanted, \"/\" s[i] \"/\")) f = 1 }} \
             END {{ exit !f }}' $d/cgroup 2>/dev/null && echo ${{d#/proc/}}; \
         done | sort -n | head -n 1"
    ))?;
    if pid.is_empty() {
        let cgroups = sys.probe(
            "loginctl list-sessions --no-legend; for d in /proc/[0-9]*; do [ \"$(awk '/^Uid:/ { print $2 }' $d/status 2>/dev/null)\" = 60600 ] && { echo \"${d#/proc/}: $(tr '\\n' ' ' < $d/cgroup)\"; }; done",
        )?;
        bail!("no uid-60600 process has {} in /proc/PID/cgroup. The sessions and the guest's processes:\n{cgroups}", segments.join(" or "));
    }
    Ok(pid)
}

fn registered(sys: &mut Sys, action: &str) -> Result<bool> {
    Ok(sys.code(&format!("pkaction --action-id {action} >/dev/null 2>&1"), Budget::Command)?.0 == 0)
}

/// End the guest and wait for its cleanup: no process of uid 60600, no home,
/// and the logout cleanup logged clean.
fn end_guest(sys: &mut Sys, init: InitSystem) -> Result<()> {
    let mark = log_lines(sys, init)?;
    sys.sh("loginctl terminate-user guest")?;
    let none = "! for d in /proc/[0-9]*; do awk '/^Uid:/ { print $2 }' $d/status 2>/dev/null; done | grep -qx 60600";
    if !wait_for(sys, &format!("{none} && test ! -e {HOME}"), 120)? {
        let left = sys.probe(&format!("ls -ld {HOME} 2>&1; for d in /proc/[0-9]*; do [ \"$(awk '/^Uid:/ {{ print $2 }}' $d/status 2>/dev/null)\" = 60600 ] && cat $d/comm; done"))?;
        bail!("120 seconds after `loginctl terminate-user guest`, the guest is not cleared:\n{left}");
    }
    wait_log(sys, init, mark, "cleanup after the guest logout: clean", "after the guest's logout")
}

fn log_lines(sys: &mut Sys, init: InitSystem) -> Result<usize> {
    let count = sys.sh(&format!("{} | wc -l", log_command(init)))?;
    count.trim().parse().with_context(|| format!("counting reclogind's log lines gave {count:?}"))
}

/// Wait up to 150 seconds for `text` in reclogind's log after line `mark`.
fn wait_log(sys: &mut Sys, init: InitSystem, mark: usize, text: &str, when: &str) -> Result<()> {
    let quoted = recqemu::shell_quote(text);
    let log = log_command(init);
    if !wait_for(sys, &format!("{log} | tail -n +{} | grep -qF -- {quoted}", mark + 1), 150)? {
        let tail = sys.probe(&format!("{log} | tail -n +{} | tail -n 30", mark + 1))?;
        bail!("{when}: reclogind's log has no {text:?} within 150 seconds. It wrote:\n{tail}");
    }
    Ok(())
}

/// Restart the login screen with its automatic-login mark removed; the log
/// line count before it. The unit allows three starts a minute (StartLimitBurst
/// in reclogin.service), which the scenario's own four restarts can exceed on a
/// fast machine, so systemd's start count is reset first.
fn restart_login_screen(sys: &mut Sys, init: InitSystem) -> Result<usize> {
    let mark = log_lines(sys, init)?;
    let restart = match init {
        InitSystem::Systemd => {
            "systemctl reset-failed reclogin.service && systemctl restart reclogin.service"
        }
        InitSystem::Openrc => "rc-service reclogin restart",
    };
    sys.ok(&format!("rm -f {AUTOLOGIN_MARK} && {restart}"), Budget::Stage)?;
    Ok(mark)
}

/// No guest session starts (watched for 20 seconds after the refusal).
fn no_guest(sys: &mut Sys, when: &str) -> Result<()> {
    let list = "loginctl list-sessions --no-legend 2>/dev/null | awk '$3 == \"guest\"'";
    if wait_for(sys, &format!("[ -n \"$({list})\" ]"), 20)? {
        let sessions = sys.probe(list)?;
        bail!("{when}: a guest session started although the guest is off:\n{sessions}");
    }
    Ok(())
}
