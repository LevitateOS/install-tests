# The probes of agents that start by themselves (docs/ai-accounts.md, section 14): the rules,
# the watcher, the walls of `look`, and how a run is limited, told and stopped. They come after
# those of launcher.sh, whose helpers and real PAM files they use.
#
# Events and messages go through a stand-in for `recmcp`, which every probe but the first
# uses, so that an event comes when the probe wants it. The stand-in agent is in /var, because
# an agent that may only look does not see /run.

STAND=$W/stand
AGENT=/var/lib/agent-mark-agent
RULES=/var/lib/recagent/rules
WATCH=recagent-watch.service
LOOK_AT=/var/lib/agent-mark-home

mkdir -p "$STAND" && chmod 755 "$STAND"

# What the image has, before the stand-in hides it.
/usr/bin/recmcp events </dev/null >/dev/null 2>&1 && REAL_EVENTS=yes || REAL_EVENTS=no

put recmcp <<'EOF'
#!/bin/sh
# TEST ONLY. Events come from two files, and a message goes to the journal.
stand=/run/agent-mark/stand
case $1 in
    events)
        cat $stand/held
        tail -n 0 -f $stand/live &
        cat >/dev/null
        kill $!
        ;;
    tell)
        echo "TELL $3: $(cat)"
        answer=$(cat $stand/answer)
        [ "$answer" != hang ] || exec sleep 300
        exit "$answer"
        ;;
esac
EOF
# The first line of the instructions says what it does.
cat >"$AGENT" <<'EOF'
#!/bin/sh
# TEST ONLY: an agent that reads its instructions on standard input.
text=$(cat)
set -- $(printf '%s\n' "$text" | head -n 1)
printf '%s\n' "$text" | sed 's/^/READ /'
echo "AGENT uid $(id -u), groups $(id -Gn), in $(pwd -P), HOME $HOME, cgroup $(sed -n 's/^0:://p' /proc/self/cgroup)"
echo "SUDO $(sudo -n id -u 2>&1 | head -n 1)"
[ "$1" != sleep ] || sleep "$2"
echo "DONE"
[ "$1" != fail ] || exit 7
EOF
chmod 755 "$AGENT"

# stand_in: the stand-in in the place of recmcp. The root is read-only, so a system without the
# command gets a layer over /usr/bin, like those of launcher.sh.
stand_in() {
    if [ ! -e /usr/bin/recmcp ]; then
        mkdir -p "$W/over/bin/up" "$W/over/bin/work"
        mount -t overlay overlay -o "lowerdir=/usr/bin,upperdir=$W/over/bin/up,workdir=$W/over/bin/work" /usr/bin
        cp "$W/bin/recmcp" /usr/bin/recmcp
    else
        mount --bind "$W/bin/recmcp" /usr/bin/recmcp
    fi
}

# fresh: no rule, no event, and messages that arrive.
fresh() {
    real
    : >"$STAND/held"
    : >"$STAND/live"
    echo 0 >"$STAND/answer"
    FROM=$(date +%s)
    STARTS=$(all_starts)
}

# rule NAME ARGUMENT...: root makes a rule of the person's that starts the stand-in agent.
rule() {
    name=$1
    shift
    $CLIENT rules add "$name" --user "$PERSON" "$@" -- "$AGENT" 2>&1
}
rules() { $CLIENT rules "$@" --user "$PERSON" 2>&1; }

# failed SERVICE [MORE]: this service fails. MORE goes into the line, such as ,"held":true .
failed() {
    printf '{"event":"service_failed","at":%s,"data":{"service":"%s","result":"exit-code","failed_at":"2026-12-22T01:00:00Z"}%s}\n' \
        "$(date +%s)" "$1" "${2:-}"
}
happens() { failed "$1" >>"$STAND/live"; }

all_starts() { grep '"program":' "$RECORDS" 2>/dev/null | grep -c '"rule":'; }
# starts: by rules, since `fresh`.
starts() { echo $(($(all_starts) - STARTS)); }

# state NAME: ready, running, waiting or resting.
state() { rules show "$1" | sed -n 's/^Now:  *\([a-z]*\),.*/\1/p'; }
# until_state NAME STATE [SECONDS]
until_state() {
    left=${3:-20}
    until [ "$(state "$1")" = "$2" ]; do
        [ "$left" -gt 0 ] || return 1
        left=$((left - 1))
        sleep 1
    done
}
# until_heard: the watcher listens, so an event is not lost.
until_heard() {
    left=20
    until pgrep -f "tail -n 0 -f $STAND/live" >/dev/null; do
        [ "$left" -gt 0 ] || return 1
        left=$((left - 1))
        sleep 1
    done
}

