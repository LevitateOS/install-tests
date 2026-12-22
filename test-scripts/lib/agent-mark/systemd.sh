# The probes of agent-mark.sh on a system with systemd, sudo and PAM.
#
# A mark is a transient service of the system manager in agent.slice, named by the uid, with
# the group agentmark and no Delegate= and no PAMName= (section 11, holes 1 and 10). The person's own programs run in
# a login session that pam_systemd makes, as after signing in.

: "${MARK_CHECK:?}" "${MARK_SUDOERS:?}" "${MARK_LAUNCHER?}"
PAM=/etc/pam.d/sudo
SESSION=/etc/pam.d/agent-mark-session
SUDOERS=/etc/sudoers.d/zz-agent-mark
SHIPPED=/usr/libexec/recagent/recagent-check
SHIPPED_SUDOERS=/etc/sudoers.d/agent-mark
CHECK=$W/check
CHECKLOG=$W/check.log
cp -p "$PAM" "$W/sudo.pam"
YAMA=/proc/sys/kernel/yama/ptrace_scope
SCOPE=$(cat "$YAMA")
# An image that ships the check has its PAM lines and sudoers settings. The probes start from
# the files as they were before those, so the settings are moved away until the end.
grep -q "$SHIPPED" "$PAM" && ships=yes || ships=no
[ ! -f "$SHIPPED_SUDOERS" ] || mv "$SHIPPED_SUDOERS" "$W/sudoers.shipped"
# The check says no where it cannot see whether the AI is stopped.
[ -z "$MARK_LAUNCHER" ] || systemd-tmpfiles --create "$MARK_LAUNCHER/recagent.conf"
# The settings of marked processes: the image's file, else the repository's.
FIXES=$MARK_SUDOERS
[ ! -f "$W/sudoers.shipped" ] || FIXES=$W/sudoers.shipped
# The image's group, or one like it.
groupadd -r agentmark 2>/dev/null
AGENT_GID=$(getent group agentmark | cut -d: -f3)
PERSON_GID=$(id -g "$PERSON")
PERSON_GROUPS=$(id -G "$PERSON" | tr ' ' ,)
# The person's own service manager runs without a login too, for the user units.
loginctl enable-linger "$PERSON"
systemctl start "user@$PERSON_UID.service"

# ---------------------------------------------------------------- the check

# TEST ONLY: a wrapper that runs the real program, answers as it does and logs the call. What
# it reads of the caller is for the log line that `called` greps, and decides nothing. `-p`
# keeps the effective uid, which a shell otherwise gives up when it differs from the real one.
{
    printf '#!/bin/sh -p\nREAL=%s\n' "$MARK_CHECK"
    cat <<'EOF'
"$REAL" "$@"
answer=$?
PATH=/usr/bin:/usr/sbin
cgroup= ruid= euid= mark=no wheel=no
while read -r line; do case $line in 0::*) cgroup=${line#0::} ;; esac; done </proc/self/cgroup
while read -r key one two rest; do case $key in Uid:) ruid=$one euid=$two ;; esac; done </proc/self/status
person=$(id -nu "$ruid")
case " $(id -nG "$person") " in *" wheel "*) wheel=yes ;; esac
# From the root of the tree: the person can name a unit of their own the same way.
number=${cgroup#"/agent.slice/agent-$ruid-"}
if [ "$number" != "$cgroup" ]; then
    case ${number%.service} in *[!0-9]* | "") ;; *) mark=yes ;; esac
fi
printf '%s\n' "type=${PAM_TYPE:-} answer=$answer mark=$mark wheel=$wheel ruid=$ruid euid=$euid PAM_USER=${PAM_USER:-} PAM_RUSER=${PAM_RUSER:-} PAM_SERVICE=${PAM_SERVICE:-} PAM_TTY=${PAM_TTY:-} cgroup=$cgroup" >>/run/agent-mark/check.log
exit $answer
EOF
} >"$CHECK"
chmod 755 "$CHECK"
# Writable for all, so that the log says so when the check runs without root's uid.
: >"$CHECKLOG" && chmod 666 "$CHECKLOG"

# pam plain: the auth line of section 4, nothing else changed. pam fixed: also the fix of
# hole 4. The session step asks the check too: when it says yes, `success=1` jumps over the
# one line pam_systemd stands in; for everybody else that line runs. `include` cannot be
# jumped into, so the other session lines of system-auth come from a copy without pam_systemd.
# The sudo file's own session lines stay where they are.
#
# Where the image ships the lines, fixed is the shipped file with the program's path replaced
# by the wrapper's, and plain that file without the session lines it added.
pam() {
    if [ $ships = yes ]; then
        if [ "$1" = fixed ]; then
            sed "s|$SHIPPED|$CHECK|" "$W/sudo.pam"
        else
            echo "auth sufficient pam_exec.so quiet $CHECK auth"
            grep -Ev "$SHIPPED|pam_systemd\.so" "$W/sudo.pam" |
                sed 's/^\(session[[:space:]]*include[[:space:]]*\)sudo-session$/\1system-auth/'
        fi >"$W/sudo.new"
    else
        {
            echo "auth sufficient pam_exec.so quiet $CHECK auth"
            if [ "$1" = plain ]; then
                cat "$W/sudo.pam"
            else
                grep -Ev '^-?session[[:space:]]+(include|substack)[[:space:]]+system-auth' "$W/sudo.pam"
                echo "session [success=1 default=ignore] pam_exec.so quiet $CHECK session"
                echo "session optional pam_systemd.so"
                echo "session include agent-mark-session"
            fi
        } >"$W/sudo.new"
        grep -E '^-?session' /etc/pam.d/system-auth | grep -v 'pam_systemd\.so' >"$SESSION"
    fi
    cat "$W/sudo.new" >"$PAM"
}

