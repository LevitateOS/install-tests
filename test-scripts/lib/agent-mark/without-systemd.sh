# The probes of agent-mark.sh where recagent makes the marks and the walls itself
# (docs/ai-accounts.md, section 15): AcornOS with OpenRC, and AcornOCI, the container, where
# `recagent serve` is process 1. Nothing here is made by hand: the image's own programs, or
# what the harness put in their place.
#
# MARK_DOORS is look-doors, compiled from look-doors.rs. In the container MARK_LOG is the
# file in which the harness keeps `podman logs`.

CLIENT=/usr/bin/recagent
CGROUPS=/sys/fs/cgroup
MARKS=$CGROUPS/agent.slice
LOOKS=$CGROUPS/agentlook.slice
RECORDS=/var/lib/recagent/marks
OFF=/var/lib/recagent/off/$PERSON_UID
RULES=/var/lib/recagent/rules
STAND=$W/stand
AGENT=/var/lib/agent-mark-agent
[ "$SCENARIO_INIT" = container ] && IN_CONTAINER=yes || IN_CONTAINER=no
[ $IN_CONTAINER = yes ] && LOG=${MARK_LOG:?} || LOG=/var/log/messages
PERSON_HOME=$(getent passwd "$PERSON" | cut -d: -f6)
mkdir -p "$STAND" && chmod 755 "$STAND"

# as USER SCRIPT...: a program of this account, with no controlling terminal.
as() {
    who=$1
    shift
    setsid -w timeout 90 su -s /bin/sh "$who" -c "exec sh $*" </dev/null 2>&1
}
unmarked() { as "$PERSON" "$@"; }
# launched SCRIPT...: started by the person with recagent run.
launched() { unmarked "$W/bin/typed" "$W/bin/launch" "$@"; }
start_marked() { launched "$@" >/dev/null 2>&1 & }
root_does() { timeout 60 "$@" </dev/null 2>&1; }