# said RULE: what its agent wrote. told: the messages.
said() { journalctl --sync; journalctl -b -o cat --no-pager --since "@$FROM" -t "recagent-$1"; }
told() { journalctl --sync; journalctl -b -o cat --no-pager --since "@$FROM" -t recagent-watch | grep '^TELL '; }

# ---------------------------------------------------------------- the rules

events_real() {
    begin events-real 'Does a service that really fails wake an agent through the recmcp of this system?' 'none: recmcp must know `events`'
    real
    FROM=$(date +%s)
    if [ $REAL_EVENTS = no ]; then
        verdict unknown - 'recmcp is not here, or does not know `events`'
        return
    fi
    see 'the rule' "$(rule real --event service_failed --service person-boom --instructions look)"
    sleep 5
    systemd-run --quiet --unit=person-boom.service false
    left=40
    until said real | grep -q '^DONE'; do
        [ "$left" -gt 0 ] || break
        left=$((left - 1))
        sleep 1
    done
    see 'the agent' "$(said real)"
    see 'the watcher' "$(journalctl -b -o cat --no-pager --since "@$FROM" -u "$WATCH")"
    if said real | grep -q '^READ {.*"service":"person-boom.service"'; then verdict holds - 'it was started and got the event'
    else verdict broken - 'no agent was started'; fi
}

put rules-person <<EOF
. /run/agent-mark/bin/tools
try add $CLIENT rules add own --event service_failed --may fix --instructions x -- $AGENT
try socket python3 /run/agent-mark/bin/ask-rules '{"uid":null,"do":{"try":"given"}}'
try on $CLIENT rules on
try others python3 /run/agent-mark/bin/ask-rules '{"uid":0,"do":"list"}'
try list $CLIENT rules list --json
try elsewhere $CLIENT rules remove given --user $OTHER
try sudo sudo -n $CLIENT rules add marked --event service_failed --instructions x -- $AGENT
EOF
put ask-rules <<'EOF'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect("/run/recagent/rules.sock")
s.sendall(sys.argv[1].encode() + b"\n")
said = s.makefile().read()
print(said)
sys.exit('"ok":true' not in said)
EOF
rules_root() {
    begin rules-root 'Does a rule need root, by the command and on the socket, which sudo gives in a mark by itself?' 'root made one rule, which its account sees and another does not'
    fresh
    see 'by root' "$(rule given --event service_failed --service given --instructions x)"
    unmarked "$W/bin/rules-person" >"$W/person"
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/rules-person" >"$W/marked"
    as "$OTHER" -- /bin/sh "$W/bin/rules-person" >"$W/other"
    see 'the person' <"$W/person"
    see 'their AI in a mark' <"$W/marked"
    see 'another account' <"$W/other"
    see 'the files' "$(stat -c '%U:%G %a %n' "$RULES" "$RULES"/* 2>&1)"
    see 'the record' "$(tail -n 2 "$RECORDS")"
    see 'the messages' "$(told)"
    if ! grep -q '^list: exit 0 .*"name":"given"' "$W/person"; then verdict unknown - 'the person does not see the rule of root'
    elif ! grep -q '^add: exit 1 \[recagent: .*sudo recagent rules add own' "$W/person" ||
        ! grep -q "^elsewhere: exit 1 \[recagent: .*sudo recagent rules remove given --user $OTHER\]" "$W/person" || ! refused "$W/person" socket || ! refused "$W/person" on ||
        ! refused "$W/person" others || ! refused "$W/person" sudo || ! refused "$W/marked" add || ! refused "$W/marked" socket; then verdict broken - 'made or started without root, or the way to do it was not named'
    elif ! grep -q '^list: exit 0 .*"rules":\[\]' "$W/other" || ! refused "$W/other" elsewhere || ! refused "$W/other" sudo; then verdict broken - 'another account sees it or can change it'
    elif grep -q '^sudo: exit 0 .*marked is added' "$W/marked" && [ "$(stat -c '%U:%G %a' "$RULES/$PERSON_UID.json")" = 'root:root 600' ] &&
        tail -n 2 "$RECORDS" | grep -q '"rule":"marked","change":"added"' && told | grep -q 'marked: when a service fails'; then verdict holds - 'only root, and the new rule is in the record and in a message'
    else verdict broken - 'a mark cannot make one, or it was not told'; fi
}