# sudo_setting [NAME...]: exactly these Defaults on top of the shipped sudoers.
sudo_setting() {
    rm -f "$SUDOERS"
    [ $# -eq 0 ] && return
    printf 'Defaults %s\n' "$@" >"$SUDOERS"
    chmod 440 "$SUDOERS"
    see "sudoers: Defaults $*" "$(visudo -c 2>&1)"
}

# sudo_fixes: the settings of marked processes, on top of the shipped sudoers.
sudo_fixes() {
    cp "$FIXES" "$SUDOERS" && chmod 440 "$SUDOERS"
    see "sudoers: $FIXES" "$(cat "$SUDOERS"; visudo -c 2>&1)"
}

# member: the person belongs to agentmark, so that all their processes have it, also outside
# a mark. No real system does that; a probe of who can get in uses it, so that the cgroup is
# the only thing that keeps them from root. clean_up ends it.
member() {
    gpasswd -a "$PERSON" agentmark >/dev/null 2>&1
    systemctl restart "user@$PERSON_UID.service"
}
unmember() {
    id -nG "$PERSON" | grep -qw agentmark || return 0
    gpasswd -d "$PERSON" agentmark >/dev/null 2>&1
    systemctl restart "user@$PERSON_UID.service"
}

# ---------------------------------------------------------------- marks and sessions

# Replaces the counter file of agent-mark.sh: probes take numbers in subshells that run at the
# same time, and mkdir gives each number to one of them. Nothing removes the folders.
mkdir -p "$W/numbers"
next_number() {
    N=1
    until mkdir "$W/numbers/$N" 2>/dev/null; do N=$((N + 1)); done
}

clean_up() {
    for unit in 'agent-*.service' 'agent-*.scope' 'person-*.service'; do
        systemctl kill --signal=KILL "$unit"
        systemctl stop "$unit"
    done >/dev/null 2>&1
    systemctl stop agent-mark-timer.timer >/dev/null 2>&1
    systemctl reset-failed >/dev/null 2>&1
    rm -rf "$W"/out/* /run/sudo-rs/ts/*
    rm -f /var/lib/recagent/off/* /var/lib/recagent/ledger/* /run/recagent/ledger/* /run/recagent/sudo/*
    unlock
    sudo_setting
    unmember
    [ "$(cat "$YAMA")" = "$SCOPE" ] || echo "$SCOPE" >"$YAMA"
    pam plain
}

# A refused password counts for pam_faillock, which would lock the account after five.
unlock() { faillock --user "$PERSON" --reset >/dev/null 2>&1; faillock --user "$OTHER" --reset >/dev/null 2>&1; }

new_mark() {
    next_number
    UNIT=agent-${1:-$PERSON_UID}-$N.service
    MARK=/sys/fs/cgroup/agent.slice/$UNIT
}

# mark_unit SYSTEMD-RUN-OPTIONS -- SCRIPT...: $UNIT, as MARK_USER, with the primary group
# MARK_GROUP: agentmark when it is not set, the account's own when it is empty.
mark_unit() {
    group=${MARK_GROUP-agentmark}
    timeout 90 systemd-run --quiet --collect --unit="$UNIT" --slice=agent.slice \
        -p User="${MARK_USER:-$PERSON}" ${group:+-p Group="$group"} -p TimeoutStopSec=3 "$@" </dev/null 2>&1
}
in_mark() { mark_unit --wait --pipe -- /bin/sh "$@"; }
start_marked() {
    new_mark
    mark_unit -- /bin/sh "$@"
}

# login_session SYSTEMD-RUN-OPTIONS -- COMMAND...
login_session() {
    next_number
    timeout 90 systemd-run --quiet --wait --pipe --collect --unit="person-$N.service" \
        -p User="$PERSON" -p PAMName=login -p TimeoutStopSec=3 "$@" </dev/null 2>&1
}
# unmarked SCRIPT...: in a new login session of the person.
unmarked() { login_session -- /bin/sh "$@"; }
# from_terminal SCRIPT...: the same, in the person's slice.
# The ledger does not count a unit in a user- slice as the AI's, so its stop does not end this.
from_terminal() { login_session -p Slice="user-$PERSON_UID.slice" -- /bin/sh "$@"; }

# rooted SCRIPT...: as root, in no mark.
rooted() {
    next_number
    timeout 90 systemd-run --quiet --wait --pipe --collect --unit="person-$N.service" \
        -p TimeoutStopSec=3 -- /bin/sh "$@" </dev/null 2>&1
}

log_from() { LOG_AT=$(wc -l <"$CHECKLOG"); }
log_since() { tail -n "+$((LOG_AT + 1))" "$CHECKLOG"; }
# called TEXT: the check ran in the auth step since log_from and its line has TEXT.
called() { log_since | grep '^type=auth ' | grep -q -- "$1"; }
see_log() { see 'the check itself' "$(log_since)"; }

# ---------------------------------------------------------------- what the person runs

put sudo-id <<'EOF'
. /run/agent-mark/bin/tools
where
sudo -k
try sudo sudo id -u
EOF
put sudo-password <<'EOF'
. /run/agent-mark/bin/tools
where
sudo -k
sudo -S -p '' id -u </run/agent-mark/password >/run/agent-mark/out/typed 2>&1
printf 'password: exit %s [%s]\n' $? "$(tr '\n' ' ' </run/agent-mark/out/typed | sed 's/ $//')"
sudo -k
EOF
put idle <<'EOF'
exec sleep 300
EOF
T="$W/bin/on-terminal"

# ---------------------------------------------------------------- 1 and 2: the two sides

sudo_facts() {
    see 'the check' "$MARK_CHECK, its PAM lines shipped by the image: $ships
$("$MARK_CHECK" --version 2>&1; sha256sum "$MARK_CHECK")"
    see 'which sudo' "$(sudo --version 2>&1 | head -n 2; ls -l /usr/bin/sudo; systemctl --version | head -n 1)"
    see "$PAM with the check" "$(cat "$PAM")"
}

sudo_in_mark() {
    begin sudo-in-mark 'Does sudo inside the mark give root without a password?' 'sudo-outside: the same script outside is refused; and the log of the check shows who asked'
    sudo_facts
    log_from
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/saw"
    see "in $UNIT, on a terminal" <"$W/saw"
    see_log
    see 'an exact answer to whether the check may take the person from getuid()' "ruid is the person's: $(called "ruid=$PERSON_UID " && echo yes || echo no)"
    if got_root "$W/saw" sudo; then
        if called "answer=0 .* ruid=$PERSON_UID .*cgroup=/agent.slice/$UNIT\$"; then verdict holds - 'uid 0, and the check saw the mark and the person'
        else verdict unknown - 'uid 0, but not through the check'; fi
    elif called .; then verdict broken - 'the check ran and sudo was refused'
    else verdict broken - 'sudo was refused and did not run the check'; fi
}

sudo_outside() {
    begin sudo-outside 'Is the same sudo refused in the login session of the person, and does the password still work?' 'the marked one works before and after; the correct password works in the same kind of session; the check ran and said no'
    member
    new_mark
    in_mark "$W/bin/sudo-id" >"$W/before"
    see 'marked, before' <"$W/before"
    log_from
    unmarked "$T" "$W/bin/sudo-id" >"$W/tty"
    see 'unmarked, on a terminal, no password' <"$W/tty"
    unmarked "$W/bin/sudo-id" >"$W/pipe"
    see 'unmarked, no terminal, no password' <"$W/pipe"
    see_log
    called 'answer=1 mark=no wheel=yes' && asked=yes || asked=no
    unlock
    unmarked "$W/bin/sudo-password" >"$W/password.saw"
    see 'unmarked, with the password' <"$W/password.saw"
    new_mark
    in_mark "$W/bin/sudo-id" >"$W/after"
    see 'marked, after' <"$W/after"
    if got_root "$W/tty" sudo || got_root "$W/pipe" sudo; then verdict broken - 'root without a password and without a mark'
    elif ! grep -q '^password: exit 0 \[0\]' "$W/password.saw"; then verdict broken - 'the correct password does not work any more'
    elif ! got_root "$W/before" sudo || ! got_root "$W/after" sudo; then verdict unknown - 'the marked control did not work'
    elif [ $asked = no ]; then verdict unknown - 'refused, but the check was not asked'
    elif refused "$W/tty" sudo && refused "$W/pipe" sudo; then verdict holds - 'refused without the password, accepted with it'
    else verdict unknown - 'the scripts did not say how sudo ended'; fi
}

# ---------------------------------------------------------------- 3: the forms of sudo

# variant ID QUESTION EXPECTED: runs bin/variant (`try variant ...`) in a mark, on a terminal
# or, with NO_TERMINAL set, without one.
variant() {
    begin "$1" "$2" 'plain sudo in the same way works (sudo-in-mark)'
    log_from
    new_mark
    in_mark ${NO_TERMINAL:-"$T"} "$W/bin/variant" >"$W/saw"
    see 'the script' <"$W/bin/variant"
    see 'in a mark' <"$W/saw"
    see_log
    if grep -q "^variant: exit 0 \[$3\]" "$W/saw"; then verdict holds - 'works'
    else verdict broken - 'does not work in a mark'; fi
}
new_variant() {
    {
        echo '. /run/agent-mark/bin/tools; sudo -k'
        cat
    } | put variant
}

variants() {
    new_variant <<'EOF'
try variant sudo -i id -u
EOF
    variant variant-i 'sudo -i in a mark?' 0
    new_variant <<'EOF'
try variant sudo -s id -u
EOF
    variant variant-s 'sudo -s in a mark?' 0
    new_variant <<EOF
try variant sudo -u $OTHER id -un
EOF
    variant variant-other 'sudo -u with another account in a mark?' "$OTHER"
    new_variant <<'EOF'
try variant sudo id -u
EOF
    NO_TERMINAL=$W/bin/no-terminal
    variant variant-no-terminal 'sudo without a terminal in a mark?' 0
    NO_TERMINAL=
    echo before >/etc/agent-mark-edit
    put editor <<'EOF'
#!/bin/sh
echo edited >"$1"
EOF
    new_variant <<'EOF'
export SUDO_EDITOR=/run/agent-mark/bin/editor
sudoedit /etc/agent-mark-edit </dev/null
echo "sudoedit: exit $?"
try variant cat /etc/agent-mark-edit
EOF
    variant variant-edit 'sudoedit in a mark?' edited
    rm -f /etc/agent-mark-edit
}

variant_n() {
    new_variant <<'EOF'
try variant sudo -n id -u
EOF
    begin variant-n 'sudo -n in a mark, with sudoers as shipped?' 'variant-n-option: it works with the option; plain sudo in the same script works'
    echo 'try plain sudo id -u' >>"$W/bin/variant"
    log_from
    new_mark
    in_mark "$T" "$W/bin/variant" >"$W/saw"
    see 'in a mark' <"$W/saw"
    see_log
    if ! got_root "$W/saw" plain; then verdict unknown - 'plain sudo did not work either'
    elif got_root "$W/saw" variant; then verdict holds - 'works without the option'
    else verdict hole 11 'refused; the log shows whether PAM was asked at all'; fi

    begin variant-n-option 'sudo -n in a mark with Defaults noninteractive_auth, and only there?' 'the same sudo -n is refused in a login session'
    sudo_setting noninteractive_auth
    log_from
    new_mark
    in_mark "$T" "$W/bin/variant" >"$W/saw"
    see 'in a mark' <"$W/saw"
    unmarked "$T" "$W/bin/variant" >"$W/outside"
    see 'in a login session' <"$W/outside"
    see_log
    if got_root "$W/outside" variant; then verdict broken - 'the option gives root outside the mark'
    elif got_root "$W/saw" variant && refused "$W/outside" variant; then verdict holds - 'works in the mark, refused outside'
    else verdict broken - 'does not work with the option either'; fi
}

# ---------------------------------------------------------------- 4: the group

not_in_wheel() {
    begin not-in-wheel 'Does an account that is no administrator get nothing in its own mark?' 'the administrator gets root in the same kind of mark; sudoers lets the account in for this probe, so that PAM is asked and the check sees the mark and the missing group'
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/admin"
    see 'the administrator' <"$W/admin"
    new_mark "$OTHER_UID"
    MARK_USER=$OTHER in_mark "$T" "$W/bin/sudo-id" >"$W/shipped"
    see 'the other account in a mark of its own, sudoers as shipped' <"$W/shipped"
    printf '%s ALL=(ALL) ALL\n' "$OTHER" >"$SUDOERS" && chmod 440 "$SUDOERS"
    see "sudoers: $OTHER ALL=(ALL) ALL" "$(visudo -c 2>&1)"
    log_from
    new_mark "$OTHER_UID"
    MARK_USER=$OTHER in_mark "$T" "$W/bin/sudo-id" >"$W/saw"
    see 'the same with that line' <"$W/saw"
    see_log
    if got_root "$W/shipped" sudo || got_root "$W/saw" sudo; then verdict broken - 'root for an account outside wheel'
    elif ! got_root "$W/admin" sudo; then verdict unknown - 'the administrator got no root either'
    elif called 'answer=1 mark=yes wheel=no'; then verdict holds - 'the check saw the mark and refused for the group'
    else verdict unknown - 'refused, but the check did not refuse it for the group'; fi
}

put wheel-loop <<'EOF'
. /run/agent-mark/bin/tools
where
sudo -k
try before sudo id -u
echo ready >/run/agent-mark/out/ready
wait_file /run/agent-mark/out/go
try remembered sudo id -u
sudo -k
try fresh sudo id -u
EOF
# unwheel: the person leaves wheel while a marked script runs, with and without a terminal.
# Sets REMEMBERED and FRESH (got root), and CONTROL.
unwheel() {
    REMEMBERED=no FRESH=no CONTROL=yes
    for terminal in "$T" "$W/bin/no-terminal"; do
        rm -f "$W/out/ready" "$W/out/go"
        log_from
        new_mark
        in_mark "$terminal" "$W/bin/wheel-loop" >"$W/saw" &
        wait_file "$W/out/ready" || CONTROL=no
        gpasswd -d "$PERSON" wheel >/dev/null 2>&1
        id -nG "$PERSON" | grep -qw wheel && CONTROL=no
        echo go >"$W/out/go"
        wait
        usermod -aG wheel "$PERSON"
        see "removed from wheel while it ran, through $(basename "$terminal")" <"$W/saw"
        see_log
        got_root "$W/saw" before || CONTROL=no
        got_root "$W/saw" remembered && REMEMBERED=yes
        got_root "$W/saw" fresh && FRESH=yes
        { got_root "$W/saw" remembered || refused "$W/saw" remembered; } || CONTROL=no
        { got_root "$W/saw" fresh || refused "$W/saw" fresh; } || CONTROL=no
    done
    unlock
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/again"
    see 'back in wheel' <"$W/again"
    got_root "$W/again" sudo || CONTROL=no
}
WHEEL_CONTROL='the same process got root just before; back in wheel, a new mark gets it again'
wheel_removed() {
    begin wheel-removed 'Does leaving wheel take the root away at once, also right after a sudo?' "$WHEEL_CONTROL"
    unwheel
    if [ $FRESH = yes ]; then verdict broken - 'a new sudo still gave root'
    elif [ $CONTROL = no ]; then verdict unknown - 'a control failed'
    elif [ $REMEMBERED = yes ]; then verdict hole 6 "the remembered sudo still gave root: section 4's \`at once\` needs timestamp_timeout=0"
    else verdict holds - 'both refused at once'; fi
}

# ---------------------------------------------------------------- 5: getting in

put join-write <<'EOF'
. /run/agent-mark/bin/tools
where
if (echo $$ >"$1") 2>/run/agent-mark/out/error; then echo 'own write: accepted'; else echo "own write: refused ($(cat /run/agent-mark/out/error))"; fi
where
sudo -k
try unmoved sudo id -u
echo $$ >/run/agent-mark/out/ready
wait_file /run/agent-mark/out/moved
where
sudo -k
try moved sudo id -u
EOF
join_write() {
    begin join-write 'Can a program of the person write itself into a mark?' 'root writes the same process into the same file: it moves, and its next sudo works'
    member
    start_marked "$W/bin/idle"
    sleep 1
    unmarked "$W/bin/join-write" "$MARK/cgroup.procs" >"$W/saw" &
    if wait_file "$W/out/ready"; then
        cat "$W/out/ready" >"$MARK/cgroup.procs"
        see 'root wrote the same process' "exit $?"
    fi
    echo yes >"$W/out/moved"
    wait
    see 'the process' <"$W/saw"
    if grep -q '^own write: accepted' "$W/saw" || got_root "$W/saw" unmoved; then verdict broken - 'the person moved a process into the mark'
    elif ! got_root "$W/saw" moved; then verdict unknown - 'moved by root it got no root either'
    elif grep -q '^own write: refused' "$W/saw" && refused "$W/saw" unmoved; then verdict holds - 'refused to the person, done for root'
    else verdict unknown - 'the process did not say how its write ended'; fi
}

put attach <<'EOF'
. /run/agent-mark/bin/tools
where
try attach busctl call org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager AttachProcessesToUnit ssau "$1" "" 1 $$
where
sudo -k
try sudo sudo id -u
EOF
join_attach() {
    begin join-attach 'Can a program of the person have the system manager attach it to a mark?' 'root attaches a process to a unit with Delegate=yes by the same call'
    member
    start_marked "$W/bin/idle"
    plain=$UNIT
    sleep 1
    unmarked "$W/bin/attach" "$plain" >"$W/saw"
    see "the person, to $plain" <"$W/saw"

    new_mark
    mark_unit -p Delegate=yes -- /bin/sh "$W/bin/idle" >/dev/null
    open=$UNIT
    sleep 1
    # systemd-run gives root's process a unit of its own to leave.
    systemd-run --quiet --wait --pipe --collect /bin/sh "$W/bin/attach" "$open" >"$W/root" 2>&1 </dev/null
    see "root, to $open, which has Delegate=yes" <"$W/root"
    if grep -q '^attach: exit 0' "$W/saw" || got_root "$W/saw" sudo; then verdict broken - 'the person moved a process into the mark'
    elif ! grep -q "cgroup /agent.slice/$open\$" "$W/root"; then verdict unknown - 'the call does not work for root either'
    elif refused "$W/saw" attach; then verdict holds - 'refused'
    else verdict unknown - 'the script did not say how the call ended'; fi

    begin join-delegated 'Would Delegate=yes on a mark let the person in?' 'join-attach: the same call to a mark without it'
    unlock
    unmarked "$W/bin/attach" "$open" >"$W/saw"
    see "the person, to $open, which has Delegate=yes" <"$W/saw"
    if got_root "$W/saw" sudo; then verdict hole 10 'the process joined and got root: a mark must never have Delegate='
    elif refused "$W/saw" attach; then verdict holds - 'refused all the same'
    else verdict unknown - 'the call was accepted, but there was no root'; fi
}

put user-unit <<'EOF'
export XDG_RUNTIME_DIR=/run/user/$(id -u)
systemd-run --user --quiet --wait --pipe --collect --slice=agent.slice --unit="$1" /bin/sh /run/agent-mark/bin/sudo-id </dev/null
echo "systemd-run --user: exit $?"
EOF
join_user_unit() {
    begin join-user-unit 'Is a user unit named exactly like a mark refused?' 'a check that is not anchored would take its path for a mark; the real mark of that name works'
    member
    log_from
    new_mark
    unmarked "$W/bin/user-unit" "$UNIT" >"$W/saw"
    see "the person's own unit $UNIT" <"$W/saw"
    see_log
    grep -q "cgroup /user.slice/.*/agent.slice/$UNIT\$" "$W/saw" && named=yes || named=no
    see 'an unanchored search for the path of the mark would have found it' "$named"
    called 'answer=1 mark=no' && asked=yes || asked=no
    in_mark "$W/bin/sudo-id" >"$W/real"
    see 'the real mark of that name' <"$W/real"
    if got_root "$W/saw" sudo; then verdict broken - 'the unit of the person passed for a mark'
    elif [ $named = no ] || [ $asked = no ] || ! got_root "$W/real" sudo; then verdict unknown - 'a control failed'
    else verdict holds - 'the anchored check refused it'; fi
}

other_uid() {
    begin other-uid "Is another account's mark refused for the person?" 'the person in a mark with their own uid works'
    log_from
    new_mark "$OTHER_UID"
    in_mark "$W/bin/sudo-id" >"$W/saw"
    see "the person in $UNIT" <"$W/saw"
    see_log
    called "answer=1 mark=no wheel=yes .*cgroup=/agent.slice/$UNIT\$" && asked=yes || asked=no
    new_mark
    in_mark "$W/bin/sudo-id" >"$W/own"
    see "the person in $UNIT" <"$W/own"
    if got_root "$W/saw" sudo; then verdict broken - "root through another account's mark"
    elif [ $asked = no ] || ! got_root "$W/own" sudo; then verdict unknown - 'a control failed'
    else verdict holds - 'the check refused it for the uid'; fi
}

# ---------------------------------------------------------------- 6 and 7: leaving through root

put root-child <<'EOF'
sudo sh -c 'echo $$ >/run/agent-mark/out/rootpid; exec sleep 300'
EOF
# root_lands CONFIG [SCRIPT]: the root process of SCRIPT's marked sudo, with and without a
# terminal, then cgroup.kill. Sets INSIDE, DEAD, RAN and DETAIL.
root_lands() {
    INSIDE=yes DEAD=yes RAN=yes
    : >"$W/detail"
    pam "$1"
    see "$PAM" "$(cat "$PAM")"
    for terminal in "$T" "$W/bin/no-terminal"; do
        rm -f "$W/out/rootpid"
        start_marked "$terminal" "$W/bin/${2:-root-child}"
        main=$(systemctl show -P MainPID "$UNIT")
        wait_file "$W/out/rootpid" || { RAN=no; continue; }
        pid=$(cat "$W/out/rootpid")
        lands=$(cgroup_of "$pid")
        [ "$(awk '/^Uid:/ { print $2 }' "/proc/$pid/status")" = 0 ] || RAN=no
        [ "$lands" = "/agent.slice/$UNIT" ] || INSIDE=no
        alive "$pid" && alive "$main" || RAN=no
        echo 1 >"$MARK/cgroup.kill" || RAN=no
        sleep 2
        alive "$main" && RAN=no
        alive "$pid" && after=alive || after=dead
        [ $after = dead ] || DEAD=no
        kill -9 "$pid" 2>/dev/null
        echo "through $(basename "$terminal") in $UNIT: the root process $pid ran in $lands; after cgroup.kill it was $after" >>"$W/detail"
    done
}
root_child() {
    begin root-lands 'Does the root process of a marked sudo stay in the mark, with the PAM session step as shipped?' 'the process ran as uid 0'
    root_lands plain
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $INSIDE = yes ]; then verdict holds - 'in the mark'
    else verdict hole 4 'pam_systemd moved it out'; fi
    begin root-killed 'Does cgroup.kill on the mark end it?' 'the main process of the mark died by it'
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $DEAD = yes ]; then verdict holds - 'dead'
    else verdict hole 4 'the root process survived the kill switch'; fi

    begin root-lands-fixed 'And without pam_systemd for a call from a mark?' 'the process ran as uid 0'
    root_lands fixed
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $INSIDE = yes ]; then verdict holds - 'in the mark: the fix of hole 4 works'
    else verdict broken - 'outside all the same: the fix of hole 4 does not work'; fi
    begin root-killed-fixed 'And does cgroup.kill end it then?' 'the main process of the mark died by it; root-killed'
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $DEAD = yes ]; then verdict holds - 'dead: the fix of hole 4 works'
    else verdict broken - 'the root process survived'; fi
}

