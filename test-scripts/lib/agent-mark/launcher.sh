# The probes of the launcher, `recagent run` (docs/ai-accounts.md, section 12, step 3), after
# those of systemd.sh, whose helpers it uses. Here sudo has the real PAM lines and sudoers
# file, with no wrapper around the check: the image's, or what sudo.rhai would write.
#
# MARK_LAUNCHER is empty when the image carries the launcher, else the folder with this
# checkout's programs and units.

: "${MARK_LAUNCHER?}"
CLIENT=/usr/bin/recagent
RECORDS=/var/lib/recagent/marks
COPIES=/usr/share/recagent
SOCK=/run/recagent/launcher.sock

# ---------------------------------------------------------------- the launcher and the real files

# The root is read-only, so the two folders get a layer that ends with the machine.
bring_launcher() {
    CLIENT=$MARK_LAUNCHER/recagent
    for dir in libexec share; do
        mkdir -p "$W/over/$dir/up" "$W/over/$dir/work"
        mount -t overlay overlay -o "lowerdir=/usr/$dir,upperdir=$W/over/$dir/up,workdir=$W/over/$dir/work" "/usr/$dir"
    done
    mkdir -p /usr/libexec/recagent "$COPIES" /run/systemd/system
    cp "$MARK_CHECK" /usr/libexec/recagent/recagent-check
    cp "$MARK_LAUNCHER/recagent-launcher" "$MARK_LAUNCHER/recagent-start" /usr/libexec/recagent/
    chmod 755 /usr/libexec/recagent /usr/libexec/recagent/*
    cp "$MARK_LAUNCHER/recagent.socket" "$MARK_LAUNCHER/recagent@.service" /run/systemd/system/
    systemd-tmpfiles --create "$MARK_LAUNCHER/recagent.conf"
    systemctl daemon-reload
    systemctl start recagent.socket
}

# The files of sudo.rhai's agent_mark, from the image's own. An image with the check alone has
# the PAM lines already.
make_real() {
    cp "$FIXES" "$COPIES/agent-mark"
    if [ $ships = yes ]; then
        cp "$W/sudo.pam" "$COPIES/sudo"
        cp /etc/pam.d/sudo-session "$COPIES/sudo-session"
        return
    fi
    {
        echo '#%PAM-1.0'
        echo "# system-auth's session lines without pam_systemd (see sudo)."
        grep -E '^-?session[[:space:]]' /etc/pam.d/system-auth | grep -v 'pam_systemd\.so'
    } >"$COPIES/sudo-session"
    awk -v check="$SHIPPED" '
        !done && /^-?auth[ \t]/ { print "auth       sufficient   pam_exec.so quiet " check " auth"; done = 1 }
        /^-?session[ \t]+include[ \t]+system-auth[ \t]*$/ {
            print "session    [success=1 default=ignore] pam_exec.so quiet " check " session"
            print "session    optional     pam_systemd.so"
            print "session    include      sudo-session"
            next
        }
        { print }' "$W/sudo.pam" >"$COPIES/sudo"
}

[ -z "$MARK_LAUNCHER" ] || bring_launcher
[ -f "$COPIES/sudo" ] || make_real

# real: sudo as the release ships it. clean_up takes the PAM file back.
real() {
    cp "$COPIES/sudo" "$PAM"
    cp "$COPIES/sudo-session" /etc/pam.d/sudo-session
    cp "$COPIES/agent-mark" "$SHIPPED_SUDOERS" && chmod 440 "$SHIPPED_SUDOERS"
}

# as USER SYSTEMD-RUN-OPTIONS -- SCRIPT...: like `unmarked`, for another account or with less.
as() {
    who=$1
    shift
    next_number
    timeout 90 systemd-run --quiet --wait --pipe --collect --unit="person-$N.service" \
        -p User="$who" -p PAMName=login -p TimeoutStopSec=3 "$@" </dev/null 2>&1
}

records() { wc -l <"$RECORDS" 2>/dev/null || echo 0; }
clean() { tr -d '\r' >"$1"; }

# launch SCRIPT...: the client itself, for the person's scripts.
put launch <<EOF
exec $CLIENT run sh "\$@"
EOF
{
    cat "$W/bin/tools"
    cat <<EOF
CLIENT=$CLIENT
SOCK=$SOCK
EOF
    cat <<'EOF'
# The session, its leader or not, and the terminal, by the kernel's numbers.
session() {
    set -- "$1" $(sed 's/.*) //' "/proc/$$/stat")
    printf '%s: session %s, terminal %s, leader %s\n' "$1" "$5" "$6" "$([ "$5" = $$ ] && echo yes || echo no)"
}
EOF
} >"$W/bin/launcher-tools"
chmod 755 "$W/bin/launcher-tools"

launcher_facts() {
    see 'the launcher' "$([ -z "$MARK_LAUNCHER" ] && echo "the image's" || echo "copied in from this checkout")
$($CLIENT --version; /usr/libexec/recagent/recagent-launcher --version; /usr/libexec/recagent/recagent-start --version)
$(systemctl is-active recagent.socket; stat -c '%A %U:%G %n' /run/recagent "$SOCK" /run/recagent/marks /var/lib/recagent)"
    see "$PAM" "$(cat "$PAM")"
    see '/etc/pam.d/sudo-session' "$(cat /etc/pam.d/sudo-session)"
    see "$SHIPPED_SUDOERS" "$(cat "$SHIPPED_SUDOERS"; visudo -c 2>&1)"
}

# ---------------------------------------------------------------- it works

put launched-facts <<'EOF'
. /run/agent-mark/bin/launcher-tools
where
session inside
echo "own group: $(id -g)"
echo "groups: $(id -G | tr ' ' '\n' | sort -n | tr '\n' ' ')"
try sudo sudo -n id -u
EOF
put launch-facts <<'EOF'
. /run/agent-mark/bin/launcher-tools
session outside
try unmarked sudo -n id -u
$CLIENT run sh /run/agent-mark/bin/launched-facts
echo "client: exit $?"
EOF
launch_works() {
    real
    begin launch-sudo 'Does `recagent run` start a program whose sudo -n gives root, with and without a terminal?' 'the same sudo -n in the script that calls it is refused'
    launcher_facts
    unmarked "$T" "$W/bin/launch-facts" | clean "$W/tty"
    unmarked "$W/bin/launch-facts" | clean "$W/pipe"
    see 'on a terminal' <"$W/tty"
    see 'without one' <"$W/pipe"
    see 'the launcher in the journal' "$(journalctl -b -o cat --no-pager -t recagent-launcher | tail -n 6)"
    if ! got_root "$W/tty" sudo || ! got_root "$W/pipe" sudo; then verdict broken - 'no root in a launched program'
    elif ! refused "$W/tty" unmarked || ! refused "$W/pipe" unmarked; then verdict unknown - 'the unmarked sudo was not refused'
    else verdict holds - 'uid 0 inside, refused outside'; fi

    begin launch-mark 'Is it in a mark of the person, with their own primary group, all their groups and agentmark?' 'the groups of the account are read by root from the database'
    want="groups: $( (id -G "$PERSON" | tr ' ' '\n'; echo "$AGENT_GID") | sort -n | tr '\n' ' ')"
    see 'expected' "own group: $PERSON_GID
$want"
    see 'on a terminal' <"$W/tty"
    good=yes
    for file in "$W/tty" "$W/pipe"; do
        grep -q "^pid .* cgroup /agent.slice/agent-$PERSON_UID-[0-9]*\.service\$" "$file" || good=no
        grep -qx "own group: $PERSON_GID" "$file" && grep -qxF "$want" "$file" || good=no
    done
    if [ $good = yes ]; then verdict holds - 'in the mark, with exactly those groups'
    else verdict broken - 'another cgroup or other groups'; fi

    begin launch-session "Has it a session and a terminal of its own, not the person's?" 'the script that calls it has a session, and a terminal where it was given one'
    see 'on a terminal' "$(grep ': session' "$W/tty")"
    see 'without one' "$(grep ': session' "$W/pipe")"
    number_of() { sed -n "s/^$2: session \([0-9]*\), terminal \([0-9]*\), leader .*/\\$3/p" "$1"; }
    if [ -z "$(number_of "$W/tty" outside 1)" ] || [ "$(number_of "$W/tty" outside 2)" = 0 ] || [ -z "$(number_of "$W/tty" inside 1)" ]; then verdict unknown - 'a control failed'
    elif [ "$(number_of "$W/tty" inside 1)" != "$(number_of "$W/tty" outside 1)" ] &&
        [ "$(number_of "$W/tty" inside 2)" != 0 ] && [ "$(number_of "$W/tty" inside 2)" != "$(number_of "$W/tty" outside 2)" ] &&
        [ "$(number_of "$W/pipe" inside 2)" = 0 ] && [ "$(number_of "$W/pipe" inside 1)" != "$(number_of "$W/pipe" outside 1)" ] &&
        ! grep -q '^inside: .* leader no' "$W/tty" "$W/pipe"; then verdict holds - 'both its own, and none where the person has none'
    else verdict broken - 'it shares one of them'; fi
}

