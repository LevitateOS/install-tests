//! recmcp-morning: the owner's morning on LevitateOS with two roots. Install the
//! system, install an agent program, it is connected by itself, it changes the
//! system, and that works after a restart.
//!
//! On a desktop install made through the install screen (a disposable overlay,
//! kept for every boot), with the user `scenario` as the person:
//!
//! 1. The person logs in at the login screen and installs claude-code, codex
//!    and opencode as the website says (`recipe install NAME`). Nothing else is
//!    typed. Each has the server on record within five seconds of the install,
//!    and its own list shows `levitate`, connected.
//! 2. A second person, logged in on the text console, installs Claude Code the
//!    way its maker says. It is connected too.
//! 3. Over the command line each program has on record, the tool `system` tells
//!    what `recab --json status`, `uname` and os-release tell.
//! 4. jq for this person alone: asked, installed, it runs, and the system does
//!    not have it.
//! 5. micro for everyone without a grant is refused and changes nothing. The
//!    person types the one command the answer names. Then the running root is
//!    copied to the spare one and micro goes there, with nobody asked. The copy
//!    is asked for as a host does that knows tasks, and comes back as one.
//! 6. `start_root` needs the next level and names that command. After it the
//!    agent picks the spare root and restarts the computer; the answer comes
//!    first.
//! 7. The other root runs and is kept, micro is there for everyone, `system`
//!    says so, jq and the connection are still there, the journal has every
//!    step, and the old root is file for file what it was.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::Flavour;
use recqemu::{Guest, shell_quote};
use serde_json::{Value, json};

use super::ab_trial::{clean_listing, slot, status};
use super::desktop_session::logs_in_at_the_screen;
use super::install::{UI_PASSWORD, UI_USER};
use super::machine_state::{BOOTED, Machine, Sys, require_mode};
use super::mcp::{Host, Mcp, Person, journal_has, masked, server_name, sh, system_is_true, wait_for};
use super::{Harness, InstallMode, InstallRun, ScenarioId, guest_shell};
use crate::budget::Budget;

/// The agent programs, by the name of their recipe.
const AGENTS: [Agent; 3] = [
    Agent { recipe: "claude-code", list: "claude mcp list", connected_suffix: ": .*Connected" },
    Agent { recipe: "codex", list: "codex mcp list", connected_suffix: " .*enabled" },
    Agent { recipe: "opencode", list: "opencode mcp list", connected_suffix: " +connected" },
];

struct Agent {
    recipe: &'static str,
    /// Its own command that shows its servers, and the pattern suffix that
    /// matches after the server name when connected.
    list: &'static str,
    connected_suffix: &'static str,
}

impl Agent {
    fn connected_pattern(&self, server: &str) -> String {
        let prefix = if self.recipe == "codex" { "^" } else { "" };
        format!("{prefix}{server}{}", self.connected_suffix)
    }
}

/// A program for one person, and one for everyone: small, and not in the base.
const FOR_ME: &str = "jq";
const FOR_EVERYONE: &str = "micro";
/// How soon after its install a program of Recipe's must have the server.
const CONNECT: Duration = Duration::from_secs(5);
/// The maker's own words for installing Claude Code.
const MAKERS_WAY: &str = "curl -fsSL https://claude.ai/install.sh | bash";
/// Every file of a root with its size, time, owner and mode.
const LISTING: &str = "find . -xdev -printf '%P %y %m %U %G %s %T@ %l\\n' | LC_ALL=C sort";
const OLD_ROOT: &str = "/var/tmp/mcp-old-root";
const MAKERS_PASSWORD: &str = "maker-test-only";

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    require_mode(install, InstallMode::Ab, ScenarioId::RecmcpMorning)?;
    ensure!(install.flavour == Flavour::Desktop, "recmcp-morning needs a desktop install, this is a {} install", install.flavour);
    let mut machine = Machine::new(h, install, ScenarioId::RecmcpMorning, run_dir)?;
    let result = morning(&mut machine);
    masked(result, run_dir, machine.boots, &[UI_PASSWORD, MAKERS_PASSWORD])
}