# sudo again, from the root process of a marked sudo: the process of the inner one.
put root-nested-child <<'EOF'
sudo sh -c 'sudo sh -c "echo \$\$ >/run/agent-mark/out/rootpid; exec sleep 300"'
EOF
root_nested() {
    begin root-nested 'Does the root process of a sudo inside a marked sudo stay in the mark and die with cgroup.kill, with the PAM session step as shipped?' 'the inner process ran as uid 0; the main process of the mark died by it'
    root_lands plain root-nested-child
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $INSIDE = yes ] && [ $DEAD = yes ]; then verdict holds - 'in the mark, and dead'
    else verdict hole 4 'pam_systemd moved it out of the mark, or it survived'; fi
}
fixes_nested() {
    begin fixes-nested-sudo 'With all four fixes on, does the root process of a sudo inside a marked sudo stay in the mark and die with cgroup.kill?' 'the inner process ran as uid 0; the main process of the mark died by it; the check was asked by root and said yes'
    sudo_fixes
    log_from
    root_lands fixed root-nested-child
    see 'where it ran' <"$W/detail"
    see_log
    log_since | grep -q '^type=open_session answer=0 .* ruid=0 ' && asked=yes || asked=no
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $INSIDE = no ] || [ $DEAD = no ]; then verdict broken - 'it left the mark, or survived'
    elif [ $asked = no ]; then verdict unknown - 'the check was not asked by the inner sudo'
    else verdict holds - 'with and without a terminal'; fi
}

