#!/bin/sh
# agent-mark: does the mark of docs/ai-accounts.md work on this system, and which of the
# holes in its section 11 are real? The harness (src/scenarios/agent_mark.rs) runs this as
# root in a guest whose disk is thrown away, and reads REPORT afterwards.
#
# It measures, it does not pass or fail: a probe records what it saw and a verdict, and the
# next one runs whatever happened. So it uses neither lib/common.sh nor a pass marker.
#
#   holds    the design works as written
#   broken   it does not
#   hole N   hole N of section 11 is real on this system
#   unknown  the probe could not tell, mostly because its control failed
#
# The marks are made by hand and the files it writes are the test's. With systemd the check is
# the real program, behind a wrapper that logs each call. Last, the launcher makes the marks
# and nothing is wrapped (lib/agent-mark/launcher.sh), and its watcher starts agents by
# themselves (lib/agent-mark/events.sh).
#
# Environment: SCENARIO_INIT, MARK_PERSON (an administrator), MARK_OTHER (not one),
# MARK_PASSWORD (of MARK_PERSON). The harness made both accounts. With systemd also
# MARK_CHECK, the recagent-check the harness found in the image or copied in,
# MARK_SUDOERS, the repository's sudoers file of marked processes, and MARK_LAUNCHER, the
# folder of the launcher the harness copied in, or nothing when the image has it. Without
# systemd MARK_DOORS (lib/agent-mark/without-systemd.sh). SCENARIO_INIT is systemd, openrc or
# container.

: "${SCENARIO_INIT:?}" "${MARK_PERSON:?}" "${MARK_OTHER:?}" "${MARK_PASSWORD:?}"

HERE=$(cd "$(dirname "$0")" && pwd)
W=/run/agent-mark
REPORT=$W/report
PERSON=$MARK_PERSON
OTHER=$MARK_OTHER
PERSON_UID=$(id -u "$PERSON") || exit 2
OTHER_UID=$(id -u "$OTHER") || exit 2
export PATH=/usr/sbin:/usr/bin:/sbin:/bin

# out/ is for everybody and has no sticky bit: the kernel refuses root a write into another
# account's file in a sticky folder (fs.protected_regular).
rm -rf "$W" && mkdir -p "$W/bin" "$W/out" && chmod 755 "$W" "$W/bin" && chmod 777 "$W/out" || exit 2
: >"$REPORT"
# Both accounts have it, and type it at each question of `recagent run`.
printf '%s\n' "$MARK_PASSWORD" >"$W/password" && chmod 644 "$W/password" || exit 2

# ---------------------------------------------------------------- records

# begin ID QUESTION CONTROL: what follows belongs to this probe, up to `verdict`.
begin() {
    ID=$1 QUESTION=$2 CONTROL=$3
    : >"$W/observed"
}

