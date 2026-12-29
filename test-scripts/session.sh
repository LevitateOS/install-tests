#!/bin/sh
# Session: the user scenario logs in at the login screen of a desktop install
# made through the install screen. Runs on the installed system after a root
# login on the serial console, once per phase; the harness types at the login
# screen through the VM's keyboard between the phases.
#   SCENARIO_SESSION_PHASE  greeter: before any key; the session checks must FAIL
#                           session: after the login; they must hold, and the
#                                    privilege tool asks for the password
#                           refused: after a wrong password; no session, the
#                                    login screen still up
#   SCENARIO_USER           the user (scenario)
#   SCENARIO_USER_PASSWORD  its throwaway password (masked in the harness's logs)
#   SCENARIO_DESKTOP        plasma or lxqt
# Only programs both images ship: loginctl (systemd, or elogind on AcornOS),
# /proc reads, test -S; the Plasma checks also use secret-tool and busctl. No pw-cli: neither image ships it.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"

: "${SCENARIO_SESSION_PHASE:?SCENARIO_SESSION_PHASE is not set}"
: "${SCENARIO_USER:?SCENARIO_USER is not set}"
: "${SCENARIO_DESKTOP:?SCENARIO_DESKTOP is not set}"
: "${SCENARIO_PRIVILEGE:?SCENARIO_PRIVILEGE is not set}"

GREETER=/usr/bin/reclogin-greeter
USER_ID=$(id -u "$SCENARIO_USER" 2>/dev/null)
RUNTIME="/run/user/$USER_ID"

# Wait up to 60 seconds for the command $1, then run it once more for its output.
eventually() {
    i=0
    while [ "$i" -lt 60 ]; do
        eval "$1" >/dev/null 2>&1 && return 0
        sleep 1
        i=$((i + 1))
    done
    eval "$1"
}

# The pids whose program is called $1 (the file name of /proc/PID/exe), one per line.
pids_named() {
    for d in /proc/[0-9]*; do
        exe=$(readlink "$d/exe" 2>/dev/null) || continue
        [ "${exe##*/}" = "$1" ] && echo "${d#/proc/}"
    done
    return 0
}

# A process called $1 runs with real user id $2 (any user when $2 is empty).
runs() {
    for pid in $(pids_named "$1"); do
        [ -z "$2" ] && return 0
        uid=$(awk '/^Uid:/ { print $2 }' "/proc/$pid/status" 2>/dev/null)
        [ "$uid" = "$2" ] && return 0
    done
    echo "no $1 runs${2:+ as uid $2}"
    return 1
}

has_session() {
    loginctl list-sessions --no-legend 2>/dev/null | awk '{ print $3 }' | grep -qx "$SCENARIO_USER"
}

desktop_runs() {
    case "$SCENARIO_DESKTOP" in
        plasma)
            { runs kwin_wayland "$USER_ID" || runs kwin_x11 "$USER_ID"; } && runs plasmashell "$USER_ID"
            ;;
        lxqt)
            { runs Xorg "" || runs Xlibre "" || runs X ""; } && runs lxqt-session "$USER_ID" && runs lxqt-panel "$USER_ID"
            ;;
        *)
            echo "unknown desktop $SCENARIO_DESKTOP"
            return 1
            ;;
    esac
}

sound_runs() {
    runs pipewire "$USER_ID" && runs wireplumber "$USER_ID" && test -S "$RUNTIME/pipewire-0" && test -S "$RUNTIME/pulse/native"
}

greeter_runs() {
    [ -n "$(pids_named "${GREETER##*/}")" ]
}

# The user is in the admin group (wheel), which the privilege tool's rule names.
in_wheel() {
    id -nG "$SCENARIO_USER" | tr ' ' '\n' | grep -qx wheel
}

# doas, read as root (/etc/doas.conf is 0440 root): the rule for the admin group
# asks for a password (`permit persist :wheel`) and no rule says nopass. doas
# reads a password only from a terminal, so the rule, not a live prompt, shows
# that it asks for and takes the user's password.
doas_rule_asks() {
    conf=${SCENARIO_PRIVILEGE_CONFIG:-/etc/doas.conf}
    grep -Eq '^[[:space:]]*permit[[:space:]]+persist[[:space:]]+:wheel([[:space:]]|$)' "$conf" || return 1
    ! grep -Ev '^[[:space:]]*(#|$)' "$conf" |
        grep -Eq '^[[:space:]]*permit[[:space:]].*[[:space:]]nopass([[:space:]]|$)'
}

# A password is needed to become root.
admin_asks_password() {
    case "$SCENARIO_PRIVILEGE" in
        sudo)
            ! su - "$SCENARIO_USER" -c 'sudo -k; sudo -n true' >/dev/null 2>&1
            ;;
        doas)
            doas_rule_asks
            ;;
    esac
}

# The user's password is taken.
admin_takes_password() {
    case "$SCENARIO_PRIVILEGE" in
        sudo)
            printf '%s\n' "$SCENARIO_USER_PASSWORD" | su - "$SCENARIO_USER" -c 'sudo -k; sudo -S -p "" true' >/dev/null 2>&1
            ;;
        doas)
            in_wheel && doas_rule_asks
            ;;
    esac
}

