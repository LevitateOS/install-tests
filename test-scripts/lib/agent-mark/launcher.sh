# The probes of the launcher, `recagent run` (docs/ai-accounts.md, section 12, step 3), and of
# seeing and stopping what it started (step 4), after those of systemd.sh, whose helpers it uses. Here sudo has the real PAM lines and sudoers
# file, with no wrapper around the check: the image's, or what sudo.rhai would write.
#
# MARK_LAUNCHER is empty when the image carries the launcher, else the folder with this
# checkout's programs and units.

CLIENT=/usr/bin/recagent
RECORDS=/var/lib/recagent/marks
COPIES=/usr/share/recagent
SOCK=/run/recagent/launcher.sock
OFF=/var/lib/recagent/off/$PERSON_UID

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
    cp "$MARK_LAUNCHER"/recagent*.socket "$MARK_LAUNCHER"/recagent*.service "$MARK_LAUNCHER"/recagent*.path /run/systemd/system/
    sed "s|/usr/bin/recagent|$CLIENT|g" "$MARK_LAUNCHER/recagent-notice.sh" >/etc/profile.d/recagent-notice.sh
    systemd-tmpfiles --create "$MARK_LAUNCHER/recagent.conf"
    mkdir -p /usr/share/polkit-1/actions
    cp "$MARK_LAUNCHER/org.levitateos.recagent.policy" /usr/share/polkit-1/actions/
    systemctl try-restart polkit
    systemctl daemon-reload
    systemctl start recagent.socket recagent-stop.socket recagent-rules.socket recagent-watch.path
}

# with_ledger: the lines that note what a sudo leaves behind, where the PAM file has none.
with_ledger() {
    awk -v check="$SHIPPED" '
        / opened$/ { has = 1 }
        { line[NR] = $0 }
        END {
            for (i = 1; i <= NR; i++) {
                print line[i]
                if (has || line[i] !~ /^session[ \t]+include[ \t]+sudo-session[ \t]*$/) continue
                print "session    [default=ignore] pam_exec.so quiet type=open_session " check " opened"
                print "session    [default=ignore] pam_exec.so quiet type=close_session " check " closed"
            }
        }'
}