fn morning(machine: &mut Machine) -> Result<String> {
    let h = machine.h;
    let host = Host(h.variant.contract.profile.init);
    let server = server_name(&h.variant.id);
    let log = machine.run_dir.join("mcp.log");
    let me = Person::new(UI_USER, UI_PASSWORD);

    let mut sys = machine.boot()?;
    let old = sys.booted()?;
    let new = old.other();
    clean_listing(sys.console()?, "the first start")?;
    guest_shell::network(sys.console()?)?;
    logs_in_at_the_screen(h, sys.vm())?;
    ensure!(me.grant(sys.console()?)?.is_none(), "a new system already lets the agent of {} change it", me.name);
    for program in [FOR_ME, FOR_EVERYONE] {
        sys.sh(&format!("! command -v {program}"))
            .with_context(|| format!("{program} is in the system already, so installing it would show nothing"))?;
    }

    // 1. The agent programs, the website's way.
    let mut commands = Vec::new();
    for agent in &AGENTS {
        let guest = sys.console()?;
        me.ok(guest, &format!("recipe install {}", agent.recipe), Budget::Stage)
            .with_context(|| format!("installing {} as the website says", agent.recipe))?;
        commands.push(on_record_at_once(guest, &me, agent, server)?);
        connected(guest, &me, agent, server)?;
    }

    // 2. The maker's way, by somebody who logs in on a text console.
    // The login screen starts on the first name, which must stay the person's.
    let other = Person::new("zoe", MAKERS_PASSWORD);
    other.add(sys.console()?, false)?;
    sys.login_user(&other.name, &other.password)?;
    sys.ok(&format!("{MAKERS_WAY} 2>&1"), Budget::Stage)
        .context("installing Claude Code the way its maker says")?;
    let list = "timeout 120 ~/.local/bin/claude mcp list </dev/null 2>&1";
    wait_for(sys.console()?, "Claude Code from its maker being connected", &format!("{list} | grep -E '{}'", AGENTS[0].connected_pattern(server)), 180)?;
    let root = machine.root_password.clone();
    sys.login_root(&root)?;
    let theirs = recorded(sys.console()?, &other, &AGENTS[0], server)?;
    let mut mcp = Mcp::open(sys.console()?, &other, &theirs, &log)?;
    system_is_true(sys.console()?, &mut mcp, "look")?;
    mcp.close(sys.console()?)?;

    // 3. The truth, over each recorded command line.
    for command in &commands[1..] {
        let mut mcp = Mcp::open(sys.console()?, &me, command, &log)?;
        system_is_true(sys.console()?, &mut mcp, "look")?;
        mcp.close(sys.console()?)?;
    }
    let mut mcp = Mcp::open(sys.console()?, &me, &commands[0], &log)?;
    system_is_true(sys.console()?, &mut mcp, "look")?;

    // 4. A program for this person alone.
    let guest = sys.console()?;
    let begun = mcp.yes(guest, "install", json!({ "names": [FOR_ME], "for": "me" }), FOR_ME)?;
    mcp.follow(guest, &begun)?;
    my_program_runs(guest, &me)?;
    sh(guest, &format!("! command -v {FOR_ME}")).context("a program for one person went into the system")?;

    // 5. A program for everyone: first the grant, then the spare root.
    let everyone = json!({ "names": [FOR_EVERYONE], "for": "everyone" });
    let refusal = mcp.refused(guest, "install", everyone.clone())?;
    me.types_what_it_names(guest, &refusal, &host.root("recmcp allow prepare"))?;
    me.has_grant(guest, "prepare")?;
    sh(guest, &format!("cd {BOOTED} && {LISTING} > {OLD_ROOT} && test -s {OLD_ROOT}"))
        .context("writing down the running root")?;
    mcp.task(guest, "prepare_root", json!({ "what": "merge" }))?;
    let begun = mcp.plain(guest, "install", everyone)?;
    mcp.follow(guest, &begun)?;
    let spare = recab::OTHER_MOUNT;
    let runs = format!("sh -lc 'command -v {FOR_EVERYONE} && {FOR_EVERYONE} -version'");
    sh(guest, &format!("chroot {spare} {runs}")).context("the program for everyone is not in the spare root")?;
    sh(guest, &format!("! {runs}")).context("the program for everyone is in the running root before the restart")?;

    // 6. Into the spare root.
    let refusal = mcp.refused(guest, "start_root", json!({ "what": "next" }))?;
    me.types_what_it_names(guest, &refusal, &host.root("recmcp allow change"))?;
    me.has_grant(guest, "change")?;
    mcp.yes(guest, "start_root", json!({ "what": "next" }), &format!("Root {new}"))?;
    let now = status(guest)?;
    ensure!(slot(&now["next_boot_once"]) == Some(new), "after start_root the next start is not root {new}: {now}");
    // The answer is here before the computer goes.
    let answer = mcp.yes(guest, "restart", json!({}), &format!("root {new}"))?;
    ensure!(answer["done"] == "restart", "`restart` answered {answer}");
    drop(mcp);
    sys.restarts_by_itself().context("the agent's restart")?;

    // 7. After the restart.
    let mut sys = machine.boot()?;
    sys.expect_booted(new, "after the agent's start_root and restart")?;
    let now = clean_listing(sys.console()?, "the start the agent asked for")?;
    ensure!(slot(&now["boot_default"]) == Some(new), "root {new} runs and is not kept: {now}");
    guest_shell::network(sys.console()?)?;
    let guest = sys.console()?;
    sh(guest, &runs).context("the program for everyone is gone after the restart")?;
    me.ok(guest, &format!("{FOR_EVERYONE} -version"), Budget::Command)?;
    my_program_runs(guest, &me)?;
    old_root_is_the_same(&mut sys)?;
    logs_in_at_the_screen(h, sys.vm())?;
    let guest = sys.console()?;
    for (agent, command) in AGENTS.iter().zip(&commands) {
        connected(guest, &me, agent, server)?;
        ensure!(recorded(guest, &me, agent, server)? == *command, "the command line {} has on record changed with the restart", agent.recipe);
    }
    let mut mcp = Mcp::open(guest, &me, &commands[0], &log)?;
    system_is_true(guest, &mut mcp, "change")?;
    mcp.close(guest)?;
    journal_has(
        guest,
        -1,
        &[
            "grant given, level prepare",
            "recab.copy started",
            "recipe.install started",
            "grant given, level change",
            "recab.boot-other begins",
            "system.restart begins",
        ],
    )?;
    sys.poweroff()?;
    Ok(format!(
        "claude-code, codex and opencode from Recipe and Claude Code from its maker listed `{server}` as connected with nothing else typed; \
         over their recorded command lines `system` told the truth, {FOR_ME} was installed for one person, {FOR_EVERYONE} for everyone \
         only after the person typed the named command, in a copy of root {old}; the agent started root {new}, which was kept, with {FOR_EVERYONE} in it; \
         root {old} is file for file what it was. The exchange is mcp.log in the run folder"
    ))
}

