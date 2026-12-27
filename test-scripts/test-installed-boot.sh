#!/bin/sh
# Test installed boot: the installed system came up healthy and is not a live
# system. Runs on the installed system after a root login.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"

scenario_header "Test Installed Boot"

section_header "Boot"
# The serial getty can accept the login before multi-user.target has finished;
# give systemd up to two minutes to settle before judging the boot.
boot_done() {
    i=0
    while [ "$i" -lt 120 ]; do
        svc_boot_done && return 0
        sleep 1
        i=$((i + 1))
    done
    echo "systemctl is-system-running: $(systemctl is-system-running 2>&1 || true)"
    svc_failed
    return 1
}
test_command "Start-up finished" "boot_done"
test_command "No service failed" "[ -z \"\$(svc_failed)\" ] || { svc_failed; false; }"
test_command "PID 1 is the init system" "[ \"\$(cat /proc/1/comm)\" = \"$(svc_pid1)\" ]"
test_file_exists /etc/fstab "fstab present"
test_command "The ESP is mounted at /boot" "findmnt -n /boot >/dev/null"
test_command "Temporary state is writable" "touch /tmp/.scenario-test && rm /tmp/.scenario-test"

if [ -f /usr/lib/recab/immutable ]; then
    section_header "A/B: the booted root is locked, the other unlocked"
    test_command "recab reports the booted and the other root" "recab --json status | grep -Eq '\"other_mount\": *\"/run/recab/other\"'"
    test_command "The other root is mounted read-write" "findmnt -n -o OPTIONS /run/recab/other | tr ',' '\\n' | grep -qx rw"
    test_command "Root mount is read-only" "findmnt -n -o OPTIONS / | tr ',' '\\n' | grep -qx ro"
    test_command "Root device is protected" '[ "$(blockdev --getro "$(findmnt -n -o SOURCE /)")" = 1 ]'
    test_command "/etc is the machine-state overlay" "awk '\$2 == \"/etc\" && \$3 == \"overlay\" { found = 1 } END { exit !found }' /proc/mounts"
    test_command "Settings writes land in the machine state, not the root" 'trap "rm -f /etc/.scenario-machine-state" EXIT; printf machine-state > /etc/.scenario-machine-state && test -f /var/lib/recab/etc/upper/.scenario-machine-state'
fi

if [ ! -f /usr/lib/recab/immutable ]; then
    section_header "Mutable: recab is in the base and refuses"
    test_command "recab is installed (every base carries it)" "command -v recab >/dev/null && test -x /usr/bin/recab"
    test_command "recab refuses its A/B commands" "! recab status >/dev/null 2>&1"
    test_command "No recab-started service" "test ! -e /usr/lib/systemd/system/recab-started.service && test ! -e /etc/init.d/recab-started"
    test_command "No /usr/lib/recab" "test ! -e /usr/lib/recab"
fi

section_header "SSH server"
# sshd ships off; its runtime directory (/run/sshd on systemd) is in the base,
# so a user who enables or starts it gets a running server.
test_command "sshd is off by default" "! svc_running sshd"
test_command "sshd starts" "svc_start sshd && svc_running sshd"
test_command "sshd stops again" "svc_stop sshd && ! svc_running sshd"

section_header "Security baseline"
# The RPM systems have one PAM stack; AcornOS has Alpine's base-* files.
if [ -f /etc/pam.d/system-auth ]; then
    pam_auth=/etc/pam.d/system-auth pam_account=/etc/pam.d/system-auth pam_password=/etc/pam.d/system-auth
else
    pam_auth=/etc/pam.d/base-auth pam_account=/etc/pam.d/base-account pam_password=/etc/pam.d/base-password