# The files of sudo.rhai's agent_mark, from the image's own. An image with the check alone has
# the PAM lines already.
make_real() {
    cp "$FIXES" "$COPIES/agent-mark"
    if [ $ships = yes ]; then
        with_ledger <"$W/sudo.pam" >"$COPIES/sudo"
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
        { print }' "$W/sudo.pam" | with_ledger >"$COPIES/sudo"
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
$(systemctl is-active recagent.socket recagent-stop.socket; stat -c '%A %U:%G %n' /run/recagent "$SOCK" /run/recagent/marks /var/lib/recagent)"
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
    unmarked "$W/bin/typed" "$W/bin/launch-facts" | clean "$W/pipe"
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
    unmarked "$W/bin/typed" "$W/bin/launch-status" >"$W/saw"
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
    unmarked "$W/bin/typed" "$W/bin/launch-streams" >"$W/saw"
    # The first line is what `run` said when it asked for the password.
    tail -n +2 "$W/out/err" >"$W/out/err.program"
    see 'the script' <"$W/saw"
    see 'sums' "$(cd "$W/out" && sha256sum blob copy file-copy blob2 err.program 2>&1)"
    if cmp -s "$W/out/blob" "$W/out/blob2" || ! grep -qx end "$W/saw"; then verdict unknown - 'a control failed'
    elif cmp -s "$W/out/blob" "$W/out/copy" && cmp -s "$W/out/blob" "$W/out/file-copy" && cmp -s "$W/out/blob2" "$W/out/err.program"; then verdict holds - 'the same bytes'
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
    unmarked "$W/bin/typed" "$W/bin/launch-exact" >"$W/saw"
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
    unmarked "$W/bin/typed" "$W/bin/launch-private" >"$W/saw" &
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
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/record-inside" agent-mark-secret-argument >"$W/saw"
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
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/launched-daemon" >"$W/saw"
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
    for terminal in "$T" "$W/bin/typed"; do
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
    unmarked "$W/bin/typed" "$W/bin/launch-parent" >"$W/pipe"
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
    { rooted "$W/bin/try-control" refused; unmarked "$W/bin/typed" "$W/bin/try-control"; } >"$W/saw"
    see 'root, then the person' <"$W/saw"
    judge_refusal 'without sudo'

    begin refuse-not-wheel 'Is an account outside wheel refused?' 'the same account in wheel is not'
    as "$OTHER" -- /bin/sh "$W/bin/typed" "$W/bin/try-control" refused >"$W/saw"
    usermod -aG wheel "$OTHER"
    as "$OTHER" -- /bin/sh "$W/bin/typed" "$W/bin/try-control" >>"$W/saw"
    gpasswd -d "$OTHER" wheel >/dev/null 2>&1
    see 'outside wheel, then in it' <"$W/saw"
    judge_refusal 'no administrator'

    begin refuse-no-new-privs 'Is a no_new_privs program refused?' 'the same call without it'
    unmarked "$W/bin/typed" "$W/bin/try-less" setpriv --no-new-privs >"$W/saw"
    see 'with it, then without' <"$W/saw"
    judge_refusal 'no_new_privs'

    begin refuse-userns 'Is a program in a user namespace refused?' 'the same call outside it'
    unmarked "$W/bin/typed" "$W/bin/try-less" unshare --user --map-current-user >"$W/saw"
    see 'in one, then outside' <"$W/saw"
    judge_refusal 'a user namespace of its own'

    begin refuse-bubblewrap 'Is a program in bubblewrap refused?' 'the same call outside it'
    if command -v bwrap >/dev/null; then
        unmarked "$W/bin/typed" "$W/bin/try-less" bwrap --dev-bind / / >"$W/saw"
        see 'in it, then outside' <"$W/saw"
        judge_refusal 'cannot be started from here'
    else
        verdict unknown - 'bubblewrap is not installed'
    fi

    begin refuse-bounding-set 'Is a program without one of the capabilities in its bounding set refused?' 'the same call with all of them'
    { as "$PERSON" -p CapabilityBoundingSet=~CAP_SYS_ADMIN -- /bin/sh "$W/bin/try-control" refused; as "$PERSON" -- /bin/sh "$W/bin/typed" "$W/bin/try-control"; } >"$W/saw"
    see 'without CAP_SYS_ADMIN, then with it' <"$W/saw"
    judge_refusal 'capability bounding set'

    begin refuse-ptrace-scope 'Is everybody refused with ptrace_scope at 0?' 'the same call with the original value'
    echo 0 >"$YAMA"
    unmarked "$W/bin/typed" "$W/bin/try-control" refused >"$W/saw"
    echo "$SCOPE" >"$YAMA"
    unmarked "$W/bin/typed" "$W/bin/try-control" >>"$W/saw"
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
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/inside-mark" "$OTHER" >"$W/saw"
    after=$(records)
    unmarked "$W/bin/typed" "$W/bin/try-control" >>"$W/saw"
    see 'inside, then outside' <"$W/saw"
    see 'lines in the record' "$before before, $after after the first"
    if [ "$(grep -c '^pid .* cgroup /agent.slice/' "$W/saw")" != 2 ] || [ "$(sed -n 's/^pid .* cgroup //p' "$W/saw" | sort -u | wc -l)" != 1 ]; then verdict broken - 'the second program is not in the same mark'
    elif [ "$after" != $((before + 2)) ]; then verdict broken - 'another mark was made'
    else judge_refusal 'runs as an AI already'; fi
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
    unmarked "$W/bin/typed" "$W/bin/try-control" >"$W/saw"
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
    unmarked "$W/bin/typed" "$W/bin/try-control" >"$W/saw"
    echo '# changed' >>"$PAM"
    unmarked "$W/bin/typed" "$W/bin/try-control" changed >>"$W/saw"
    see 'as shipped, then changed' <"$W/saw"
    line=$(tail -n 2 "$RECORDS" | head -n 1)
    see 'its record' "$line"
    if ! grep -q '^control: exit 0 \[RAN\]' "$W/saw"; then verdict unknown - 'something was said, or nothing ran, with the shipped files'
    elif grep -q '^changed: exit 0 \[recagent: /etc/pam.d/sudo is not .*RAN\]' "$W/saw" &&
        printf '%s\n' "$line" | grep -qF '"changed":["/etc/pam.d/sudo"]'; then verdict holds - 'named in both'
    else verdict broken - 'not named, or not started'; fi
}

# ---------------------------------------------------------------- the password at each start

ask_password() {
    begin ask-password 'Without a terminal, where the password cannot be asked for, is nothing started?' 'the same call with a terminal, where the password is typed'
    real
    before=$(records)
    unmarked "$W/bin/try-control" refused >"$W/saw"
    between=$(records)
    unmarked "$W/bin/typed" "$W/bin/try-control" >>"$W/saw"
    see 'without a terminal, then with one' <"$W/saw"
    see 'lines in the record' "$before before, $between after the first"
    # sudo says first that it cannot ask.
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
    real
    unmarked "$W/bin/unanswered" "$W/bin/remembered" | clean "$W/saw"
    see 'the person, who only presses Enter' <"$W/saw"
    if ! grep -q '^remembered: exit 0' "$W/saw"; then verdict unknown - 'sudo did not remember it'
    elif grep -q '^refused: .*RAN' "$W/saw"; then verdict broken - 'it was started'
    elif grep -q '^refused: exit 125 .*password was not given' "$W/saw"; then verdict holds - 'asked again'
    else verdict unknown - 'not started, but not for the reason meant'; fi
}

# A client of its own, which sends the byte that says the password was given. With `yes` it has
# sudo note that first, as `recagent run` does.
cat >"$W/bin/own-client.py" <<'EOF'
import socket, struct, subprocess, sys
client = socket.socket(socket.AF_UNIX)
client.settimeout(30)
client.connect("/run/recagent/launcher.sock")
def frame():
    head = client.recv(5, socket.MSG_WAITALL)
    size = int.from_bytes(head[1:], "little")
    return head[:1].decode(), client.recv(size, socket.MSG_WAITALL).decode(errors="replace") if size else ""
