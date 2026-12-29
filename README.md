# install-tests

The scenario harness for LevitateOS, EmberOS, AcornOS and BLOODLOSS. It boots a variant's built ISO
in a libvirt domain (through `recqemu`), drives the live and installed systems
over the serial console and SSH, and records each scenario's result. It is a
library: `cargo xtask test`, `status`, `reset` and `run` call it with typed
options (`scenarios::RunOptions`, `interactive::Mode`) and render what it
returns; `cargo xtask --help` is the command reference.

## Where things live

- The scenarios, their order and what each one's input is:
  `distro_contract::registry`. What a variant adds to them is its
  `distro/variants/<id>/distro.toml`.
- Running a scenario, its status and reset: `src/scenarios/`. Each run is a
  `distro_contract::runs` record in its own run directory; the newest finished
  one is the scenario's status.
- The one VM launcher, for scenarios and `cargo xtask run`: `src/qemu/session.rs`;
  `cargo xtask run` itself: `src/interactive.rs`.
- Checks of the ISO before a VM starts: `src/preflight.rs` (a desktop release
  also needs its `release.json` and one `parts-<category>.tar.zst` per category;
  a test-release must have the same rootfs image, overlay image and release set
  as a release run, whose `release.json` and parts it uses).
- The local release channel the desktop install fetches its package parts from:
  `src/channel.rs` (below).
- Published releases, downloaded once into `.artifacts/releases-cache/` and
  checked against `distro/keys/release/`: `src/release_cache.rs`; a whole
  release served as a signed local channel for an installed system to update
  from: `src/release_channel.rs`. Both serve the `update` scenario; every
  scenario that installs a published release takes it from the first.
- Settings handed to a test live boot: `src/boot_injection.rs` (with the guest
  side in `recinit::live` and its test-hooks fragment). Only test media read
  them; the release ISO has no test hooks.
- The serial console: `src/qemu/serial/`.
- The scripts a scenario runs in the guest: `test-scripts/`.

Scenarios consume existing artifacts; products are built explicitly with
`cargo xtask build`.

## Explicit base/desktop artifacts

`cargo xtask test` and `cargo xtask run` accept `--flavour base|desktop`,
`--release-run /absolute/existing/run` and `--install-run /absolute/existing/run`.
Installation and build preflight select test-release for desktop (the
release's parts with the test initramfs the harness logs in through), and the
existing base products for base. Installed boot/login/runtime checks select an
install of that exact flavour; the VM gets the corresponding memory size and
the guest's actual flavour is checked (every image is the base system; a
desktop install has Recipe's system receipt from the release medium's default
software set, a base install has none). Live-only scenarios retain their own
named product. A wrong explicit run fails rather than substituting the newest
product or another flavour. Old install records without a flavour establish base only.

A pass is reused when the newest finished run of the same scenario, mode,
flavour and driver passed with the same fingerprint; a newer failure of that
combination means it runs again. The fingerprint covers the selected ISO bytes,
run records, install disk/firmware identity and the harness sources, except
source files that only other scenarios use (`src/private_sources.rs` works out
which). An `install` is reused only while its disk is the one it left. Status rechecks the same recorded paths,
including explicit historical artifacts. Preflight checks the selected release's
own canonical payload hashes and kernel/module binding; it does not substitute
the checkout's current kernel for a selected historical baseline. No input
selector builds artifacts or invokes another scenario as a prerequisite.

## The desktop install's package parts