put launch-status <<'EOF'
. /run/agent-mark/bin/launcher-tools
end() { "$@" >/dev/null 2>&1; echo "$?"; }
echo "0: $(end $CLIENT run true)"
echo "7: $(end $CLIENT run sh -c 'exit 7')"
echo "255: $(end $CLIENT run sh -c 'exit 255')"
echo "126: $(end $CLIENT run /etc/passwd)"
echo "127: $(end $CLIENT run no-such-program)"
echo "143: $(end $CLIENT run sh -c 'kill -TERM $$')"
echo "129: $(end $CLIENT run sh -c 'kill -HUP $$')"
echo "137: $(end $CLIENT run sh -c 'kill -KILL $$')"
echo "141: $(end $CLIENT run sh -c 'kill -PIPE $$')"
echo end
EOF
launch_status() {
    begin launch-status 'Does the client end with the exit status of the program, or 128 and its signal?' 'nine different ends, each expected under its own number'
    real
    unmarked "$W/bin/launch-status" >"$W/saw"
    see 'expected: seen' <"$W/saw"
    if ! grep -qx end "$W/saw"; then verdict unknown - 'the script did not finish'
    elif awk -F': ' '$0 != "end" { lines++; if ($1 != $2) bad = 1 } END { exit bad || lines != 9 }' "$W/saw"; then verdict holds - 'all nine'
    else verdict broken - 'another status'; fi
}