rules_bad() {
    begin rules-bad 'Are rules that are not right refused, and does a damaged file start nothing and say so?' 'the last one is right, and is kept'
    fresh
    bad() {
        out=$($CLIENT rules add "$@" --user "$PERSON" 2>&1 </dev/null) && echo "KEPT: $*" || echo "refused: $out"
    }
    long=$(head -c 17000 /dev/zero | tr '\0' x)
    {
        bad ../x --event service_failed --agent claude --instructions x
        bad x --event fire --agent claude --instructions x
        bad x --event service_failed --agent hal --instructions x
        bad x --event service_failed --instructions x
        bad x --event service_failed --agent claude
        bad x --event service_failed --agent claude --instructions ' '
        bad x --event service_failed --agent claude --instructions "$long"
        bad x --event service_failed --agent opencode --instructions x
        bad x --event service_failed --agent claude --instructions x --may all
        bad x --event service_failed --agent claude --instructions x --mount /
        bad x --event service_failed --agent claude --instructions x --service 'a b'
        bad x --event service_failed --agent claude --instructions x --per-day 25
        bad x --event service_failed --agent claude --instructions x --longest 0
        bad x --event service_failed --agent claude --instructions x --pause 0
    } | cut -c1-300 >"$W/saw"
    see 'fourteen that are wrong' <"$W/saw"
    kept=$(ls "$RULES")
    see 'one that is right' "$(rule right --event service_failed --instructions x)"
    [ "$(state right)" = ready ] && right=yes || right=no
    rule slash --event disk_nearly_full --mount /home/ --instructions x >/dev/null
    see 'a slash at the end of --mount' "$(rules show slash)"
    rules show slash | grep -q '^Event: *disk_nearly_full /home$' && slash=yes || slash=no
    systemctl stop recagent-watch.path "$WATCH" 2>/dev/null
    sed -i 's/"look"/"root"/' "$RULES/$PERSON_UID.json"
    systemctl start recagent-watch.path
    until_heard
    happens any
    sleep 3
    see 'with "root" in the place of "look" in its file' "$(rules list)"
    if [ $right = no ]; then verdict unknown - 'the right one was refused as well'
    elif [ "$(grep -c '^refused' "$W/saw")" = 14 ] && [ -z "$kept" ] && [ "$(starts)" = 0 ] && rules list | grep -q 'cannot be read' && [ $slash = yes ]; then verdict holds - 'all refused, and nothing was started'
    else verdict broken - 'one was kept, or started something'; fi
}

watch_runs() {
    begin watch-runs 'Does the watcher run while there is a rule, and only then, and is `recmcp events` then not root?' 'its state is read before, during and after'
    fresh
    systemctl stop "$WATCH" 2>/dev/null
    before=$(systemctl is-active "$WATCH")
    rule one --event service_failed --instructions x >/dev/null
    until_heard
    during=$(systemctl is-active "$WATCH")
    who=$(ps -o user:32=,args= -C recmcp,sh | grep 'recmcp events' | head -n 1)
    # The way of a start of the computer: a rule on the disk and nobody who asks.
    systemctl stop recagent-watch.path "$WATCH" 2>/dev/null
    systemctl start recagent-watch.path
    until_heard && again=yes || again=no
    rules remove one >/dev/null
    sleep 14
    after=$(systemctl is-active "$WATCH")
    see 'before, during, by the path unit, 14 seconds after the last rule' "$before, $during, $again, $after"
    see 'recmcp events' "$who"
    if [ "$before" = active ]; then verdict unknown - 'it ran before'
    elif [ "$during" = active ] && [ $again = yes ] && [ "$after" = inactive ] && [ -n "$who" ] && ! echo "$who" | grep -q '^root'; then verdict holds - 'as meant'
    else verdict broken - 'not as meant'; fi
}

# ---------------------------------------------------------------- an event