The release medium carries no package cache; recsetup's software step runs
`recupdate fetch-parts`. The install scenario takes the release run directory's
unsigned `release.json` and `parts-*.tar.zst`, fills each part's url, sha256 and
size for a local http address, signs the manifest with a throwaway Ed25519 key
made for the run, and serves it from the host. The live session reaches the host
through its default gateway (passt maps it to the host's loopback); it trusts
only the throwaway key (`RECUPDATE_KEYS_DIR`) and reads the channel through
`RECUPDATE_RELEASE_BASE_URL`, both set on the `recsetup apply` command line.
Before the real run, one run with `--parts-from` a folder that holds the signed
manifest and no part must fail with recsetup's list of missing parts and the way
forward. Nothing goes to the internet.

## Cold fetch

`cold-fetch` (`src/scenarios/cold_fetch.rs`) is the check that the public URLs work. It
takes no local build: it reads the distro's public channel (`channels/<os>/stable.json` in
`LevitateOS/releases`, signature checked against `distro/keys/release`), downloads the
published ISO of that release, asks the public server for one byte of every package part the
manifest lists, and installs the ISO with `install::install` and no local channel: no
throwaway key, no `RECUPDATE_*` variable, no `--parts-from`. The live session must carry no
override and no part before the software step, so `recupdate fetch-parts` fetches every part
from the manifest's addresses and verifies it against the signed manifest. A part that
answers an HTTP error, or whose hash is wrong, fails the scenario with recsetup's reason
and every part with its URL. Then Recipe's receipt on the target must name every recipe of
the medium's own default set (for EmberOS: network, firewall, manuals, filesystems and the
web console; no desktop) and the installed disk boots once with nothing failed. When the
repository has no channel for the distro it fails before any disk or VM. It is never reused
from an earlier pass. It runs after `release publish`, in the gate's `published` level
(`testing/gate.toml`, `docs/release-runbook.md` step 10), not in `test all`, `nightly` or
`release`.

```sh
cargo xtask test cold-fetch levitate --mode ab
cargo xtask test cold-fetch ember --mode mutable
```

## Release media

`release-media` boots the real `release` ISO, the one that is published. It
attaches a `BOOT_INJECT` medium with a fresh key and an SSH forward, as every
test boot gets, waits for the live issue hint on the serial console (there is
no serial test profile) and drives the autologin shell, echo on, with recqemu's
marker exec. SSH with the injected key must fail for 60 s once the network is
up; the live root must have no `/root/.ssh/authorized_keys`, no
`/run/boot-injection`, no running sshd, no `99-serial-test.sh` and no `video=`
on the kernel command line. Then it follows `live-help`: writes a key to
`/root/.ssh/authorized_keys`, starts sshd, and logs in over SSH. Every other
scenario that boots a desktop medium boots `test-release` instead, except
those that install from published ISOs (`update`, `update-bridge`, `cold-fetch`,
`machine-state-1.0`, `loader-refresh*`, `esp-private`): they boot them the same way
(`boot_published_live`: plain live shell, then the harness key and sshd over
the serial console), so both 1.0 (test hooks) and later release media work. `test-installed-boot`
starts and stops sshd on the installed system (its `/run/sshd` entry is in the
base).

## The A/B scenarios

`install` installs the way a user does, with the tools the ISO ships, then
checks, on the mounted target in the live system: an A/B install
verifies with `recab verify-installation`, has both boot entries and kernels,
root A as the boot default, its `recab-started` service and the root
marker file (`/usr/lib/recab/immutable`) in root A, and root B equal to root A (`recab compare --roots`). Every
install, A/B and mutable, has `usr/bin/recab` and the programs and policies of
the recab app and the Updater (`BASE_DESKTOP_APP_FILES`): every base carries
them for the systems that come from 1.3. The app that fits the install comes as
a package with the default software set, with its launcher and icon. A mutable install has no `recab-started` service,
no `usr/lib/recab` and no recab app launcher; an A/B install has no Updater
launcher. `test-installed-boot` checks, on an A/B install, that the booted root is
read-only and the other root mounted read-write at `/run/recab/other`, and on a
mutable install that recab is there and refuses its A/B commands. It also checks the security
baseline (auditing, PAM, the sshd drop-in, module signatures, kexec) and, on
AcornOS, zram swap, the swap service and the loaded audit rules.

`other-root` boots an existing A/B install through an overlay several times
(`src/scenarios/other_root.rs`): a file written into the unlocked other root
boots with `recab boot-other`, the booted root is locked and becomes the boot
default once `recab-started` ran; `recab copy` makes the roots equal (`recab
compare --read-all`); and an other root that cannot start (its init removed), picked once,
stops in the initramfs, after which the next boot starts the previous root.
Each boot keeps its own `boot-NN.serial.log` in the run directory. It needs an
A/B install run and does not run `install` for you:

```sh
cargo xtask test other-root levitate
cargo xtask test other-root acorn
```

`install-guards` installs A/B from the test-install-base ISO (the test-release ISO with
`--flavour desktop`) with a second disk attached
(`src/scenarios/install_guards.rs`): a boot request naming a partition of the
second disk as root B is refused and leaves it byte-identical, `recpart
list-disks` hides loop devices, a boot request over a killed configuration is
refused, the re-run with another hostname replaces the earlier request, and the
installed system boots with that hostname. Fail-before: run it on the 1.0 medium
(`--flavour desktop --release-run <the 1.0 release run>`); its recab formats the
second disk's partition and the scenario fails at that step.

