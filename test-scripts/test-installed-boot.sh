#!/bin/sh
# Test installed boot: the installed system came up healthy and is not a live
# system. Runs on the installed system after a root login.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"

scenario_header "Test Installed Boot"

section_header "Boot"
test_command "Start-up finished" "svc_boot_done"
test_command "No service failed" "[ -z \"\$(svc_failed)\" ] || { svc_failed; false; }"
test_command "PID 1 is the init system" "[ \"\$(cat /proc/1/comm)\" = \"$(svc_pid1)\" ]"
test_file_exists /etc/fstab "fstab present"
test_command "The ESP is mounted at /boot" "findmnt -n /boot >/dev/null"
test_command "Temporary state is writable" "touch /tmp/.scenario-test && rm /tmp/.scenario-test"

if [ -f /usr/lib/recab/immutable ]; then
    section_header "A/B: the booted root is locked, the other unlocked"
    test_command "recab reports the booted and the other root" "recab --json status | grep -Eq '\"other_mount\": *\"/run/recab/other\"'"
    test_command "The other root is mounted read-write" "findmnt -n -o OPTIONS /run/recab/other | tr ',' '\\n' | grep -qx rw"
    test_command "Root mount is read-only" "findmnt -n -o OPTIONS / | tr ',' '\\n' | grep -qx ro"
    test_command "Root device is protected" '[ "$(blockdev --getro "$(findmnt -n -o SOURCE /)")" = 1 ]'
    test_command "Configuration uses the immutable root" '[ "$(findmnt -n -T /etc -o TARGET)" = / ]'
    test_command "System writes are refused" 'if (printf forbidden > /etc/.scenario-refused) 2>/dev/null; then false; else true; fi'
fi

if [ ! -f /usr/lib/recab/immutable ]; then
    section_header "Mutable: recab is in the base and refuses"
    test_command "recab is installed (every base carries it)" "command -v recab >/dev/null && test -x /usr/bin/recab"
    test_command "recab refuses its A/B commands" "! recab status >/dev/null 2>&1"
    test_command "No recab-started service" "test ! -e /usr/lib/systemd/system/recab-started.service && test ! -e /etc/init.d/recab-started"
    test_command "No /usr/lib/recab" "test ! -e /usr/lib/recab"
fi

section_header "Installed System Separation"
test_command "Recipe setup program is installed" "test -x /usr/libexec/recipe-system-setup"
test_command "Live helper is absent" "test ! -e /usr/local/bin/live-help"
test_command "Live shell profile is absent" "test ! -e /etc/profile.d/20-live-shell.sh"
test_command "Live serial test profile is absent" "test ! -e /etc/profile.d/99-serial-test.sh"
test_command "Live serial autologin is absent" "test ! -e /usr/local/bin/serial-autologin"
test_command "Consoles ask for a password" "! svc_autologin"
test_command "No empty root password" "! grep -q '^root::' /etc/shadow"

report_results "Installed Boot"