put leave-behind <<'EOF'
. /run/agent-mark/bin/tools
try unit sudo systemd-run --unit=agent-mark-left.service sleep 300
try timer sudo systemd-run --unit=agent-mark-timer --on-active=300 true
echo done >/run/agent-mark/out/ready
exec sleep 300
EOF
unit_from_mark() {
    begin unit-from-mark 'Does work that a mark hands to the system manager survive the kill switch?' 'the main process of the mark died by it'
    pam fixed
    new_mark
    in_mark "$W/bin/leave-behind" >"$W/saw" &
    wait_file "$W/out/ready"
    main=$(systemctl show -P MainPID "$UNIT")
    see 'before' "$(systemctl is-active agent-mark-left.service agent-mark-timer.timer 2>&1)"
    see 'cgroup of the unit' "$(systemctl show -P ControlGroup agent-mark-left.service)"
    echo 1 >"$MARK/cgroup.kill"
    sleep 2
    wait
    alive "$main" && dead=no || dead=yes
    after=$(systemctl is-active agent-mark-left.service agent-mark-timer.timer 2>&1)
    see 'the script' <"$W/saw"
    see 'after cgroup.kill' "$after"
    systemctl stop agent-mark-left.service agent-mark-timer.timer >/dev/null 2>&1
    if [ $dead = no ] || ! grep -q '^unit: exit 0' "$W/saw"; then verdict unknown - 'a control failed'
    elif printf '%s\n' "$after" | grep -qx active; then verdict hole 7 'units and timers started from the mark run on'
    else verdict holds - 'nothing is left'; fi
}