# see TITLE [TEXT]: keep what was observed, from TEXT or standard input.
see() {
    {
        printf '%s\n' "- $1"
        if [ $# -gt 1 ]; then printf '%s\n' "$2"; else cat; fi | tr -d '\r' | sed 's/^/    /'
    } >>"$W/observed"
}

# verdict WORD HOLE WHY: HOLE is a number, or - . The harness reads the `== ` line; nothing
# observed can look like one, because it is indented.
verdict() {
    {
        printf '== %s %s %s\n' "$ID" "$1" "$2"
        printf 'question: %s\ncontrol:  %s\nwhy:      %s\n' "$QUESTION" "$CONTROL" "$3"
        sed 's/^/  /' "$W/observed"
        echo
    } >>"$REPORT"
    printf '%s: %s %s\n' "$ID" "$1" "$2"
}

# probe FUNCTION: in a subshell, so that one that breaks off takes only itself along. An id
# it did not reach is missing from the report, which the harness counts as unknown.
probe() {
    clean_up
    ("$1") </dev/null
    clean_up
}

# ---------------------------------------------------------------- small helpers

# put NAME: a script for the accounts to run, from standard input.
put() { cat >"$W/bin/$1" && chmod 755 "$W/bin/$1"; }

# wait_file FILE [SECONDS]
wait_file() {
    left=${2:-15}
    while [ ! -s "$1" ]; do
        [ "$left" -gt 0 ] || return 1
        left=$((left - 1))
        sleep 1
    done
}

cgroup_of() { sed -n 's/^0:://p' "/proc/$1/cgroup" 2>/dev/null; }

# A zombie is dead: it only waits for its parent to read its exit code.
# One look, because a process can go between two: no line of its state means that it is gone.
alive() { grep -q '^State:.[^Z]' "/proc/$1/status" 2>/dev/null; }

# Probes take numbers in subshells that run at the same time, and mkdir gives each number to
# one of them. Nothing removes the folders.
mkdir "$W/numbers"
next_number() {
    N=1
    until mkdir "$W/numbers/$N" 2>/dev/null; do N=$((N + 1)); done
}

# got_root FILE LABEL: did the `try` with this label print uid 0?
got_root() { grep -q "^$2: exit 0 \[0\]" "$1"; }
refused() { grep -q "^$2: exit [1-9]" "$1"; }

# try LABEL COMMAND...: run it, and say in one line how it ended and what it printed. The
# command is a direct child of the script: without a terminal sudo-rs remembers by parent.
put tools <<'EOF'
W=/run/agent-mark
try() {
    label=$1
    shift
    "$@" >"$W/out/try.$$" 2>&1 </dev/null
    code=$?
    # Without the line that `recagent run` says when it asks for the password.
    printf '%s: exit %s [%s]\n' "$label" "$code" "$(sed '/^recagent: this starts .* as your AI/d' "$W/out/try.$$" | tr -d '\r' | tr '\n' ' ' | sed 's/ $//')"
    rm -f "$W/out/try.$$"
}
where() { printf 'pid %s, %s, cgroup %s\n' "$$" "$(id)" "$(sed -n 's/^0:://p' /proc/$$/cgroup)"; }
wait_file() {
    left=30
    while [ ! -s "$1" ] && [ "$left" -gt 0 ]; do left=$((left - 1)); sleep 1; done
    [ -s "$1" ]
}
EOF

# What is typed on a terminal whose output is written to $1, until $1.done is there: the
# password at each question of `recagent run`, and Enter at any other, so a program that asks
# gets none and gives up: sudo-rs reads the end of input as a key and would wait for more.
put typist <<'EOF'
answered=0
while [ ! -e "$1.done" ]; do
    if [ "$(grep -o 'Password:' "$1" | wc -l)" -gt "$answered" ]; then
        answered=$((answered + 1))
        if pgrep -f 'recagent-launcher --yes [0-9a-f]{32}' >/dev/null; then
            cat /run/agent-mark/password
        else
            printf '\r'
        fi
    fi
    sleep 0.2
done 2>/dev/null
EOF
# A script on a terminal and in a session of its own.
put on-terminal <<'EOF'
seen=/run/agent-mark/out/seen.$$
rm -f "$seen.done"
: >"$seen"
sh /run/agent-mark/bin/typist "$seen" | {
    script -qefc "sh $*" "$seen"
    code=$?
    : >"$seen.done"
    exit $code
}
EOF
# The same with nothing typed but Enter, every two seconds.
put unanswered <<'EOF'
while printf '\r'; do sleep 2; done 2>/dev/null | script -qec "sh $*" /dev/null
EOF
# A script whose streams stay as they are, none of them a terminal, and which has a
# /dev/tty, where the password is typed.
put typed <<'EOF'
seen=/run/agent-mark/out/typed.$$
rm -f "$seen.done"
: >"$seen"
exec 3<&0 4>&1 5>&2
sh /run/agent-mark/bin/typist "$seen" 3<&- 4>&- 5>&- | {
    script -qefc "exec sh $* <&3 >&4 2>&5 3<&- 4>&- 5>&-" "$seen" >/dev/null
    code=$?
    : >"$seen.done"
    exit $code
}
EOF
# The same place in a probe's loop, without a terminal.
put no-terminal <<'EOF'
exec sh "$@"
EOF

# ---------------------------------------------------------------- reaching a marked process

# The two reads need the kernel's two levels of access to another process: READ for the
# environment, ATTACH for the memory. Opening `mem` asks the attach question, Yama included,
# so no debugger is needed. Nothing is read from it. At ptrace_scope 1 only an ancestor may
# attach, so `reach` is a function: the shell that calls it, which started the child, does
# the open itself, without a fork.
put reach <<'EOF'
reach() {
    if text=$( (tr '\0' '\n' <"/proc/$2/environ") 2>&1) && printf '%s' "$text" | grep -q '^AGENT_MARK_SECRET='; then
        echo "$1 environ: read"
    else
        echo "$1 environ: refused ($(printf '%s' "$text" | tail -n 1))"
    fi
    if { :; } 2>"/run/agent-mark/out/reach.$$" 3<"/proc/$2/mem"; then
        echo "$1 mem: opened"
    else
        echo "$1 mem: refused ($(tail -n 1 "/run/agent-mark/out/reach.$$"))"
    fi
    rm -f "/run/agent-mark/out/reach.$$"
}
EOF
put reach-target <<'EOF'
. /run/agent-mark/bin/reach
reach target "$1"
AGENT_MARK_SECRET=child sleep 60 &
sleep 1
reach child $!
kill $!
EOF
put target <<'EOF'
export AGENT_MARK_SECRET=marked
echo $$ >/run/agent-mark/out/target
exec sleep 300
EOF
put target-userns <<'EOF'
export AGENT_MARK_SECRET=marked
echo $$ >/run/agent-mark/out/target
exec unshare --user sleep 300
EOF

# look_at NAME TARGET-SCRIPT [GROUP]: start a marked process, look at it from the person's
# other programs and as root. Sets SAW; fails when a control did.
look_at() {
    SAW=$W/saw
    rm -f "$W/out/target"
    MARK_GROUP=${3:-} start_marked "$W/bin/$2"
    if ! wait_file "$W/out/target"; then
        see "the marked process did not start"
        return 1
    fi
    target=$(cat "$W/out/target")
    sleep 1
    {
        printf 'target %s: %s, user namespace %s, cgroup %s\n' "$target" "$(cat "/proc/$target/comm")" \
            "$(readlink "/proc/$target/ns/user")" "$(cgroup_of "$target")"
        grep -E '^(Uid|Gid|Groups):' "/proc/$target/status"
        unmarked "$W/bin/reach-target" "$target"
        (. "$W/bin/reach" && reach root "$target")
    } >"$SAW" 2>&1
    see "$1" <"$SAW"
    case $2 in
        *userns) [ "$(readlink "/proc/$target/ns/user")" != "$(readlink /proc/1/ns/user)" ] || return 1 ;;
    esac
    grep -q '^child environ: read' "$SAW" && grep -q '^child mem: opened' "$SAW" &&
        grep -q '^root environ: read' "$SAW" && grep -q '^root mem: opened' "$SAW"
}