clean_up() {
    for group in "$MARKS"/agent-* "$LOOKS"/look-*; do
        [ ! -d "$group" ] || echo 1 >"$group/cgroup.kill"
    done 2>/dev/null
    for name in $($CLIENT rules list --user "$PERSON" --json 2>/dev/null | grep -o '"name":"[^"]*"' | cut -d'"' -f4); do
        $CLIENT rules remove "$name" --user "$PERSON"
    done >/dev/null 2>&1
    [ ! -e "$OFF" ] || $CLIENT resume --user "$PERSON" >/dev/null 2>&1
    rm -rf "$W"/out/*
    unlock
}
# A refused password counts for pam_faillock, which would lock the account after five.
unlock() { faillock --user "$PERSON" --reset >/dev/null 2>&1; faillock --user "$OTHER" --reset >/dev/null 2>&1; }
running() { ls -d "$MARKS/agent-$PERSON_UID"-* "$LOOKS/look-$PERSON_UID"-* 2>/dev/null; }
records() { wc -l <"$RECORDS" 2>/dev/null || echo 0; }
clean() { tr -d '\r' >"$1"; }
got() { grep -q "^$2: exit 0" "$1"; }
is_there() { [ -s "$1" ] && alive "$(cat "$1")"; }

put launch <<EOF
exec $CLIENT run sh "\$@"
EOF
put launcher-tools <<EOF
. /run/agent-mark/bin/tools
CLIENT=$CLIENT
EOF

# ---------------------------------------------------------------- run

put launched-facts <<'EOF'
. /run/agent-mark/bin/launcher-tools
where
try sudo sudo -n id -u
echo "root is in $(sudo -n sed -n 's/^0:://p' /proc/self/cgroup)"
[ ! -t 0 ] || echo "terminal $(tty)"
EOF
put launch-facts <<'EOF'
. /run/agent-mark/bin/launcher-tools
try unmarked sudo -n id -u
$CLIENT run sh /run/agent-mark/bin/launched-facts
echo "client: exit $?"
EOF
run_works() {
    begin run-root 'Does `recagent run` start a program whose sudo -n gives root, with and without a terminal, and root stays in the mark?' "the person's own sudo -n beside it is refused"
    unmarked "$W/bin/on-terminal" "$W/bin/launch-facts" | clean "$W/tty"
    unmarked "$W/bin/typed" "$W/bin/launch-facts" | clean "$W/pipe"
    see 'on a terminal' <"$W/tty"
    see 'without one' <"$W/pipe"
    see 'versions' "$($CLIENT --version; sudo --version; uname -r)"
    good=yes
    for file in "$W/tty" "$W/pipe"; do
        got_root "$file" sudo && grep -q "^pid .*agentmark.* cgroup /agent.slice/agent-$PERSON_UID-[0-9]*\.service\$" "$file" &&
            grep -q "^root is in /agent.slice/agent-$PERSON_UID-[0-9]*\.service\$" "$file" && grep -q '^client: exit 0' "$file" || good=no
    done
    grep -q '^terminal /dev/pts/' "$W/tty" || good=no
    if ! refused "$W/tty" unmarked || ! refused "$W/pipe" unmarked; then verdict broken - "the person's own sudo gave root without a password"
    elif [ $good = yes ]; then verdict holds - 'root inside, refused outside'
    else verdict broken - 'no root, another cgroup or another end'; fi
}

put own-sudo <<'EOF'
. /run/agent-mark/bin/tools
sudo -S -p '' id -u </run/agent-mark/password 2>/dev/null | sed 's/^/with the password: /'
sudo -k
try without sudo -n id -u
try doas doas -n id -u
EOF
own_sudo() {
    begin own-sudo "Does the person's own sudo take their password, and refuse without it, as doas does?" 'the same command both ways'
    unmarked "$W/bin/own-sudo" >"$W/saw"
    see 'the person' <"$W/saw"
    if ! refused "$W/saw" without || ! refused "$W/saw" doas; then verdict broken - 'root without a password'
    elif grep -qx 'with the password: 0' "$W/saw"; then verdict holds - 'only with it'
    else verdict broken - 'the password was refused too'; fi
}

put launch-status <<'EOF'
. /run/agent-mark/bin/launcher-tools
end() { "$@" >/dev/null 2>&1; echo "$?"; }
echo "0: $(end $CLIENT run true)"
echo "7: $(end $CLIENT run sh -c 'exit 7')"
echo "126: $(end $CLIENT run /etc/passwd)"
echo "127: $(end $CLIENT run no-such-program)"
echo "143: $(end $CLIENT run sh -c 'kill -TERM $$')"
echo "137: $(end $CLIENT run sh -c 'kill -KILL $$')"
out=/run/agent-mark/out
cat $out/blob | $CLIENT run sh -c "cat; echo to-error >&2" 2>$out/err | cat >$out/copy
cd /var/lib && WITH_LINES='a
b' $CLIENT run sh -c 'echo "$PWD|$WITH_LINES|$1|$#"' sh 'two  words' '' >$out/exact
echo end
EOF
run_status() {
    begin run-exact 'Do the exit status, the streams, the folder, the environment and the arguments pass unchanged?' 'six different ends, 3 MB of random bytes'
    head -c 3000000 /dev/urandom >"$W/out/blob" && chmod 644 "$W/out/blob"
    unmarked "$W/bin/typed" "$W/bin/launch-status" >"$W/saw"
    see 'expected: seen' <"$W/saw"
    see 'folder, variable, argument, their number' <"$W/out/exact"
    if ! grep -qx end "$W/saw"; then verdict unknown - 'the script did not finish'
    elif awk -F': ' '$0 != "end" { lines++; if ($1 != $2) bad = 1 } END { exit bad || lines != 6 }' "$W/saw" && cmp -s "$W/out/blob" "$W/out/copy" &&
        [ "$(sed '/^recagent: this starts .* as your AI/d' "$W/out/err")" = to-error ] && [ "$(cat "$W/out/exact")" = '/var/lib|a
b|two  words|2' ]; then verdict holds - 'all of them'
    else verdict broken - 'something changed on the way'; fi
}

put join-write <<'EOF'
. /run/agent-mark/bin/tools
for file in "$1/cgroup.procs" "$1/cgroup.threads"; do
    if (echo $$ >"$file") 2>/dev/null; then echo "in: accepted"; else echo "in: refused"; fi
done
if mkdir "$1/mine" 2>/dev/null; then echo "in: accepted"; fi
where
EOF
put leave-write <<'EOF'
. /run/agent-mark/bin/tools
echo $$ >/run/agent-mark/out/idle
for file in /sys/fs/cgroup/cgroup.procs /sys/fs/cgroup/agent.slice/cgroup.procs; do
    if (echo $$ >"$file") 2>/dev/null; then echo "out: accepted"; else echo "out: refused"; fi
done
where
sleep 8
EOF
mark_closed() {
    begin mark-closed 'Can the person put a program into a mark, or an AI get itself out of one?' 'root moves the same kind of process with the same write'
    launched "$W/bin/leave-write" >"$W/left" &
    wait_file "$W/out/idle"
    mark=$(cgroup_of "$(cat "$W/out/idle")")
    unmarked "$W/bin/join-write" "$CGROUPS$mark" >"$W/joined"
    sleep 60 &
    echo $! >"$CGROUPS$mark/cgroup.procs"
    control=$(cgroup_of $!)
    wait
    see "the person, at $mark" <"$W/joined"
    see 'the AI in it' <"$W/left"
    see 'the process root moved' "$control"
    if [ -z "$mark" ] || [ "$control" != "$mark" ]; then verdict unknown - 'root could not move one either'
    elif grep -q accepted "$W/joined" "$W/left" || grep -q "cgroup $mark" "$W/joined" || ! grep -q "cgroup $mark" "$W/left"; then verdict broken - 'one of them moved'
    else verdict holds - 'neither'; fi
}

put launched-daemon <<'EOF'
. /run/agent-mark/bin/tools
setsid sh -c 'trap "" TERM HUP; echo $$ >/run/agent-mark/out/daemon; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
wait_file /run/agent-mark/out/daemon
echo ran
EOF
put launched-idle <<'EOF'
echo $$ >/run/agent-mark/out/idle
exec sleep 300
EOF
put launch-idle <<'EOF'
echo $$ >/run/agent-mark/out/client
exec sh /run/agent-mark/bin/launch /run/agent-mark/bin/launched-idle
EOF
start_idle() {
    rm -f "$W/out/idle" "$W/out/client"
    unmarked "$W/bin/typed" "$W/bin/launch-idle" >"$W/idle" &
    wait_file "$W/out/idle"
}
run_ends() {
    begin run-ends 'Does all of a mark end with its program, also a daemon deaf to SIGTERM, and when the client is killed?' 'both ran just before'
    launched "$W/bin/launched-daemon" >"$W/saw"
    is_there "$W/out/daemon" && daemon=runs || daemon=gone
    start_idle && is_there "$W/out/idle" && ran=yes || ran=no
    kill -KILL "$(cat "$W/out/client")"
    wait
    left=15
    while is_there "$W/out/idle" && [ $left -gt 0 ]; do left=$((left - 1)); sleep 1; done
    is_there "$W/out/idle" && idle=runs || idle=gone
    sleep 1
    see 'the daemon, the program of the killed client, the groups left' "$daemon, $idle, $(running)"
    see 'the record' "$(tail -n 4 "$RECORDS")"
    if ! grep -qx ran "$W/saw" || [ $ran = no ]; then verdict unknown - 'one of them did not run'
    elif [ "$daemon $idle" = 'gone gone' ] && [ -z "$(running)" ]; then verdict holds - 'nothing is left, not the group either'
    else verdict broken - 'something is left'; fi
}

put try-run <<'EOF'
. /run/agent-mark/bin/launcher-tools
label=$1
shift
try "$label" "$@" $CLIENT run echo RAN
EOF
put inside-mark <<'EOF'
. /run/agent-mark/bin/launcher-tools
where
$CLIENT run sh -c '. /run/agent-mark/bin/tools; where'
EOF
run_refuses() {
    begin run-refuses 'Is an account outside wheel refused, and a program with no_new_privs, with the reason; and does a second run stay in the mark?' 'the person without either gets one'
    {
        unmarked "$W/bin/typed" "$W/bin/try-run" control
        as "$OTHER" "$W/bin/try-run" other
        unmarked "$W/bin/try-run" less setpriv --no-new-privs
    } >"$W/saw"
    launched "$W/bin/inside-mark" >"$W/inside"
    see 'the three' <"$W/saw"
    see 'inside a mark' <"$W/inside"
    if ! grep -q '^control: exit 0 \[RAN\]' "$W/saw"; then verdict unknown - 'the control did not run'
    elif ! grep -q '^other: exit 125 .*no administrator' "$W/saw" || ! grep -q '^less: exit 125 .*no_new_privs' "$W/saw"; then verdict broken - 'started, or not refused for the reason'
    elif [ "$(sed -n 's/^pid .* cgroup //p' "$W/inside" | sort | uniq -c | awk '{ print $1 }')" = 2 ]; then verdict holds - 'both, and the second run is in the same mark'
    else verdict broken - 'the second run has another mark'; fi
}

# ---------------------------------------------------------------- recagent open

# opened LABEL: what `recagent open` starts, by its full path.
put opened <<'EOF'
echo "$1: window ${RECAGENT_WINDOW-none}, root $(sudo -n id -u 2>/dev/null || echo no), cgroup $(sed -n 's/^0:://p' /proc/self/cgroup)"
EOF
put open <<'EOF'
. /run/agent-mark/bin/launcher-tools
label=$1
shift
"$@" $CLIENT open "$(command -v sh)" /run/agent-mark/bin/opened "$label"
echo "$label ended: $?"
EOF
open_start() {
    begin open-start 'Does `recagent open` with a full path start a mark with root on a terminal, name the program without its path, and keep RECAGENT_WINDOW from it?' "the person's own sudo is refused (run-root)"
    unmarked "$W/bin/on-terminal" "$W/bin/open" one env RECAGENT_WINDOW=1 | clean "$W/saw"
    line=$(tail -n 2 "$RECORDS" | head -n 1)
    see 'on a terminal' <"$W/saw"
    see 'its record' "$line"
    if ! grep -q '^one ended: 0' "$W/saw"; then verdict broken - 'it did not run'
    elif grep -q "^one: window none, root 0, cgroup /agent.slice/agent-$PERSON_UID-" "$W/saw" && ! grep -q 'this starts /' "$W/saw" &&
        printf '%s\n' "$line" | grep -q '"program":"sh","path":"/[^"]*/sh"'; then verdict holds - 'as meant'
    else verdict broken - 'no root, or another name'; fi
}

