# install-tests

The scenario harness for LevitateOS and AcornOS. It boots a variant's built ISO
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
  also needs its `release.json` and one `parts-<category>.tar.zst` per category).
- The local release channel the desktop install fetches its package parts from:
  `src/channel.rs` (below).
- Published releases, downloaded once into `.artifacts/releases-cache/` and
  checked against `distro/keys/release/`: `src/release_cache.rs`; a whole
  release served as a signed local channel for an installed system to update
  from: `src/release_channel.rs`. Both serve the `update` scenario.
- Settings handed to a live boot: `src/boot_injection.rs` (with the guest side in
  `recinit::live`).
- The serial console: `src/qemu/serial/`.
- The scripts a scenario runs in the guest: `test-scripts/`.

Scenarios consume existing artifacts; products are built explicitly with
`cargo xtask build`.

## Explicit base/desktop artifacts

`cargo xtask test` and `cargo xtask run` accept `--flavour base|desktop`,
`--release-run /absolute/existing/run` and `--install-run /absolute/existing/run`.
Installation and build preflight select release for desktop, and the
existing base products for base. Installed boot/login/runtime checks select an
install of that exact flavour; the VM gets the corresponding memory size and
the guest's actual flavour is checked (every image is the base system; a
desktop install has Recipe's system receipt from the release medium's default
software set, a base install has none). Live-only scenarios retain their own
named product. A wrong explicit run fails rather than substituting the newest
product or another flavour. Old install records without a flavour establish base only.

Selected ISO bytes, run records and install disk/firmware
identity participate in result reuse. Status rechecks the same recorded paths,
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

## The A/B scenarios

`install` installs the way a user does, with the tools the ISO ships, then
checks, on the mounted target in the live system: an A/B install
verifies with `recab verify-installation`, has both boot entries and kernels,
root A as the boot default, its `recab-started` service and the root
marker file (`/usr/lib/recab/immutable`) in root A, and root B equal to root A (`recab compare --roots`). Every
install, A/B and mutable, has `usr/bin/recab` and the programs and policies of
the recab app and the Updater (`BASE_DESKTOP_APP_FILES`): every base carries
them, so updates replace them. A mutable install has no `recab-started` service,
no `usr/lib/recab` and no recab app launcher; an A/B install has no Updater
launcher. `test-installed-boot` checks, on an A/B install, that the booted root is
read-only and the other root mounted read-write at `/run/recab/other`, and on a
mutable install that recab is there and refuses its A/B commands.

`other-root` boots an existing A/B install through an overlay several times
(`src/scenarios/other_root.rs`): a file written into the unlocked other root
boots with `recab boot-other`, the booted root is locked and becomes the boot
default once `recab-started` ran; `recab copy` makes the roots equal (`recab
compare`); and an other root that cannot start (its init removed), picked once,
stops in the initramfs, after which the next boot starts the previous root.
Each boot keeps its own `boot-NN.serial.log` in the run directory. It needs an
A/B install run and does not run `install` for you:

```sh
cargo xtask test other-root levitate
cargo xtask test other-root acorn
```

`install-guards` installs A/B from the test-install-base ISO (the release ISO with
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
  dead, is served from the host; `recab update` stops at step 3 and changes
  nothing, then with the release's parts as `RECIPE_CACHE_DIR` it finishes and
  the other root boots the new Recipe.

The two 1.0 scenarios check that the install run's medium is the published
1.0 (serial 1, `release.json.sig` verifying against `distro/keys/release/`).
Make that install from the 1.0 release run, then pass it on:

```sh
cargo xtask test install acorn --flavour desktop --mode ab --release-run <the 1.0 release run>
cargo xtask test release-1.0-cache-workaround acorn --flavour desktop --mode ab --install-run <that install run>
cargo xtask test late-update-from-1.0 acorn --flavour desktop --mode ab --install-run <that install run>
```

## The update scenario

`update` (`src/scenarios/update.rs`) installs published releases of the OS
from their own ISOs, changes each as a person does, updates it to the newest
local release build through a signed local channel with its own `recab
update` (A/B) or `recupdate apply` (mutable), and checks the updated system
(the module comment lists every check). Without `--from-release` it runs from
serial 1 and from the serial the public channel names; a published release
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

## Host scenarios: channel trust

`src/bin/channel-trust.rs` holds two scenarios that need no VM and no root
(docs/production-readiness-designs/02-release-key-and-channel-trust.md,
Verification 1 and 2). Each runs a recupdate binary against a local HTTP server
with throwaway keys and recupdate's test overrides.

```
cargo build -p recupdate
cargo run -p install-tests --bin channel-trust -- trust [--recupdate PATH] [--old-recupdate PATH]
cargo run -p install-tests --bin channel-trust -- compat-1.0 [--os levitateos|acornos|all]
```

- `trust` (`channel-trust`): revocation, overrides, freshness, the report's
  `channel.error` and `attempted_at`, `fetch-parts --from` offline. Its
  fail-before group runs the withdrawn-key and bad-signature cases against the
  published 1.0 recupdate (from the `levitateos-1` base, downloaded once into
  `.artifacts/releases-cache/`) and requires the old behaviour.
- `compat-1.0` (`channel-compat-1.0`): the 1.0 recupdate of each published
  `<os>-1` base accepts channels written the new way and a `bridge.json`
  address, refuses a two-line `.sig`, and the keys of that base verify the
  current public channel and its release. A musl 1.0 binary needs a musl host.

A resumed `apply` needs root and is checked in the VM scenarios, not here.
