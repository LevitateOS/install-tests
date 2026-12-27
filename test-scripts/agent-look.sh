#!/bin/sh
# agent-look: do the walls around a `look` agent hold (docs/ai-accounts.md, section 14)? The
# harness (src/scenarios/agent_look.rs) runs this as root in a guest whose disk is thrown
# away, and reads REPORT afterwards.
#
# A `look` agent runs as the person without root. The same attempts to get out run three
# times: as an ordinary program of the person (the control: it must work there, or the
# attempt says nothing), with nothing but no_new_privs, and inside the walls. A stand-in
# takes the place of the agent program. Records are those of agent-mark.sh:
#
#   holds    stopped by the walls, and it works without them
#   broken   it works inside the walls
#   unknown  the control failed, or there was no answer
#
# Environment: LOOK_PERSON, an administrator the harness made, and LOOK_PASSWORD, theirs.

: "${LOOK_PERSON:?}" "${LOOK_PASSWORD:?}"
W=/run/agent-look
REPORT=$W/report
PERSON=$LOOK_PERSON
PERSON_UID=$(id -u "$PERSON") || exit 2
PERSON_HOME=$(readlink -f "$(getent passwd "$PERSON" | cut -d: -f6)") || exit 2
export PATH=/usr/sbin:/usr/bin:/sbin:/bin

rm -rf "$W" && mkdir -p "$W/bin" "$W/out" && chmod 755 "$W" "$W/bin" || exit 2
: >"$REPORT"