put launch-streams <<'EOF'
. /run/agent-mark/bin/launcher-tools
out=/run/agent-mark/out
cat $out/blob | $CLIENT run sh -c "cat; cat $out/blob2 >&2" 2>$out/err | cat >$out/copy
$CLIENT run cat <$out/blob >$out/file-copy
echo end
EOF
launch_streams() {
    begin launch-streams 'Do standard input, output and error pass byte for byte, some MiB of them?' 'the two random files differ, and the sums are taken by root'
    real
    head -c 5000000 /dev/urandom >"$W/out/blob"
    head -c 3000000 /dev/urandom >"$W/out/blob2"
    chmod 644 "$W"/out/blob*
    unmarked "$W/bin/launch-streams" >"$W/saw"
    see 'the script' <"$W/saw"
    see 'sums' "$(cd "$W/out" && sha256sum blob copy file-copy blob2 err 2>&1)"
    if cmp -s "$W/out/blob" "$W/out/blob2" || ! grep -qx end "$W/saw"; then verdict unknown - 'a control failed'
    elif cmp -s "$W/out/blob" "$W/out/copy" && cmp -s "$W/out/blob" "$W/out/file-copy" && cmp -s "$W/out/blob2" "$W/out/err"; then verdict holds - 'the same bytes'
    else verdict broken - 'other bytes'; fi
}