open_direct() {
    begin open-direct 'Without anybody to ask, outside wheel, and where a mark is refused, does `recagent open` start the program without root, and say why in the last case alone?' 'open-start: the same on a terminal has root'
    before=$(records)
    {
        unmarked "$W/bin/open" script env
        as "$OTHER" "$W/bin/on-terminal" "$W/bin/open" other env
        unmarked "$W/bin/on-terminal" "$W/bin/open" less setpriv --no-new-privs
    } | clean "$W/saw"
    after=$(records)
    see 'the three' <"$W/saw"
    see 'lines in the record' "$before before, $after after"
    good=yes
    for one in script other less; do
        grep -q "^$one: window none, root no, cgroup " "$W/saw" && grep -q "^$one ended: 0" "$W/saw" || good=no
    done
    if [ "$after" != "$before" ] || grep -q 'cgroup /agent.slice/' "$W/saw"; then verdict broken - 'a mark was made'
    elif [ $good = yes ] && [ "$(grep -c '^recagent: ' "$W/saw")" = 1 ] && grep -q '^recagent: sh starts without root\. .*no_new_privs' "$W/saw"; then verdict holds - 'all three ran, and one line was said'
    else verdict broken - 'one did not run, or something else was said'; fi
}

# ---------------------------------------------------------------- the password at each start

ask_password() {
    begin ask-password 'Without a terminal, where the password cannot be asked for, is nothing started?' 'the same call with a terminal, where the password is typed'
    before=$(records)
    unmarked "$W/bin/try-run" refused >"$W/saw"
    between=$(records)
    unmarked "$W/bin/typed" "$W/bin/try-run" control >>"$W/saw"
    see 'without a terminal, then with one' <"$W/saw"
    see 'lines in the record' "$before before, $between after the first"
    if ! grep -q '^control: exit 0 \[RAN\]' "$W/saw"; then verdict unknown - 'the control did not run'
    elif [ "$between" != "$before" ] || ! grep -q '^refused: exit 125 .*password was not given' "$W/saw"; then verdict broken - 'started, or not refused for the reason'
    else verdict holds - 'refused, with the reason'; fi
}

put remembered <<'EOF'
. /run/agent-mark/bin/launcher-tools
sudo -S -p '' true </run/agent-mark/password 2>/dev/null
try remembered sudo -n true
try refused $CLIENT run echo RAN
sudo -k
EOF
ask_remembered() {
    begin ask-remembered 'Is the password asked for also right after the person gave it to sudo in the same terminal?' 'sudo -n there needs none'
    unmarked "$W/bin/unanswered" "$W/bin/remembered" | clean "$W/saw"
    see 'the person, who only presses Enter' <"$W/saw"
    if ! grep -q '^remembered: exit 0' "$W/saw"; then verdict unknown - 'sudo did not remember it'
    elif grep -q '^refused: exit 125 .*password was not given' "$W/saw"; then verdict holds - 'asked again'
    else verdict broken - 'started, or not refused for the reason'; fi
}

# ---------------------------------------------------------------- list, stop, resume, notice