strings = b"/\0true\0"
client.sendall(b"recagnt1" + struct.pack("<6I", 7, 0o22, 0, 1, 0, len(strings)) + strings)
kind, token = frame()
if kind != "A":
    sys.exit(f"asked nothing: {kind} {token}")
if sys.argv[1] == "yes":
    with open("/run/agent-mark/password", "rb") as password:
        subprocess.run(["sudo", "-k", "-S", "-p", "", "--", "/usr/libexec/recagent/recagent-launcher", "--yes", token], stdin=password, check=True)
client.sendall(b"y")
kind, said = frame()
print(f"{sys.argv[1]}: {kind} {said}")
EOF
put own-client <<'EOF'
python3 /run/agent-mark/bin/own-client.py "$1" 2>&1
EOF
ask_yes() {
    begin ask-yes "Is a client that says by itself that the password was given refused, without root's yes?" 'the same client with the yes is served'
    real
    before=$(records)
    unmarked "$W/bin/own-client" no >"$W/saw"
    between=$(records)
    unmarked "$W/bin/own-client" yes >>"$W/saw"
    see 'without the yes, then with it' <"$W/saw"
    see 'lines in the record' "$before before, $between after the first"
    if grep -q '^no: S' "$W/saw" || [ "$between" != "$before" ]; then verdict broken - 'it was started'
    elif ! grep -q '^yes: S' "$W/saw"; then verdict unknown - 'the control was not served'
    elif grep -q '^no: R .*password was not given' "$W/saw"; then verdict holds - 'refused'
    else verdict unknown - 'not started, but not for the reason meant'; fi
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
    begin open-start 'Does `recagent open` with a full path start a mark with root on a terminal, name the program without its path, and keep RECAGENT_WINDOW from it?' "the person's own sudo is refused (launch-sudo)"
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
    real
    before=$(records)
    {
        unmarked "$W/bin/open" script env
        as "$OTHER" -- /bin/sh "$W/bin/on-terminal" "$W/bin/open" other env
        rooted "$W/bin/on-terminal" "$W/bin/open" root env
        unmarked "$W/bin/on-terminal" "$W/bin/open" less setpriv --no-new-privs
    } | clean "$W/saw"
    after=$(records)
    see 'the four' <"$W/saw"
    see 'lines in the record' "$before before, $after after"
    good=yes
    for one in script other root less; do
        grep -q "^$one: window none, .* cgroup " "$W/saw" && grep -q "^$one ended: 0" "$W/saw" || good=no
    done
    if [ "$after" != "$before" ] || grep -q 'cgroup /agent.slice/' "$W/saw"; then verdict broken - 'a mark was made'
    elif [ $good = yes ] && [ "$(grep -c '^recagent: ' "$W/saw")" = 1 ] && grep -q '^recagent: sh starts without root\. .*no_new_privs' "$W/saw"; then verdict holds - 'all four ran, and one line was said'
    else verdict broken - 'one did not run, or something else was said'; fi
}

open_refused() {
    begin open-refused 'Does `recagent open` refuse while the AI is stopped, also without a terminal?' 'the same call after `resume` runs'
    real
    from_terminal "$W/bin/try-stop" >"$W/saw"
    unmarked "$W/bin/open" stopped env >>"$W/saw"
    $CLIENT resume --user "$PERSON" >>"$W/saw" 2>&1
    unmarked "$W/bin/open" resumed env >>"$W/saw"
    see 'the stop, then the two' <"$W/saw"
    if ! grep -q '^resumed ended: 0' "$W/saw"; then verdict unknown - 'the control did not run'
    elif grep -q '^stopped: ' "$W/saw"; then verdict broken - 'it was started'
    elif grep -q '^stopped ended: 125' "$W/saw" && grep -q '^recagent: Your AI is stopped' "$W/saw"; then verdict holds - 'refused, with the reason'
    else verdict unknown - 'not started, but not for the reason meant'; fi
}

# No program asks for passwords on this machine's desktop, so nobody can give one. A rule of the
# test's own says yes in the control, which shows that polkit's answer decides.
open_window() {
    begin open-window 'Is a start from a menu refused when nobody gives the password in a window?' "where there is polkit, the same start with a rule that answers yes"
    real
    unmarked "$W/bin/open" window env RECAGENT_WINDOW=1 >"$W/saw"
    if command -v pkcheck >/dev/null; then
        rule=/etc/polkit-1/rules.d/00-agent-mark.rules
        mkdir -p /etc/polkit-1/rules.d
        echo 'polkit.addRule(function(action, subject) { if (action.id == "org.levitateos.recagent.start") return polkit.Result.YES; });' >"$rule"
        chmod 644 "$rule"
        systemctl restart polkit
        unmarked "$W/bin/open" allowed env RECAGENT_WINDOW=1 >>"$W/saw"
        rm -f "$rule"
        systemctl restart polkit
    else
        echo 'there is no polkit here' >>"$W/saw"
    fi
    see 'without an answer, then with a yes' <"$W/saw"
    if grep -q '^window: ' "$W/saw"; then verdict broken - 'it was started'
    elif ! grep -q '^there is no polkit' "$W/saw" && ! grep -q "^allowed: window none, root 0, cgroup /agent.slice/" "$W/saw"; then verdict unknown - 'the control was not started'
    elif grep -q '^recagent: It was not started: ' "$W/saw" && grep -q '^window ended: 125' "$W/saw"; then verdict holds - 'refused, with the reason'
    else verdict unknown - 'not started, but not for the reason meant'; fi
}