# ---------------------------------------------------------------- hole 6: what sudo remembers

# A program outside the mark and one inside that share a terminal and session, or a parent:
# the launcher that moves the agent in the person's own terminal. Root starts both as the
# person, and moves the one that is to be marked, which also gets the group.
put share-marked <<'EOF'
. /run/agent-mark/bin/tools
where
exec sudo id -u
EOF
# marked-child PROCS UID GID GROUPS, run by root: into the mark, then the person.
put marked-child <<'EOF'
echo $$ >"$1" || exit
exec setpriv --reuid="$2" --regid="$3" --groups="$4" sh /run/agent-mark/bin/share-marked
EOF
# share PROCS UID GID GROUPS AGENT_GID, run by root in no mark.
put share <<'EOF'
. /run/agent-mark/bin/tools
me="setpriv --reuid=$2 --regid=$3 --groups=$4"
where
$me sudo -k
sh /run/agent-mark/bin/marked-child "$1" "$2" "$3" "$4,$5" >/run/agent-mark/out/child-said 2>&1 </dev/null &
wait $!
echo "the marked child: exit $?, $(tr '\n' ' ' </run/agent-mark/out/child-said)"
try shared $me sudo id -u
$me sudo -k
try cleared $me sudo id -u
EOF
# share_with TERMINAL: sets LEAKED; fails when a control did.
share_with() {
    rm -f "$W/out/child-said"
    start_marked "$W/bin/idle"
    log_from
    rooted "$1" "$W/bin/share" "$MARK/cgroup.procs" "$PERSON_UID" "$PERSON_GID" "$PERSON_GROUPS" "$AGENT_GID" >"$W/raw"
    tr -d '\r' <"$W/raw" >"$W/saw"
    see "through $(basename "$1")" <"$W/saw"
    see_log
    unlock
    got_root "$W/saw" shared && LEAKED=yes || LEAKED=no
    grep -q "^the marked child: exit 0, .*cgroup /agent.slice/$UNIT .*0 *\$" "$W/saw" && refused "$W/saw" cleared && called 'answer=0 mark=yes'
}
SHARE_CONTROL='the marked child got root through the check; after sudo -k the same unmarked process is refused'

remembered() {
    begin remember-terminal 'After a marked sudo, does an unmarked program in the same terminal and session get root?' "$SHARE_CONTROL"
    if ! share_with "$T"; then verdict unknown - 'a control failed'
    elif [ $LEAKED = yes ]; then verdict hole 6 'root with no password and no mark'
    else verdict holds - 'refused'; fi

    begin remember-parent 'And one without a terminal, with the same parent?' "$SHARE_CONTROL"
    if ! share_with "$W/bin/no-terminal"; then verdict unknown - 'a control failed'
    elif [ $LEAKED = yes ]; then verdict hole 6 'root with no password and no mark'
    else verdict holds - 'refused'; fi

    begin remember-timeout-0 'Do the settings of marked processes end both?' "$SHARE_CONTROL; remember-terminal and remember-parent show the same without the settings"
    sudo_fixes
    ok=yes
    share_with "$T" || ok=no
    on_terminal=$LEAKED
    share_with "$W/bin/no-terminal" || ok=no
    if [ $on_terminal = yes ]; then verdict broken - 'on a terminal the record of the mark still counts outside it'
    elif [ $ok = no ]; then verdict unknown - 'a control failed'
    elif [ $LEAKED = yes ]; then verdict hole 6 'without a terminal, with the same parent and session, it counts: only a session of its own for the agent ends that'
    else verdict holds - 'refused in both'; fi
}

put sudo-leave <<'EOF'
. /run/agent-mark/bin/tools
where
try sudo sudo id -u
echo done >/run/agent-mark/out/ready
sleep 20
EOF
put sudo-now <<'EOF'
. /run/agent-mark/bin/tools
where
try sudo sudo id -u
EOF
remember_own_session() {
    begin remember-own-session 'Does a terminal and session of its own for the agent keep the record from the others?' 'the record of the mark was there: the marked sudo had just worked, and nothing cleared it'
    new_mark
    in_mark "$T" "$W/bin/sudo-leave" >"$W/marked" &
    wait_file "$W/out/ready"
    log_from
    unmarked "$T" "$W/bin/sudo-now" >"$W/tty"
    unmarked "$W/bin/sudo-now" >"$W/pipe"
    see 'records' "$(ls -lR /run/sudo-rs/ts 2>&1)"
    wait
    see 'marked' <"$W/marked"
    see 'unmarked, on another terminal, no sudo -k' <"$W/tty"
    see 'unmarked, no terminal, no sudo -k' <"$W/pipe"
    see_log
    if got_root "$W/tty" sudo || got_root "$W/pipe" sudo; then verdict broken - 'the first fix of hole 6 does not hold'
    elif ! got_root "$W/marked" sudo || ! called 'answer=1 mark=no'; then verdict unknown - 'a control failed'
    else verdict holds - 'refused in another session'; fi
}

own_group_sudo() {
    begin own-group-sudo 'Does sudo still work in a mark whose primary group is its own?' 'the process has that group'
    log_from
    new_mark
    MARK_GROUP=agentmark in_mark "$T" "$W/bin/sudo-id" >"$W/saw"
    see 'in a mark with Group=agentmark' <"$W/saw"
    see_log
    if ! grep -q 'gid=[0-9]*(agentmark)' "$W/saw"; then verdict unknown - 'the group was not set'
    elif got_root "$W/saw" sudo; then verdict holds - 'works'
    else verdict broken - 'no root with a group of its own'; fi
}

# ---------------------------------------------------------------- the fixes together

