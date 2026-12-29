#!/bin/sh
# Runtime: the installed system's privilege policy. The harness runs every
# contract tool itself (the runtime scenario), and passes the privilege
# tool (SCENARIO_PRIVILEGE) and its configuration file.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"

scenario_header "Runtime"

section_header "Privilege Policy"
case "${SCENARIO_PRIVILEGE:?SCENARIO_PRIVILEGE is not set}" in
    sudo) test_command "sudo policy syntax" "visudo -c" ;;
    doas)
        test_command "doas policy syntax" "doas -C '${SCENARIO_PRIVILEGE_CONFIG:?}'"
        if command -v visudo >/dev/null 2>&1 && [ -f /etc/sudoers ]; then
            test_command "sudo policy syntax (AI mark sudo-rs)" "visudo -c"
        fi
        ;;
    *) record_failed "unknown privilege tool '$SCENARIO_PRIVILEGE'" ;;
esac
# The check of the AI mark in sudo's PAM stack (docs/ai-accounts.md).
if [ -x /usr/libexec/recagent/recagent-check ]; then
    if [ "$SCENARIO_INIT" = systemd ]; then
        test_command "The AI mark's check is in sudo's PAM stack and sudoers" \
            "test -x /usr/libexec/recagent/recagent-check && grep -q 'recagent-check auth' /etc/pam.d/sudo && test -f /etc/pam.d/sudo-session && test -f /etc/sudoers.d/agent-mark && getent group agentmark"
        test_command "The AI launcher's socket is there and listens" \
            "systemctl is-active recagent.socket && test -S /run/recagent/launcher.sock && test -x /usr/bin/recagent && test -x /usr/libexec/recagent/recagent-launcher && test -x /usr/libexec/recagent/recagent-start"
    else
        test_command "The AI mark's check is in sudo's PAM stack and sudoers" \
            "test -x /usr/libexec/recagent/recagent-check && grep -q 'recagent-check auth' /etc/pam.d/sudo && test -f /etc/sudoers.d/agent-mark && getent group agentmark"
        test_command "The AI launcher's service and socket are up" \
            "rc-service recagent status && test -S /run/recagent/launcher.sock && test -x /usr/bin/recagent && test -x /usr/libexec/recagent/recagent-launcher && test -x /usr/libexec/recagent/recagent-start"
    fi
fi

section_header "Recipe and Ginux runtime"
# Build a recipe whose worker runs in Ginux. $1: the seconds it may take; the
# harness's own budget bounds the first run.
recipe_runtime() {
    local work
    work=$(mktemp -d /var/tmp/recipe-runtime.XXXXXX) || return 1
    cat > "$work/scenario-native-worker.rhai" <<'RHAI'
const RECIPE_API = 1;
const NEEDS = #{ outputs: #{ proof: "file" } };
const PACKAGE = #{ name: "scenario-native-worker", version: "1" };
// The worker runs a program and writes its answer: the architecture it runs on.
fn build(src, out) {
    write_file(out, trim(exec_output("uname", ["-m"])) + "\n");
}
RHAI
    if ! (cd "$work" && timeout "$1" recipe --json --no-activate --build-dir "$work/build" --state-dir "$work/state" install "$work/scenario-native-worker.rhai") > "$work/report.json" 2> "$work/stderr"; then
        tail -n 5 "$work/stderr"; return 1
    fi
    RECIPE_STDERR="$work/stderr"
    set -- "$work"/state/exports/*/proof
    [ "$#" -eq 1 ] && [ -f "$1" ] && [ "$(cat "$1")" = "$(uname -m)" ]
}
# The first run on a host copies the runtime image (1.3 GB) from the root into
# /var and prepares it, which takes minutes on a slow disk.
test_command "Native worker executes through the installed Recipe/Ginux/runtime image" "recipe_runtime 840"
# Every later run uses what the first one left: it is quick and copies no image.
recipe_runtime_again() {
    recipe_runtime 60 || return 1
    ! grep -F 'importing the image' "$RECIPE_STDERR"
}
test_command "A second run uses the imported runtime image and ends within a minute" "recipe_runtime_again"

report_results "Runtime"