put open-first <<'EOF'
. /run/agent-mark/bin/launcher-tools
exec $CLIENT open "$(command -v sleep)" 300
EOF
put open-second <<'EOF'
. /run/agent-mark/bin/launcher-tools
export RECAGENT_WINDOW=1
try same $CLIENT open "$(command -v sleep)" 0
try other $CLIENT open "$(command -v true)"
EOF
open_second() {
    begin open-second 'Is a program that runs in a mark already started from the menu a second time without a question?' 'another program is not started, because nobody answers'
    real
    unmarked "$W/bin/on-terminal" "$W/bin/open-first" >"$W/first" &
    left=20
    until $CLIENT list --all 2>/dev/null | grep -q ' sleep '; do
        left=$((left - 1))
        [ $left -gt 0 ] || break
        sleep 1
    done
    before=$(records)
    unmarked "$W/bin/open-second" >"$W/saw"
    after=$(records)
    from_terminal "$W/bin/try-stop" >/dev/null
    wait
    see 'the same program, then another' <"$W/saw"
    see 'lines in the record' "$before before, $after after"
    if [ $left = 0 ]; then verdict unknown - 'the first one did not run'
    elif ! grep -q '^other: exit 125 ' "$W/saw"; then verdict broken - 'another program was started too'
    elif grep -q '^same: exit 0 \[\]' "$W/saw" && [ "$before" = "$after" ]; then verdict holds - 'started, in no new mark'
    else verdict broken - 'it was asked for, or refused'; fi
}

# ---------------------------------------------------------------- seeing what runs

# is_there FILE: the process whose number the file has runs.
is_there() { [ -s "$1" ] && alive "$(cat "$1")"; }
# start_idle: a launched program that waits, in out/idle, with its client in the background.
start_idle() {
    rm -f "$W/out/idle" "$W/out/client"
    unmarked "$W/bin/typed" "$W/bin/launch-idle" >"$W/idle" &
    wait_file "$W/out/idle"
}

put try-list <<'EOF'
. /run/agent-mark/bin/launcher-tools
try "$1" $CLIENT list
try "$1-all" $CLIENT list --all
try "$1-json" $CLIENT list --all --json
EOF
put try-help <<'EOF'
. /run/agent-mark/bin/launcher-tools
try help $CLIENT run --help
EOF
look_list() {
    begin look-list 'Does `recagent list` show a running mark to its owner, with the program, and to another account only with --all?' 'the mark runs, and is gone from the list when it has ended'
    real
    start_idle
    unit=$(basename "$(cgroup_of "$(cat "$W/out/idle" 2>/dev/null)")")
    { unmarked "$W/bin/try-list" own; as "$OTHER" -- /bin/sh "$W/bin/try-list" other; } >"$W/saw"
    before=$(records)
    unmarked "$W/bin/try-help" >>"$W/saw"
    started=$(($(records) - before))
    root=$(SUDO_UID=$PERSON_UID $CLIENT list 2>&1)
    see '`recagent list` as sudo runs it for the person' "$root"
    see 'lines in the record from `recagent run --help`' "$started"
    systemctl stop "$unit"
    wait
    unmarked "$W/bin/try-list" after >>"$W/saw"
    see "the owner, another account, and the owner after the end of $unit" <"$W/saw"
    if ! grep -q "^after: exit 0 \[No AI of yours is running" "$W/saw"; then verdict unknown - 'a control failed'
    elif [ "$started" != 0 ] || ! grep -q '^help: exit 0 \[Usage: recagent run' "$W/saw"; then verdict broken - '`run --help` started something'
    elif ! echo "$root" | grep -q "$unit"; then verdict broken - 'sudo does not list the AI of the person'
    elif grep -q "^own: exit 0 \[SINCE.* 20[0-9-]* [0-9:]* *$PERSON *sh *$unit\]" "$W/saw" &&
        grep -q "^own-json: exit 0 .*\"on\":true.*\"unit\":\"$unit\",\"uid\":$PERSON_UID,.*\"program\":\"sh\",\"since\":[0-9]" "$W/saw" &&
        grep -q '^other: exit 0 \[No AI of yours' "$W/saw" &&
        grep -q "^other-all: exit 0 .*$PERSON *not known *$unit\]" "$W/saw"; then verdict holds - 'listed to both as meant'
    else verdict broken - 'the list is not as it should be'; fi
}

# ---------------------------------------------------------------- the stop switch