fi
test_command "Kernel auditing is enabled from boot" "tr ' ' '\\n' < /proc/cmdline | grep -qx audit=1"
test_command "auditd is running" "svc_running auditd"
test_command "PAM faillock is configured" "grep -q 'pam_faillock.so' $pam_auth && grep -q 'pam_faillock.so' $pam_account"
test_command "PAM password quality is configured" "grep -q 'pam_pwquality.so' $pam_password"
test_command "Baseline audit rules are installed" "grep -q '/etc/passwd' /etc/audit/audit.rules"
# The kernel's security modules in the order they start: lockdown early
# (CONFIG_SECURITY_LOCKDOWN_LSM_EARLY), then capability, then the rest in the order of CONFIG_LSM.
test_command "The expected security modules are active" "[ \"\$(cat /sys/kernel/security/lsm)\" = lockdown,capability,landlock,yama,selinux ] || { cat /sys/kernel/security/lsm; false; }"
test_command "SSH hardening drop-in is installed" "grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config.d/45-levitateos.conf"
sshd_config_ok() {
    k=$(mktemp -u /var/tmp/sshd-testkey.XXXXXX) || return 1
    ssh-keygen -q -t ed25519 -N '' -f "$k" || { rm -f "$k" "$k.pub"; return 1; }
    out=$(sshd -T -h "$k" 2>&1) || { rm -f "$k" "$k.pub"; printf '%s\n' "$out"; return 1; }
    rm -f "$k" "$k.pub"
    # OpenSSH 10.6 prints the option names in CamelCase; older versions print lowercase, so match case-insensitively.
    printf '%s\n' "$out" | grep -Eiq '^permitrootlogin (prohibit-password|without-password)$' &&
        printf '%s\n' "$out" | grep -Eiq '^maxauthtries 4$' &&
        printf '%s\n' "$out" | grep -Eiq '^permitemptypasswords no$' &&
        printf '%s\n' "$out" | grep -Eiq '^passwordauthentication yes$' &&
        printf '%s\n' "$out" | grep -Eiq '^x11forwarding no$' &&
        printf '%s\n' "$out" | grep -Eiq '^kbdinteractiveauthentication no$' &&
        printf '%s\n' "$out" | grep -Eiq '^clientaliveinterval 300$' &&
        printf '%s\n' "$out" | grep -Eiq '^clientalivecountmax 2$' &&
        printf '%s\n' "$out" | grep -Eiq '^logingracetime 30$' ||
        { printf '%s\n' "$out"; return 1; }
}
test_command "sshd accepts the hardening drop-in" "sshd_config_ok"
test_command "Kernel module signatures are enforced at boot" "[ \"\$(cat /sys/module/module/parameters/sig_enforce)\" = Y ] || [ \"\$(cat /sys/module/module/parameters/sig_enforce)\" = 1 ]"
test_command "kexec is disabled at boot" "[ \"\$(cat /proc/sys/kernel/kexec_load_disabled)\" = 1 ]"

if grep -q '^ID=acornos$' /etc/os-release; then
    section_header "AcornOS"
    test_command "Compressed swap in RAM is active" "grep -q '^/dev/zram' /proc/swaps"
    test_command "The swap service is on" "svc_enabled swap && svc_running swap"
    # auditctl stops at the first rule it cannot load; this watch comes late in the file.
    test_command "The audit rules are loaded" "auditctl -l | grep -Eq '(-w |dir=|path=)/etc/audit/? ' || { auditctl -l; false; }"
fi