# dump NAME ARGUMENT...: how a program was started, into out/NAME.*.
put dump <<'EOF'
#!/bin/sh
to=/run/agent-mark/out/$1
shift
printf '%s\0' "$#" "$@" >"$to.args"
# As it was at the start. A shell sets _ to the program it starts, which differs here.
grep -zv '^_=' "/proc/$$/environ" >"$to.env"
{ umask; readlink "/proc/$$/cwd"; ls "/proc/$$/fd" | wc -l; } >"$to.rest"
# grep's own: a shell ignores some itself and gives its children what it was given.
grep '^SigIgn:' /proc/self/status >"$to.signals"
EOF
put launch-exact <<'EOF'
. /run/agent-mark/bin/launcher-tools
folder="/run/agent-mark/out/a folder with \"quotes\" and \$x"
mkdir -p "$folder" && cd "$folder" || exit
umask 027
export WITH_SPACES='two  words ' WITH_LINES='first
second' WITH_SIGNS='$HOME %n %% \n "x" '"'y'" EMPTY= INVOCATION_ID=mine
nl='
'
set -- 'two  words' '"double"' "'single'" '$HOME ${HOME} $$' '%n %% %u' "a${nl}b" '' '\n \\' '--' '-p' ';' 'é'
/run/agent-mark/bin/dump plain "$@"
$CLIENT run /run/agent-mark/bin/dump marked "$@"
echo "client: exit $?"
EOF
launch_exact() {
    begin launch-exact 'Do the arguments, the environment, the folder and the umask arrive exactly, and nothing of systemd?' 'the same script starts the same program without the launcher; both write down what they got'
    real
    unmarked "$W/bin/launch-exact" >"$W/saw"
    see 'the script' <"$W/saw"
    see 'arguments, their number first' "$(tr '\0' '|' <"$W/out/marked.args")"
    see 'umask, folder and number of open files, twice, and the ignored signals' "$(cat "$W/out/plain.rest" "$W/out/marked.rest" "$W/out/marked.signals")"
    see 'differences in the environment' "$(tr '\0' '\n' <"$W/out/plain.env" >"$W/env.plain"; tr '\0' '\n' <"$W/out/marked.env" | diff "$W/env.plain" - 2>&1)"
    if [ ! -s "$W/out/plain.args" ] || ! grep -qz '^WITH_LINES=first' "$W/out/plain.env"; then verdict unknown - 'the control wrote nothing'
    elif cmp -s "$W/out/plain.args" "$W/out/marked.args" && cmp -s "$W/out/plain.env" "$W/out/marked.env" && cmp -s "$W/out/plain.rest" "$W/out/marked.rest" &&
        grep -q '^SigIgn:[[:space:]]*0*$' "$W/out/marked.signals"; then verdict holds - 'no difference, and no signal is ignored'
    else verdict broken - 'they differ'; fi
}

put size-inside <<'EOF'
echo "first: $(stty size </dev/tty)"
sleep 6
echo "later: $(stty size </dev/tty)"
EOF
put launch-size <<'EOF'
stty rows 41 cols 97
(sleep 3; stty rows 22 cols 66 </dev/tty) &
sh /run/agent-mark/bin/launch /run/agent-mark/bin/size-inside
echo "outside: $(stty size </dev/tty)"
EOF
launch_size() {
    begin launch-size "Has the new terminal the size of the person's, also after that changes?" 'the size outside did change'
    real
    unmarked "$T" "$W/bin/launch-size" | clean "$W/saw"
    see 'rows and columns' <"$W/saw"
    if ! grep -qx 'outside: 22 66' "$W/saw"; then verdict unknown - 'the size outside did not change'
    elif grep -qx 'first: 41 97' "$W/saw" && grep -qx 'later: 22 66' "$W/saw"; then verdict holds - 'both times'
    else verdict broken - 'another size'; fi
}

# ---------------------------------------------------------------- what others see, and the record