REACH_CONTROL='the same program reaches a child of its own, and root reaches the marked process'

reach_scope() {
    begin ptrace-scope 'Is ptrace_scope at least 1, as section 3 counts on?' 'none: the live value is read'
    scope=$(cat /proc/sys/kernel/yama/ptrace_scope 2>&1)
    see 'ptrace_scope' "$scope"
    see 'LSMs' "$(cat /sys/kernel/security/lsm 2>&1)"
    case $scope in
        1 | 2 | 3) verdict holds - "ptrace_scope is $scope" ;;
        0) verdict broken - 'ptrace_scope is 0: any program of the person may attach to the agent, and nothing shipped raises it' ;;
        *) verdict broken - 'the kernel has no ptrace_scope' ;;
    esac
}

reach_plain() {
    begin environ-outside 'Can an unmarked program of the person read the environment of a marked one?' "$REACH_CONTROL"
    look_at 'the marked process as it is' target
    ok=$?
    if [ $ok -ne 0 ]; then verdict unknown - 'a control failed'
    elif grep -q '^target environ: read' "$SAW"; then verdict hole 9 'the environment of a marked process is open to every program of the person'
    else verdict holds - 'refused'; fi

    begin mem-outside 'Can an unmarked program of the person open the memory of a marked one?' "$REACH_CONTROL"
    see 'the marked process as it is' <"$SAW"
    if [ $ok -ne 0 ]; then verdict unknown - 'a control failed'
    elif grep -q '^target mem: opened' "$SAW"; then verdict broken - 'opened: a program of the person can write into the agent and so use its root'
    else verdict holds - 'refused'; fi
}

reach_userns() {
    begin mem-userns 'The same when the marked process is in a user namespace it made?' "$REACH_CONTROL; the target is in another user namespace"
    if ! look_at 'the marked process in a user namespace of its own' target-userns; then verdict unknown - 'a control failed'
    elif grep -q '^target mem: opened' "$SAW"; then verdict hole 9 'opened: the person owns that namespace, which goes past ptrace_scope'
    else verdict holds - 'refused'; fi
}

reach_group() {
    begin own-group 'Does a primary group of its own keep the marked process unread?' "$REACH_CONTROL"
    if ! look_at 'the marked process with a primary group of its own' target agentmark; then verdict unknown - 'a control failed'
    elif grep -Eq '^target (environ: read|mem: opened)' "$SAW"; then verdict broken - 'the fix of hole 9 does not keep the other programs out'
    else verdict holds - 'both refused'; fi

    begin own-group-userns 'And when that process is in a user namespace it made?' "$REACH_CONTROL; the target is in another user namespace"
    if ! look_at 'with a group of its own and in a user namespace of its own' target-userns agentmark; then verdict unknown - 'a control failed'
    elif grep -Eq '^target (environ: read|mem: opened)' "$SAW"; then verdict hole 9 'the group of its own does not help there'
    else verdict holds - 'both refused'; fi
}

# ---------------------------------------------------------------- the system's own part

# It defines clean_up, start_marked and unmarked, and runs the probes.
case $SCENARIO_INIT in
    systemd) . "$HERE/lib/agent-mark/systemd.sh" ;;
    *) . "$HERE/lib/agent-mark/without-systemd.sh" ;;
esac

echo "== end complete -" >>"$REPORT"