if grep -q '^ID=emberos$' /etc/os-release; then
    section_header "EmberOS"
    test_command "The boot entry requests integrity lockdown" "tr ' ' '\\n' < /proc/cmdline | grep -qx lockdown=integrity"
    test_command "Kernel lockdown is integrity" "grep -q '\\[integrity\\]' /sys/kernel/security/lockdown"
    test_command "recmcp is installed with its agent configuration" "command -v recmcp >/dev/null && recmcp --version >/dev/null 2>&1 && test -f /etc/codex/config.toml"
    if [ -x /usr/bin/nmcli ]; then
        section_header "EmberOS server"
        test_command "NetworkManager is enabled and active" "systemctl is-enabled NetworkManager.service && systemctl is-active --quiet NetworkManager.service"
        test_command "Wired networking is visible to NetworkManager" "nmcli -t -f TYPE device | grep -qx ethernet"
        # recfirewall is enabled with a link in /usr, not in /etc.
        test_command "recfirewall is enabled and active" "test -L /usr/lib/systemd/system/sysinit.target.wants/recfirewall.service && systemctl is-active --quiet recfirewall.service"
        test_command "The firewall's rules are in force and locked" "s=\$(recfirewall state --json) && printf '%s' \"\$s\" | grep -Eq '\"active\": ?\"matches\"' && printf '%s' \"\$s\" | grep -Eq '\"locked\": ?true'"
        test_command "The firewall opens SSH" "s=\$(recfirewall check 22/tcp --json) && ! printf '%s' \"\$s\" | grep -Eq '\"cause\": ?\"no_opening\"'"
        test_command "The firewall leaves port 9090 closed" "! grep -q '9090' /etc/recfirewall.toml"
        test_command "firewalld is gone" "! command -v firewall-cmd && ! pidof -x firewalld"
        test_command "recweb socket is enabled and recweb is not running yet" "systemctl is-enabled recweb.socket && systemctl is-active --quiet recweb.socket && ! systemctl is-active --quiet recweb.service"
        test_command "restic is installed" "command -v restic >/dev/null && restic version >/dev/null"
        restic_roundtrip() {
            d=$(mktemp -d /var/tmp/restic-test.XXXXXX) || return 1
            mkdir -p "$d/src" "$d/restore"
            printf 'ember-backup-test\n' > "$d/src/file.txt"
            RESTIC_PASSWORD=test-only restic --no-cache -r "$d/repo" init >/dev/null 2>&1 || { rm -rf "$d"; return 1; }
            RESTIC_PASSWORD=test-only restic --no-cache -r "$d/repo" backup "$d/src" >/dev/null 2>&1 || { rm -rf "$d"; return 1; }
            RESTIC_PASSWORD=test-only restic --no-cache -r "$d/repo" restore latest --target "$d/restore" >/dev/null 2>&1 || { rm -rf "$d"; return 1; }
            got=$(find "$d/restore" -type f -name file.txt -exec cat {} \;)
            rm -rf "$d"
            [ "$got" = ember-backup-test ]
        }
        test_command "restic backs up and restores a file" "restic_roundtrip"
    fi
fi

if [ -x /usr/bin/reclogind ]; then
    section_header "Login screen: the guest"
    # reclogind logs the setting once at its start, which can come after the
    # serial login: wait up to 60 seconds for the line.
    guest_off_logged() {
        i=0
        while [ "$i" -lt 60 ]; do
            reclogin_log | grep -q 'the Guest entry is switched off' && return 0
            sleep 1
            i=$((i + 1))
        done
        echo "reclogind's log has no 'the Guest entry is switched off':"
        reclogin_log | tail -n 20
        return 1
    }
    # The first rule file polkit reads: base names across its four folders,
    # in byte order.
    first_polkit_rule() {
        for d in /etc/polkit-1/rules.d /run/polkit-1/rules.d /usr/local/share/polkit-1/rules.d /usr/share/polkit-1/rules.d; do
            ls -1A "$d" 2>/dev/null
        done | grep '\.rules$' | LC_ALL=C sort | head -n 1
    }
    test_command "The guest is off by default" \
        "! grep -Eq '^[[:space:]]*guest[[:space:]]*=[[:space:]]*(on|yes|true)' /etc/reclogin.conf 2>/dev/null && guest_off_logged"
    test_command "The guest's polkit rule is read first" \
        "[ \"\$(first_polkit_rule)\" = 00-reclogin-guest.rules ] || { echo \"first: \$(first_polkit_rule)\"; false; }"
fi

section_header "Crash records"
# A shell of the ordinary user that ends itself as a bad pointer would. The
# record may come after it has ended: wait up to 30 seconds.
crash_recorded() {
    setpriv --reuid 1000 --regid 1000 --clear-groups sh -c 'kill -SEGV $$' &
    crashed=$!
    wait "$crashed"
    i=0
    until crash_record "$crashed"; do
        [ "$i" -lt 30 ] || { crash_diagnose "$crashed"; return 1; }
        sleep 1
        i=$((i + 1))
    done
}
test_command "A crash of the user's program is recorded, with its core" "crash_recorded"

section_header "Installed System Separation"
test_command "Recipe setup program is installed" "test -x /usr/libexec/recipe-system-setup"
test_command "Live helper is absent" "test ! -e /usr/local/bin/live-help"
test_command "Live shell profile is absent" "test ! -e /etc/profile.d/20-live-shell.sh"
test_command "Live serial test profile is absent" "test ! -e /etc/profile.d/99-serial-test.sh"
test_command "Live serial autologin is absent" "test ! -e /usr/local/bin/serial-autologin"
test_command "Consoles ask for a password" "! svc_autologin"
test_command "No empty root password" "! grep -q '^root::' /etc/shadow"

report_results "Installed Boot"