```sh
cargo xtask test install-guards levitate
```

`encrypted` installs with disk encryption (LUKS2) from the test-install-base ISO, A/B or
with `--mode mutable` mutable, and boots the disk four times (mutable three)
(`src/scenarios/encrypted.rs`). It needs no install run and makes its own disk:

1. the install runs `recpart apply --encrypt --passphrase-file`, recstrap, recfstab and
   `recsetup` with the German keymap, the console options `boot-setup` writes and, on A/B,
   `--disk-key`. Every partition but the ESP is LUKS2; `cryptsetup luksDump` shows the key
   slots 0 (passphrase), 1 (recovery key) and, on A/B, 2 (disk key), and each opens with its
   own secret;
2. the first boot asks on the serial console, refuses a wrong passphrase, asks again and takes
   the right one. On A/B `/var` and the other root are open with no second question, and the
   disk key is root's alone and the same in both roots;
3. on A/B, `recab copy` and `recab boot-other` work, and root B boots with one question and
   becomes the default;
4. the recovery key opens the disk;
5. the passphrase typed on the VM's keyboard with US keys, as by a person who chose the German
   layout only after the disk step, is refused at the first try (German layout) and opens the
   disk at a later one (US layout). `keyboard-prompt.png` and `keyboard-refused.png` in the run
   folder show the prompt on the screen;
6. after the install and after the last boot, neither the raw ESP nor the disk image holds the
   passphrase, the recovery key or the disk key.

```sh
cargo xtask test encrypted levitate
cargo xtask test encrypted levitate --mode mutable
```

No other scenario encrypts: the tools driver passes no `--encrypt`, and the install screen's
driver picks "Leave plain" in the disk step, where encryption is the default.

The runtime scenario also executes an output-only recipe through the installed
Recipe/Ginux worker and runtime image, and verifies its native architecture.
No system package is activated for that check.

## Failing fast

A scenario stops at the first fatal console line or failed step and tears its
domain down. Timeouts are upper bounds for a step that is still making
progress: when a step times out, find out what is slow or broken instead of
raising the timeout.

## The pinned-input scenarios

Three scenarios check what happens when upstream drops a file a recipe pins
(`docs/production-readiness-designs/05-durable-pinned-inputs.md`). They reach
the internet, so `test all` leaves them out; run them by name.

- `group-mirror-fallback` (`src/scenarios/group_mirror_fallback.rs`), on an
  install built from this checkout: printing installs from a copy of the
  release recipes whose every pin URL answers 404, and Recipe prints one
  "from the LevitateOS mirror" line per pin of the OS's section.
- `release-1.0-cache-workaround` (`src/scenarios/release_1_0.rs`), on an
  install of the published 1.0: reinstalling printing fails on a 404, then the
  documented `recupdate fetch-parts --categories` workaround installs it, its
  files are readable by all, and `/var/cache/recipe-parts` is gone after `rm`.
- `late-update-from-1.0` (`src/scenarios/late_update.rs`), on an A/B install
  of the published 1.0: the newest release build, with one printing pin made
  dead, is served from the host; the 1.0 `recab update` writes the new base and
  reads no group, and the root it wrote finishes the update with its own tools
  and the release's parts as `RECIPE_CACHE_DIR`.

The two 1.0 scenarios take an install of the published 1.0 only from
`--install-run`, so they cannot be cells of the gate, which never passes it
(`cargo xtask check` refuses such a cell). They check that the install run's medium is the published
1.0 (serial 1, `release.json.sig` verifying against `distro/keys/release/`).
Make that install from the 1.0 release run, then pass it on:

```sh
cargo xtask test install acorn --flavour desktop --mode ab --release-run <the 1.0 release run>
cargo xtask test release-1.0-cache-workaround acorn --flavour desktop --mode ab --install-run <that install run>
cargo xtask test late-update-from-1.0 acorn --flavour desktop --mode ab --install-run <that install run>
```

## The MCP server's scenarios

Five scenarios play the owner's morning with recmcp: an agent program is
installed, knows the system by itself, changes it, and that holds after a
restart. Each file says its steps at the top.