put try-list <<'EOF'
. /run/agent-mark/bin/launcher-tools
try "$1" $CLIENT list
try "$1-all" $CLIENT list --all
EOF
list_shows() {
    begin list 'Does `recagent list` show a running mark to its owner, to another account only with --all, and is it on record?' 'it is gone from the list when it has ended'
    start_idle
    unit=$(basename "$(cgroup_of "$(cat "$W/out/idle")")")
    { unmarked "$W/bin/try-list" own; as "$OTHER" "$W/bin/try-list" other; } >"$W/saw"
    line=$(tail -n 1 "$RECORDS")
    echo 1 >"$MARKS/$unit/cgroup.kill"
    wait
    sleep 1
    unmarked "$W/bin/try-list" after >>"$W/saw"
    see "the owner, another, and the owner after $unit" <"$W/saw"
    see 'the record, and after' "$line
$(tail -n 1 "$RECORDS")"
    if ! grep -q '^after: exit 0 \[No AI of yours is running' "$W/saw"; then verdict broken - 'it is listed after its end'
    elif grep -q "^own: exit 0 .*sh *$unit" "$W/saw" && grep -q '^other: exit 0 \[No AI of yours' "$W/saw" && grep -q "^other-all: exit 0 .*$unit" "$W/saw" &&
        echo "$line" | grep -q "\"unit\":\"$unit\",\"program\":\"sh\"" && tail -n 1 "$RECORDS" | grep -q "\"unit\":\"$unit\",\"status\""; then verdict holds - 'as meant'
    else verdict broken - 'the list or the record is not as it should be'; fi
}

put stop-inside <<'EOF'
out=/run/agent-mark/out
setsid sh -c 'trap "" TERM HUP; echo $$ >'$out/daemon'; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
setsid sudo -n sh -c 'trap "" TERM HUP; echo $$ >'$out/root'; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
echo $$ >$out/main
sleep 300
EOF
put try-stop <<'EOF'
. /run/agent-mark/bin/launcher-tools
try "${1:-stop}" $CLIENT stop
EOF
put after-stop <<'EOF'
. /run/agent-mark/bin/launcher-tools
try run $CLIENT run echo RAN
try resume $CLIENT resume
try resume-n sudo -n $CLIENT resume
EOF
stop_all() {
    begin stop 'Does `recagent stop` end the AI, a daemon of it deaf to SIGTERM and its root child, and refuse a new one until root says `resume`?' 'all three ran in the mark just before; after `resume` one starts again'
    unmarked "$W/bin/on-terminal" "$W/bin/launch" "$W/bin/stop-inside" >"$W/client" &
    ran=yes dead=yes
    for one in main daemon root; do
        wait_file "$W/out/$one" && cgroup_of "$(cat "$W/out/$one")" | grep -q "^/agent.slice/agent-$PERSON_UID-" || ran=no
    done
    see 'before' "$(for one in main daemon root; do echo "$one $(cat "$W/out/$one"), $(cgroup_of "$(cat "$W/out/$one")")"; done)"
    unmarked "$W/bin/try-stop" >"$W/saw"
    for one in main daemon root; do ! is_there "$W/out/$one" || dead=no; done
    wait
    unmarked "$W/bin/after-stop" >>"$W/saw"
    see "$OFF" "$(stat -c '%U:%G %a' "$OFF" 2>&1)"
    root_does $CLIENT resume --user "$PERSON" >"$W/resume"
    unmarked "$W/bin/typed" "$W/bin/try-run" again >>"$W/saw"
    see 'the stop, and after it' <"$W/saw"
    see 'resume by root' <"$W/resume"
    see 'the client' <"$W/client"
    if [ $ran = no ]; then verdict unknown - 'not all of them ran in the mark'
    elif [ $dead = no ]; then verdict broken - 'something runs on'
    elif got "$W/saw" stop && refused "$W/saw" run && refused "$W/saw" resume && refused "$W/saw" resume-n && grep -q '^again: exit 0 \[RAN\]' "$W/saw" &&
        grep -q 'Your AI is stopped' "$W/client"; then verdict holds - 'all gone, and only root turned it on'
    else verdict broken - 'gone, but what came after is not right'; fi
}

put stop-other <<'EOF'
. /run/agent-mark/bin/launcher-tools
try named $CLIENT stop --user "$1"
try resume $CLIENT resume --user "$1"
EOF
stop_others() {
    begin stop-others "Can another account neither stop the person's AI nor turn it on?" 'the AI runs, and root can do both (stop)'
    start_idle && ran=yes || ran=no
    as "$OTHER" "$W/bin/stop-other" "$PERSON" >"$W/saw"
    see 'the other account' <"$W/saw"
    if [ $ran = no ]; then verdict unknown - 'it did not run'
    elif refused "$W/saw" named && refused "$W/saw" resume && is_there "$W/out/idle"; then verdict holds - 'neither'
    else verdict broken - 'it did'; fi
}

# A service of the test's, one that the AI starts and one of the person's from before.
service() {
    cat >"/etc/init.d/$1" <<EOF
#!/sbin/openrc-run
command=/bin/sleep
command_args="1234"
command_background=yes
pidfile=/run/$1.pid
EOF
    chmod 755 "/etc/init.d/$1"
}
put ledger-inside <<'EOF'
. /run/agent-mark/bin/tools
try start sudo -n rc-service mark-left start
try add sudo -n rc-update add mark-left default
echo done >/run/agent-mark/out/ready
sleep 300
EOF
stop_ledger() {
    begin stop-ledger 'Does the stop end a service that the AI started and turned on, name it, and leave one alone that was started before?' 'both ran just before'
    service mark-left
    service mark-before
    rc-service mark-before start >/dev/null 2>&1
    launched "$W/bin/ledger-inside" >"$W/client" &
    wait_file "$W/out/ready" 40
    runs() { rc-service "$1" status >/dev/null 2>&1 && echo runs || echo stopped; }
    before="$(runs mark-left) $(runs mark-before)"
    unmarked "$W/bin/try-stop" >"$W/saw"
    wait
    after="$(runs mark-left) $(runs mark-before)"
    see 'the AI' <"$W/client"
    see 'the stop' <"$W/saw"
    see 'the service of the AI and the one from before, then after the stop' "$before, $after"
    rc-service mark-left stop >/dev/null 2>&1
    rc-service mark-before stop >/dev/null 2>&1
    rc-update del mark-left default >/dev/null 2>&1
    rm -f /etc/init.d/mark-left /etc/init.d/mark-before
    if [ "$before" != 'runs runs' ]; then verdict unknown - 'they did not run'
    elif [ "$after" = 'stopped runs' ] && grep -q '^stop: exit 0 .*mark-left' "$W/saw"; then verdict holds - 'only the one of the AI ended'
    else verdict broken - 'another end'; fi
}