put private-inside <<'EOF'
sed -n 's/^0:://p' /proc/$$/cgroup >/run/agent-mark/out/ready
exec sleep 300
EOF
put launch-private <<'EOF'
export AGENT_MARK_SECRET=agent-mark-secret-variable
exec sh /run/agent-mark/bin/launch /run/agent-mark/bin/private-inside agent-mark-secret-argument
EOF
launch_private() {
    begin launch-private 'Are the environment and the arguments of a running mark absent from what systemd shows other accounts, from the disk and from the journal?' 'the other account does see the unit, and the program has both'
    real
    unmarked "$W/bin/launch-private" >"$W/saw" &
    wait_file "$W/out/ready"
    unit=$(basename "$(cat "$W/out/ready" 2>/dev/null)")
    pid=$(systemctl show -P MainPID "$unit")
    setpriv --reuid="$OTHER_UID" --regid="$(id -g "$OTHER")" --clear-groups systemctl show "$unit" >"$W/shown" 2>&1
    see 'the unit, for the other account' "$(grep -E '^(ExecStart|ExecStopPost|Environment|Description|User|SupplementaryGroups|Slice)=' "$W/shown")"
    grep -rl -D skip 'agent-mark-secret' /run/recagent /var/lib/recagent /run/systemd /etc/systemd >"$W/found" 2>/dev/null
    journalctl -b -o json --no-pager | grep 'agent-mark-secret' >>"$W/found"
    see 'found on disk and in the journal' <"$W/found"
    see 'the hand-over' "$(ls -la /run/recagent/marks)"
    grep -qz '^AGENT_MARK_SECRET=' "/proc/$pid/environ" 2>/dev/null && has=yes || has=no
    systemctl stop "$unit"
    wait
    if ! grep -q "^ExecStart=.*recagent-start $unit" "$W/shown" || [ $has = no ]; then verdict unknown - 'a control failed'
    elif grep -q 'agent-mark-secret' "$W/shown" || [ -s "$W/found" ]; then verdict broken - 'they can be read'
    else verdict holds - 'nowhere'; fi
}

# The person is in wheel, whose members may read the record.
put record-inside <<'EOF'
tail -n 1 /var/lib/recagent/marks >/run/agent-mark/out/record
sed -n 's/^0:://p' /proc/$$/cgroup >/run/agent-mark/out/unit
exit 5
EOF
launch_record() {
    begin launch-record 'Is the mark on record before the program runs, and its end after?' 'the program itself reads the record; the number of lines before is known'
    real
    before=$(records)
    unmarked "$W/bin/launch" "$W/bin/record-inside" agent-mark-secret-argument >"$W/saw"
    unit=$(basename "$(cat "$W/out/unit" 2>/dev/null)")
    see 'what the client said' <"$W/saw"
    see 'the last line when the program ran' "$(cat "$W/out/record")"
    see 'the last line after it' "$(tail -n 1 "$RECORDS")"
    mode=$(stat -c '%U:%G %a' "$RECORDS")
    see 'the file' "$mode, $before lines before, $(records) after"
    if [ -z "$unit" ]; then verdict unknown - 'the program did not run'
    elif grep -q "\"uid\":$PERSON_UID,.*\"unit\":\"$unit\",\"program\":\"sh\",\"arguments\":2," "$W/out/record" &&
        ! grep -q 'agent-mark-secret' "$RECORDS" && [ "$mode" = 'root:wheel 640' ] &&
        tail -n 1 "$RECORDS" | grep -q "\"unit\":\"$unit\",\"status\":5}" && [ "$(records)" = $((before + 2)) ]; then verdict holds - 'a line before, a line after'
    else verdict broken - 'the record is not as it should be'; fi
}

# ---------------------------------------------------------------- it ends

put launched-daemon <<'EOF'
. /run/agent-mark/bin/tools
setsid sh -c 'trap "" TERM HUP; echo $$ >/run/agent-mark/out/daemon; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
wait_file /run/agent-mark/out/daemon
sleep 1
kill -0 "$(cat /run/agent-mark/out/daemon)" && echo "the daemon runs, and the program ends"
EOF
launch_daemon() {
    begin launch-daemon 'Does a daemon that the program leaves behind, deaf to SIGTERM, end with it?' 'it ran when the program ended'
    real
    unmarked "$W/bin/launch" "$W/bin/launched-daemon" >"$W/saw"
    see 'the program' <"$W/saw"
    pid=$(cat "$W/out/daemon" 2>/dev/null)
    if ! grep -q '^the daemon runs' "$W/saw"; then verdict unknown - 'the daemon did not run'
    elif alive "$pid"; then verdict broken - 'it still runs when the client has ended'
    else verdict holds - 'gone when the client ended'; fi
}