- `recmcp-morning`, `recmcp-one-root`, `recmcp-limits` and `recmcp-events`
  speak MCP themselves (`src/scenarios/mcp.rs`), over the command line the agent
  program, or the image, has on record. What recmcp answers is never enough: it
  is laid beside files, `recab status`, units and the journal, and a refusal
  beside a picture of the system before and after. The whole exchange is
  `mcp.log` in the run folder.
- `recmcp-agent` asks the real OpenCode with a real model and reads the recorded
  session: the first tool it called, and whether the answer is right. The key is
  the one line of `~/.config/levitate-test/opencode.key` on the host (mode 600). It
  goes into the VM over the standard input of the one command that starts
  OpenCode; the disk is thrown away, and a run that left the key anywhere fails.
  Without the file the scenario is not run, which is no pass.

## The agent look scenario

`agent-look` (`src/scenarios/agent_look.rs`, `test-scripts/agent-look.sh`) is the
earlier standalone prototype of the walls around an agent started by an event without
root (`docs/ai-accounts.md`, section 14). Current wall checks run inside `agent-mark`.
Each way out is tried as an ordinary program of the person, with `no_new_privs` alone
and inside the walls. The report is `agent-look-report.txt` in the run folder.

```sh
cargo xtask test agent-look ember --mode ab
```

## The agent mark scenario

`agent-mark` (`src/scenarios/agent_mark.rs`, `test-scripts/agent-mark.sh`)
measures whether the mark of `docs/ai-accounts.md` works: on an A/B base
install it makes marks by hand and probes them. With systemd sudo asks the real
`recagent-check`, behind a wrapper that logs each call: the image's own, or else
the static musl build of `tools/recagent` that the run makes on the host and
copies into the guest. The sudoers settings of marked processes are the image's
file, or else `distro/builder/os-recipes/sudo-rs/agent-mark.sudoers`.

The last probes (`test-scripts/lib/agent-mark/launcher.sh`) start programs with
`recagent run`, with the PAM lines and the sudoers file as the release ships
them and nothing wrapped. Where the image has no launcher, its programs and the
files of `tools/recagent/dist` are copied in too, over the read-only root.
`recagent run` asks for the password at each start, so the scripts type the test
account's password on a terminal (`typed` and `on-terminal` in `agent-mark.sh`), and
probe that without it nothing starts. In the container nothing asks. The `open-`
probes do the same for `recagent open`, which starts the program without root where
nobody can be asked. Nobody gives a password in a window there: with polkit a rule of
the test's own answers in the control.

On AcornOS recagent makes the marks and the walls of `look` itself, so
`test-scripts/lib/agent-mark/without-systemd.sh` makes nothing by hand and needs an
image with recagent and sudo. The `container` scenario runs the same script in
AcornOCI. `look-doors.rs` beside it, compiled with `rustc` for the run, tries the ways
out of `look`.

The report with every probe is `agent-mark-report.txt` in the run folder.

Without a test ISO, `--from-release <os>-<serial>` installs that published
release A/B from its own ISO (a desktop install) and runs the same probes on it:

```sh
cargo xtask test agent-mark levitate --mode ab --from-release levitateos-4
```

The install is made once and kept in
`.artifacts/releases-cache/<os>-<serial>/installed-ab-desktop/`. Every run boots
an overlay of it. It is made again when it did not finish or the release's signed
manifest changed; delete the folder to force that. `--from-release` does not go
with `--install-run` or `--mode mutable`.

## The busybox scenario

`busybox-reproducible` (`src/scenarios/busybox_reproducible.rs`) boots no VM.
It builds `busybox-static` from this checkout in a new Recipe work folder.
Then it reads the release run's
`sources.json` (from the newest `release` build, or `--release-run`),
downloads its `busybox` entries (the busybox and musl tarballs) and its
`build--levitate-build-<commit12>.tar` from their mirror URLs in
`LevitateOS/sources`, unpacks the build tar into an empty folder and builds
again from its recipe and config, with an offline cache that holds only the
two tarballs in place of the builder's store. Recipe's log must show every
source of that recipe taken from the offline cache, and the binary must equal
the first. Only when it does not, a second build from the checkout tells an
unreproducible recipe from a source store that gives another binary. An entry the release only planned (not yet published) whose
mirror URL answers 404 is taken from the builder's store, and the evidence
says so. The build tools (`linux-deps`, Rocky RPMs) are not source and come by
their own pins. It downloads from GitHub, so `test all` leaves it out:

