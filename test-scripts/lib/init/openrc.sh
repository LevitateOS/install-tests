# The scenario scripts' service backend for OpenRC: the only place besides
# lib/init/systemd.sh that knows an init system.

svc_level() {
    for level in /etc/runlevels/*; do
        [ -e "$level/$1" ] && return 0
    done
    return 1
}
svc_enabled() { svc_level "$1"; }
svc_running() { rc-service "$1" status >/dev/null 2>&1; }
svc_start() { rc-service "$1" start; }
svc_stop() { rc-service "$1" stop; }
svc_states() { rc-status --format ini sysinit boot default 2>/dev/null; }
# The sysinit, boot and default services that crashed or are not started, one per line.
# Services start in parallel and the console takes a login while some still do,
# so wait for them first (90 s, inside the harness's command budget).
svc_failed() {
    i=0
    while [ "$i" -lt 90 ] && svc_states | grep -q ' = *starting'; do
        sleep 1
        i=$((i + 1))
    done
    rc-status --crashed 2>/dev/null
    svc_states | awk -F' = ' '$2 ~ /starting|stopped|crashed|failed/ { print $1 }'
}
svc_boot_done() { [ "$(rc-status --runlevel 2>/dev/null)" = default ]; }
svc_pid1() { echo init; }
svc_autologin() { grep -qsE -- 'autologin|-n -l' /etc/inittab; }
# What the login screen's reclogind wrote this boot (the service logs it to
# syslog with the tag reclogind), one line per message.
reclogin_log() { { logread 2>/dev/null || cat /var/log/messages 2>/dev/null; } | grep 'reclogind'; }
# Whether the crash of process $1 is in the log, with where it was in the
# program, and its report and core are kept (crash-record).
crash_record() {
    core=$(sed -n "s/.* crash-record: .*\[$1\] core: //p" /var/log/messages | tail -n 1)
    [ -s "$core" ] && [ -s "${core%.core.gz}.txt" ] || return 1
    grep -q "crash-record: .*\[$1\] of user 1000 crashed with SIGSEGV" /var/log/messages &&
        grep -q '^#0 ' "${core%.core.gz}.txt"
}
crash_diagnose() {
    cat /proc/sys/kernel/core_pattern
    grep 'crash-record: ' /var/log/messages | tail -n 3
}
svc_diagnose() {
    rc-service "$1" status
    rc-status --all
}
svc_add_failing() {
    mkdir -p "$1/etc/runlevels/default" &&
    printf '#!/sbin/openrc-run\nstart() {\n\treturn 1\n}\n' > "$1/etc/init.d/$2" &&
    chmod 755 "$1/etc/init.d/$2" &&
    ln -s "/etc/init.d/$2" "$1/etc/runlevels/default/$2"
}
svc_remove() {
    rm "$1/etc/init.d/$2" "$1/etc/runlevels/default/$2"
}