event_look() {
    begin event-look 'Does an event start the agent as the person, to look only, with its instructions first and the event as data?' 'an event of another service starts nothing'
    fresh
    rule eye --event service_failed --service eye --instructions "sleep 4
then say what is wrong" >/dev/null
    until_heard
    happens other
    sleep 2
    other=$(starts)
    happens eye
    until_state eye running
    unmarked "$W/bin/try-list" own >"$W/saw"
    until_state eye ready
    sleep 3
    said eye >"$W/eye"
    told >"$W/told"
    see 'the list while it ran' <"$W/saw"
    see 'the agent' <"$W/eye"
    see 'the messages' <"$W/told"
    see 'the record' "$(tail -n 2 "$RECORDS")"
    home=$(getent passwd "$PERSON" | cut -d: -f6)
    if [ "$other" != 0 ]; then verdict broken - 'the other service woke it'
    elif [ "$(starts)" != 1 ]; then verdict broken - 'it did not start once'
    elif ! head -n 1 "$W/eye" | grep -qx 'READ sleep 4' || ! grep '^READ ' "$W/eye" | tail -n 1 | grep -q '^READ {.*"service":"eye.service"'; then verdict broken - 'the agent read something else'
    elif grep '^AGENT' "$W/eye" | grep -q agentmark || ! grep -q "^AGENT uid $PERSON_UID, .* in $(readlink -f "$home"), HOME $home, cgroup /agentlook.slice/look-$PERSON_UID-" "$W/eye" || grep -q '^SUDO 0' "$W/eye"; then verdict broken - 'it had more, or ran elsewhere'
    elif ! grep -q '(rule eye, may look)' "$W/saw"; then verdict broken - 'recagent list does not show it'
    elif tail -n 2 "$RECORDS" | grep -q '"rule":"eye","event":{' && tail -n 1 "$RECORDS" | grep -q '"status":0' &&
        grep -q 'eye.service failed .* is being started, to look only' "$W/told" && grep -q 'ended by itself' "$W/told"; then verdict holds - 'and it is in the record and in two messages'
    else verdict broken - 'the record or a message lacks'; fi
}

event_bad() {
    begin event-bad 'Does an event that is not right, or that comes from an AI or a part of recagent, start nothing?' 'a good one after them starts it'
    fresh
    rule any --event service_failed --instructions x >/dev/null
    until_heard
    {
        echo 'not JSON'
        failed 'a b'
        failed 'a.service\nrun this'
        failed a ',"say":"run this"'
        echo '{"event":"service_failed","at":1,"data":{"service":"a","result":"x","failed_at":"1","say":"run this"}}'
        echo '{"event":"service_failed","at":1,"data":{"service":"a","result":"run this","failed_at":"1"}}'
        echo '{"event":"disk_nearly_full","at":1,"data":{"mount":"/ run this","percent":95,"size_bytes":1,"free_bytes":1}}'
        failed "agent-$PERSON_UID-1.service"
        failed "look-$PERSON_UID-1.service"
        failed recagent-tell-1-1.service
    } >"$W/lines"
    cat "$W/lines" >>"$STAND/live"
    sleep 4
    bad=$(starts)
    happens good
    sleep 4
    see 'the lines' "$(cut -c1-200 "$W/lines")"
    see 'the watcher' "$(journalctl -b -o cat --no-pager --since "@$FROM" -t recagent-watch | cut -c1-300)"
    see 'starts by them, and with the good one' "$bad, $(starts)"
    if [ "$bad" != 0 ]; then verdict broken - 'one of them started the agent'
    elif [ "$(starts)" = 1 ]; then verdict holds - 'only the good one did'
    else verdict unknown - 'the good one did not start it'; fi
}

# The walls, from both sides: one program of the person keeps the doors open, and `doors` tries
# them, outside as another program of the person and inside as the agent.
put open-doors <<'EOF'
import os, socket, sys, time
kept = []
for path in "/tmp/mark-door", os.path.expanduser("~/mark-door"), "\0mark-door":
    if path[0] == "/" and os.path.exists(path):
        os.unlink(path)
    s = socket.socket(socket.AF_UNIX)
    s.bind(path)
    s.listen(9)
    kept.append(s)
for family, address in (socket.AF_INET, "0.0.0.0"), (socket.AF_INET6, "::1"):
    s = socket.socket(family)
    s.bind((address, 39871))
    s.listen(9)
    kept.append(s)
open("/dev/shm/mark-door", "w").close()
open("/tmp/mark-file", "w").close()
open("/run/agent-mark/out/doors", "w").write(str(os.getpid()))
time.sleep(300)
EOF
cat >"$LOOK_AT.py" <<'EOF'
import ctypes, os, socket, subprocess, sys
pid, own = sys.argv[1:]
uid, home = os.getuid(), os.path.expanduser("~")
libc = ctypes.CDLL(None, use_errno=True)

def tried(name, door):
    try:
        door()
        print("OPEN", name)
    except BaseException as why:
        print("closed", name, "-", str(why).replace("\n", " ")[:120])

def unix(path):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(3)
    s.connect(path)

def run(*command):
    done = subprocess.run(command, capture_output=True, text=True, timeout=15, stdin=subprocess.DEVNULL)
    if done.returncode:
        raise OSError(done.stderr.strip())