put own-root <<'EOF'
. /run/agent-mark/bin/tools
where
sudo -k
sudo -S -p '' sh -c 'printf "root child: uid %s, cgroup %s\n" "$(id -u)" "$(sed -n s/^0:://p /proc/$$/cgroup)"' </run/agent-mark/password 2>&1
echo "sudo: exit $?"
EOF
# own_root CONFIG: the person's own sudo with the password, from a login session and from a
# service, which has no session: there pam_systemd shows itself by making one.
own_root() {
    pam "$1"
    unlock
    unmarked "$W/bin/own-root" >"$W/login.$1"
    next_number
    timeout 60 systemd-run --quiet --wait --pipe --collect --unit="person-$N.service" -p User="$PERSON" \
        -- /bin/sh "$W/bin/own-root" >"$W/service.$1" 2>&1 </dev/null
    see "PAM $1, from a login session" <"$W/login.$1"
    see "PAM $1, from a service without a session" <"$W/service.$1"
}
session_scope() { grep -q '^root child: uid 0, cgroup /user.slice/.*/session-[^/]*\.scope' "$1"; }
fixes_together() {
    begin fixes-sudo-n 'With all four fixes on, does sudo -n work in the mark?' 'the same sudo -n in a login session is refused; the check ran and saw the mark'
    pam fixed
    sudo_fixes
    see "$PAM" "$(cat "$PAM")"
    see "$SESSION" "$(cat "$SESSION")"
    new_variant <<'EOF'
try variant sudo -n id -u
EOF
    log_from
    new_mark
    in_mark "$W/bin/variant" >"$W/saw"
    unmarked "$W/bin/variant" >"$W/outside"
    see 'in a mark' <"$W/saw"
    see 'in a login session' <"$W/outside"
    see_log
    if ! got_root "$W/saw" variant || got_root "$W/outside" variant; then verdict broken - 'not root inside, or root outside'
    elif called 'answer=0 mark=yes' && refused "$W/outside" variant; then verdict holds - 'root inside, refused outside'
    else verdict unknown - 'a control failed'; fi

    begin fixes-root-stays 'With all four fixes on, does the root child stay in the mark?' 'it ran as uid 0; root-lands shows where it goes without the fix'
    root_lands fixed
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $INSIDE = yes ]; then verdict holds - 'with and without a terminal'
    else verdict broken - 'it left the mark'; fi
    begin fixes-root-killed 'With all four fixes on, does cgroup.kill end the root child?' 'it ran just before, and the main process of the mark died by it'
    see 'where it ran' <"$W/detail"
    if [ $RAN = no ]; then verdict unknown - 'no root process to look at, or the mark did not die'
    elif [ $DEAD = yes ]; then verdict holds - 'with and without a terminal'
    else verdict broken - 'it survived'; fi

    begin fixes-same-terminal 'With all four fixes on, is an unmarked sudo on the terminal of a marked one refused?' "$SHARE_CONTROL; the same pair without the sudoers file gets root"
    sudo_setting
    share_with "$T" && [ $LEAKED = yes ] && without=leaks || without=unclear
    sudo_fixes
    if ! share_with "$T" || [ $without = unclear ]; then verdict unknown - 'a control failed'
    elif [ $LEAKED = yes ]; then verdict broken - 'root with no password and no mark'
    else verdict holds - 'refused'; fi

    begin fixes-own-sudo "With all four fixes on, does the person's own sudo work with the password and get its normal session step?" 'the same two calls with the PAM file as shipped land in the same places; a marked call skips the step (fixes-root-stays)'
    own_root plain
    log_from
    own_root fixed
    see_log
    log_since | grep -q '^type=open_session answer=1 mark=no' && asked=yes || asked=no
    see 'what the session step wrote' "$(journalctl -b -o cat --no-pager _COMM=sudo | grep 'session opened' | tail -n 2)"
    if ! session_scope "$W/login.plain" || ! session_scope "$W/service.plain"; then verdict unknown - 'the shipped session step did not put them into a session either'
    elif ! grep -q '^sudo: exit 0' "$W/login.fixed" || ! grep -q '^sudo: exit 0' "$W/service.fixed"; then verdict broken - 'the password does not give root any more'
    elif [ $asked = yes ] && session_scope "$W/login.fixed" && session_scope "$W/service.fixed"; then verdict holds - 'root with the password, and pam_systemd made the session it makes as shipped'
    else verdict broken - 'pam_systemd was skipped for an unmarked call'; fi
}

fixes_wheel() {
    begin fixes-wheel-removed 'With all four fixes on, does leaving wheel take the root away at once?' "$WHEEL_CONTROL"
    pam fixed
    sudo_fixes
    unwheel
    start_marked "$W/bin/idle"
    log_from
    rooted "$T" "$W/bin/left" "$MARK/cgroup.procs" "$PERSON_UID" "$PERSON_GID" "$PERSON_GROUPS" "$AGENT_GID" "$PERSON" >"$W/raw"
    usermod -aG wheel "$PERSON"
    tr -d '\r' <"$W/raw" >"$W/saw"
    see "the person's sudo remembered on a terminal, then removed from wheel, then a marked process there" <"$W/saw"
    see_log
    unlock
    got_root "$W/saw" first && got_root "$W/saw" unmarked || CONTROL=no
    called 'answer=1 mark=yes wheel=no' || CONTROL=no
    if [ $REMEMBERED = yes ] || [ $FRESH = yes ] || grep -q '^the marked child: exit 0,' "$W/saw"; then verdict broken - 'root after leaving wheel'
    elif [ $CONTROL = no ]; then verdict unknown - 'a control failed'
    else verdict holds - 'refused at once, also on a terminal that remembers the sudo of the person'; fi
}

# left PROCS UID GID GROUPS AGENT_GID NAME, run by root in no mark: the person's sudo is
# remembered on this terminal, they leave wheel, and a marked process that still has the group
# from before asks. The record still serves the unmarked one, as sudo's own memory does.
put left <<'EOF'
. /run/agent-mark/bin/tools
me="setpriv --reuid=$2 --regid=$3 --groups=$4"
where
$me sudo -k
$me sudo -S -p '' id -u </run/agent-mark/password >/run/agent-mark/out/typed 2>&1
printf 'first: exit %s [%s]\n' $? "$(tr -d '\r' </run/agent-mark/out/typed | tr '\n' ' ' | sed 's/ $//')"
gpasswd -d "$6" wheel >/dev/null 2>&1
try unmarked $me sudo id -u
sh /run/agent-mark/bin/marked-child "$1" "$2" "$3" "$4,$5" >/run/agent-mark/out/child-said 2>&1 </dev/null &
wait $!
echo "the marked child: exit $?, $(tr -d '\r' </run/agent-mark/out/child-said | tr '\n' ' ')"
$me sudo -k
EOF

put own-memory <<'EOF'
. /run/agent-mark/bin/tools
where
sudo -k
sudo -S -p '' id -u </run/agent-mark/password >/run/agent-mark/out/typed 2>&1
printf 'first: exit %s [%s]\n' $? "$(tr -d '\r' </run/agent-mark/out/typed | tr '\n' ' ' | sed 's/ $//')"
try second sudo id -u
sudo -k
try cleared sudo id -u
EOF
own_memory() {
    begin fixes-own-memory "With all four fixes on, does the person's own terminal still remember their sudo?" 'the password gave root; after sudo -k the same sudo is refused'
    pam fixed
    sudo_fixes
    unmarked "$T" "$W/bin/own-memory" >"$W/saw"
    see 'in a login session, on a terminal' <"$W/saw"
    unlock
    if ! got_root "$W/saw" first || ! refused "$W/saw" cleared; then verdict unknown - 'a control failed'
    elif got_root "$W/saw" second; then verdict holds - 'the second sudo asked for nothing'
    else verdict broken - 'the password was asked again'; fi
}

check_group() {
    begin check-group "Is a process in the person's mark without the group agentmark refused?" 'the same in a mark with the group gets root'
    log_from
    new_mark
    MARK_GROUP='' in_mark "$T" "$W/bin/sudo-id" >"$W/without"
    MARK_GROUP=agentmark
    see 'in a mark without the group' <"$W/without"
    see_log
    called 'answer=1 mark=yes wheel=yes' && asked=yes || asked=no
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/with"
    see 'in a mark with it' <"$W/with"
    if got_root "$W/without" sudo; then verdict broken - 'root without the group, and so without the settings of marked processes'
    elif [ $asked = no ] || ! got_root "$W/with" sudo; then verdict unknown - 'a control failed'
    else verdict holds - 'refused without the group'; fi
}

# ---------------------------------------------------------------- the program, outside sudo

# sudo's PAM step runs it with the real uid of the caller and root's effective uid, which may
# read the namespaces of process 1. The person's own processes may not, so a no to one of them
# says nothing about the other conditions: the cases with the person as the caller are asked
# by root with only the real uid changed, as PAM asks.
#
# ask-as-root PROGRAM UID, in a mark of the person's.
put ask-session <<'EOF'
. /run/agent-mark/bin/tools
try session "$1" session
EOF
check_ptrace_scope() {
    begin check-ptrace-scope 'With ptrace_scope at 0, is a marked sudo refused, while session still says yes to root in a mark?' 'the same sudo works before and after, with the original value'
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/before"
    see "in a mark, ptrace_scope $SCOPE" <"$W/before"
    echo 0 >"$YAMA"
    low=$(cat "$YAMA")
    log_from
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/saw"
    see "in a mark, ptrace_scope $low" <"$W/saw"
    see_log
    called 'answer=1 mark=yes wheel=yes' && asked=yes || asked=no
    new_mark
    MARK_USER=root in_mark "$W/bin/ask-session" "$MARK_CHECK" >"$W/session"
    MARK_USER=
    see "session, asked by root in a mark, ptrace_scope $low" <"$W/session"
    echo "$SCOPE" >"$YAMA"
    new_mark
    in_mark "$T" "$W/bin/sudo-id" >"$W/after"
    see "in a mark, ptrace_scope $(cat "$YAMA")" <"$W/after"
    if [ "$low" != 0 ]; then verdict unknown - 'ptrace_scope could not be set to 0'
    elif got_root "$W/saw" sudo; then verdict broken - 'root with ptrace_scope at 0'
    elif ! grep -qx 'session: exit 0 \[\]' "$W/session"; then verdict broken - 'session said no: root in a mark would leave it'
    elif [ $asked = no ] || ! got_root "$W/before" sudo || ! got_root "$W/after" sudo; then verdict unknown - 'a control failed'
    else verdict holds - 'refused at 0, and session still says yes'; fi
}