put try-stop <<'EOF'
. /run/agent-mark/bin/launcher-tools
try "${1:-stop}" $CLIENT stop
EOF
put stop-inside <<'EOF'
out=/run/agent-mark/out
setsid sh -c 'trap "" TERM HUP; echo $$ >'$out/$1.daemon'; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
setsid sudo -n sh -c 'trap "" TERM HUP; echo $$ >'$out/$1.root'; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
echo $$ >$out/$1.main
sleep 300
EOF
put stop-target <<'EOF'
exec sh /run/agent-mark/bin/launch /run/agent-mark/bin/stop-inside "$1"
EOF
stop_marks() {
    begin stop-marks 'Does `recagent stop` end every mark of the person at once: with and without a terminal, a daemon deaf to SIGTERM and a root child?' 'all six ran in two marks just before'
    real
    unmarked "$T" "$W/bin/stop-target tty" >"$W/tty" &
    unmarked "$W/bin/typed" "$W/bin/stop-target" pipe >"$W/pipe" &
    ran=yes
    for one in tty.main tty.daemon tty.root pipe.main pipe.daemon pipe.root; do
        wait_file "$W/out/$one" && is_there "$W/out/$one" || ran=no
        see "$one" "$(cat "$W/out/$one" 2>/dev/null), $(cgroup_of "$(cat "$W/out/$one" 2>/dev/null)")"
        cgroup_of "$(cat "$W/out/$one" 2>/dev/null)" | grep -q "^/agent.slice/agent-$PERSON_UID-" || ran=no
    done
    from=$(date +%s)
    from_terminal "$W/bin/try-stop" >"$W/saw"
    took=$(($(date +%s) - from))
    dead=yes
    for one in tty.main tty.daemon tty.root pipe.main pipe.daemon pipe.root; do
        ! is_there "$W/out/$one" || dead=no
    done
    wait
    see "the stop, $took seconds" <"$W/saw"
    see 'the client on the terminal' <"$W/tty"
    see 'the client without' <"$W/pipe"
    if [ $ran = no ]; then verdict unknown - 'not all of them ran in a mark'
    elif [ $dead = no ]; then verdict broken - 'something runs on'
    elif grep -q "^stop: exit 0 \[Your AI is stopped. Ended: .*sh (agent-$PERSON_UID-.*sudo recagent resume" "$W/saw" &&
        grep -q 'Your AI is stopped' "$W/tty" && grep -q 'Your AI is stopped' "$W/pipe"; then verdict holds - 'all six gone, and everybody was told'
    else verdict broken - 'they are gone, but the person was not told what happened'; fi
}

put stop-su-inside <<'EOF'
setsid sudo -n su - root -c 'trap "" TERM HUP; echo $$ >/run/agent-mark/out/su; while :; do sleep 5; done' >/dev/null 2>&1 </dev/null &
echo $$ >/run/agent-mark/out/main
sleep 300
EOF
stop_su() {
    begin stop-su 'Does the stop end a root shell that `sudo su -` opened, whose session step takes it out of the mark?' 'it ran just before'
    real
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/stop-su-inside" >"$W/saw" &
    wait_file "$W/out/su" && is_there "$W/out/su" && ran=yes || ran=no
    see 'the root shell' "$(cat "$W/out/su" 2>/dev/null), $(cgroup_of "$(cat "$W/out/su" 2>/dev/null)")"
    from_terminal "$W/bin/try-stop" >"$W/stop"
    wait
    see 'the stop' <"$W/stop"
    if [ $ran = no ]; then verdict unknown - 'it did not run'
    elif is_there "$W/out/su"; then verdict broken - 'it runs on'; kill -KILL "$(cat "$W/out/su")"
    else verdict holds - 'gone'; fi
}

stop_refuses() {
    begin stop-refuses 'Is a start after the stop refused, with the way to turn it on again, also when the sockets start anew?' 'the same start ran before the stop; the state is a file of root on a disk'
    real
    { unmarked "$W/bin/typed" "$W/bin/try-control"; from_terminal "$W/bin/try-stop"; } >"$W/saw"
    systemctl daemon-reload
    systemctl restart recagent.socket recagent-stop.socket
    unmarked "$W/bin/typed" "$W/bin/try-control" refused >>"$W/saw"
    state="$(stat -c '%U:%G %a' "$OFF" 2>&1) on $(stat -f -c %T "$(dirname "$OFF")" 2>&1)"
    see 'before, the stop, after' <"$W/saw"
    see "$OFF" "$state"
    case $state in
        'root:root 644 on tmpfs' | 'root:root 644 on ramfs') verdict broken - 'the state does not survive a restart' ;;
        'root:root 644 on '*) judge_refusal 'sudo recagent resume' ;;
        *) verdict broken - 'there is no such state' ;;
    esac
}

put race-inside <<'EOF'
echo $$ >>/run/agent-mark/out/race
exec sleep 300
EOF
# The clients are not waited for one by one: those that were not refused must end by the stop.
put race-client <<EOF
exec $CLIENT run sh /run/agent-mark/bin/race-inside
EOF
put stop-race <<'EOF'
. /run/agent-mark/bin/launcher-tools
start() { sh /run/agent-mark/bin/typed /run/agent-mark/bin/race-client >>/run/agent-mark/out/race.said 2>&1 & }
start
wait_file /run/agent-mark/out/race
for _ in 1 2 3 4 5 6 7 8 9 10; do start; done
try stop $CLIENT stop &
for _ in 1 2 3 4 5 6 7 8 9 10; do start; done
wait
echo "all clients ended"
EOF
stop_race() {
    begin stop-race 'Does no mark get by that is being started at the moment of the stop?' 'one ran before it; twenty more were started around it'
    real
    unmarked "$W/bin/stop-race" >"$W/saw"
    left=0
    for pid in $(cat "$W/out/race"); do ! alive "$pid" || left=$((left + 1)); done
    see 'the script' <"$W/saw"
    see 'programs that ran, and what the clients said' "$(wc -l <"$W/out/race"); $(sort "$W/out/race.said" | uniq -c)"
    see 'marks left' "$(systemctl list-units --plain --no-legend 'agent-*.service')"
    if [ ! -s "$W/out/race" ] || ! grep -q '^stop: exit 0' "$W/saw"; then verdict unknown - 'a control failed'
    elif [ $left = 0 ] && grep -q '^all clients ended' "$W/saw" && [ -z "$(systemctl list-units --plain --no-legend "agent-$PERSON_UID-*.service")" ]; then verdict holds - 'none is left'
    else verdict broken - "$left run on, or a client does"; fi
}