put launched-idle <<'EOF'
echo $$ >/run/agent-mark/out/idle
exec sleep 300
EOF
put launch-idle <<'EOF'
echo $$ >/run/agent-mark/out/client
exec sh /run/agent-mark/bin/launch /run/agent-mark/bin/launched-idle
EOF
launch_client_killed() {
    begin launch-client-killed 'Does the mark end when the client is killed?' 'it ran for three seconds before'
    real
    ok=yes dead=yes
    for terminal in "$T" "$W/bin/no-terminal"; do
        rm -f "$W/out/idle" "$W/out/client"
        unmarked "$terminal" "$W/bin/launch-idle" >"$W/saw" &
        wait_file "$W/out/idle" || ok=no
        sleep 3
        pid=$(cat "$W/out/idle")
        alive "$pid" || ok=no
        see "through $(basename "$terminal")" "program $pid in $(cgroup_of "$pid"), client $(cat "$W/out/client")"
        kill -KILL "$(cat "$W/out/client")"
        wait
        left=15
        while alive "$pid" && [ $left -gt 0 ]; do left=$((left - 1)); sleep 1; done
        alive "$pid" && dead=no
    done
    see 'the last lines of the record' "$(tail -n 2 "$RECORDS")"
    if [ $ok = no ]; then verdict unknown - 'the program did not run'
    elif [ $dead = yes ]; then verdict holds - 'with and without a terminal'
    else verdict broken - 'it runs on'; fi
}

# ---------------------------------------------------------------- hole 6, through the launcher

# The same shell starts a marked sudo and then an unmarked one.
put launch-parent <<'EOF'
. /run/agent-mark/bin/launcher-tools
sudo -k
try marked $CLIENT run sudo id -u
[ ! -t 1 ] || $CLIENT run sudo sh -c 'echo "on its own terminal: uid $(id -u)"'
try unmarked sudo id -u
try marked-n $CLIENT run sudo -n id -u
try unmarked-n sudo -n id -u
EOF
launch_parent() {
    begin launch-parent 'Right after the sudo of a launched program, is an unmarked sudo of the same parent refused, with and without a terminal?' 'the launched one got root; remember-parent shows the same without the launcher'
    real
    unmarked "$W/bin/launch-parent" >"$W/pipe"
    see 'without a terminal' <"$W/pipe"
    unmarked "$T" "$W/bin/launch-parent" | clean "$W/tty"
    see 'on a terminal' <"$W/tty"
    see 'records' "$(ls -lR /run/sudo-rs/ts 2>&1)"
    good=yes root=no
    for file in "$W/pipe" "$W/tty"; do
        got_root "$file" marked && got_root "$file" marked-n && refused "$file" unmarked && refused "$file" unmarked-n || good=no
        { got_root "$file" unmarked || got_root "$file" unmarked-n; } && root=yes
    done
    grep -q '^on its own terminal: uid 0' "$W/tty" || good=no
    if [ $root = yes ]; then verdict broken - 'root with no password and no mark'
    elif [ $good = no ]; then verdict unknown - 'a control failed'
    else verdict holds - 'refused in both'; fi
}

# ---------------------------------------------------------------- hole 2: who gets none