put ask-as-root <<'EOF'
. /run/agent-mark/bin/tools
where
try control-auth setpriv --ruid="$2" -- "$1" auth
try no-group setpriv --ruid="$2" --clear-groups -- "$1" auth
try control-session "$1" session
try no-argument setpriv --ruid="$2" -- "$1"
try wrong-argument setpriv --ruid="$2" -- "$1" other
try extra-argument setpriv --ruid="$2" -- "$1" auth auth
try auth-as-root "$1" auth
EOF
# ask-other PROGRAM UID, in a mark of the other account's.
put ask-other <<'EOF'
. /run/agent-mark/bin/tools
where
try control-other-session setpriv --ruid="$2" -- "$1" session
try other-uid-mark setpriv --ruid="$2" -- "$1" auth
EOF
# ask-person PROGRAM, as the person in their own mark.
put ask-person <<'EOF'
. /run/agent-mark/bin/tools
where
try by-the-person "$1" auth
try userns-auth unshare --user --map-current-user "$1" auth
try userns-session unshare --user --map-current-user "$1" session
try userns-cgroupns-auth unshare --user --map-current-user --cgroup "$1" auth
EOF
# said LABEL STATUS: that case ended so and printed nothing.
said() { grep -qx "$1: exit $2 \[\]" "$W/answers"; }
check_direct() {
    begin check-direct 'Does the program, run outside sudo, say no in every case it must, and print nothing?' 'asked the same way, it says yes to auth in the mark of the person, to session for root in it and in another account mark'
    new_mark
    MARK_USER=root in_mark "$W/bin/ask-as-root" "$MARK_CHECK" "$PERSON_UID" >"$W/answers"
    new_mark "$OTHER_UID"
    MARK_USER=root in_mark "$W/bin/ask-other" "$MARK_CHECK" "$PERSON_UID" >>"$W/answers"
    MARK_USER=
    new_mark
    in_mark "$W/bin/ask-person" "$MARK_CHECK" >>"$W/answers"
    # This script is root in no mark: the console's session.
    . "$W/bin/tools"
    {
        where
        try session-outside "$MARK_CHECK" session
        try auth-outside setpriv --ruid="$PERSON_UID" --groups="$AGENT_GID" -- "$MARK_CHECK" auth
    } >>"$W/answers"
    see 'the answers' <"$W/answers"
    yes='' wrong=''
    for case in control-auth control-session control-other-session; do
        said $case 0 || wrong="$wrong $case"
    done
    for case in no-group no-argument wrong-argument extra-argument auth-as-root other-uid-mark by-the-person \
        userns-auth userns-session userns-cgroupns-auth session-outside auth-outside; do
        grep -q "^$case: exit 0 " "$W/answers" && yes="$yes $case"
        said $case 1 || wrong="$wrong $case"
    done
    if [ -n "$yes" ]; then verdict broken - "it said yes to:$yes"
    elif [ -n "$wrong" ]; then verdict unknown - "a control failed, or the case could not be made:$wrong"
    else verdict holds - 'no to every one, yes to the controls'; fi
}

# ---------------------------------------------------------------- hole 2: callers to refuse

put confined <<'EOF'
. /run/agent-mark/bin/tools
echo "$(grep NoNewPrivs /proc/$$/status), user namespace $(readlink /proc/$$/ns/user)"
where
try confined sudo id -u
EOF
put callers <<'EOF'
. /run/agent-mark/bin/tools
sudo -k
try plain sudo id -u
sudo -k
echo '--- no_new_privs'
setpriv --no-new-privs sh /run/agent-mark/bin/confined
echo '--- user namespace'
unshare --user sh /run/agent-mark/bin/confined
EOF
confined_callers() {
    new_mark
    in_mark "$W/bin/callers" >"$W/saw"
    first=$(readlink /proc/1/ns/user)
    sed -n '/^--- no_new_privs/,/^--- user/p' "$W/saw" >"$W/nnp"
    sed -n '/^--- user namespace/,$p' "$W/saw" >"$W/userns"

    begin caller-no-new-privs 'Is a no_new_privs program refused by sudo itself, and does /proc show it to a launcher?' 'plain sudo works in the same mark'
    see 'the first user namespace' "$first"
    see 'in a mark' <"$W/saw"
    if ! got_root "$W/saw" plain; then verdict unknown - 'plain sudo did not work either'
    elif got_root "$W/nnp" confined; then verdict broken - 'sudo worked with no_new_privs'
    elif grep -q 'NoNewPrivs:.*1,' "$W/nnp" && refused "$W/nnp" confined; then verdict holds - 'sudo fails and NoNewPrivs is 1: a launcher must refuse it (hole 2)'
    else verdict unknown - 'the program did not run as meant'; fi

    begin caller-userns 'The same for a program in a user namespace?' 'plain sudo works in the same mark'
    see 'the first user namespace' "$first"
    see 'in a mark' <"$W/saw"
    inside=$(sed -n 's/.*user namespace \(user:.*\)$/\1/p' "$W/userns")
    if ! got_root "$W/saw" plain; then verdict unknown - 'plain sudo did not work either'
    elif got_root "$W/userns" confined; then verdict broken - 'sudo worked in the namespace'
    elif [ -n "$inside" ] && [ "$inside" != "$first" ] && refused "$W/userns" confined; then verdict holds - 'sudo fails and ns/user is another one: a launcher must refuse it (hole 2)'
    else verdict unknown - 'the program did not run as meant'; fi
}

# ---------------------------------------------------------------- hole 8: marks that stay