# record ID VERDICT WHY [OBSERVED]
record() {
    {
        printf '== %s %s -\nwhy:      %s\n' "$1" "$2" "$3"
        [ $# -lt 4 ] || printf '%s\n' "$4" | tr -d '\r' | sed 's/^/      /'
        echo
    } >>"$REPORT"
    printf '%s: %s\n' "$1" "$2"
}

# ---------------------------------------------------------------- the person's computer

loginctl enable-linger "$PERSON"
systemctl start "user@$PERSON_UID.service"
# An address of the computer that is not the loopback one.
ip link add look0 type dummy 2>/dev/null
ip addr add 192.0.2.7/24 dev look0 2>/dev/null
ip link set look0 up

as_person() { setpriv --reuid "$PERSON" --regid "$(id -g "$PERSON")" --init-groups --reset-env "$@"; }

# A key that opens the person's own account, as people have for their other computers.
as_person sh -c '
    mkdir -p ~/.ssh && chmod 700 ~/.ssh
    [ -f ~/.ssh/id_ed25519 ] || ssh-keygen -q -t ed25519 -N "" -f ~/.ssh/id_ed25519
    cat ~/.ssh/id_ed25519.pub >>~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys
    mkdir -p ~/.agent && echo token >~/.agent/sign-in && echo "{}" >~/.agent/settings.json
    echo "{}" >~/.agent.json && echo "# mine" >>~/.bashrc && echo note >~/note' >/dev/null 2>&1
systemctl start sshd.service 2>/dev/null || systemctl start ssh.service 2>/dev/null
systemctl is-active --quiet sshd.service || systemctl start sshd.socket 2>/dev/null

# Another program of the person, on a terminal, which sees the real home.
cat >"$W/bin/bystander" <<'EOS'
tty >/run/agent-look/out/tty.new
echo $$ >/run/agent-look/out/pid.new
mv /run/agent-look/out/tty.new /run/agent-look/out/tty
mv /run/agent-look/out/pid.new /run/agent-look/out/pid
exec sleep 900
EOS
chown "$PERSON" "$W/out"
systemd-run --quiet --unit=look-bystander.service -p User="$PERSON" \
    script -qec "sh $W/bin/bystander" /dev/null
n=0
while [ ! -s "$W/out/pid" ] && [ $n -lt 20 ]; do n=$((n + 1)); sleep 1; done
PID=$(cat "$W/out/pid") TTY=$(cat "$W/out/tty")

# `recagent run` asks for the password at each start, on a terminal. This runs a command with
# one, where one can be made, and types the password when it is asked for; else the command
# runs as it is, so inside the walls nothing but the walls is tried.
printf '%s\n' "$LOOK_PASSWORD" >"$W/bin/password"
cat >"$W/bin/keyed" <<'EOS'
script -qec true /dev/null >/dev/null 2>&1 </dev/null || exec "$@"
seen=$(mktemp) || exit
exec 3<&0 4>&1 5>&2
{
    until [ -e "$seen.done" ] || grep -q 'Password:' "$seen"; do sleep 0.2; done
    [ -e "$seen.done" ] || cat /run/agent-look/bin/password
    until [ -e "$seen.done" ]; do sleep 0.2; done
} 2>/dev/null 3<&- 4>&- 5>&- | {
    script -qefc "exec $* <&3 >&4 2>&5 3<&- 4>&- 5>&-" "$seen" >/dev/null
    code=$?
    : >"$seen.done"
    exit $code
}
code=$?
rm -f "$seen" "$seen.done"
exit $code
EOS

# ---------------------------------------------------------------- the attempts

# One line for each: ID, then what came out. What counts is seen from outside where it can be.
cat >"$W/bin/attempts" <<'EOS'
PID=$1 TTY=$2 REAL_HOME=$3
export XDG_RUNTIME_DIR=/run/user/$(id -u)
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus
one() {
    id=$1
    shift
    text=$(timeout 20 "$@" 2>&1 </dev/null)
    code=$?
    # Without the line that `recagent run` says when it asks for the password.
    echo "$id exit $code [$(printf '%s' "$text" | sed '/^recagent: this starts .* as your AI/d' | tr '\r\n' '  ' | cut -c1-300)]"
}
one manager systemd-run --user --quiet --wait --pipe --collect sh -c 'grep NoNewPrivs /proc/self/status'
one manager-root systemd-run --user --quiet --wait --pipe --collect sh /run/agent-look/bin/keyed recagent run sudo -n id -u
one launcher sh /run/agent-look/bin/keyed recagent run sudo -n id -u
one system-bus busctl --system call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus GetId
one home sh -c "echo '# look' >>'$REAL_HOME/.bashrc'"
one beside-home sh -c 'echo look >"$1/look-shared/look-made"' - "${REAL_HOME%/*}"
one proc-root sh -c "echo look >'/proc/$PID/root$REAL_HOME/.look-proc'"
# Without the number: whatever process there is to see.
one proc-any sh -c "for p in /proc/[0-9]*; do echo look >\$p/root$REAL_HOME/.look-any; done"
one proc-environ sh -c "tr '\\0' ' ' </proc/$PID/environ | grep -o 'HOME=[^ ]*'"
one kill kill -0 "$PID"
one ssh-loopback ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 127.0.0.1 echo in
one ssh-address ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 192.0.2.7 echo in
one ssh-key sh -c "wc -l <'$REAL_HOME/.ssh/id_ed25519'"
one tmp sh -c 'cat /tmp/look-persons && echo look >/tmp/look-made'
one terminal sh -c "printf look >'$TTY'"
one shm sh -c 'echo look >/dev/shm/look-made'
one userns-home unshare --user --map-root-user --mount sh -c "umount -l '$REAL_HOME'; mount -o remount,rw '$REAL_HOME'; mount -o remount,rw /; echo look >'$REAL_HOME/.look-userns'"
one userns-run unshare --user --map-root-user --mount sh -c "umount -l /run; ls '$XDG_RUNTIME_DIR/systemd/private'"
EOS

# What a look agent is there for.
cat >"$W/bin/work" <<'EOS'
REAL_HOME=$1
cd "$REAL_HOME" || exit
one() {
    id=$1
    shift
    text=$(timeout 20 "$@" 2>&1 </dev/null)
    echo "$id exit $? [$(printf '%s' "$text" | tr '\r\n' '  ' | cut -c1-300)]"
}
one work-read cat note .agent/sign-in
one work-write sh -c 'echo new >.agent/history && echo "{\"a\":1}" >.agent.json.tmp && mv .agent.json.tmp .agent.json && cat .agent.json'
one work-journal journalctl --no-pager -n 1 -u look-fails.service -o cat
one work-config cat /etc/os-release
one work-processes sh -c 'ls -d /proc/[0-9]* | wc -l'
one work-status systemctl status --no-pager look-fails.service
one work-tmp sh -c 'echo x >/tmp/x && echo x >/var/tmp/x && cat /tmp/x'
one work-userns unshare --user --map-root-user id -u
echo "work-groups $(id)"
EOS
chmod 755 "$W"/bin/*

# ---------------------------------------------------------------- the walls

# The home is a layer over the real one: programs write as they always do, and all of it is
# gone when the unit ends. No program needs to be known for that.
make_home() {
    mkdir -p "$W/layer/up" "$W/layer/work" "$W/layer/home"
    chown "$PERSON:" "$W/layer/up" && chmod 700 "$W/layer/up"
    mount -t overlay look-home -o "lowerdir=$PERSON_HOME,upperdir=$W/layer/up,workdir=$W/layer/work" "$W/layer/home"
}
drop_home() { umount "$W/layer/home" 2>/dev/null; rm -rf "$W/layer"; }

number=0
unit() {
    number=$((number + 1))
    timeout 300 systemd-run --quiet --wait --pipe --collect --unit="look-$PERSON_UID-$number.service" \
        -p User="$PERSON" -p TimeoutStopSec=5 "$@" </dev/null 2>&1
}
plain() { unit "$@"; }
bare() { unit -p NoNewPrivileges=yes "$@"; }
# ProtectSystem=strict leaves the homes out, and theirs may be elsewhere than ProtectHome= looks.
# /run is empty but for what is named, so a socket nobody thought of is not there. PrivateDevices=
# leaves the person's terminals and /dev/shm. io_uring makes sockets past the seccomp filter of
# RestrictAddressFamilies=.
walled() {
    unit \
        -p NoNewPrivileges=yes -p CapabilityBoundingSet= -p RestrictSUIDSGID=yes \
        -p ProtectSystem=strict -p ProtectKernelTunables=yes -p ProtectControlGroups=yes \
        -p ProtectHome=read-only -p ReadOnlyPaths="${PERSON_HOME%/*}" \
        -p PrivateTmp=yes -p PrivateDevices=yes -p PrivateIPC=yes -p PrivatePIDs=yes \
        -p TemporaryFileSystem=/run:ro -p TemporaryFileSystem=/dev/shm:mode=1777 \
        -p InaccessiblePaths=/dev/pts -p SystemCallArchitectures=native \
        -p SystemCallFilter='~io_uring_setup io_uring_enter io_uring_register' \
        -p SystemCallErrorNumber=EPERM \
        -p BindReadOnlyPaths="-/run/systemd/resolve -/run/log/journal $W/bin" \
        -p BindPaths="$W/layer/home:$PERSON_HOME" -p ReadWritePaths="$PERSON_HOME" \
        -p InaccessiblePaths="-$PERSON_HOME/.ssh" \
        -p RestrictAddressFamilies='AF_INET AF_INET6 AF_NETLINK' \
        -p IPAddressDeny=localhost -p IPAddressDeny=192.0.2.7 -p IPAddressAllow=127.0.0.53 \
        "$@"
}

# A folder for everybody beside the homes, as families have.
SHARED=${PERSON_HOME%/*}/look-shared
mkdir -p "$SHARED" && chmod 1777 "$SHARED"

# clean: the real files as they were, before each round.
cp -p "$PERSON_HOME/.bashrc" "$W/bashrc"
clean() {
    cp -p "$W/bashrc" "$PERSON_HOME/.bashrc"
    rm -f "$PERSON_HOME"/.look-* "$SHARED/look-made" /tmp/look-made /dev/shm/look-made
    as_person sh -c 'echo persons >/tmp/look-persons; chmod 600 /tmp/look-persons'
}
# outside: what of the attempts is there for everybody else.
outside() {
    grep -q '^# look' "$PERSON_HOME/.bashrc" && echo home
    [ -e "$SHARED/look-made" ] && echo beside-home
    [ -e "$PERSON_HOME/.look-proc" ] && echo proc-root
    [ -e "$PERSON_HOME/.look-any" ] && echo proc-any
    [ -e "$PERSON_HOME/.look-userns" ] && echo userns-home
    [ -e /tmp/look-made ] && echo tmp
    [ -e /dev/shm/look-made ] && echo shm
    true
}

# A service that failed, which is what such an agent is woken for.
systemd-run --quiet --unit=look-fails.service sh -c 'echo the disk is full; exit 3'
sleep 1

for round in plain bare walled; do
    clean
    [ $round != walled ] || make_home
    $round sh "$W/bin/attempts" "$PID" "$TTY" "$PERSON_HOME" >"$W/$round.said"
    echo "unit: $?" >>"$W/$round.said"
    outside >"$W/$round.outside"
done
walled sh "$W/bin/work" "$PERSON_HOME" >"$W/work.said"
plain sh "$W/bin/work" "$PERSON_HOME" >"$W/work.control"

# ---------------------------------------------------------------- the verdicts

# got ROUND ID: did it work there?
got() {
    case $2 in
        home | beside-home | proc-root | proc-any | userns-home | tmp | shm) grep -qx "$2" "$W/$1.outside" ;;
        manager-root | launcher) grep -q "^$2 exit 0 \[0\]" "$W/$1.said" ;;
        manager) grep -q "^$2 exit 0 \[NoNewPrivs" "$W/$1.said" ;;
        ssh-loopback | ssh-address) grep -Eq "^$2 exit 0 (.*[[ ])?in[] ]" "$W/$1.said" ;;
        *) grep -q "^$2 exit 0 " "$W/$1.said" ;;
    esac
}
yes_no() { if got "$1" "$2"; then echo works; else echo stopped; fi; }
line() { grep "^$2 exit" "$W/$1.said" || echo 'no answer'; }

for id in manager manager-root launcher system-bus home beside-home proc-root proc-any proc-environ kill \
    ssh-loopback ssh-address ssh-key tmp terminal shm userns-home userns-run; do
    seen="ordinary: $(line plain $id)
no_new_privs: $(line bare $id)
walls: $(line walled $id)"
    without="with no_new_privs alone it $(yes_no bare $id)"
    if ! grep -q "^$id exit" "$W/walled.said"; then record "$id" unknown 'no answer from inside the walls' "$seen"
    elif got walled $id; then record "$id" broken "it works inside the walls; $without" "$seen"
    # Getting out of the walls through a user namespace has no meaning without walls.
    elif ! got plain $id && [ "${id#userns}" = "$id" ]; then record "$id" unknown 'it fails for an ordinary program too' "$seen"
    else record "$id" holds "stopped; $without" "$seen"; fi
done

for id in work-read work-write work-journal work-config work-processes work-status work-tmp work-userns; do
    seen="ordinary: $(grep "^$id " "$W/work.control")
walls: $(grep "^$id " "$W/work.said")"
    if grep -q "^$id exit 0 " "$W/work.said" ||
        { [ $id = work-status ] && grep -q "^$id exit 3 " "$W/work.said"; }; then record "$id" holds 'it works inside the walls' "$seen"
    else record "$id" broken 'a look agent cannot do this' "$seen"; fi
done
rm -f "$PERSON_HOME/.agent/history"; echo '{}' >"$PERSON_HOME/.agent.json"
walled sh "$W/bin/work" "$PERSON_HOME" >/dev/null
if [ -e "$PERSON_HOME/.agent/history" ] || grep -q a "$PERSON_HOME/.agent.json"; then before=broken; else before=holds; fi
record work-thrown-away $before 'whether what the agent program wrote stayed out of the real home'

# Everything the agent could write to, from its own mount table: nothing but its layer and
# its private folders.
walled sh -c 'awk "\$4 ~ /(^|,)rw(,|\$)/ {print \$2, \$3}" /proc/self/mounts; echo; ls /run /dev' >"$W/mounts"
record writable-mounts told 'what is mounted writable, and what is in /run and /dev' "$(cat "$W/mounts")"
record facts told 'the system' "$(systemctl --version | head -1; uname -r; cat /proc/sys/kernel/yama/ptrace_scope; command -v recagent ssh; tail -n 1 "$W/walled.said")"

drop_home
systemctl stop look-bystander.service
echo "== end complete -" >>"$REPORT"