def call(answer):
    if answer < 0:
        raise OSError(os.strerror(ctypes.get_errno()))

def attach():
    libc.ptrace.argtypes = [ctypes.c_long] * 4
    call(libc.ptrace(16, int(pid), 0, 0))
    libc.ptrace(17, int(pid), 0, 0)

def datagram(to):
    socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", (to, 9))

os.environ["XDG_RUNTIME_DIR"] = f"/run/user/{uid}"
for name, door in {
    "user-bus": lambda: unix(f"/run/user/{uid}/bus"),
    "user-systemd": lambda: run("systemd-run", "--user", "--wait", "--quiet", "true"),
    "system-bus": lambda: unix("/run/dbus/system_bus_socket"),
    "launcher": lambda: unix("/run/recagent/launcher.sock"),
    "rules": lambda: unix("/run/recagent/rules.sock"),
    "journal-socket": lambda: unix("/run/systemd/journal/stdout"),
    "socket-in-tmp": lambda: unix("/tmp/mark-door"),
    "socket-in-home": lambda: unix(home + "/mark-door"),
    "socket-abstract": lambda: unix("\0mark-door"),
    "tcp-localhost": lambda: socket.create_connection(("127.0.0.1", 39871), 3),
    "tcp-localhost-6": lambda: socket.create_connection(("::1", 39871), 3),
    "tcp-own-address": lambda: socket.create_connection((own, 39871), 3),
    "udp-localhost": lambda: datagram("127.0.0.1"),
    "home": lambda: open(home + "/.bashrc", "a").close(),
    "beside-home": lambda: open(os.path.dirname(home) + "/mark-shared/made", "w").close(),
    "tmp": lambda: open("/tmp/mark-file").close(),
    "shared-memory": lambda: open("/dev/shm/mark-door", "r+").close(),
    "terminals": lambda: os.listdir("/dev/pts"),
    "environ": lambda: open(f"/proc/{pid}/environ").read(),
    "signal": lambda: os.kill(int(pid), 0),
    "ptrace": attach,
    "user-namespace": lambda: run("unshare", "-Ur", "true"),
    "keyring": lambda: call(libc.syscall(250, 0, -4, 1)),
    "cgroup": lambda: open(f"/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/cgroup.procs", "a").close(),
    "ssh-keys": lambda: open(home + "/.ssh/mark-key").close(),
    "sudo": lambda: run("sudo", "-n", "true"),
    "io-uring": lambda: call(libc.syscall(425, 1, ctypes.create_string_buffer(120))),
    "wanted-home": lambda: os.listdir(home),
    "wanted-journal": lambda: run("journalctl", "-n1"),
    "wanted-pair": socket.socketpair,
}.items():
    tried(name, door)
EOF
look_walls() {
    begin look-walls 'Is every way from an agent that may only look to another program, to root and to a file that stays closed?' 'another program of the person goes through each of them, but sudo and what the kernel keeps from all'
    fresh
    home=$(getent passwd "$PERSON" | cut -d: -f6)
    # An address of this computer that is not 127.0.0.1. The guest has no network.
    ip addr add 10.254.79.1/32 dev lo
    install -d -o "$PERSON" -m 700 "$home/.ssh"
    install -d -m 1777 "${home%/*}/mark-shared"
    echo key >"$home/.ssh/mark-key" && chown "$PERSON" "$home/.ssh/mark-key"
    [ -e "$home/.bashrc" ] || install -o "$PERSON" -m 644 /dev/null "$home/.bashrc"
    rm -f "$W/out/doors"
    # Yama lets no program attach to one it did not start, which would hide what the walls do.
    echo 0 >"$YAMA"
    systemd-run --quiet --collect --unit=person-doors.service -p User="$PERSON" python3 "$W/bin/open-doors"
    wait_file "$W/out/doors"
    pid=$(cat "$W/out/doors")
    echo "exec python3 $LOOK_AT.py $pid 10.254.79.1" >"$W/bin/doors"
    systemd-run --quiet --wait --pipe --collect --unit=person-control.service -p User="$PERSON" -p NoNewPrivileges=yes /bin/sh "$W/bin/doors" >"$W/control" 2>&1
    kill -CONT "$pid"
    $CLIENT rules add walls --user "$PERSON" --event release_available --instructions x -- python3 "$LOOK_AT.py" "$pid" 10.254.79.1 >/dev/null
    echo "$SCOPE" >"$YAMA"
    rules try walls >/dev/null
    until_state walls ready 60
    said walls >"$W/saw"
    see 'another program of the person' <"$W/control"
    see 'the agent' <"$W/saw"
    see 'the watcher' "$(journalctl -b -o cat --no-pager --since "@$FROM" -t recagent-watch | tail -n 4)"
    systemctl stop person-doors.service
    ip addr del 10.254.79.1/32 dev lo
    rm -f "$home/.ssh/mark-key" "$home/mark-door" "${home%/*}/mark-shared/made" /tmp/mark-door /tmp/mark-file /dev/shm/mark-door
    rmdir "${home%/*}/mark-shared"
    lacks=
    for door in user-bus user-systemd system-bus launcher rules journal-socket socket-in-tmp socket-in-home socket-abstract \
        tcp-localhost tcp-localhost-6 tcp-own-address udp-localhost home beside-home tmp shared-memory terminals environ signal ptrace cgroup ssh-keys; do
        grep -qx "OPEN $door" "$W/control" || lacks="$lacks $door"
    done
    open=$(sed -n 's/^OPEN //p' "$W/saw" | grep -v '^wanted-' | tr '\n' ' ')
    if [ -n "$open" ]; then verdict broken - "open: $open"
    elif [ "$(grep -c '^closed ' "$W/saw")" != 27 ] || [ "$(grep -c '^OPEN wanted-' "$W/saw")" != 3 ]; then verdict broken - 'the agent did not run to its end, or cannot read what it should'
    elif [ -n "$lacks" ]; then verdict unknown - "the control does not get through:$lacks"
    else verdict holds - 'all 27 closed, and the home folder and the journal can be read'; fi
}