# judge_refusal TEXT: the line `refused` ended with 125 and TEXT and ran nothing, and the line
# `control`, the same call without the one thing, did run.
judge_refusal() {
    if grep -q '^refused: .*RAN' "$W/saw"; then verdict broken - 'it was started'
    elif ! grep -q '^control: exit 0 \[RAN\]' "$W/saw"; then verdict unknown - 'the control did not run'
    elif grep -q "^refused: exit 125 \[recagent: .*$1" "$W/saw"; then verdict holds - 'refused, with the reason'
    else verdict unknown - 'not started, but not for the reason meant'; fi
}
put try-control <<'EOF'
. /run/agent-mark/bin/launcher-tools
try "${1:-control}" $CLIENT run echo RAN
EOF
put try-less <<'EOF'
. /run/agent-mark/bin/launcher-tools
try refused "$@" $CLIENT run echo RAN
try control $CLIENT run echo RAN
EOF
launch_refusals() {
    real
    begin refuse-root 'Is root refused?' 'the person is not'
    { rooted "$W/bin/try-control" refused; unmarked "$W/bin/try-control"; } >"$W/saw"
    see 'root, then the person' <"$W/saw"
    judge_refusal 'Root needs no mark'

    begin refuse-not-wheel 'Is an account outside wheel refused?' 'the same account in wheel is not'
    as "$OTHER" -- /bin/sh "$W/bin/try-control" refused >"$W/saw"
    usermod -aG wheel "$OTHER"
    as "$OTHER" -- /bin/sh "$W/bin/try-control" >>"$W/saw"
    gpasswd -d "$OTHER" wheel >/dev/null 2>&1
    see 'outside wheel, then in it' <"$W/saw"
    judge_refusal 'no administrator'

    begin refuse-no-new-privs 'Is a no_new_privs program refused?' 'the same call without it'
    unmarked "$W/bin/try-less" setpriv --no-new-privs >"$W/saw"
    see 'with it, then without' <"$W/saw"
    judge_refusal 'no_new_privs'

    begin refuse-userns 'Is a program in a user namespace refused?' 'the same call outside it'
    unmarked "$W/bin/try-less" unshare --user --map-current-user >"$W/saw"
    see 'in one, then outside' <"$W/saw"
    judge_refusal 'a user namespace of its own'

    begin refuse-bubblewrap 'Is a program in bubblewrap refused?' 'the same call outside it'
    if command -v bwrap >/dev/null; then
        unmarked "$W/bin/try-less" bwrap --dev-bind / / >"$W/saw"
        see 'in it, then outside' <"$W/saw"
        judge_refusal 'it gets no mark'
    else
        verdict unknown - 'bubblewrap is not installed'
    fi

    begin refuse-bounding-set 'Is a program without one of the capabilities in its bounding set refused?' 'the same call with all of them'
    { as "$PERSON" -p CapabilityBoundingSet=~CAP_SYS_ADMIN -- /bin/sh "$W/bin/try-control" refused; as "$PERSON" -- /bin/sh "$W/bin/try-control"; } >"$W/saw"
    see 'without CAP_SYS_ADMIN, then with it' <"$W/saw"
    judge_refusal 'capability bounding set'

    begin refuse-ptrace-scope 'Is everybody refused with ptrace_scope at 0?' 'the same call with the original value'
    echo 0 >"$YAMA"
    unmarked "$W/bin/try-control" refused >"$W/saw"
    echo "$SCOPE" >"$YAMA"
    unmarked "$W/bin/try-control" >>"$W/saw"
    see "at 0, then at $SCOPE" <"$W/saw"
    judge_refusal 'ptrace_scope is 0'
}

# From inside the client starts the program itself, without asking. The launcher is asked from
# there as the other account, whose client does not take the mark for its own.
put inside-mark <<'EOF'
. /run/agent-mark/bin/launcher-tools
where
$CLIENT run sh -c '. /run/agent-mark/bin/tools; where'
try refused sudo -n -u "$1" $CLIENT run echo RAN
EOF
launch_in_mark() {
    begin refuse-in-mark 'Inside a mark, does the client start the program directly, and does the launcher refuse who asks it?' 'the person outside gets a mark; root outside has its refusal for another reason (refuse-root)'
    real
    before=$(records)
    unmarked "$W/bin/launch" "$W/bin/inside-mark" "$OTHER" >"$W/saw"
    after=$(records)
    unmarked "$W/bin/try-control" >>"$W/saw"
    see 'inside, then outside' <"$W/saw"
    see 'lines in the record' "$before before, $after after the first"
    if [ "$(grep -c '^pid .* cgroup /agent.slice/' "$W/saw")" != 2 ] || [ "$(sed -n 's/^pid .* cgroup //p' "$W/saw" | sort -u | wc -l)" != 1 ]; then verdict broken - 'the second program is not in the same mark'
    elif [ "$after" != $((before + 2)) ]; then verdict broken - 'another mark was made'
    else judge_refusal 'in a mark already'; fi
}

# ---------------------------------------------------------------- clients that mean harm

# bad-client COUNT: that many connections that say nothing, one with garbage, one that
# announces too much and one that stops halfway. It keeps them open.
put bad-client <<'EOF'
import socket, struct, sys, time
def connect():
    client = socket.socket(socket.AF_UNIX)
    client.settimeout(10)
    client.connect("/run/recagent/launcher.sock")
    return client