put sudo-n-id <<'EOF'
. /run/agent-mark/bin/tools
try sudo sudo -n id -u
EOF
stop_sudo() {
    begin stop-sudo 'Is sudo in a mark refused while the AI is stopped, and when that cannot be read?' 'the same sudo in the same kind of mark gives root before and after; the mark is made by hand, because a stop leaves none'
    real
    marked_sudo() { new_mark; in_mark "$W/bin/sudo-n-id" >"$W/$1"; see "$1" <"$W/$1"; }
    marked_sudo before
    : >"$OFF"
    marked_sudo stopped
    rm -f "$OFF"
    mv "$(dirname "$OFF")" "$W/off"
    marked_sudo unreadable
    mv "$W/off" "$(dirname "$OFF")"
    marked_sudo after
    if ! got_root "$W/before" sudo || ! got_root "$W/after" sudo; then verdict unknown - 'the control got no root'
    elif refused "$W/stopped" sudo && refused "$W/unreadable" sudo; then verdict holds - 'refused both times'
    else verdict broken - 'root while the AI is stopped'; fi
}

# ---------------------------------------------------------------- the ledger

put own-units <<'EOF'
. /run/agent-mark/bin/tools
sudo -S -p '' systemd-run --unit="$1" sleep 300 </run/agent-mark/password >/run/agent-mark/out/own.said 2>&1
echo "$1: exit $?"
sudo -k
EOF
put ledger-file <<'EOF'
cat >/etc/systemd/system/agent-mark-file.service <<'UNIT'
[Service]
ExecStart=/usr/bin/sleep 300
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now agent-mark-file.service
EOF
put ledger-open <<'EOF'
systemd-run --unit=agent-mark-open.service sleep 300
echo open >/run/agent-mark/out/open
sleep 300
EOF
put ledger-inside <<'EOF'
. /run/agent-mark/bin/tools
try service sudo -n systemd-run --unit=agent-mark-left.service sleep 300
try timer sudo -n systemd-run --unit=agent-mark-timer --on-active=900 true
try soon sudo -n systemd-run --unit=agent-mark-soon --on-active=1 --timer-property=AccuracySec=100ms sleep 300
# A root shell that writes a unit file and starts it.
try file sudo -n sh /run/agent-mark/bin/ledger-file
echo done >/run/agent-mark/out/ready
exec sudo -n sh /run/agent-mark/bin/ledger-open
EOF
put launch-ledger <<'EOF'
exec sh /run/agent-mark/bin/launch /run/agent-mark/bin/ledger-inside
EOF
LEFT='agent-mark-left.service agent-mark-timer.timer agent-mark-soon.service agent-mark-file.service agent-mark-open.service'
stop_ledger() {
    begin stop-ledger 'Does the stop end what the AI handed to systemd: a service, a timer, what a timer started, a unit file it wrote and enabled, and a unit of a sudo that is still open?' 'all five ran just before; the file stays, and the person is told that it starts again'
    real
    unmarked "$W/bin/own-units" outside-before.service >"$W/own"
    unmarked "$W/bin/typed" "$W/bin/launch-ledger" >"$W/saw" &
    wait_file "$W/out/ready" 40
    wait_file "$W/out/open" 40
    sleep 3
    # Now a sudo of the AI is open, and what the person started counts as the AI's (the ledger
    # goes by time), so theirs is from before.
    before=$(systemctl is-active $LEFT 2>&1 | tr '\n' ' ')
    see 'ledgers' "$(head -n 20 /run/recagent/ledger/* /var/lib/recagent/ledger/* 2>&1; ls /run/recagent/sudo)"
    from_terminal "$W/bin/try-stop" >"$W/stop"
    wait
    after=$(systemctl is-active $LEFT 2>&1 | tr '\n' ' ')
    own=$(systemctl is-active outside-before.service)
    see 'the AI' <"$W/saw"
    see 'the stop' <"$W/stop"
    see "$LEFT" "before: $before
after: $after"
    kept=$(systemctl is-enabled agent-mark-file.service 2>&1)
    see 'the unit file' "$kept"
    if [ "$before" != 'active active active active active ' ]; then verdict unknown - 'not all of them ran'
    elif printf '%s\n' "$after" | grep -qE '(^| )(active|activating|deactivating) '; then verdict broken - 'something runs on'
    elif [ "$kept" = enabled ] && grep -q '^stop: exit 0 .*start again with the computer: agent-mark-file.service' "$W/stop"; then verdict holds - 'all five are stopped, and the file is named'
    else verdict broken - 'stopped, but the unit file is gone or not named'; fi

    begin stop-own-unit 'Is a unit left alone that the person started outside a mark?' 'they started it with their password, and the same stop ended the units of the AI'
    see 'the person' <"$W/own"
    see 'outside-before.service after the stop' "$own"
    if ! grep -q '^outside-before.service: exit 0' "$W/own"; then verdict unknown - 'it was not started'
    elif [ "$own" = active ]; then verdict holds - 'it runs on'
    else verdict broken - 'the stop ended it'; fi
    systemctl disable --now agent-mark-file.service >/dev/null 2>&1
    systemctl stop outside-before.service $LEFT agent-mark-soon.timer >/dev/null 2>&1
    rm -f /etc/systemd/system/agent-mark-file.service
    systemctl daemon-reload
}