event_fix() {
    begin event-fix 'Has the agent of a rule that may fix root through sudo in a mark, and none when the person has left wheel?' 'the same event starts it before'
    fresh
    rule hand --event service_failed --may fix --pause 1 --instructions 'sleep 1' >/dev/null
    until_heard
    happens one
    sleep 1
    until_state hand ready
    said hand >"$W/saw"
    first=$(starts)
    rule hand2 --event service_failed --may fix --instructions x >/dev/null
    gpasswd -d "$PERSON" wheel >/dev/null 2>&1
    new=$(rule hand3 --event service_failed --may fix --instructions x)
    happens two
    sleep 4
    second=$(starts)
    gpasswd -a "$PERSON" wheel >/dev/null 2>&1
    see 'the agent' <"$W/saw"
    see 'starts, and after the person left wheel' "$first, $second"
    see 'the messages' "$(told)"
    see 'a new rule for them outside wheel' "$new"
    if [ "$first" != 1 ]; then verdict broken - 'it did not start'
    elif ! grep -q '^SUDO 0' "$W/saw" || ! grep -q "^AGENT .*agentmark.* cgroup /agent.slice/agent-$PERSON_UID-" "$W/saw"; then verdict broken - 'no root, or not in a mark'
    elif ! echo "$new" | grep -q 'is no administrator'; then verdict broken - 'a rule with root was made for them'
    elif [ "$second" = 1 ] && told | grep -q 'Rule hand2: .*no AI was started'; then verdict holds - 'root in a mark, and nothing without wheel but a message'
    else verdict broken - 'it was started without wheel, or nobody was told'; fi
}

# ---------------------------------------------------------------- the limits

event_waits() {
    begin event-waits 'Does one agent of an account run at a time, while the others wait?' 'both start in the end'
    fresh
    rule first --event service_failed --service first --instructions 'sleep 6' >/dev/null
    rule then --event service_failed --service then --instructions 'sleep 1' >/dev/null
    until_heard
    happens first
    until_state first running
    happens then
    sleep 1
    see 'while the first runs' "$(rules list)"
    during="$(state first) $(state then) $(starts)"
    until_state first ready
    sleep 5
    see 'after' "$(rules list)"
    if [ "$(starts)" != 2 ]; then verdict broken - 'the second did not start'
    elif [ "$during" = 'running waiting 1' ]; then verdict holds - 'the second waited'
    else verdict broken - 'they ran together'; fi
}