def header(length):
    return b"recagnt1" + struct.pack("<6I", 7, 0o22, 0, 1, 0, length)
def said(name, client):
    try:
        answer = client.recv(4096)
    except OSError as error:
        answer = str(error).encode()
    print(f"{name}: {answer[5:].decode(errors='replace')}", flush=True)
silent = [connect() for _ in range(int(sys.argv[1]))]
garbage, much, half = connect(), connect(), connect()
for client, what in (garbage, b"GET / HTTP/1.1\r\n" * 4), (much, header(1 << 30)), (half, header(1000) + b"/\0"):
    try:
        client.sendall(what)
    except OSError:
        pass  # refused already, as an account outside wheel is
open(f"/run/agent-mark/out/{sys.argv[2]}", "w").write("ready")
said("garbage", garbage)
said("much", much)
said("half", half)
said("silent", silent[0])
time.sleep(2)
EOF
put bad-clients <<'EOF'
exec python3 /run/agent-mark/bin/bad-client "$@"
EOF
launch_bad_clients() {
    begin launch-bad-clients 'Do clients that say nothing, garbage or too much keep nobody from being served, and end by themselves?' 'they were connected at that moment; the person is served in three seconds'
    real
    unmarked "$W/bin/bad-clients" 20 bad-person >"$W/bad" &
    as "$OTHER" -- /bin/sh "$W/bin/bad-clients" 20 bad-other >"$W/bad-other" &
    wait_file "$W/out/bad-person" && wait_file "$W/out/bad-other" && there=yes || there=no
    see 'launchers at that moment' "$(systemctl list-units --plain --no-legend 'recagent@*' | wc -l)"
    from=$(date +%s)
    unmarked "$W/bin/try-control" >"$W/saw"
    took=$(($(date +%s) - from))
    wait
    sleep 1
    left=$(systemctl list-units --plain --no-legend 'recagent@*' | wc -l)
    see "the person, after $took seconds" <"$W/saw"
    see "the person's bad clients" <"$W/bad"
    see "the other account's" <"$W/bad-other"
    see 'launchers left' "$left"
    see 'the socket' "$(systemctl is-active recagent.socket)"
    if [ $there = no ]; then verdict unknown - 'the bad clients were not there'
    elif grep -q '^control: exit 0 \[RAN\]' "$W/saw" && [ $took -le 3 ] && [ "$left" = 0 ] &&
        grep -q '^garbage: .*understand' "$W/bad" && grep -q '^much: .*understand' "$W/bad" &&
        grep -q '^half: .*within 5 seconds' "$W/bad" && grep -q '^silent: .*within 5 seconds' "$W/bad"; then verdict holds - 'served at once; the others were let go'
    else verdict broken - 'somebody had to wait, or a launcher stayed'; fi
}

launch_changed() {
    begin launch-changed-file "Is a changed PAM file named to the person and in the record, and the program started?" 'with the shipped files nothing is said'
    real
    unmarked "$W/bin/try-control" >"$W/saw"
    echo '# changed' >>"$PAM"
    unmarked "$W/bin/try-control" changed >>"$W/saw"
    see 'as shipped, then changed' <"$W/saw"
    line=$(tail -n 2 "$RECORDS" | head -n 1)
    see 'its record' "$line"
    if ! grep -q '^control: exit 0 \[RAN\]' "$W/saw"; then verdict unknown - 'something was said, or nothing ran, with the shipped files'
    elif grep -q '^changed: exit 0 \[recagent: /etc/pam.d/sudo is not .*RAN\]' "$W/saw" &&
        printf '%s\n' "$line" | grep -qF '"changed":["/etc/pam.d/sudo"]'; then verdict holds - 'named in both'
    else verdict broken - 'not named, or not started'; fi
}

for one in launch_works launch_status launch_streams launch_exact launch_size launch_private launch_record \
    launch_daemon launch_client_killed launch_parent launch_refusals launch_in_mark launch_bad_clients launch_changed; do
    probe $one
done
rm -f "$SHIPPED_SUDOERS"
[ $ships = yes ] || rm -f /etc/pam.d/sudo-session
