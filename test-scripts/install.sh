#!/bin/sh
# Install: what "the install passed" means, checked on the mounted target in
# the live system. The harness passes the target recpart reported, the
# install mode, the variant's os id, the ESP directory recab puts the kernel
# in (mutable), recab's installation record, its recab-started service link,
# the system's flavour (desktop: the release medium installed the default
# software set through Recipe, with the package parts fetched into the target
# disk and removed again), the receipt Recipe keeps in the root, the files of
# the recab app and the Updater every base carries (their programs and
# policies) and the launchers only one install mode gets. On a desktop it also
# (empty on a headless variant, whose base carries no desktop apps).
# checks that the desktop apps' licence and Qt notice are installed and that the
# app of this install mode carries the notice that --help prints
# (licence-notice-desktop-apps).

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"

TARGET="${SCENARIO_INSTALL_TARGET:?SCENARIO_INSTALL_TARGET is not set}"
MODE="${SCENARIO_INSTALL_MODE:?SCENARIO_INSTALL_MODE is not set}"
OS_ID="${SCENARIO_OS_ID:?SCENARIO_OS_ID is not set}"

scenario_header "Install"

section_header "Root filesystem"
test_file_exists "$TARGET/bin" "Root filesystem extracted"
test_file_exists "$TARGET/etc/os-release" "os-release present"
test_command "fstab has a root entry" "awk '\$2==\"/\" {ok=1} END{exit(ok?0:1)}' '$TARGET/etc/fstab'"
# Every base carries recab and the programs and policies of the recab app and
# the Updater, on both install modes, so every update replaces them.
test_file_exists "$TARGET/usr/bin/recab" "recab is in the base"
for file in ${SCENARIO_BASE_DESKTOP_FILES-}; do
    test_file_exists "$TARGET/$file" "/$file is in the base"
done

if [ "${SCENARIO_FLAVOUR:?SCENARIO_FLAVOUR is not set}" = desktop ] && [ -n "${SCENARIO_DEFAULT_SET:-}" ]; then
    section_header "Default software set (Recipe)"
    RECEIPT="$TARGET/${SCENARIO_RECIPE_RECEIPT:?SCENARIO_RECIPE_RECEIPT is not set}"
    test_file_exists "$RECEIPT" "Recipe's system receipt"
    for recipe in ${SCENARIO_DEFAULT_SET:?SCENARIO_DEFAULT_SET is not set}; do
        test_command "$recipe is in the receipt" "grep -q '\"$recipe\"' '$RECEIPT'"
    done
    test_command "No package cache in the installed system" "test ! -e '$TARGET${SCENARIO_RECIPE_CACHE:?SCENARIO_RECIPE_CACHE is not set}'"
    test_command "No fetched package parts left on the target disk" "test ! -e '$TARGET${SCENARIO_FETCHED_PARTS_DIR:?SCENARIO_FETCHED_PARTS_DIR is not set}'"
    test_command "No default-set medium tree in the installed system" "test ! -e '$TARGET${SCENARIO_DEFAULT_SET_DIR:?SCENARIO_DEFAULT_SET_DIR is not set}'"
fi

if [ "${SCENARIO_FLAVOUR:?SCENARIO_FLAVOUR is not set}" = desktop ] && [ "${SCENARIO_HAS_DESKTOP:-1}" = 1 ]; then
    # licence-notice-desktop-apps: rec-apps installs the desktop apps' licence
    # and Qt notice, the recipe catalog copy carries its licence, and the app
    # of this install mode carries the notice text that --help prints.
    #
    # The check reads the installed program with grep -a instead of running
    # `chroot ... --help`: the target chroot has no /proc or /dev, and Qt needs
    # both to start even when only the help text is wanted. The notice is the
    # sentence "use Qt under the LGPL-3.0" in the program's QCommandLineParser
    # description (tools/gui/<app>/src/main.cpp), so finding it proves it was
    # built into the program a user runs; --help prints that same description.
    # Mounting /proc and /dev only to run it would add state that must be
    # cleaned up.
    section_header "licence-notice-desktop-apps"
    for file in LICENSE-MIT LICENSE-APACHE NOTICE; do
        test_file_exists "$TARGET/usr/share/licenses/desktop-apps/$file" "The desktop apps' $file"
    done
    test_file_exists "$TARGET/usr/share/recipe/sources/levitate/LICENSE-MIT" "The recipe catalog's licence"
    case "$MODE" in
        ab) NOTICE_APP=recab-gui; NOTICE_SRC=recab ;;
        *) NOTICE_APP=updater-gui; NOTICE_SRC=updater ;;
    esac
    test_file_exists "$TARGET/usr/bin/$NOTICE_APP" "$NOTICE_APP is installed"
    test_command "$NOTICE_APP carries the LGPL-3.0 notice in its --help text" \
        "grep -aq 'use Qt under the LGPL-3.0' '$TARGET/usr/bin/$NOTICE_APP' || {
            echo 'The installed $NOTICE_APP is missing or was built without the LGPL-3.0 notice. Fix: rec-apps must install /usr/share/licenses/desktop-apps, and tools/gui/$NOTICE_SRC/src/main.cpp must add the notice to the QCommandLineParser description that --help prints.';
            false
        }"
fi

section_header "Boot"
case "$(uname -m)" in
    x86_64) EFI_BOOT=BOOTX64.EFI ;;
    *) record_failed "unsupported guest architecture"; EFI_BOOT=unsupported ;;
