#!/bin/sh
# Suspend-lock: the logged-in session of a desktop install made through the
# install screen, before and after a suspend and wake. Runs on the installed
# system after a root login on the serial console, once per phase; the harness
# types at the login and lock screens through the VM's keyboard, suspends with
# `loginctl suspend` on this console and wakes the domain with
# `virsh dompmwakeup` between the phases.
#   SCENARIO_SUSPENDLOCK_PHASE  unlocked: after a login or an unlock; the
#                               session runs with its desktop and sound, and
#                               is not locked (fails while it is)
#                               locked: after the wake or a lock; the session
#                               still runs, and is locked
#   SCENARIO_USER               the user (scenario)
#   SCENARIO_DESKTOP            plasma or lxqt
# Only programs both images ship: loginctl (systemd, or elogind on AcornOS),
# /proc reads, test -S. No pw-cli: neither image ships it.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"

: "${SCENARIO_SUSPENDLOCK_PHASE:?SCENARIO_SUSPENDLOCK_PHASE is not set}"
: "${SCENARIO_USER:?SCENARIO_USER is not set}"
: "${SCENARIO_DESKTOP:?SCENARIO_DESKTOP is not set}"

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

session_id() {
    loginctl list-sessions --no-legend 2>/dev/null | awk -v user="$SCENARIO_USER" '$3 == user { print $1; exit }'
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

# LevitateOS (Plasma): logind marks the session locked and kscreenlocker shows
# its greeter as the user (the daemon is /usr/libexec/kscreenlocker_greet).
levitate_locked() {
    sid=$(session_id)
    [ -n "$sid" ] || { echo "no session for $SCENARIO_USER"; return 1; }
    loginctl show-session "$sid" -p LockedHint 2>/dev/null | grep -qx "LockedHint=yes" || return 1
    runs kscreenlocker_greet "$USER_ID"
}

# AcornOS (LXQt): XScreenSaver answers "screen locked since" (its -time line).
# DISPLAY and XAUTHORITY come from the environment of the user's lxqt-session:
# reclogin starts the X server with a fresh authority file per session
# (tools/reclogin/src/bin/reclogind/xserver.rs), so no fixed path is read.
display_env() {
    pid=""
    for p in $(pids_named lxqt-session); do
        uid=$(awk '/^Uid:/ { print $2 }' "/proc/$p/status" 2>/dev/null)
        if [ "$uid" = "$USER_ID" ]; then pid=$p; break; fi
    done
    [ -n "$pid" ] || { echo "no lxqt-session runs as uid $USER_ID"; return 1; }
    XS_DISPLAY=$(tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | sed -n 's/^DISPLAY=//p' | head -n 1)
    XS_XAUTHORITY=$(tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | sed -n 's/^XAUTHORITY=//p' | head -n 1)
    [ -n "$XS_DISPLAY" ] && [ -n "$XS_XAUTHORITY" ]
}

xs_time() {
    display_env || return 1
    su - "$SCENARIO_USER" -c "DISPLAY='$XS_DISPLAY' XAUTHORITY='$XS_XAUTHORITY' xscreensaver-command -time" 2>&1
}

acorn_locked() {
    xs_time | grep -q "screen locked since"
}

is_locked() {
    case "$SCENARIO_DESKTOP" in
        plasma) levitate_locked ;;
        lxqt) acorn_locked ;;
        *)
            echo "unknown desktop $SCENARIO_DESKTOP"
            return 1
            ;;
    esac
}

scenario_header "Suspend Lock ($SCENARIO_SUSPENDLOCK_PHASE)"

section_header "The user"
test_command "The user $SCENARIO_USER exists" "[ -n \"$USER_ID\" ]"
test_command "A session for $SCENARIO_USER" "eventually has_session"

case "$SCENARIO_SUSPENDLOCK_PHASE" in
    unlocked)
        section_header "Not locked"
        test_command "The $SCENARIO_DESKTOP desktop runs" "eventually desktop_runs"
        test_command "PipeWire and WirePlumber run, $RUNTIME/pipewire-0 and $RUNTIME/pulse/native are sockets" "eventually sound_runs"
        test_command "The session is not locked" "! is_locked"
        ;;
    locked)
        section_header "Locked"
        test_command "The $SCENARIO_DESKTOP desktop still runs" "eventually desktop_runs"
        test_command "The session is locked" "is_locked"
        # XScreenSaver's daemon maps no window: without xscreensaver-gfx the
        # desktop stays visible behind the lock. A check of its own, so that
        # "not locked" above cannot pass for a lock that covers nothing.
        if [ "$SCENARIO_DESKTOP" = lxqt ]; then
            test_command "xscreensaver-gfx covers the screen" "eventually 'runs xscreensaver-gfx \"$USER_ID\"'"
        fi
        ;;
    *)
        test_command "SCENARIO_SUSPENDLOCK_PHASE is unlocked or locked" "false"
        ;;
esac

report_results "Suspend Lock"