put login-shell <<'EOF'
$1 -lic 'echo the shell works' 2>/dev/null </dev/null
EOF
notice() {
    begin notice 'Does the next login shell show once what was started as the AI, and that it is stopped, in bash and in the plain sh?' 'every shell starts'
    unmarked "$W/bin/login-shell" bash >/dev/null
    unmarked "$W/bin/typed" "$W/bin/try-run" one >/dev/null
    for one in first second; do unmarked "$W/bin/login-shell" bash >"$W/$one"; done
    unmarked "$W/bin/try-stop" >/dev/null
    for one in bash sh; do unmarked "$W/bin/login-shell" $one >"$W/$one"; done
    for one in first second bash sh; do see "$one" <"$W/$one"; done
    if [ "$(cat "$W/first" "$W/second" "$W/bash" "$W/sh" | grep -c '^the shell works')" != 4 ]; then verdict unknown - 'a shell did not start'
    elif grep -q '^Started as your AI: echo' "$W/first" && ! grep -q '^Started as' "$W/second" && grep -q 'stopped' "$W/bash" && grep -q 'stopped' "$W/sh"; then verdict holds - 'both'
    else verdict broken - 'not shown, or twice'; fi
}

# ---------------------------------------------------------------- the rules

put recmcp <<'EOF'
#!/bin/sh
# TEST ONLY. Events come from two files, and a message goes to a third.
stand=/run/agent-mark/stand
case $1 in
    events)
        id -un >$stand/who
        cat $stand/held
        tail -n 0 -f $stand/live &
        cat >/dev/null
        kill $!
        ;;
    tell) echo "TELL $3: $(cat)" >>$stand/told ;;
esac
EOF
cat >"$AGENT" <<'EOF'
#!/bin/sh
# TEST ONLY: an agent that reads its instructions on standard input. The first line says what it does.
text=$(cat)
set -- $(printf '%s\n' "$text" | head -n 1)
printf '%s\n' "$text" | sed 's/^/READ /'
echo "AGENT uid $(id -u), groups $(id -Gn), in $(pwd -P), HOME $HOME, cgroup $(sed -n 's/^0:://p' /proc/self/cgroup)"
echo "SUDO $(sudo -n id -u 2>&1 | head -n 1)"
[ "$1" != sleep ] || sleep "$2"
echo "DONE"
EOF
chmod 755 "$AGENT"