esac
test_file_exists "$TARGET/boot/EFI/BOOT/$EFI_BOOT" "Boot loader installed"
test_file_exists "$TARGET/boot/loader/loader.conf" "systemd-boot loader config"
case "$MODE" in
    mutable)
        test_file_exists "$TARGET/boot/loader/entries/$OS_ID.conf" "Boot entry"
        KERNEL_DIR="$TARGET/boot/${SCENARIO_KERNEL_DIR:?SCENARIO_KERNEL_DIR is not set}"
        test_file_exists "$KERNEL_DIR/vmlinuz" "Kernel on the ESP"
        test_file_exists "$KERNEL_DIR/initramfs.img" "Installed initramfs on the ESP"
        test_command "No recab-started service on a mutable install" "test ! -e '$TARGET/usr/lib/systemd/system/recab-started.service' && test ! -e '$TARGET/etc/init.d/recab-started'"
        test_command "No /usr/lib/recab on a mutable install" "test ! -e '$TARGET/usr/lib/recab'"
        for file in ${SCENARIO_AB_DESKTOP_FILES-}; do
            test_command "No /$file (the recab app's launcher) on a mutable install" "test ! -e '$TARGET/$file'"
        done
        if [ "$SCENARIO_FLAVOUR" = desktop ]; then
            for file in ${SCENARIO_MUTABLE_DESKTOP_FILES-}; do
                test_file_exists "$TARGET/$file" "/$file (the Updater app's launcher) on a mutable install"
            done
        fi
        test_command "The ESP is mounted at /boot by fstab" "awk '\$2==\"/boot\" && \$3==\"vfat\" {ok=1} END{exit(ok?0:1)}' '$TARGET/etc/fstab'"
        ;;
    ab)
        INSTALLATION_FILE="${SCENARIO_INSTALLATION_FILE:?SCENARIO_INSTALLATION_FILE is not set}"
        STARTED_LINK="${SCENARIO_STARTED_LINK:?SCENARIO_STARTED_LINK is not set}"
        test_command "The A/B installation verifies" "recab --json verify-installation --root '$TARGET'"
        for slot in a b; do
            test_file_exists "$TARGET/boot/loader/entries/$OS_ID-$slot.conf" "Boot entry of root $slot"
            test_file_exists "$TARGET/boot/$OS_ID-$slot/vmlinuz" "Kernel of root $slot on the ESP"
            test_file_exists "$TARGET/boot/$OS_ID-$slot/initramfs.img" "Installed initramfs of root $slot on the ESP"
        done
        test_command "Root A is the boot default" "grep -qx 'default $OS_ID-a.conf' '$TARGET/boot/loader/loader.conf'"
        # The trial option: the default root's entries never carry it, the other
        # root's always do, so a failed trial of B reboots into A. Fail-before:
        # recab before topic 14 wrote no rd.emergency=reboot, so the root B check fails.
        TRIAL="${SCENARIO_TRIAL_OPTION:?SCENARIO_TRIAL_OPTION is not set}"
        for entry in "$OS_ID-a.conf" "$OS_ID-a-shipped.conf"; do
            test_command "Entry $entry (root A, the default) does not carry $TRIAL" \
                "test -f '$TARGET/boot/loader/entries/$entry' && ! grep '^options' '$TARGET/boot/loader/entries/$entry' | tr ' ' '\n' | grep -qx '$TRIAL'"
        done
        for entry in "$OS_ID-b.conf" "$OS_ID-b-shipped.conf"; do
            test_command "Entry $entry (root B) carries $TRIAL" \
                "grep '^options' '$TARGET/boot/loader/entries/$entry' | tr ' ' '\n' | grep -qx '$TRIAL'"
        done
        test_file_exists "$TARGET$INSTALLATION_FILE" "recab's installation record"
        test_command "recab-started is enabled in root A" "test -L '$TARGET/$STARTED_LINK'"
        test_file_exists "$TARGET/usr/lib/recab/immutable" "Root A's slot marker"
        for file in ${SCENARIO_MUTABLE_DESKTOP_FILES-}; do
            test_command "No /$file (the Updater app's launcher) on an A/B install" "test ! -e '$TARGET/$file'"
        done
        if [ "$SCENARIO_FLAVOUR" = desktop ]; then
            for file in ${SCENARIO_AB_DESKTOP_FILES-}; do
                test_file_exists "$TARGET/$file" "/$file (the recab app's launcher) in root A"
            done
        fi
        # Root B is a copy of root A: mount it read-only beside A and compare.
        ROOT_B=$(tr -d ' \n' < "$TARGET$INSTALLATION_FILE" | sed -n 's/.*"roots":\["[^"]*","\([^"]*\)".*/\1/p')
        B_MOUNT=/run/scenario-root-b
        if [ -n "$ROOT_B" ] && mkdir -p "$B_MOUNT" && mount -o ro "/dev/disk/by-partuuid/$ROOT_B" "$B_MOUNT"; then
            recab --json compare --roots "$TARGET" "$B_MOUNT" > /tmp/scenario-compare.json
            test_command "Root B is a copy of root A" "grep -Eq '\"differences\": *\[\]' /tmp/scenario-compare.json && grep -Eq '\"more\": *0' /tmp/scenario-compare.json"
            test_command "recab-started is enabled in root B" "test -L '$B_MOUNT/$STARTED_LINK'"
            umount "$B_MOUNT"
        else
            record_failed "root B (PARTUUID '$ROOT_B') could not be mounted to compare it with root A"
        fi
        ;;
    *) record_failed "unknown install mode '$MODE'" ;;
esac

report_results "Install"