```sh
cargo xtask test busybox-reproducible levitate
```

## The update scenario

`update` (`src/scenarios/update.rs`) installs published releases of the OS
from their own ISOs, changes each as a person does, updates it to the newest
local release build through a signed local channel with its own `recab
update` (A/B) or `recupdate apply` (mutable), and checks the updated system
(the module comment lists every check). On one root the power is cut once while the
new base is put in place, and the same command must finish the update. An update from 1.0 has two steps
(`docs/release-engineering.md`, section 6): the updated system runs the same
command again for its groups. `src/scenarios/finish_update.rs` does and checks
the second one, here and in `machine-state-1.0`, `late-update-from-1.0` and
`update-bridge`. Without `--from-release` it runs from
the serial the public channel names, and on EmberOS also from serial 1; a published release
whose serial is not below the build's is left out, and when every one is, the
scenario does not apply. It is not part of `test all`; `docs/release-runbook.md`
runs it for every release in both modes:

```sh
cargo xtask test update acorn --mode ab
cargo xtask test update acorn --mode mutable --from-release acornos-1
```

Known limit: the catalog program the scenario installs (the first of a short
list per OS that is not in the default set, installs and runs before the
update) is downloaded from upstream during the run; its downloads are not kept
in the release cache. A dead upstream URL or a guest without internet fails
that step for reasons outside the update; the error lists every program it
tried.

## The machine-state-1.0 scenario

`machine-state-1.0` (`src/scenarios/machine_state_1_0.rs`) takes the published
1.0 to the newest local release build for the computer's settings. It downloads
the published 1.0 and installs it A/B from its own ISO (always a desktop
install, into `from-1.0/` of the run), shows that `/etc` is read-only there,
updates with the 1.0 tools, runs the `machine-state` checks on the root they
wrote and finishes the update with its second step. `update` proves the same
hop for the programs, the kernel and the receipt; this one proves what happens
to `/etc`: the settings shared by both roots and the retired 1.0 policy files
gone with the next copy. It is a cell of the gate's release level. Its result
is reused only for the same published release (the digest of its signed
manifest) and the same release build.

```sh
cargo xtask test machine-state-1.0 levitate --flavour desktop --mode ab
```

With `--install-run` it boots that install through an overlay instead; it must
be an A/B desktop install of the published 1.0, made as for the two pinned-input
scenarios above.

## The update-bridge scenario

`update-bridge` (`src/scenarios/update_bridge.rs`) checks the release-key
bridge of `docs/production-readiness-designs/02-release-key-and-channel-trust.md`
in both install modes. It installs the published 1.0 from GitHub, serves the
newest local 1.1 build through a local channel with throwaway old, new and root
keys, and updates the 1.0 machine through the old-key-signed release asset; a
fresh 1.0 install runs the bridge command against `bridge.json` instead, twice
(the second step of an update from 1.0). The
updated system must follow a channel signed only by the new key, verify a
fetched release with the network off, and refuse an unchecked withdrawal list
until `RECUPDATE_SKIP_REVOCATION_CHECK=1` (with the old recab on A/B, with the
1.0 recupdate on mutable). A 1.1 ISO must install with the old key retired: its
medium signed by the old key, its base carrying the committed `.pub` set under
`usr/share/levitate/release-keys`, and the live install trusting old, new and
root together. Then the old key is revoked, the medium is re-signed by the new
key, and a 1.1 ISO installs both online and with every part from a local folder
(`--parts-from`). It downloads the published 1.0, so it is not part of
`test all`; run it by name in each mode:

```sh
cargo xtask test update-bridge levitate --mode ab
cargo xtask test update-bridge levitate --mode mutable
```

## Host scenarios: channel trust

`src/bin/channel-trust.rs` holds two scenarios that need no VM and no root
(docs/production-readiness-designs/02-release-key-and-channel-trust.md,
Verification 1 and 2). Each runs a recupdate binary against a local HTTP server
with throwaway keys and recupdate's test overrides.

```
cargo build -p recupdate -p levitate-recipe
cargo run -p install-tests --bin channel-trust -- trust [--recupdate PATH] [--recipe PATH] [--old-recupdate PATH]
cargo run -p install-tests --bin channel-trust -- compat-1.0 [--os levitateos|acornos|all]
```