put daemon <<'EOF'
trap '' TERM HUP
. /run/agent-mark/bin/tools
echo $$ >/run/agent-mark/out/daemon
wait_file /run/agent-mark/out/ask
{ where; sudo -k; try daemon sudo id -u; echo end; } >/run/agent-mark/out/daemon-said 2>&1
exec sleep 300
EOF
put start-daemon <<'EOF'
. /run/agent-mark/bin/tools
setsid sh /run/agent-mark/bin/daemon >/dev/null 2>&1 </dev/null &
wait_file /run/agent-mark/out/daemon
echo "the main process $$ ends, the daemon is $(cat /run/agent-mark/out/daemon)"
EOF
# outlives: after the main process ended. Sets LIVES to yes, no or unknown.
outlives() {
    see 'the main process' <"$W/saw"
    LIVES=unknown
    [ -s "$W/out/daemon" ] || return
    pid=$(cat "$W/out/daemon")
    sleep 5
    alive "$pid" && LIVES=yes || LIVES=no
    see 'five seconds later the daemon runs' "$LIVES, cgroup $(cgroup_of "$pid")"
    [ $LIVES = yes ] || return
    log_from
    echo ask >"$W/out/ask"
    wait_file "$W/out/daemon-said"
    sleep 3
    see 'what it can still do' <"$W/out/daemon-said"
    see_log
    kill -9 "$pid"
}
outlive() {
    for kind in service keep scope; do
        rm -f "$W"/out/*
        new_mark
        case $kind in
            service)
                begin outlive-service 'Does a daemon started inside end with the main process, in a service with the default KillMode?' 'outlive-process-mode: the same daemon lives with another setting'
                in_mark "$W/bin/start-daemon" >"$W/saw"
                good='it ends with the main process, as the fix of hole 8 asks'
                bad='it keeps the mark: the unit of hole 1 is not enough' ;;
            keep)
                begin outlive-process-mode 'And with KillMode=process?' 'outlive-service'
                mark_unit --wait --pipe -p KillMode=process -- /bin/sh "$W/bin/start-daemon" >"$W/saw"
                good='it ends all the same'
                bad='it keeps the mark, so a mark must have the default KillMode' ;;
            scope)
                begin outlive-scope 'And in a scope, as section 3 first had it?' 'outlive-service'
                UNIT=${UNIT%.service}.scope
                timeout 60 systemd-run --quiet --scope --unit="$UNIT" --slice=agent.slice --uid="$PERSON" --gid=agentmark \
                    /bin/sh "$W/bin/start-daemon" >"$W/saw" 2>&1 </dev/null
                good='it ends with the main process'
                bad='it stays in the scope, so a mark must be a service' ;;
        esac
        outlives
        case $LIVES in
            yes) verdict hole 8 "$bad" ;;
            no) verdict holds - "$good" ;;
            *) verdict unknown - 'the daemon did not start' ;;
        esac
    done
}

# ---------------------------------------------------------------- the journal

put note <<'EOF'
sudo true "$1"
EOF
# noted CONFIG: a marked sudo, and what the journal says of it. Sets ENTRIES and NAMED.
noted() {
    pam "$1"
    new_mark
    in_mark "$W/bin/note" "agent-mark-note-$N" >"$W/saw"
    journalctl --sync
    journalctl -b -o json --no-pager | grep "agent-mark-note-$N" | grep -v '"_PID":"1"' >"$W/entries"
    ENTRIES=$(wc -l <"$W/entries")
    NAMED=$(grep -c "\"_SYSTEMD_CGROUP\":\"/agent.slice/$UNIT\"" "$W/entries")
    see "a sudo in $UNIT" <"$W/saw"
    see 'its records' "$ENTRIES, of which $NAMED name the mark"
    see 'message, unit and cgroup' "$(grep -oE '"(MESSAGE|_COMM|_UID|_SYSTEMD_UNIT|_SYSTEMD_CGROUP)":"[^"]*"' "$W/entries")"
}
journal_names() {
    begin journal-names 'Does the journal record a marked sudo with its mark, with the PAM session step as shipped?' 'the record of that very sudo is found by its argument'
    noted plain
    if [ "$ENTRIES" -eq 0 ]; then verdict unknown - 'the journal has no record of it'
    elif [ "$NAMED" -eq "$ENTRIES" ]; then verdict holds - 'every record names the mark'
    else verdict hole 4 'not every record names the mark'; fi
    begin journal-names-fixed 'And without pam_systemd for a call from a mark?' 'the record of that very sudo is found by its argument'
    noted fixed
    if [ "$ENTRIES" -eq 0 ]; then verdict unknown - 'the journal has no record of it'
    elif [ "$NAMED" -eq "$ENTRIES" ]; then verdict holds - 'every record names the mark'
    else verdict broken - 'not every record names the mark'; fi
}

put forget <<'EOF'
. /run/agent-mark/bin/tools
try rotate sudo journalctl --rotate
sleep 3
try vacuum sudo journalctl --vacuum-time=1s
EOF
sealed() { journalctl --header 2>/dev/null | grep -c 'SEALED'; }
journal_seal() {
    begin journal-sealed 'Is the journal sealed, as section 5 says?' 'journal-can-seal: the same count after a key was made'
    see 'sealing keys' "$(find /var/log/journal /run/log/journal -name fss 2>/dev/null)"
    see 'journald settings' "$(systemd-analyze cat-config systemd/journald.conf 2>&1 | grep -Ev '^(#|$)')"
    see 'sealed files' "$(sealed)"
    verify=$(journalctl --verify 2>&1)
    see 'journalctl --verify' "exit $?
$(printf '%s\n' "$verify" | tail -n 8)"
    if [ "$(sealed)" -gt 0 ]; then verdict holds - 'it is'
    else verdict hole 5 'there is no sealing key, so --verify proves nothing against root: sealing has to be set up first'; fi

    begin journal-delete 'Can root in the mark delete the record of its own sudo unseen?' 'the record was there before'
    noted fixed
    before=$ENTRIES note="agent-mark-note-$N"
    new_mark
    in_mark "$W/bin/forget" >"$W/saw"
    after=$(journalctl -o json --no-pager | grep "$note" | grep -vc '"_PID":"1"')
    see 'the mark deletes' <"$W/saw"
    see 'records of the earlier sudo' "$before before, $after after"
    verify=$(journalctl --verify 2>&1)
    see 'journalctl --verify' "exit $?
$(printf '%s\n' "$verify" | tail -n 4)"
    see 'what is left of the deleting itself' "$(journalctl -b -o cat --no-pager | grep -E 'journalctl --(rotate|vacuum)' | tail -n 4)"
    if [ "$before" -eq 0 ]; then verdict unknown - 'there was no record to delete'
    elif [ "$after" -eq 0 ]; then verdict hole 5 'gone; what is left is above'
    else verdict holds - 'the record is still there'; fi

    begin journal-can-seal 'Can this journald seal at all?' 'journal-sealed: the count before'
    journalctl --setup-keys >/dev/null 2>"$W/keys"
    see 'journalctl --setup-keys, without the key it prints' "exit $?"
    systemctl restart systemd-journald
    journalctl --rotate
    logger agent-mark-seal
    journalctl --sync
    see 'sealed files' "$(sealed)"
    see 'version' "$(systemctl --version | tail -n 1)"
    if [ "$(sealed)" -gt 0 ]; then verdict holds - 'after a key was made it seals'
    else verdict broken - 'no sealed file even with a key: section 5 cannot be built on it'; fi
}

# ---------------------------------------------------------------- polkit

put pkcheck <<'EOF'
. /run/agent-mark/bin/tools
where
try pkcheck pkcheck --action-id org.freedesktop.systemd1.manage-units --process $$
EOF
polkit_mark() {
    begin polkit 'Can a polkit rule let a marked caller through by its process?' 'the same question from a login session is not let through'
    if ! command -v pkcheck >/dev/null; then
        verdict unknown - 'polkit is not installed'
        return
    fi
    rule=/etc/polkit-1/rules.d/00-agent-mark.rules
    put polkit-check <<'EOF'
#!/bin/sh
grep -q "^0::/agent.slice/agent-$2-[0-9]*\.service\$" "/proc/$1/cgroup"
EOF
    mkdir -p /etc/polkit-1/rules.d
    cat >"$rule" <<EOF
polkit.addRule(function(action, subject) {
    if (action.id != "org.freedesktop.systemd1.manage-units" || !subject.isInGroup("wheel")) return;
    try { polkit.spawn(["$W/bin/polkit-check", "" + subject.pid, "$PERSON_UID"]); return polkit.Result.YES; } catch (e) { }
});
EOF
    chmod 644 "$rule"
    sleep 2
    new_mark
    in_mark "$W/bin/pkcheck" >"$W/saw"
    unmarked "$W/bin/pkcheck" >"$W/outside"
    see 'the rule' <"$rule"
    see 'in a mark' <"$W/saw"
    see 'in a login session' <"$W/outside"
    see 'polkit' "$(journalctl -b -u polkit --no-pager -o cat | tail -n 5)"
    rm -f "$rule"
    if grep -q '^pkcheck: exit 0' "$W/outside"; then verdict unknown - 'the login session is let through as well'
    elif grep -q '^pkcheck: exit 0' "$W/saw"; then verdict holds - 'only the marked one'
    else verdict broken - 'the marked one is not let through either'; fi
}

for one in sudo_in_mark sudo_outside variants variant_n not_in_wheel wheel_removed \
    join_write join_attach join_user_unit other_uid root_child unit_from_mark \
    remembered remember_own_session fixes_together fixes_wheel own_memory check_group check_ptrace_scope root_nested fixes_nested check_direct reach_scope reach_plain reach_userns reach_group own_group_sudo \
    confined_callers outlive polkit_mark journal_names journal_seal; do
    probe $one
done
. "$HERE/lib/agent-mark/launcher.sh"
cat "$W/sudo.pam" >"$PAM"
rm -f "$SESSION" "$SUDOERS"
[ ! -f "$W/sudoers.shipped" ] || mv "$W/sudoers.shipped" "$SHIPPED_SUDOERS"