put ledger-time <<'EOF'
from=$(date +%s%N)
for _ in 1 2 3 4 5 6 7 8 9 10; do sudo -n true || exit; done
echo "$((($(date +%s%N) - from) / 10000000)) ms"
EOF
ledger_time() {
    begin ledger-time 'Does the ledger make a sudo at most 50 ms slower?' 'ten times sudo in a mark without its two PAM lines, then ten times with them'
    real
    grep -vE ' (opened|closed)$' "$COPIES/sudo" >"$PAM"
    without=$(unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/ledger-time" | tr -d '\r' | grep ' ms$')
    cp "$COPIES/sudo" "$PAM"
    with=$(unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/ledger-time" | tr -d '\r' | grep ' ms$')
    see 'one sudo' "without: $without
with: $with"
    case "$without,$with" in
        [0-9]*' ms,'[0-9]*' ms')
            more=$((${with% ms} - ${without% ms}))
            if [ $more -le 50 ]; then verdict holds - "$more ms"; else verdict broken - "$more ms"; fi ;;
        *) verdict unknown - 'sudo did not work' ;;
    esac
}

# ---------------------------------------------------------------- who can stop, and turn it on

put stop-less <<'EOF'
. /run/agent-mark/bin/launcher-tools
try stop "$@" $CLIENT stop
EOF
put stop-self <<'EOF'
echo $$ >/run/agent-mark/out/idle
. /run/agent-mark/bin/launcher-tools
wait_file /run/agent-mark/out/go
$CLIENT stop
sleep 300
EOF
stop_anywhere() {
    begin stop-anywhere 'Does the stop work from a no_new_privs process, a user namespace and inside a mark?' 'an AI ran before each'
    real
    ran=yes good=yes
    for less in 'setpriv --no-new-privs' 'unshare --user --map-current-user'; do
        rm -f "$OFF"
        start_idle && is_there "$W/out/idle" || ran=no
        unmarked "$W/bin/stop-less" $less >"$W/saw"
        wait
        see "through $less" <"$W/saw"
        grep -q '^stop: exit 0' "$W/saw" && ! is_there "$W/out/idle" && [ -e "$OFF" ] || good=no
    done
    rm -f "$OFF" "$W/out/idle"
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/stop-self" >"$W/saw" &
    wait_file "$W/out/idle" && is_there "$W/out/idle" || ran=no
    echo go >"$W/out/go"
    wait
    see 'inside a mark' <"$W/saw"
    ! is_there "$W/out/idle" && [ -e "$OFF" ] || good=no
    if [ $ran = no ]; then verdict unknown - 'the AI did not run'
    elif [ $good = yes ]; then verdict holds - 'from all three'
    else verdict broken - 'not from all three'; fi
}

put stop-other <<'EOF'
. /run/agent-mark/bin/launcher-tools
try named $CLIENT stop --user "$1"
try resume $CLIENT resume --user "$1"
# What root sends, from somebody who is not.
python3 - "$2" <<'PYTHON'
import socket, sys
client = socket.socket(socket.AF_UNIX)
client.connect("/run/recagent/stop.sock")
try:
    client.sendall(sys.argv[1].encode() + b"\n")
except OSError:
    pass
print("socket:", client.recv(4096)[5:].decode(errors="replace").replace("\n", " "))
PYTHON
try own $CLIENT stop
EOF
stop_others() {
    begin stop-others "Can another account neither stop the person's AI nor turn it on?" 'the same account can stop its own; the AI of the person runs'
    real
    start_idle && ran=yes || ran=no
    as "$OTHER" -- /bin/sh "$W/bin/stop-other" "$PERSON" "$PERSON_UID" >"$W/saw"
    is_there "$W/out/idle" && [ ! -e "$OFF" ] && runs=yes || runs=no
    see 'the other account, while the AI runs' <"$W/saw"
    from_terminal "$W/bin/try-stop" >/dev/null
    wait
    as "$OTHER" -- /bin/sh "$W/bin/stop-other" "$PERSON" "$PERSON_UID" >"$W/off"
    see 'and when it is stopped' <"$W/off"
    [ -e "$OFF" ] && off=yes || off=no
    see 'states' "$(ls -l "$(dirname "$OFF")")"
    if [ $ran = no ] || ! grep -q '^own: exit 0 \[Your AI is stopped' "$W/saw" || [ ! -e "$(dirname "$OFF")/$OTHER_UID" ]; then verdict unknown - 'a control failed'
    elif [ $runs = yes ] && [ $off = yes ] && refused "$W/saw" named && refused "$W/off" resume; then verdict holds - 'neither'
    else verdict broken - 'it changed the AI of the person'; fi
}