- `trust` (`channel-trust`): revocation, overrides, freshness, the report's
  `channel.error` and `attempted_at`, `fetch-parts --from` offline, and the
  states of `tools/recupdate/docs/states.md`: the channel's five words and
  this computer's, all but `settled`. Then the signed updates of the system's
  programs (`src/bin/channel_trust/programs.rs`), which Recipe fetches, checks
  and installs into small roots made for each case. Its
  fail-before group runs the withdrawn-key and bad-signature cases against the
  published 1.0 recupdate (from the `levitateos-1` base, downloaded once into
  `.artifacts/releases-cache/`) and requires the old behaviour.
- `compat-1.0` (`channel-compat-1.0`): the 1.0 recupdate of each published
  `<os>-1` base accepts channels written the new way and a `bridge.json`
  address, refuses a two-line `.sig`, and the keys of that base verify the
  current public channel and its release. Both 1.0 recupdates are static musl
  and run on a glibc host; the scenarios stay out of `test all` because they
  download from GitHub and, for `trust`, build the current recupdate.

A resumed `apply` needs root and is checked in the VM scenarios, not here.

## The install screen driver and the session scenario

`cargo xtask test install <distro> --flavour desktop --driver ui --mode ab`
installs through the install screen instead of the tools: disk-plan,
base-system, system-setup and boot-setup each start over `ssh -tt` in a
120x40 vt100 terminal (`src/pty.rs`) and are driven by their real story, the
story marked `"real": true` in the app's `package.json`
(`src/story.rs`). The story's `{disk}`, `{mode}`, `{user}`, `{password}`,
`{root_password}` and `{hostname}` are filled in; each step's keys are typed and
the screen must show the step's text before the step's time runs out. Before an
app starts its step must be absent from `/run/install/state.json`, after it
present. The install creates the user `scenario` with the throwaway password
`scenario-test-only`, shown as `***` in every log (`ui-<app>.log` in the run
folder, the serial log). Root's password is `scenario-root-only`, as with the
tools. `cargo xtask check tui` parses the real stories and never replays them
against stand-ins. The run manifest records `driver: "ui"`; runs written before
it count as `tools`.

`session` needs such an install (any other install run is "missing", with the
command that makes one). It boots the installed desktop and, over the serial
console as root, runs `test-scripts/session.sh` per phase: with the login screen
up and no key typed, the session checks must fail; then it types the user's
Enter, password and Enter through the VM's keyboard (`virsh send-key`), and a
logind session of `scenario` must run with its desktop (kwin and plasmashell, or
X and lxqt-session and lxqt-panel), PipeWire and WirePlumber with their sockets
(`pipewire-0` and `pulse/native`), and no login screen left, and the privilege
tool must ask for the password and take it. sudo is asked live, with the password
piped to `sudo -S`. doas reads a password only from a terminal, so on AcornOS
this is shown by its rule, not by a live prompt: read as root, `/etc/doas.conf`
has `permit persist :wheel` and no `nopass` rule, and the user is in `wheel`. After
`loginctl terminate-user` and a wrong password no session starts and
the login screen is still up. Screenshots `1-greeter.png` to `4-refused.png` go
into the run folder.

`suspend-lock` needs the same install. It logs in the same way and checks the
session is not locked; then it suspends with `loginctl suspend` on the serial
console, waits until libvirt reports the domain as `pmsuspended`, and wakes it
with `virsh dompmwakeup` (the domain advertises S3 to the guest, this
scenario's domain XML only). After the wake it checks the session is locked:
LevitateOS `loginctl show-session -p LockedHint` says `yes` with
`kscreenlocker_greet` running as the user; AcornOS `xscreensaver-command -time`
run as the user with the `DISPLAY` and `XAUTHORITY` of its `lxqt-session` says
the screen is locked, and `xscreensaver-gfx`, which covers the screen, runs as
the user. A wrong password typed through the keyboard leaves it
locked; the right one unlocks it with the same session id, the same desktop
process ids as before the sleep, and PipeWire still running. A lock asked for
by the person (`loginctl lock-session` on the user's session; the configured `lock_command` run as
the user on AcornOS) locks and unlocks the same way. Screenshots
(`1-greeter.png` to `8-unlocked-again.png`) go into the run folder:
`3-after-wake.png` is taken right after the wake before any key, so it shows
the lock screen with no desktop content visible; every later shot sends a
harmless `KEY_LEFTSHIFT` first so the display wakes from its fade. The
password is masked in every log.
