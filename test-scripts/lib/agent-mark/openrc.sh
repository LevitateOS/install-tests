# The probes of agent-mark.sh on a system with OpenRC and doas. A mark is a cgroup that root
# makes by hand. There is no check to install: finding out whether there is a place for one
# is a question here. AcornOS comes later (section 12, step 7), so these are facts only.

CGROUPS=/sys/fs/cgroup
PERSON_GID=$(id -g "$PERSON")

clean_up() {
    for mark in "$CGROUPS"/agent/agent-*; do
        [ -d "$mark" ] || continue
        echo 1 >"$mark/cgroup.kill"
        sleep 1
        rmdir "$mark"
    done 2>/dev/null
    rm -rf "$W"/out/*
}

new_mark() {
    next_number
    MARK=$CGROUPS/agent/agent-$PERSON_UID-$N
    mkdir -p "$MARK"
}

# as_person GROUP COMMAND...: with no controlling terminal, so that doas cannot ask on root's.
as_person() {
    group=$1
    shift
    setsid -w setpriv --reuid "$PERSON_UID" --regid "$group" --init-groups \
        env HOME="$(getent passwd "$PERSON" | cut -d: -f6)" USER="$PERSON" "$@"
}
unmarked() { as_person "$PERSON_GID" timeout 60 sh "$@" </dev/null 2>&1; }

# in_mark SCRIPT...: a shell moves itself into $MARK as root and then becomes the person.
in_mark() {
    (
        sh -c 'echo $PPID >"$1/cgroup.procs"' sh "$MARK" || exit 1
        as_person "$PERSON_GID" timeout 60 sh "$@" </dev/null 2>&1
    )
}
start_marked() {
    new_mark
    in_mark "$@" >/dev/null 2>&1 &
}

put where <<'EOF'
. /run/agent-mark/bin/tools
where
EOF
# doas reads the password from the terminal and throws away what was typed before it asked.
put doas-typed <<'EOF'
(sleep 3; cat /run/agent-mark/password; sleep "${2:-3}") | script -qec "sh $1" /dev/null
EOF
put doas-id <<'EOF'
. /run/agent-mark/bin/tools
where
try doas doas id -u
EOF
put doas-child <<'EOF'
exec doas sh -c 'echo $$ >/run/agent-mark/out/rootpid; exec sleep 300'
EOF
put join-write <<'EOF'
. /run/agent-mark/bin/tools
where
if (echo $$ >"$1/cgroup.procs") 2>/run/agent-mark/out/error; then echo 'own write: accepted'; else echo "own write: refused ($(cat /run/agent-mark/out/error))"; fi
where
echo $$ >/run/agent-mark/out/ready
wait_file /run/agent-mark/out/moved
where
EOF

openrc_cgroups() {
    begin cgroup-v2 'Is there a cgroup v2 tree in which root can make a mark?' 'none: the mount and a new cgroup are read'
    see 'mounts' "$(grep cgroup /proc/mounts)"
    new_mark
    in_mark "$W/bin/where" >"$W/saw"
    see 'a process of the person that root put into a new cgroup' <"$W/saw"
    if grep -q "cgroup /agent/agent-$PERSON_UID-$N\$" "$W/saw"; then verdict holds - 'root made the mark and a process of the person runs in it'
    else verdict broken - 'no process could be put into a cgroup of root'; fi
}

openrc_join() {
    begin join-write 'Can a program of the person write itself into a mark?' 'root writes the same process into the same file, which moves it'
    new_mark
    unmarked "$W/bin/join-write" "$MARK" >"$W/saw" &
    if wait_file "$W/out/ready"; then
        pid=$(cat "$W/out/ready")
        echo "$pid" >"$MARK/cgroup.procs"
        see 'root wrote the same process' "exit $?"
    fi
    echo yes >"$W/out/moved"
    wait
    see 'the process' <"$W/saw"
    if [ "$(grep -c "cgroup /agent/agent-$PERSON_UID-$N\$" "$W/saw")" -gt 1 ] || grep -q '^own write: accepted' "$W/saw"; then
        verdict broken - 'the person moved a process into the mark'
    elif ! tail -n 1 "$W/saw" | grep -q "cgroup /agent/agent-$PERSON_UID-$N\$"; then verdict unknown - 'root could not move it either'
    elif grep -q '^own write: refused' "$W/saw"; then verdict holds - 'refused to the person, done for root'
    else verdict unknown - 'the process did not say how its write ended'; fi
}

openrc_doas() {
    begin doas-pam 'Does doas ask PAM, so that the check has a step to stand in?' 'the same search finds the C library'
    links=$(ldd /usr/bin/doas 2>&1)
    see 'libraries' "$links"
    see 'program' "$(ls -l /usr/bin/doas 2>&1)"
    see 'package' "$(grep -A1 '^P:doas' /lib/apk/db/installed 2>&1)"
    see '/etc/doas.conf and /etc/doas.d' "$(cat /etc/doas.conf 2>&1; ls -l /etc/doas.d 2>&1)"
    see '/etc/pam.d' "$(ls /etc/pam.d 2>&1)"
    see 'pam_exec.so' "$(find /usr/lib/security /lib/security -name pam_exec.so 2>/dev/null)"
    see 'names in the program' "$(for word in pam_start pam_authenticate getspnam crypt; do grep -q "$word" /usr/bin/doas && echo "$word"; done)"
    case $links in
        *libpam*) verdict holds - 'doas is linked with libpam' ;;
        *musl*) verdict broken - 'doas reads the shadow file itself: a check has no place in it, and doas.conf has no rule that asks another program' ;;
        *) verdict unknown - 'the libraries of doas could not be read' ;;
    esac

    begin doas-in-mark 'Does the mark alone change anything for doas?' 'the correct password, typed in the same mark, works'
    new_mark
    in_mark "$W/bin/on-terminal" "$W/bin/doas-id" >"$W/saw"
    see 'in a mark, no password' <"$W/saw"
    new_mark
    in_mark "$W/bin/doas-typed" "$W/bin/doas-id" >"$W/typed"
    see 'in a mark, the password typed' <"$W/typed"
    tr -d '\r' <"$W/typed" >"$W/typed.clean"
    if got_root "$W/saw" doas; then verdict unknown - 'doas gave root without a password, and no check is installed'
    elif ! grep -Eq '^doas: exit 0 \[(.* )?0\]' "$W/typed.clean"; then verdict unknown - 'doas did not take the correct password either'
    else verdict broken - 'doas asks for the password in a mark as everywhere: AcornOS needs another check'; fi
}

openrc_kill() {
    begin doas-child-lands 'Does the root process of a doas in a mark stay in the mark?' 'the process runs as uid 0'
    new_mark
    in_mark "$W/bin/doas-typed" "$W/bin/doas-child" 300 >"$W/saw" 2>&1 &
    if ! wait_file "$W/out/rootpid" 20; then
        see 'doas' <"$W/saw"
        verdict unknown - 'doas started no root process'
        begin doas-child-killed 'Does cgroup.kill on the mark end that root process?' 'it ran just before'
        verdict unknown - 'there was no root process'
        return
    fi
    pid=$(cat "$W/out/rootpid")
    uid=$(awk '/^Uid:/ { print $2 }' "/proc/$pid/status")
    lands=$(cgroup_of "$pid")
    see 'the root process' "pid $pid, uid $uid, cgroup $lands"
    if [ "$uid" != 0 ]; then verdict unknown - 'it is not root'
    elif [ "$lands" = "/agent/agent-$PERSON_UID-$N" ]; then verdict holds - 'it is in the mark'
    else verdict broken - "it is in $lands"; fi

    begin doas-child-killed 'Does cgroup.kill on the mark end that root process?' 'it ran just before'
    alive "$pid" && before=yes || before=no
    echo 1 >"$MARK/cgroup.kill"
    see 'cgroup.kill' "exit $?, the process ran before: $before"
    sleep 2
    alive "$pid" && after=yes || after=no
    see 'it runs afterwards' "$after"
    kill -9 "$pid" 2>/dev/null
    if [ $before = no ]; then verdict unknown - 'it had ended already'
    elif [ $after = no ]; then verdict holds - 'it is gone'
    else verdict broken - 'it survived'; fi
}

for one in openrc_cgroups openrc_join reach_scope reach_plain reach_userns openrc_doas openrc_kill; do
    probe $one
done
