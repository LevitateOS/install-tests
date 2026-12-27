# Scenario scripts

The guest-side half of the scenarios. The harness (`src/scenarios/`) copies a
scenario's script, `lib/common.sh` and the init backend into the guest's
`/run/scenario-tests/`, runs the script with the facts it needs as
environment, and passes the scenario only when the script exits 0 and prints
`SCENARIO_PASS_MARKER`.

```
test-scripts/
├── lib/
│   ├── common.sh          # checks that record and carry on, one report
│   └── init/
│       ├── systemd.sh     # svc_enabled, svc_running, svc_failed, svc_boot_done,
│       └── openrc.sh      # svc_pid1, svc_autologin, svc_diagnose, svc_add_failing, svc_remove,
│                          # reclogin_log (what reclogind wrote this boot),
│                          # crash_record, crash_diagnose (the record of a crashed process)
├── test-live-ssh.sh           # live system up, its services running, sshd, a default route
├── test-install-base.sh          # the live environment around the tools, the live overlay
├── install.sh             # what "the install passed" means, on the mounted target (A/B: both roots, both entries, recab and its service; mutable: recab in the base, no A/B marker, recab-started service or recab-app launchers)
├── install-pty.sh         # host-side driver of the live install screen over an SSH-allocated PTY (not run in the guest)
├── test-installed-boot.sh      # installed system healthy (no failed service), not live; sshd starts and stops; a crash of the user's program is recorded; on a desktop, the guest is off and its polkit rule is read first
├── automated-login.sh     # a root login runs commands
├── runtime.sh             # privilege policy and real Recipe/Ginux native worker execution
├── desktop-boot.sh        # test-release medium (the release's parts): installer up, live network, default software set and its package cache
├── login.sh               # desktop install: reclogin on console 7 (greeter as reclogin), no SDDM, text login on console 1
├── session.sh             # desktop install made with --driver ui: per phase (greeter: the session checks must fail first; session: logind session, desktop, PipeWire and the PulseAudio socket, privilege tool asks for and takes the password; refused: a wrong password starts nothing)
└── suspend-lock.sh        # the same install, logged in: per phase (unlocked: the session runs with its desktop and sound and is not locked; locked: the session still runs and is locked, Plasma's locker or XScreenSaver)
```

## Rules

- One script per scenario, the same on every variant: a script never detects
  the distro. What differs comes in as environment (`SCENARIO_INIT`,
  `SCENARIO_SERVICES`, `SCENARIO_PRIVILEGE`, ...), and only `lib/init/*.sh`
  knows an init system.
- Portable sh: what bash and busybox ash both run (no `echo -e`, no
  `pipefail`), and no `set -e`. Every check goes through `test_command` or
  `test_file_exists`, which record the result and carry on, so a failing
  script reports every failed check.
- A check tests a property; it never changes the guest to make itself pass.
- `other-root` has no script: `src/scenarios/other_root.rs` drives it over the
  serial console and SSH. Nor has `release-media`
  (`src/scenarios/release_media.rs`): the release medium has no test hooks,
  so it is driven over the plain serial shell.
- The tools themselves are run by the harness from the contract's lists, not
  by these scripts.

To run one by hand in a guest, copy the tree there and set the environment:
`SCENARIO_PASS_MARKER=OK SCENARIO_INIT=systemd SCENARIO_SERVICES=sshd sh test-live-ssh.sh`.