put resume-password <<'EOF'
. /run/agent-mark/bin/launcher-tools
sudo -S -p '' true </run/agent-mark/password 2>/dev/null
try remembered sudo -n id -u
try stop $CLIENT stop
try forgotten sudo -n id -u
try plain $CLIENT resume
try without sudo -n $CLIENT resume
try still $CLIENT run echo RAN
sudo -S -p '' $CLIENT resume </run/agent-mark/password
echo "with: exit $?"
sudo -k
try again $CLIENT run echo RAN
EOF
resume_password() {
    begin resume-password "Does turning the AI on need the person's password, also right after they gave it to sudo?" 'sudo remembered it before the stop; with the password it works, and a program starts'
    real
    unmarked "$W/bin/typed" "$W/bin/resume-password" >"$W/saw"
    see 'the person' <"$W/saw"
    if ! got_root "$W/saw" remembered || ! grep -q '^stop: exit 0' "$W/saw"; then verdict unknown - 'a control failed'
    elif refused "$W/saw" forgotten && refused "$W/saw" plain && refused "$W/saw" without && refused "$W/saw" still &&
        grep -q '^with: exit 0' "$W/saw" && grep -q '^again: exit 0 \[RAN\]' "$W/saw"; then verdict holds - 'only with it'
    else verdict broken - 'without it, or not with it either'; fi
}

# ---------------------------------------------------------------- the notice and the record

put login-shell <<'EOF'
bash -lic 'echo the shell works' 2>/dev/null </dev/null
EOF
notice_once() {
    begin notice-once 'Does the next login shell show once what was started as the AI, and not to the AI itself?' 'every shell starts; a second start is shown again'
    real
    unmarked "$W/bin/login-shell" >"$W/clear"
    unmarked "$W/bin/typed" "$W/bin/try-control" >"$W/saw"
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/login-shell" >"$W/marked"
    unmarked "$W/bin/login-shell" >"$W/first"
    unmarked "$W/bin/login-shell" >"$W/second"
    unmarked "$W/bin/typed" "$W/bin/try-control" >>"$W/saw"
    unmarked "$W/bin/login-shell" >"$W/third"
    for one in clear marked first second third; do see "$one" <"$W/$one"; done
    count() { grep -c '^Started as your AI: ' "$W/$1"; }
    if [ "$(cat "$W/clear" "$W/marked" "$W/first" "$W/second" "$W/third" | grep -c '^the shell works')" != 5 ] || [ "$(grep -c RAN "$W/saw")" != 2 ]; then verdict unknown - 'a control failed'
    elif [ "$(count marked)" = 0 ] && [ "$(count second)" = 0 ] && grep -q '^Started as your AI: echo, at 20' "$W/first" &&
        [ "$(count third)" = 1 ] && grep -q '^Started as your AI: echo, at 20' "$W/third"; then verdict holds - 'once each'
    else verdict broken - 'not shown, or shown again'; fi
}

record_full() {
    begin record-full 'When the record is full, does it begin anew, keep one older file, and still know the start of a running mark?' 'it is filled twice while the mark runs'
    real
    start_idle && ran=yes || ran=no
    for _ in 1 2; do
        yes '{"filled":"by the test"}' | head -n 100000 >>"$RECORDS"
        unmarked "$W/bin/typed" "$W/bin/try-control" >"$W/saw"
        see 'a start with a full record, and the files' "$(cat "$W/saw"; stat -c '%U:%G %a %s %n' "$RECORDS"*)"
        grep -q '^control: exit 0 \[RAN\]' "$W/saw" || ran=no
    done
    unmarked "$W/bin/try-list" own >"$W/saw"
    see 'the list' <"$W/saw"
    from_terminal "$W/bin/try-stop" >/dev/null
    wait
    if [ $ran = no ]; then verdict unknown - 'a program did not start'
    elif [ "$(wc -c <"$RECORDS")" -lt 100000 ] && [ "$(stat -c '%U:%G %a' "$RECORDS.1")" = 'root:wheel 640' ] &&
        [ "$(ls "$RECORDS"* | wc -l)" = 2 ] && grep -q "^own: exit 0 .* sh *agent-$PERSON_UID-" "$W/saw"; then verdict holds - 'both, and the list names the program'
    else verdict broken - 'too long, or the start is lost'; fi
    rm -f "$RECORDS.1"
}

for one in launch_works launch_status launch_streams launch_exact launch_size launch_private launch_record \
    launch_daemon launch_client_killed launch_parent ask_password ask_remembered ask_yes open_start open_direct open_refused open_window open_second launch_refusals launch_in_mark launch_bad_clients launch_changed \
    look_list stop_marks stop_su stop_refuses stop_race stop_sudo stop_ledger ledger_time stop_anywhere stop_others resume_password \
    notice_once record_full; do
    probe $one
done