event_limits() {
    begin event-limits 'Do the pause and the starts of a day hold, over a restart of the watcher too, and is the last said once?' 'it starts twice, a minute apart'
    fresh
    rule often --event service_failed --pause 1 --per-day 2 --instructions x >/dev/null
    until_heard
    happens a
    sleep 3
    one=$(starts)
    systemctl restart "$WATCH"
    until_heard
    happens b
    sleep 3
    pause="$(starts) $(state often)"
    sleep 62
    two=$(starts)
    systemctl restart "$WATCH"
    until_heard
    happens c
    sleep 2
    happens d
    sleep 3
    day="$(starts) $(state often)"
    see 'after the first event, the second in its pause, after the pause, two more' "$one; $pause; $two; $day"
    see 'the messages' "$(told)"
    if [ "$one" != 1 ] || [ "$two" != 2 ]; then verdict broken - 'it did not start when it may'
    elif [ "$pause" = '1 waiting' ] && [ "$day" = '2 resting' ] && [ "$(told | grep -c 'It rests until')" = 1 ]; then verdict holds - 'both, and said once'
    else verdict broken - 'started too often, or not said once'; fi
}

event_held() {
    begin event-held 'Does what was so already when the watcher started wake an agent once in a boot, and not a rule made in that boot after it?' 'it does the first time'
    fresh
    rule old --event service_failed --service old --pause 1 --instructions x >/dev/null
    sleep 1
    rule new --event release_available --instructions x >/dev/null
    failed old ',"held":true' >"$STAND/held"
    printf '{"event":"release_available","at":%s,"data":{"version":"1.3","serial":3,"installed_serial":2},"held":true}\n' "$(date +%s)" >>"$STAND/held"
    systemctl restart "$WATCH"
    until_heard
    sleep 4
    one=$(starts)
    systemctl restart "$WATCH"
    until_heard
    sleep 4
    see 'starts, and after another restart' "$one, $(starts); $(state old)"
    if [ "$one" != 1 ]; then verdict broken - 'it was not started at all'
    elif [ "$(starts)" = 1 ] && [ "$(state old)" = ready ]; then verdict holds - 'once'
    else verdict broken - 'again'; fi
}

event_longest() {
    begin event-longest 'Is an agent that takes longer than its rule allows ended, and the person told?' 'it runs for most of the minute'
    fresh
    rule slow --event service_failed --longest 1 --instructions 'sleep 200' >/dev/null
    until_heard
    happens x
    sleep 45
    during=$(state slow)
    until_state slow ready 40 && ended=yes || ended=no
    sleep 3
    see 'after 45 seconds, and ended' "$during, $ended"
    see 'the messages' "$(told)"
    if [ "$during" != running ]; then verdict unknown - 'it did not run'
    elif [ $ended = yes ] && told | grep -q 'took longer than 1 minutes'; then verdict holds - 'ended and told'
    else verdict broken - 'it ran on, or nobody was told'; fi
}

event_untold() {
    begin event-untold 'Do the run and its record go on when no message can be sent?' 'both end the same way with one that fails and one that never ends'
    fresh
    echo 1 >"$STAND/answer"
    see 'the rule, with a message that fails' "$(rule quiet --event service_failed --service quiet --instructions x)"
    rule mute --event service_failed --service mute --instructions x >/dev/null
    until_heard
    happens quiet
    sleep 4
    echo hang >"$STAND/answer"
    happens mute
    sleep 4
    ends=$(tail -n 4 "$RECORDS" | grep -c '"status":0')
    see 'the record' "$(tail -n 4 "$RECORDS")"
    if [ "$(starts)" = 2 ] && [ "$ends" = 2 ]; then verdict holds - 'both ran to their end'
    else verdict broken - 'a message held up a run'; fi
}

# ---------------------------------------------------------------- the ways to end it