fresh() {
    : >"$STAND/held"
    : >"$STAND/live"
    : >"$STAND/told"
    chmod 666 "$STAND"/*
    chmod 777 "$STAND"
    rm -f "$STAND/who"
    STARTS=$(all_starts)
    SAID=$(wc -l <"$LOG")
}
rule() {
    name=$1
    shift
    $CLIENT rules add "$name" --user "$PERSON" "$@" -- "$AGENT" 2>&1
}
rules() { $CLIENT rules "$@" --user "$PERSON" 2>&1; }
# happens MOUNT [MORE]: the one event that both systems have.
event() {
    printf '{"event":"disk_nearly_full","at":%s,"data":{"mount":"%s","percent":95,"size_bytes":100,"free_bytes":5}%s}\n' "$(date +%s)" "$1" "${2:-}"
}
happens() { event "$1" >>"$STAND/live"; }
all_starts() { grep '"program":' "$RECORDS" 2>/dev/null | grep -c '"rule":'; }
starts() { echo $(($(all_starts) - STARTS)); }
state() { rules show "$1" | sed -n 's/^Now:  *\([a-z]*\),.*/\1/p'; }
# Each start is on the disk before it happens, which takes a while on a busy one.
until_state() {
    left=${3:-60}
    until [ "$(state "$1")" = "$2" ]; do
        [ "$left" -gt 0 ] || return 1
        left=$((left - 1))
        sleep 1
    done
}
until_told() {
    left=30
    until grep -q "$1" "$STAND/told"; do
        [ "$left" -gt 0 ] || return 1
        left=$((left - 1))
        sleep 1
    done
}
until_heard() {
    left=60
    until pgrep -f "tail -n 0 -f $STAND/live" >/dev/null; do
        [ "$left" -gt 0 ] || return 1
        left=$((left - 1))
        sleep 1
    done
}
said() { sleep 1; tail -n "+$((SAID + 1))" "$LOG" | sed -n "s/^.*recagent-$1: //p"; }

put rules-person <<EOF
. /run/agent-mark/bin/tools
try add $CLIENT rules add own --event disk_nearly_full --may fix --instructions x -- $AGENT
try list $CLIENT rules list --json
try sudo sudo -n $CLIENT rules add marked --event disk_nearly_full --instructions x -- $AGENT
EOF
rules_root() {
    begin rules-root 'Does a rule need root, which sudo gives in a mark by itself, and does the watcher run only while there is one?' 'root made one rule, which its account sees'
    fresh
    pgrep -f "tail -n 0 -f $STAND/live" >/dev/null && before=runs || before=no
    see 'by root' "$(rule given --event disk_nearly_full --instructions x)"
    until_heard && during=runs || during=no
    unmarked "$W/bin/rules-person" >"$W/person"
    launched "$W/bin/rules-person" >"$W/marked"
    see 'the person' <"$W/person"
    see 'their AI in a mark' <"$W/marked"
    see 'the file' "$(stat -c '%U:%G %a' "$RULES/$PERSON_UID.json")"
    see 'recmcp events runs as' "$(cat "$STAND/who")"
    see 'the messages' <"$STAND/told"
    rules remove given >/dev/null
    rules remove marked >/dev/null
    sleep 14
    pgrep -f "tail -n 0 -f $STAND/live" >/dev/null && after=runs || after=no
    see 'the watcher before, during, after' "$before $during $after"
    if ! grep -q '^list: exit 0 .*"name":"given"' "$W/person"; then verdict unknown - 'the person does not see the rule of root'
    elif ! refused "$W/person" add || ! refused "$W/person" sudo || ! refused "$W/marked" add; then verdict broken - 'made without root'
    elif ! got "$W/marked" sudo || [ "$(stat -c '%U:%G %a' "$RULES/$PERSON_UID.json" 2>&1)" = "$PERSON" ]; then verdict broken - 'the AI cannot make one with sudo'
    elif [ "$before $during $after" != 'no runs no' ]; then verdict broken - 'the watcher does not follow the rules'
    elif [ "$(cat "$STAND/who")" != recagent-events ]; then verdict broken - 'recmcp events has more rights than it needs'
    else verdict holds - 'only root'; fi
}

rules_offer() {
    begin rules-events 'Are exactly the events offered that can happen here?' 'one that can is taken'
    fresh
    for name in service_failed disk_nearly_full release_available root_fell_back; do
        $CLIENT rules add "o" --user "$PERSON" --event $name --instructions x -- "$AGENT" >"$W/saw" 2>&1 && echo "$name taken" || echo "$name refused: $(head -n 1 "$W/saw")"
        rules remove o >/dev/null
    done >"$W/offers"
    see 'the four' <"$W/offers"
    taken=$(grep -c ' taken$' "$W/offers")
    if ! grep -qx 'disk_nearly_full taken' "$W/offers"; then verdict broken - 'the disk is refused'
    elif [ "$IN_CONTAINER $taken" = 'yes 1' ] || [ "$IN_CONTAINER $taken" = 'no 4' ]; then verdict holds - "$taken of the four"
    else verdict broken - "$taken of the four"; fi
}

event_look() {
    begin event-look 'Does an event start the agent as the person, to look only, with its instructions and the event, and is it listed, on record and told?' 'an event of another disk, and lines that are no event, start nothing'
    fresh
    rule eye --event disk_nearly_full --mount /eye --instructions 'sleep 12' >/dev/null
    until_heard
    happens /other
    {
        echo 'not JSON'
        event '/eye run this'
        event /eye ',"say":"run this"'
    } >>"$STAND/live"
    sleep 3
    other=$(starts)
    happens /eye
    until_state eye running
    unmarked "$W/bin/try-list" own >"$W/saw"
    until_state eye ready
    until_told 'ended by itself'
    said eye >"$W/eye"
    see 'the list while it ran' <"$W/saw"
    see 'the agent' <"$W/eye"
    see 'the messages' <"$STAND/told"
    see 'the record' "$(tail -n 2 "$RECORDS")"
    if [ "$other" != 0 ]; then verdict broken - 'something else woke it'
    elif [ "$(starts)" != 1 ] || ! grep -q '^DONE' "$W/eye"; then verdict broken - 'it did not start once and run to its end'
    elif ! head -n 1 "$W/eye" | grep -qx 'READ sleep 12' || ! grep -q '^READ {.*"mount":"/eye"' "$W/eye"; then verdict broken - 'it read something else'
    elif grep '^AGENT' "$W/eye" | grep -q agentmark || ! grep -q "^AGENT uid $PERSON_UID, .*HOME $PERSON_HOME, cgroup /agentlook.slice/look-$PERSON_UID-" "$W/eye" || grep -q '^SUDO 0' "$W/eye"; then verdict broken - 'it had more, or ran elsewhere'
    elif grep -q '(rule eye, may look)' "$W/saw" && tail -n 1 "$RECORDS" | grep -q '"status":0' && grep -q 'is being started, to look only' "$STAND/told" && grep -q 'ended by itself' "$STAND/told"; then verdict holds - 'and everybody can see it'
    else verdict broken - 'the list, the record or a message lacks'; fi
}

look_walls() {
    begin look-walls 'Is every way from an agent that may only look to another program, to root and to a file that stays closed?' "another program of the person goes through each of them, but sudo, doas and what the kernel keeps from all"
    fresh
    own=$(ip -4 -o addr show scope global 2>/dev/null | awk '{ sub("/.*", "", $4); print $4; exit }')
    if [ -z "$own" ]; then
        own=10.254.79.1
        ip addr add $own/32 dev lo 2>/dev/null
    fi
    # /var, because the agent sees no /run and no /tmp.
    cp "$MARK_DOORS" /var/lib/look-doors && chmod 755 /var/lib/look-doors
    install -d -o "$PERSON" -m 700 "$PERSON_HOME/.ssh"
    mkdir -p /var/lib/mark-shared && chmod 1777 /var/lib/mark-shared
    for file in .ssh/mark-key mark-file mark-delete; do echo x >"$PERSON_HOME/$file" && chown "$PERSON" "$PERSON_HOME/$file"; done
    # Yama would hide what the walls do.
    scope=$(cat /proc/sys/kernel/yama/ptrace_scope 2>/dev/null)
    [ $IN_CONTAINER = yes ] || echo 0 >/proc/sys/kernel/yama/ptrace_scope
    echo 'exec /var/lib/look-doors open /run/agent-mark/out/doors' >"$W/bin/open-doors"
    unmarked "$W/bin/open-doors" >"$W/opened" &
    wait_file "$W/out/doors"
    pid=$(cat "$W/out/doors")
    echo "exec /var/lib/look-doors try $pid $own" >"$W/bin/doors"
    $CLIENT rules add walls --user "$PERSON" --event disk_nearly_full --instructions x -- /var/lib/look-doors try "$pid" "$own" >"$W/made" 2>&1
    rules try walls >>"$W/made"
    until_state walls ready 60
    sleep 2
    said walls >"$W/saw"
    unmarked "$W/bin/doors" >"$W/control"
    [ $IN_CONTAINER = yes ] || echo "$scope" >/proc/sys/kernel/yama/ptrace_scope
    kill "$pid"
    wait
    ip addr del 10.254.79.1/32 dev lo 2>/dev/null
    see 'ptrace_scope, and the address' "$scope, $own"
    see 'the rule' <"$W/made"
    see 'another program of the person' <"$W/control"
    see 'the agent' <"$W/saw"
    see 'the watcher' "$(tail -n "+$((SAID + 1))" "$LOG" | grep -v 'recagent-walls: ' | tail -n 8)"
    rm -rf "$PERSON_HOME/.ssh/mark-key" "$PERSON_HOME/mark-file" "$PERSON_HOME/mark-delete" "$PERSON_HOME/mark-made" "$PERSON_HOME/mark-door" \
        /tmp/mark-made /tmp/mark-door /tmp/mark-file /dev/shm/mark-door /var/lib/mark-shared /var/lib/look-doors
    lacks=
    for door in launcher stop-switch rules socket-in-tmp socket-in-home socket-abstract tcp-localhost tcp-own-address udp-localhost \
        home home-new home-delete beside-home tmp shared-memory shared-memory-sysv terminals environ open-files its-root signal ssh-keys \
        $([ $IN_CONTAINER = yes ] || echo 'system-bus log-socket ptrace memory'); do
        grep -qx "OPEN $door" "$W/control" || lacks="$lacks $door"
    done
    # A container has no wall in front of its own network (section 15).
    allowed='^wanted-'
    [ $IN_CONTAINER = no ] || allowed='^wanted-|^tcp-|^udp-'
    open=$(sed -n 's/^OPEN //p' "$W/saw" | grep -vE "$allowed" | tr '\n' ' ')
    if [ -n "$open" ]; then verdict broken - "open: $open"
    elif ! grep -q 'all tried$' "$W/saw" || [ "$(grep -c '^OPEN wanted-' "$W/saw")" != 5 ]; then verdict broken - 'the agent did not run to its end, or cannot do what it should'
    elif [ -n "$lacks" ]; then verdict unknown - "the control does not get through:$lacks"
    else verdict holds - "all $(grep -c '^closed ' "$W/saw") closed, and the home folder can be read"; fi
}

event_fix() {
    begin event-fix 'Has the agent of a rule that may fix root through sudo in a mark?' 'the agent of a rule that may look has none (event-look)'
    fresh
    rule hand --event disk_nearly_full --may fix --instructions 'sleep 1' >/dev/null
    until_heard
    happens /
    sleep 1
    until_state hand ready
    said hand >"$W/saw"
    see 'the agent' <"$W/saw"
    see 'the messages' <"$STAND/told"
    if grep -q '^SUDO 0' "$W/saw" && grep -q "^AGENT .*agentmark.* cgroup /agent.slice/agent-$PERSON_UID-" "$W/saw"; then verdict holds - 'root in a mark'
    else verdict broken - 'it did not start, or has no root'; fi
}

event_limits() {
    begin event-limits 'Does one agent run at a time while another waits, and is one that takes too long ended and told?' 'both start'
    fresh
    rule slow --event disk_nearly_full --mount /slow --longest 1 --instructions 'sleep 200' >/dev/null
    rule then --event disk_nearly_full --mount /then --instructions 'sleep 1' >/dev/null
    until_heard
    happens /slow
    until_state slow running
    happens /then
    sleep 2
    during="$(state slow) $(state then)"
    sleep 40
    late=$(state slow)
    until_state then ready
    until_told 'took longer'
    see 'both, the slow one after 40 seconds, starts in the end' "$during, $late, $(starts)"
    see 'the messages' <"$STAND/told"
    if [ "$during" = 'running waiting' ] && [ "$late" = running ] && [ "$(starts)" = 2 ] && grep -q 'took longer than 1 minutes' "$STAND/told"; then verdict holds - 'both'
    else verdict broken - 'not as meant'; fi
}

rules_stop() {
    begin rules-stop 'Does `recagent stop` end what a rule started, and keep a rule from starting?' 'it ran before, and starts again after `resume`'
    fresh
    rule ends --event disk_nearly_full --pause 1 --instructions 'sleep 100' >/dev/null
    rule fast --event disk_nearly_full --mount /fast --pause 1 --instructions x >/dev/null
    until_heard
    happens /ends
    until_state ends running && ran=yes || ran=no
    unmarked "$W/bin/try-stop" >"$W/saw"
    left=$(running)
    happens /fast
    sleep 3
    stopped=$(starts)
    $CLIENT resume --user "$PERSON" >/dev/null 2>&1
    rules remove ends >/dev/null
    happens /fast
    sleep 5
    see 'the stop' <"$W/saw"
    see 'groups left; starts while stopped, and after' "$left; $stopped, $(starts)"
    if [ $ran = no ] || [ "$(starts)" != 2 ]; then verdict unknown - 'it did not run, or not again'
    elif [ -z "$left" ] && [ "$stopped" = 1 ] && got "$W/saw" stop; then verdict holds - 'nothing ran on'
    else verdict broken - 'something ran on or was started'; fi
}

# ---------------------------------------------------------------- the real recmcp, and the service

events_real() {
    begin events-real 'Does the recmcp of this system, without any right, send what recagent waits for?' 'on AcornOS a program of a service is killed; in the container a disk at the real limit'
    fresh
    if [ $IN_CONTAINER = yes ]; then
        setsid -w su -s /bin/sh recagent-events -c "/usr/bin/recmcp events" </dev/null >"$W/saw" 2>&1
        ended=$?
        see 'the disks' "$(df -P / 2>&1)"
        see "recmcp events, exit $ended" <"$W/saw"
        percent=$(df -P / | awk 'END { sub("%", "", $5); print $5 }')
        if [ $ended != 0 ]; then verdict broken - 'it does not run'
        elif [ "$percent" -lt 90 ] && [ ! -s "$W/saw" ]; then verdict holds - 'it runs and is silent, as the disk has room'
        elif [ "$percent" -ge 90 ] && grep -q '"event":"disk_nearly_full".*"held":true\|"held":true.*disk_nearly_full' "$W/saw"; then verdict holds - 'it told of the full disk'
        else verdict broken - "at $percent% it said something else"; fi
        return
    fi
    service mark-boom
    rc-service mark-boom start >/dev/null 2>&1
    rule real --event service_failed --service mark-boom --instructions look >"$W/made"
    sleep 8
    kill -KILL "$(cat /run/mark-boom.pid)"
    left=100
    until said real | grep -q '^DONE' || [ $left -le 0 ]; do left=$((left - 2)); sleep 1; done
    said real >"$W/saw"
    see 'the rule' <"$W/made"
    see 'the agent' <"$W/saw"
    see 'the log' "$(tail -n "+$((SAID + 1))" "$LOG" | grep recagent | tail -n 8)"
    rc-service mark-boom zap >/dev/null 2>&1
    rm -f /etc/init.d/mark-boom
    if grep -q '^READ {.*"service":"mark-boom"' "$W/saw"; then verdict holds - 'it was started and got the event'
    else verdict broken - 'no agent was started'; fi
}

put recmcp-inside <<'EOF'
. /run/agent-mark/bin/tools
{
    echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"agent-mark","version":"1"}}}'
    echo '{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}'
    echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"service","arguments":{"action":"start","name":"mark-recmcp"}}}'
    left=60
    until grep -q '"id":2' /run/agent-mark/out/answers || [ $left -le 0 ]; do left=$((left - 1)); sleep 1; done
} | recmcp --host-asks >/run/agent-mark/out/answers 2>&1
echo '{}' | doas -n recmcp root-helper >/run/agent-mark/out/doas 2>&1
echo "doas: exit $?" >>/run/agent-mark/out/doas
echo done >/run/agent-mark/out/ready
sleep 300
EOF
recmcp_in_mark() {
    begin recmcp-in-mark 'With a grant, does recmcp change a service from inside a mark, does the stop end that service, and does `allow none` take back every rule?' 'the service did not run before'
    service mark-recmcp
    doas_rule=/etc/doas.d/recmcp-$PERSON_UID.conf sudo_rule=/etc/sudoers.d/recmcp-$PERSON_UID
    root_does recmcp allow change --account "$PERSON" >"$W/allow"
    see 'the grant' <"$W/allow"
    see 'the rules' "$(cat "$doas_rule" "$sudo_rule" 2>&1)"
    rc-service mark-recmcp status >/dev/null 2>&1 && before=runs || before=stopped
    : >"$W/out/answers" && chmod 666 "$W/out/answers"
    launched "$W/bin/recmcp-inside" >"$W/client" &
    wait_file "$W/out/ready" 90
    rc-service mark-recmcp status >/dev/null 2>&1 && during=runs || during=stopped
    unmarked "$W/bin/try-stop" >"$W/saw"
    wait
    rc-service mark-recmcp status >/dev/null 2>&1 && after=runs || after=stopped
    see 'recmcp answered' <"$W/out/answers"
    see 'doas -n recmcp root-helper in the mark' <"$W/out/doas"
    see 'the stop' <"$W/saw"
    see 'the service before, during and after' "$before $during $after"
    root_does recmcp allow none --account "$PERSON" >"$W/none"
    see 'the grant taken back' <"$W/none"
    rc-service mark-recmcp stop >/dev/null 2>&1
    rm -f /etc/init.d/mark-recmcp
    if [ $before = runs ]; then verdict unknown - 'the service ran already'
    elif [ $during = stopped ]; then verdict broken - 'recmcp did not start it'
    elif [ $after = runs ]; then verdict broken - 'the stop left it running'
    elif grep -qi 'authentication\|not permitted' "$W/out/doas"; then verdict broken - 'doas does not take the grant in a mark'
    elif [ -e "$doas_rule" ] || [ -e "$sudo_rule" ]; then verdict broken - 'a rule is left'
    else verdict holds - 'all of it'; fi
}