# $1 as the user, on the user's own D-Bus.
as_user() {
    su - "$SCENARIO_USER" -c "export XDG_RUNTIME_DIR=$RUNTIME DBUS_SESSION_BUS_ADDRESS=unix:path=$RUNTIME/bus; $1"
}

# A secret goes in and comes back, with nothing to set up or answer first.
secret_kept_lxqt() {
    local pid bus
    for p in $(pids_named lxqt-session); do
        if [ "$(awk '/^Uid:/ { print $2 }' "/proc/$p/status" 2>/dev/null)" = "$USER_ID" ]; then pid=$p; break; fi
    done
    [ -n "$pid" ] || { echo "no lxqt-session runs as uid $USER_ID"; return 1; }
    bus=$(tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | sed -n 's/^DBUS_SESSION_BUS_ADDRESS=//p' | head -n 1)
    [ -n "$bus" ] || { echo "no DBUS_SESSION_BUS_ADDRESS in lxqt-session"; return 1; }
    as_user "DBUS_SESSION_BUS_ADDRESS='$bus' bash -c 'printf hello | timeout 20 secret-tool store --label=test app levitate-test'" &&
        [ "$(as_user "DBUS_SESSION_BUS_ADDRESS='$bus' timeout 20 secret-tool lookup app levitate-test")" = hello ] &&
        as_user "DBUS_SESSION_BUS_ADDRESS='$bus' timeout 20 secret-tool clear app levitate-test"
}

secret_kept() {
    as_user "printf hello | timeout 20 secret-tool store --label=test app levitate-test" &&
        [ "$(as_user 'timeout 20 secret-tool lookup app levitate-test')" = hello ] &&
        as_user "timeout 20 secret-tool clear app levitate-test"
}

# D-Bus starts recsecret for the Secret Service when nothing runs it, as after
# an automatic login, where PAM has no password to open the store with.
secrets_start_on_demand() {
    for pid in $(pids_named recsecret); do kill "$pid"; done
    eventually '! runs recsecret "$USER_ID"' >/dev/null || { echo "recsecret does not stop"; return 1; }
    # The answer is `u 1` for started, `u 2` for already running.
    started=$(as_user "timeout 30 busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus StartServiceByName su org.freedesktop.secrets 0") || return 1
    [ "$started" = "u 1" ] && runs recsecret "$USER_ID"
}

scenario_header "Session ($SCENARIO_SESSION_PHASE)"

section_header "The user"
test_command "The user $SCENARIO_USER exists" "[ -n \"$USER_ID\" ]"

case "$SCENARIO_SESSION_PHASE" in
    greeter)
        section_header "Before any key: the session checks fail"
        test_command "The login screen runs" "eventually greeter_runs"
        test_command "No session for $SCENARIO_USER yet" "! has_session"
        test_command "No $SCENARIO_DESKTOP desktop of $SCENARIO_USER yet" "! desktop_runs"
        test_command "No PipeWire of $SCENARIO_USER yet" "! sound_runs"
        ;;
    session)
        section_header "Logged in"
        test_command "A session for $SCENARIO_USER" "eventually has_session"
        test_command "$RUNTIME exists" "eventually 'test -d $RUNTIME'"
        test_command "The $SCENARIO_DESKTOP desktop runs" "eventually desktop_runs"
        test_command "PipeWire and WirePlumber run, $RUNTIME/pipewire-0 and $RUNTIME/pulse/native are sockets" "eventually sound_runs"
        test_command "No login screen is left" "eventually '! greeter_runs'"
        if [ "$SCENARIO_DESKTOP" = plasma ]; then
            section_header "Secrets"
            test_command "secret-tool stores, reads and clears a secret (org.freedesktop.secrets)" "eventually secret_kept"
            test_command "org.freedesktop.secrets starts on demand" "secrets_start_on_demand"
        elif [ "$SCENARIO_DESKTOP" = lxqt ] && command -v secret-tool >/dev/null 2>&1; then
            section_header "Secrets"
            test_command "secret-tool stores, reads and clears a secret (gnome-keyring / org.freedesktop.secrets)" "eventually secret_kept_lxqt"
        fi
        section_header "Administrator"
        if [ "$SCENARIO_PRIVILEGE" = doas ]; then
            test_command "doas asks $SCENARIO_USER for a password (rule 'permit persist :wheel', no nopass; read as root, not a live prompt)" "admin_asks_password"
            test_command "doas takes the password of $SCENARIO_USER ($SCENARIO_USER is in wheel, which that rule names)" "admin_takes_password"
        else
            test_command "sudo asks $SCENARIO_USER for a password" "admin_asks_password"
            test_command "sudo takes the password of $SCENARIO_USER" "admin_takes_password"
        fi
        ;;
    refused)
        section_header "A wrong password"
        test_command "No session for $SCENARIO_USER" "! has_session"
        test_command "The login screen still runs" "eventually greeter_runs"
        ;;
    *)
        test_command "SCENARIO_SESSION_PHASE is greeter, session or refused" "false"
        ;;
esac

report_results "Session"