/// The program has the server on record as soon as Recipe has installed it. A
/// look that begins more than five seconds later does not count.
fn on_record_at_once(guest: &mut dyn Guest, me: &Person, agent: &Agent, server: &str) -> Result<String> {
    let installed = Instant::now();
    loop {
        match recorded(guest, me, agent, server) {
            Ok(command) => return Ok(command),
            Err(err) if installed.elapsed() >= CONNECT => {
                return Err(err.context(format!("{} seconds after `recipe install {}` ended", CONNECT.as_secs(), agent.recipe)));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// The program's own list shows the server, connected. Nobody types anything
/// else. OpenCode's first list after it starts its service is still empty.
fn connected(guest: &mut dyn Guest, me: &Person, agent: &Agent, server: &str) -> Result<()> {
    let mut said = String::new();
    for _ in 0..3 {
        said = me.code(guest, &format!("timeout 120 {}", agent.list), Budget::Evidence)?.1;
        let found = format!("printf '%s\\n' {} | grep -Eq {}", shell_quote(&said), shell_quote(&agent.connected_pattern(server)));
        if super::mcp::code(guest, &found, Budget::Command)?.0 == 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    bail!("`{}` does not show the server {server} as connected, with nothing typed after installing {}:\n{said}", agent.list, agent.recipe)
}

/// The command line the program has on record for the server.
fn recorded(guest: &mut dyn Guest, me: &Person, agent: &Agent, server: &str) -> Result<String> {
    let codex_read = format!("codex mcp get {server} --json");
    let read = match agent.recipe {
        "claude-code" => "cat ~/.claude.json",
        "codex" => codex_read.as_str(),
        _ => "if [ -e ~/.config/opencode/opencode.jsonc ]; then cat ~/.config/opencode/opencode.jsonc; else cat ~/.config/opencode/opencode.json; fi",
    };
    let text = me.ok(guest, read, Budget::Command)?;
    let json = if agent.recipe == "opencode" { plain_json(&text) } else { text.clone() };
    let start = json.find('{').with_context(|| format!("`{read}` printed no JSON:\n{text}"))?;
    let record: Value = serde_json::from_str(&json[start..]).with_context(|| format!("`{read}` printed no plain JSON:\n{text}"))?;
    let entry = match agent.recipe {
        "claude-code" => &record["mcpServers"][server],
        "codex" => &record["transport"],
        _ => &record["mcp"]["servers"][server],
    };
    for key in ["env", "environment"] {
        ensure!(
            entry[key].is_null() || entry[key].as_object().is_some_and(|all| all.is_empty()),
            "{} starts the server with variables of its own, which this test does not set: {entry}",
            agent.recipe
        );
    }
    // OpenCode keeps one list; the others a program and its arguments.
    let words: Vec<&str> = match &entry["command"] {
        Value::String(program) => std::iter::once(program.as_str())
            .chain(entry["args"].as_array().into_iter().flatten().filter_map(Value::as_str))
            .collect(),
        Value::Array(words) => words.iter().filter_map(Value::as_str).collect(),
        _ => bail!("{} has no command for {server} on record: {text}", agent.recipe),
    };
    Ok(words.iter().map(|word| shell_quote(word)).collect::<Vec<_>>().join(" "))
}

/// JSONC as plain JSON: comments and a comma before `}` or `]` go, strings stay.
fn plain_json(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut without_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let (mut in_string, mut escaped) = (false, false);
    while i < bytes.len() {
        let byte = bytes[i];
        if in_string {
            without_comments.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            i += 1;
        } else if byte == b'"' {
            in_string = true;
            without_comments.push(byte);
            i += 1;
        } else if byte == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            without_comments.push(byte);
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(without_comments.len());
    let mut i = 0;
    let (mut in_string, mut escaped) = (false, false);
    while i < without_comments.len() {
        let byte = without_comments[i];
        if in_string {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            i += 1;
        } else if byte == b'"' {
            in_string = true;
            out.push(byte);
            i += 1;
        } else if byte == b',' {
            let mut j = i + 1;
            while j < without_comments.len() && without_comments[j].is_ascii_whitespace() {
                j += 1;
            }
            if without_comments.get(j).is_some_and(|b| *b == b'}' || *b == b']') {
                i += 1;
            } else {
                out.push(byte);
                i += 1;
            }
        } else {
            out.push(byte);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn my_program_runs(guest: &mut dyn Guest, me: &Person) -> Result<()> {
    let said = me.ok(guest, &format!("command -v {FOR_ME}; {FOR_ME} -n 20+22"), Budget::Command)?;
    ensure!(
        said.lines().next().is_some_and(|path| path.contains(&format!("/{}/", me.name))) && said.ends_with("42"),
        "{FOR_ME} does not run from the home of {}:\n{said}",
        me.name
    );
    Ok(())
}

/// The root that ran before is now the spare one. Nothing in it was touched.
fn old_root_is_the_same(sys: &mut Sys) -> Result<()> {
    let (_, differs) = sys.code(
        &format!("cd {} && {LISTING} > {OLD_ROOT}.now && diff {OLD_ROOT} {OLD_ROOT}.now | head -n 40; test -s {OLD_ROOT}.now || echo no listing", recab::OTHER_MOUNT),
        Budget::Evidence,
    )?;
    ensure!(differs.trim().is_empty(), "the root that ran before is not what it was (before <, now >):\n{differs}");
    Ok(())
}