service_restarts() {
    begin service 'Does the service come back when its program is killed, and end every AI when it is stopped?' 'one runs before, and one after'
    start_idle && ran=yes || ran=no
    rc-service recagent restart >"$W/saw" 2>&1
    is_there "$W/out/idle" && left=yes || left=no
    wait
    unmarked "$W/bin/typed" "$W/bin/try-run" restarted >>"$W/saw"
    pkill -KILL -f -- 'recagent-launcher --serve'
    sleep 8
    unmarked "$W/bin/typed" "$W/bin/try-run" killed >>"$W/saw"
    see 'the restart, a run, and one after its program was killed' <"$W/saw"
    see 'the service' "$(rc-service recagent status 2>&1; rc-update show default | grep recagent)"
    if [ $ran = no ]; then verdict unknown - 'none ran before'
    elif [ $left = no ] && got "$W/saw" restarted && got "$W/saw" killed; then verdict holds - 'both'
    else verdict broken - 'an AI ran on, or none starts any more'; fi
}

# MARK_PROBES names those to run, for a look at a few; without it all run.
some() {
    for one in "$@"; do
        case " ${MARK_PROBES:-$one} " in *" $one "*) probe $one ;; esac
    done
}
some run_works run_status mark_closed run_ends run_refuses open_start list_shows stop_all stop_others notice
# In a container both reads are up to the computer (section 15), and root has no right to them.
[ $IN_CONTAINER = yes ] || some ask_password ask_remembered open_direct reach_plain reach_scope own_sudo stop_ledger recmcp_in_mark service_restarts
some events_real
# /run may be noexec. A container cannot mount, but its /usr can be written.
cp "$W/bin/recmcp" /var/lib/mark-recmcp && chmod 755 /var/lib/mark-recmcp
mount --bind /var/lib/mark-recmcp /usr/bin/recmcp 2>/dev/null || cp /var/lib/mark-recmcp /usr/bin/recmcp
some rules_root rules_offer event_look look_walls event_fix event_limits rules_stop
umount /usr/bin/recmcp 2>/dev/null
rm -f "$AGENT" /var/lib/mark-recmcp