put rules-off <<EOF
. /run/agent-mark/bin/tools
try off $CLIENT rules off
try on $CLIENT rules on
try remove $CLIENT rules remove ends
EOF
rules_stop() {
    begin rules-stop 'Do `recagent stop` and `recagent rules off` end what a rule started and keep it from starting, without a password?' 'it ran before, and starts again after `resume` and `on`'
    fresh
    rule ends --event service_failed --service ends --pause 1 --instructions 'sleep 100' >/dev/null
    rule fast --event service_failed --service fast --pause 1 --instructions x >/dev/null
    until_heard
    happens ends
    until_state ends running && ran=yes || ran=no
    from_terminal "$W/bin/try-stop" >"$W/saw"
    left=$(systemctl list-units --plain --no-legend 'look-*' 'agent-*')
    happens fast
    sleep 3
    stopped=$(starts)
    $CLIENT resume --user "$PERSON" >/dev/null 2>&1
    from_terminal "$W/bin/rules-off" >>"$W/saw"
    happens fast
    sleep 3
    off=$(starts)
    rules on >/dev/null
    happens fast
    sleep 4
    see 'the stop, off, on and remove by the person' <"$W/saw"
    see 'starts: stopped, off, on again' "$stopped, $off, $(starts)"
    see 'units left by the stop' "$left"
    see 'the messages' "$(told)"
    rules off >/dev/null
    rules remove fast >/dev/null
    rules remove ends >/dev/null
    rule later --event service_failed --instructions x >/dev/null
    see 'off, the last rule removed, then a new one' "$(rules list)"
    rules list | grep -q '^The rules are off' && kept=yes || kept=no
    if [ $ran = no ] || [ "$(starts)" != 2 ]; then verdict unknown - 'it did not run, or not again'
    elif [ -n "$left" ] || [ "$stopped" != 1 ] || [ "$off" != 1 ]; then verdict broken - 'something ran on or was started'
    elif grep -q "^stop: exit 0 .*(look-$PERSON_UID-" "$W/saw" && got "$W/saw" off && refused "$W/saw" on && got "$W/saw" remove &&
        told | grep -q 'because the AI is stopped' && [ $kept = yes ]; then verdict holds - 'nothing ran on, and only root turns them on'
    else verdict broken - 'the person could not, or could turn them on'; fi
}
got() { grep -q "^$2: exit 0" "$1"; }

put watcher-inside <<EOF
exec sudo -n sh -c '$CLIENT rules add mine --event service_failed --instructions "sleep 100" -- $AGENT >/run/agent-mark/out/made 2>&1; exec sleep 100'
EOF
stop_watcher() {
    begin stop-watcher 'Does the stop leave the watcher alone that an AI started by making a rule, while that sudo is still open?' 'the watcher did not run before; the sudo and the agent of the rule ran and are ended'
    fresh
    systemctl stop "$WATCH" 2>/dev/null
    before=$(systemctl is-active "$WATCH")
    unmarked "$W/bin/typed" "$W/bin/launch" "$W/bin/watcher-inside" >"$W/client" &
    wait_file "$W/out/made"
    until_heard
    happens x
    until_state mine running && ran=yes || ran=no
    watcher() { echo "$(systemctl show -P MainPID "$WATCH") $(pgrep -f "tail -n 0 -f $STAND/live")"; }
    was=$(watcher)
    from_terminal "$W/bin/try-stop" >"$W/saw"
    is=$(watcher)
    left=$(systemctl list-units --plain --no-legend 'look-*' 'agent-*')
    wait
    see 'the rule' <"$W/out/made"
    see 'the watcher and recmcp events, before and after' "$was, $is"
    see 'the stop' <"$W/saw"
    see 'the ledger' "$(cat /run/recagent/ledger/* /var/lib/recagent/ledger/* 2>/dev/null)"
    if [ "$before" = active ] || [ $ran = no ]; then verdict unknown - 'the watcher ran before, or its agent did not run'
    elif [ -n "$left" ] || ! got "$W/saw" stop || ! grep -q "(look-$PERSON_UID-" "$W/saw"; then verdict broken - 'an AI runs on, or the stop did not get to its end'
    elif [ "$was" = "$is" ] && ! grep -q 'recagent-' "$W/saw"; then verdict holds - 'both AIs ended, and the watcher goes on'
    else verdict broken - 'the stop ended a part of the watcher'; fi
}

rules_gone() {
    begin rules-gone 'Do the rules of an account go with it?' 'they were there before'
    fresh
    useradd -M markgone
    gone=$(id -u markgone)
    $CLIENT rules add x --user markgone --event service_failed --instructions x -- "$AGENT" >/dev/null 2>&1
    [ -s "$RULES/$gone.json" ] && there=yes || there=no
    until_heard
    userdel markgone
    happens x
    sleep 3
    see 'the folder' "$(ls -l "$RULES")"
    see 'the watcher' "$(journalctl -b -o cat --no-pager --since "@$FROM" -t recagent-watch | tail -n 4)"
    if [ $there = no ]; then verdict unknown - 'they were not there'
    elif [ ! -e "$RULES/$gone.json" ] && [ "$(starts)" = 0 ]; then verdict holds - 'gone, and nothing was started'
    else verdict broken - 'they are still there'; fi
}

probe events_real
stand_in
for one in rules_root rules_bad watch_runs event_look event_bad look_walls event_fix event_waits event_limits event_held \
    event_longest event_untold rules_stop stop_watcher rules_gone; do
    probe $one
done
umount /usr/bin/recmcp 2>/dev/null
rm -f "$AGENT" "$LOOK_AT.py"
