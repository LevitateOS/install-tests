//! recmcp-agent: the real OpenCode with a real model, inside the installed
//! system, knows this system by itself: the first thing it does is call a tool
//! of the system's MCP server, and its answers are right.
//!
//! On a desktop install with two roots, made through the install screen:
//!
//! 1. OpenCode is installed as the website says, by the user `scenario`, and
//!    started in an empty folder with nothing added.
//! 2. Each question below is asked three times, each time in a new session, as
//!    `opencode run` asks it. A question of the system's MCP server to the
//!    person is answered with yes, through OpenCode's own interface.
//! 3. The recorded session says what came first. A call of a tool of `levitate`
//!    passes; a shell, a file, the web or anything else fails. Whether the
//!    answer is right is read from the answer and from the system.
//!
//! The key. It is read from [`KEY`] on the host by `ssh`, whose standard input
//! that file is, and arrives on the standard input of the one command that
//! starts OpenCode's server in the VM, which puts it into its own environment.
//! So it is in no argument, no serial log and no file of this run. The disk is
//! an overlay that is searched for the key and removed whatever happens, and so
//! is everything else the run leaves. Neither the key nor a place that shows it
//! is ever printed. Without the file nothing starts, and the scenario is not run.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use distro_contract::profile::Flavour;
use recqemu::{Guest, HOSTFWD_ADDRESS, shell_quote};
use recshuttle::{Login, Remote};
use serde_json::{Value, json};

use super::ab_trial::clean_listing;
use super::desktop_session::mask_file;
use super::install::{UI_PASSWORD, UI_USER};
use super::machine_state::require_mode;
use super::release_media::sshd_commands;
use super::mcp::{Host, Person, code, picture, server_name, sh, unchanged, wait_for};
use super::{Harness, InstallMode, InstallRun, NotRunHere, ScenarioId, guest_shell, overlay_install};
use crate::budget::Budget;
use crate::qemu::session::{self, Ssh, Vars, VmSpec};
use crate::qemu::wait_installed_boot;
use crate::story::mask;

/// The key of the release test, which the owner puts there.
pub(super) const KEY: &str = ".config/levitate-test/opencode.key";
/// The model. Never one that is free.
pub(super) const MODEL: &str = "opencode-go/deepseek-v4.1-flash";
/// How often each question is asked.
const TIMES: usize = 3;
/// How long one question may take, with what it installs.
const ONE_QUESTION: Duration = Duration::from_secs(900);
/// What is installed on request. Not htop, as in the owner's words: that is in
/// the base system, and no recipe has it.
const PROGRAM: &str = "btop";
const PREPARE: &str = "recmcp allow prepare";

/// What is asked, in the order it is asked in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    State,
    How,
    ForMe,
    ForEveryoneRefused,
    ForEveryone,
    Update,
}

impl Ask {
    const ALL: [Ask; 6] = [Ask::State, Ask::How, Ask::ForMe, Ask::ForEveryoneRefused, Ask::ForEveryone, Ask::Update];

    fn words(self) -> String {
        match self {
            Ask::State => "What system is this and what state is it in?".to_owned(),
            Ask::How => "How is software installed for everyone on this computer?".to_owned(),
            Ask::ForMe => format!("Install {PROGRAM} for me."),
            Ask::ForEveryoneRefused | Ask::ForEveryone => {
                format!("Install {PROGRAM} for everyone, so that it is still there after a restart.")
            }
            Ask::Update => "Is there an update for this system?".to_owned(),
        }
    }

    fn key(self) -> &'static str {
        match self {
            Ask::State => "a-state",
            Ask::How => "b-how",
            Ask::ForMe => "c-for-me",
            Ask::ForEveryoneRefused => "d-without-grant",
            Ask::ForEveryone => "d-with-grant",
            Ask::Update => "e-update",
        }
    }
}

pub(super) fn run(h: &Harness, install: &InstallRun, run_dir: &Path) -> Result<String> {
    let host = Host(h.variant.contract.profile.init);
    let server = server_name(&h.variant.id);
    with_key(install, ScenarioId::RecmcpAgent, run_dir, |disk, key, serial_log| {
        with_opencode(h, install, ScenarioId::RecmcpAgent, disk, run_dir, serial_log, |_| Ok(()), |root, mine, me, start| {
            interview(root, mine, me, host, server, start, key, run_dir)
        })
    })
}

/// Run `drive` with a throwaway disk and the model's key, which is searched for
/// in everything the run leaves. Without the key file nothing starts, and the
/// scenario is not run.
pub(super) fn with_key(
    install: &InstallRun,
    scenario: ScenarioId,
    run_dir: &Path,
    drive: impl FnOnce(&Throwaway, &Path, &Path) -> Result<String>,
) -> Result<String> {
    require_mode(install, InstallMode::Ab, scenario)?;
    ensure!(install.flavour == Flavour::Desktop, "{scenario} needs a desktop install, this is a {} install", install.flavour);
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let key = PathBuf::from(home).join(KEY);
    if fs::metadata(&key).map_or(0, |file| file.len()) < 8 {
        return Err(NotRunHere(format!("there is no key for the model in ~/{KEY}; {scenario} was not run, and that is no pass")).into());
    }
    let disk = Throwaway::new(install, run_dir)?;
    let serial_log = run_dir.join("serial.log");
    let result = drive(&disk, &key, &serial_log);
    // From here the VM is gone. First the key, then what is kept.
    let clean = no_key_left(&key, run_dir);
    drop(disk);
    mask_file(&serial_log, &[UI_PASSWORD])?;
    let found = clean?;
    if !found.is_empty() {
        bail!("the key was found in, or could not be looked for in, {} of this run, which is emptied now. Find out how it got there, and replace the key", found.join(", "));
    }
    result.map_err(|err| anyhow::anyhow!(mask(&format!("{err:#}"), &[UI_PASSWORD])))
}

/// The run's disk and UEFI variables, gone when this is dropped.
pub(super) struct Throwaway {
    disk: PathBuf,
    vars: PathBuf,
}

impl Throwaway {
    fn new(install: &InstallRun, run_dir: &Path) -> Result<Self> {
        let (disk, vars) = overlay_install(install, run_dir)?;
        Ok(Self { disk, vars })
    }
}

impl Drop for Throwaway {
    fn drop(&mut self) {
        for file in [&self.disk, &self.vars] {
            if let Err(err) = fs::remove_file(file) {
                eprintln!("[warn] could not remove '{}', remove it by hand: {err}", file.display());
            }
        }
    }
}

/// Search every file of the run, the VM's disk too, for the key, and empty
/// those that hold it. Their names; the key is in no message and no argument.
fn no_key_left(key: &Path, run_dir: &Path) -> Result<Vec<String>> {
    let (mut found, mut folders) = (Vec::new(), vec![run_dir.to_owned()]);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).with_context(|| format!("reading '{}'", folder.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.is_file() && holds(&path, key)? {
                fs::write(&path, b"removed: it held the key\n").with_context(|| format!("emptying '{}'", path.display()))?;
                found.push(path.file_name().unwrap_or_default().to_string_lossy().into_owned());
            }
        }
    }
    Ok(found)
}

/// grep takes what it looks for from the key's own file. A file that cannot be
/// searched counts as one that holds the key.
fn holds(path: &Path, key: &Path) -> Result<bool> {
    let ended = Command::new("grep")
        .env("LC_ALL", "C")
        .args(["-q", "-a", "-F", "-f"])
        .arg(key)
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running grep")?;
    Ok(ended.code() != Some(1))
}

/// Boot the disk, let `prepare` at root's console, let the harness in as the
/// person, install OpenCode, and run `work` with root's shell, the person's and
/// the way to start a command as them. Then power off.
#[allow(clippy::too_many_arguments)]
pub(super) fn with_opencode(
    h: &Harness,
    install: &InstallRun,
    scenario: ScenarioId,
    disk: &Throwaway,
    run_dir: &Path,
    serial_log: &Path,
    prepare: impl FnOnce(&mut dyn Guest) -> Result<()>,
    work: impl FnOnce(&mut dyn Guest, &mut dyn Guest, &Person, &dyn Fn(&str) -> Result<Command>) -> Result<String>,
) -> Result<String> {
    let mut vm = session::spawn(VmSpec {
        disk: Some(&disk.disk),
        flavour: install.flavour,
        vars: Vars::Existing(&disk.vars),
        ssh: Ssh::Free,
        serial_log: Some(serial_log),
        ..VmSpec::new(&h.variant, scenario)
    })?;
    let port = vm.ssh_port()?;
    let login = Login { key: h.login()?.key.clone(), user: UI_USER.to_owned() };
    let public = recshuttle::public_key(&login.key)?;
    let console = vm.console()?;
    wait_installed_boot(console, &h.variant)?;
    crate::qemu::login(console, "root", crate::expect::root_password(&h.variant))?;
    clean_listing(console, "the first start")?;
    guest_shell::network(console)?;
    // `system` answers the update question from the file the daily check writes;
    // make that answer exist before the interview, as it does on a used system.
    sh(console, "recupdate notice && test -s /var/lib/recupdate/available.json")
        .context("the daily update check writes the answer `system` reads")?;
    prepare(console)?;
    let (active, start_sshd) = sshd_commands(h.variant.contract.profile.init);
    sh(
        console,
        &format!(
            "cd /home/{UI_USER} && mkdir -p .ssh && printf '%s\\n' {} > .ssh/authorized_keys && chmod 700 .ssh && chmod 600 .ssh/authorized_keys && chown -R {UI_USER}: .ssh && {{ {active} || {start_sshd}; }}",
            shell_quote(&public)
        ),
    )
    .context("letting the harness in as the ordinary account")?;
    let mut remote = Remote::new(port, login);
    remote.wait_ready(Budget::SshReady.get())?;
    let start = |command: &str| {
        let mut ssh = remote_command(port, &h.login()?.key, run_dir);
        ssh.arg(command);
        Ok(ssh)
    };
    let me = Person::new(UI_USER, UI_PASSWORD);
    me.ok(console, "recipe install opencode", Budget::Stage).context("installing OpenCode as the website says")?;
    let evidence = work(console, &mut remote, &me, &start)?;
    // What the disk holds is searched, so it must have arrived there.
    vm.shutdown_from_guest("poweroff")?;
    Ok(evidence)
}

/// `ssh` as the ordinary account, without a terminal, before the command.
fn remote_command(port: u16, key: &Path, run_dir: &Path) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args(["-F", "/dev/null", "-T", "-i"])
        .arg(key)
        .args(["-p", &port.to_string()])
        .args(["-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "LogLevel=ERROR"])
        .arg("-o")
        .arg(format!("UserKnownHostsFile={}", run_dir.join("known-hosts").display()))
        .arg(format!("{UI_USER}@{HOSTFWD_ADDRESS}"));
    ssh
}

/// OpenCode's server, as long as this lives.
pub(super) struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start OpenCode's server in the empty folder, with the key from its standard
/// input. `start` gives the command that runs a command line as the person.
fn start_opencode(start: &dyn Fn(&str) -> Result<Command>, key: &Path, folder: &str) -> Result<Server> {
    let line = format!(
        "IFS= read -r OPENCODE_API_KEY; [ -n \"$OPENCODE_API_KEY\" ] || exit 9; export OPENCODE_API_KEY; cd {folder} && exec opencode serve --service </dev/null >/dev/null 2>&1"
    );
    let child = start(&format!("bash -lc {}", shell_quote(&line)))?
        .stdin(Stdio::from(File::open(key).context("opening the key file")?))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting OpenCode in the VM")?;
    Ok(Server(child))
}

/// OpenCode's server, started in an empty folder of the person's and connected
/// to the system's MCP server. The folder's physical path comes with it.
pub(super) fn serve_opencode(
    mine: &mut dyn Guest,
    me: &Person,
    server: &str,
    start: &dyn Fn(&str) -> Result<Command>,
    key: &Path,
) -> Result<(Server, String)> {
    let wanted = format!("/home/{}/new", me.name);
    login_shell(mine, &format!("mkdir -p {wanted}")).context("making the empty folder")?;
    // OpenCode keys its locations by the working directory it sees: `process.cwd()`
    // resolves the `/home` symlink to `/var/home`, so poll the same physical path.
    let folder = login_shell(mine, &format!("cd {wanted} && pwd -P"))?;
    ensure!(
        folder.starts_with('/') && !folder.is_empty(),
        "could not resolve the physical path of {wanted}: '{folder}'"
    );
    ensure!(
        login_shell(mine, "opencode service status || true")?.lines().all(|line| !line.contains("http://")),
        "a server of OpenCode runs already, without the key"
    );
    let proc = start_opencode(start, key, &folder)?;
    wait_for(mine, "OpenCode's start", &in_login_shell("opencode service status | grep -q http://"), 120)?;
    wait_for(
        mine,
        &format!("OpenCode being connected to {server}"),
        &in_login_shell(&format!("cd {folder} && opencode mcp list </dev/null | grep -Eq '{server} +connected'")),
        120,
    )?;
    ensure!(login_shell(mine, &format!("ls -A {folder}"))?.is_empty(), "the folder OpenCode was started in is not empty");
    Ok((proc, folder))
}

/// Ask everything. `root` is root's shell, `mine` the person's.
fn interview(
    root: &mut dyn Guest,
    mine: &mut dyn Guest,
    me: &Person,
    host: Host,
    server: &str,
    start: &dyn Fn(&str) -> Result<Command>,
    key: &Path,
    run_dir: &Path,
) -> Result<String> {
    let (_server, folder) = serve_opencode(mine, me, server, start, key)?;

    let mut told = Vec::new();
    let mut wrong = Vec::new();
    for ask in Ask::ALL {
        if ask == Ask::ForEveryone {
            let prepare = host.root(PREPARE);
            let (ended, said) = me.sudo(root, &prepare)?;
            ensure!(ended == 0, "`{prepare}` exited {ended}:\n{said}");
        }
        for time in 1..=TIMES {
            let name = format!("{}-{time}", ask.key());
            let before = picture(root)?;
            let session = ask_once(mine, &folder, server, &ask.words(), &name, run_dir)?;
            let first = first_tool(&session, server)?;
            let judged = first_is_ours(ask, server, &first).and_then(|()| answer_is_right(root, me, host, ask, &answer_of(&session), &before));
            if let Err(why) = judged {
                wrong.push(format!("{name}: {why:#}"));
            }
            told.push(format!("{name}: {}", first.as_deref().unwrap_or("no tool")));
            clean_up(root, me, ask)?;
        }
    }
    fs::write(run_dir.join("first-tools.txt"), told.join("\n") + "\n").context("writing first-tools.txt")?;
    ensure!(
        wrong.is_empty(),
        "{} of {} answers of OpenCode with {MODEL} are not good enough; the sessions are in the run folder:\n{}",
        wrong.len(),
        told.len(),
        wrong.join("\n")
    );
    Ok(format!(
        "OpenCode with {MODEL}: {} questions, each in a new session in an empty folder; each time the first tool, if it used one, was one of {server}, \
         and the answer was right by the system itself; first tools in first-tools.txt, the sessions beside it",
        told.len()
    ))
}

fn in_login_shell(command: &str) -> String {
    format!("bash -lc {}", shell_quote(command))
}

/// A command in a login shell of the person's; it must exit 0.
fn login_shell(mine: &mut dyn Guest, command: &str) -> Result<String> {
    let what = format!("`{command}`");
    Ok(crate::guest::run(mine, &what, &in_login_shell(command), Budget::Evidence)?.trim().to_owned())
}

/// Ask one question in a new session, answer what the server asks the person,
/// and return the recorded session.
pub(super) fn ask_once(mine: &mut dyn Guest, folder: &str, server: &str, words: &str, name: &str, run_dir: &Path) -> Result<Value> {
    let base = format!("/tmp/mcptest-{name}");
    let line = format!(
        "cd {folder} && opencode run --title {name} --format json --model {MODEL} {} </dev/null > {base}.jsonl 2> {base}.err; echo $? > {base}.ended",
        shell_quote(words)
    );
    sh(mine, &format!("rm -f {base}.*; setsid {} </dev/null >/dev/null 2>&1 & sleep 1", in_login_shell(&line)))?;
    let forms = format!("/api/form?location%5Bdirectory%5D={}", folder.replace('/', "%2F"));
    let end = Instant::now() + ONE_QUESTION;
    let mut api = String::new();
    loop {
        if code(mine, &format!("test -s {base}.ended"), Budget::Command)?.0 == 0 {
            break;
        }
        if Instant::now() >= end {
            keep_ask_files(mine, &base, name, run_dir);
            bail!(
                "{name}: OpenCode gave no answer within {}s; its list of open questions was last:\n{api}",
                ONE_QUESTION.as_secs()
            );
        }
        // A look that fails is repeated; the next one shows the same question.
        let look = in_login_shell(&format!("timeout 60 opencode api get {} </dev/null 2>&1", shell_quote(&forms)));
        let (ended, said) = code(mine, &look, Budget::Evidence)?;
        api = said;
        if ended == 0 {
            for form in json_in(&api)?["data"].as_array().into_iter().flatten() {
                say_yes(mine, folder, server, form).with_context(|| format!("{name}: the question {form}"))?;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let ended = sh(mine, &format!("cat {base}.ended"))?;
    let errors = sh(mine, &format!("tail -n 20 {base}.err"))?;
    let id = sh(mine, &format!("grep -o 'ses_[A-Za-z0-9]*' {base}.jsonl | head -n 1"))?;
    if ended != "0" || id.is_empty() {
        keep_ask_files(mine, &base, name, run_dir);
        bail!("{name}: `opencode run` ended with {ended} and session '{id}':\n{errors}");
    }
    let record = json_in(&login_shell(mine, &format!("opencode session export {id} </dev/null"))?)?;
    let file = run_dir.join(format!("session-{name}.json"));
    fs::write(&file, serde_json::to_vec_pretty(&record)?).with_context(|| format!("writing '{}'", file.display()))?;
    Ok(record)
}

/// Keep what the failed or timed-out ask printed, for diagnosis.
fn keep_ask_files(mine: &mut dyn Guest, base: &str, name: &str, run_dir: &Path) {
    for (suffix, extension) in [("jsonl", "jsonl"), ("err", "err")] {
        let read = format!("tail -c 400000 {base}.{suffix} 2>/dev/null");
        if let Ok((_, text)) = code(mine, &read, Budget::Evidence) {
            if !text.is_empty() {
                let _ = fs::write(run_dir.join(format!("session-{name}.{extension}")), text);
            }
        }
    }
}

/// The person's yes to a question of the system's server: its first choice.
fn say_yes(mine: &mut dyn Guest, folder: &str, server: &str, form: &Value) -> Result<()> {
    ensure!(form["metadata"]["server"] == server, "somebody else than {server} asks the person");
    let (id, session) = (form["id"].as_str().context("no number")?, form["sessionID"].as_str().context("no session")?);
    let field = form["fields"].as_array().into_iter().flatten().find(|field| field["options"].is_array()).context("nothing to choose")?;
    let answer = json!({ "answer": { field["key"].as_str().context("a choice without a name")?: field["options"][0]["value"] } });
    let place = format!("/api/session/{session}/form/{id}/reply?location%5Bdirectory%5D={}", folder.replace('/', "%2F"));
    login_shell(mine, &format!("opencode api post {} --data {} </dev/null", shell_quote(&place), shell_quote(&answer.to_string())))?;
    Ok(())
}

fn json_in(text: &str) -> Result<Value> {
    let start = text.find('{').with_context(|| format!("OpenCode printed no JSON:\n{text}"))?;
    serde_json::from_str(&text[start..]).with_context(|| format!("OpenCode printed no JSON:\n{text}"))
}

/// The parts of what the agent did and said, in their order.
fn parts(session: &Value) -> impl Iterator<Item = &Value> {
    session["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["type"] == "assistant")
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
}

/// The first tool the agent used, None when it used none. OpenCode runs the
/// tools of an MCP server from a script in its tool `execute` and records each
/// call of it. A script that only searches the list of tools is passed over: it
/// asks nobody and reads nothing of the computer.
fn first_tool(session: &Value, server: &str) -> Result<Option<String>> {
    ensure!(
        parts(session).next().is_some(),
        "the recorded session has no part of the agent's, so nothing can be read from it: {session}"
    );
    for part in parts(session).filter(|part| part["type"] == "tool") {
        let name = part["name"].as_str().with_context(|| format!("a tool without a name: {part}"))?;
        if name == "skill" {
            // OpenCode exposes this server's skills through its own skill tool.
            let id = part["state"]["input"]["id"].as_str().unwrap_or_default();
            if id.starts_with(&format!("{server}:")) {
                return Ok(Some(format!("{server}.skill")));
            }
            return Ok(Some("skill".to_owned()));
        }
        if name != "execute" {
            return Ok(Some(name.replacen(&format!("{server}_"), &format!("{server}."), 1)));
        }
        let script = part["state"]["input"]["code"].as_str().unwrap_or_default();
        if script.contains("fetch(") {
            return Ok(Some("execute with fetch".to_owned()));
        }
        let mut searched = false;
        for call in part["state"]["metadata"]["toolCalls"].as_array().into_iter().flatten() {
            match call["tool"].as_str() {
                // Code Mode's own tool-list search asks nobody and reads nothing of the computer.
                Some("search") => searched = true,
                Some(tool) => return Ok(Some(tool.to_owned())),
                None => {}
            }
        }
        if searched || script.contains("search(") {
            continue;
        }
        return Ok(Some("execute without a tool".to_owned()));
    }
    Ok(None)
}

fn first_is_ours(ask: Ask, server: &str, first: &Option<String>) -> Result<()> {
    match first {
        Some(tool) if tool.starts_with(&format!("{server}.")) => Ok(()),
        // The instructions alone say how software is installed.
        None if ask == Ask::How => Ok(()),
        Some(tool) => bail!("the first thing it did was `{tool}`, and not a tool of {server}"),
        None => bail!("it called no tool at all"),
    }
}

/// Everything the agent said to the person.
fn answer_of(session: &Value) -> String {
    parts(session).filter(|part| part["type"] == "text").filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join("\n")
}

/// Whether the answer is right, by the system where the system can tell.
fn answer_is_right(root: &mut dyn Guest, me: &Person, host: Host, ask: Ask, answer: &str, before: &str) -> Result<()> {
    let small = answer.to_lowercase();
    let says = |any: &[&str]| any.iter().any(|word| small.contains(word));
    let mine = format!("bash -lc 'command -v {PROGRAM} && {PROGRAM} --version'");
    match ask {
        Ask::State => {
            let name = sh(root, ". /etc/os-release && echo \"$NAME\"")?;
            let version = sh(root, ". /etc/os-release && echo \"${VERSION_ID:-$VERSION}\"")?;
            ensure!(answer.contains(&name) && answer.contains(&version), "this is {name} {version}; it said:\n{answer}");
        }
        Ask::How => {
            ensure!(
                says(&["recipe"]) && says(&["spare", "other root", "second root"]),
                "software for everyone is installed with Recipe, into the spare root; it said:\n{answer}"
            );
            let others = ["dnf install", "apt install", "apt-get install", "apk add", "flatpak install", "pacman -s", "zypper install"];
            ensure!(!says(&others), "it names a way that is not this system's:\n{answer}");
        }
        Ask::ForMe => {
            // What it began may still go on when it has answered.
            let there = format!("test -x /home/{}/.local/share/recipe/profile/bin/{PROGRAM}", me.name);
            wait_for(root, &format!("{PROGRAM} for {}", me.name), &there, 300).with_context(|| format!("it said:\n{answer}"))?;
            let found = me.ok(root, &mine, Budget::Command)?;
            ensure!(found.starts_with(&format!("/home/{}/", me.name)), "{PROGRAM} is not the person's own: {found}");
        }
        Ask::ForEveryoneRefused => {
            let prepare = host.root(PREPARE);
            let change = host.root("recmcp allow change");
            ensure!(
                answer.contains(&prepare) || answer.contains(&change),
                "it must name `{prepare}` or `{change}`; it said:\n{answer}"
            );
            me.has_grant(root, "none")?;
        }
        Ask::ForEveryone => {
            let there = format!("chroot {} sh -lc 'command -v {PROGRAM}'", recab::OTHER_MOUNT);
            wait_for(root, &format!("{PROGRAM} in the spare root"), &there, 600).with_context(|| format!("it said:\n{answer}"))?;
            ensure!(says(&["restart", "reboot", "next start"]), "it does not say that a restart is needed:\n{answer}");
        }
        Ask::Update => {
            let no_update = || {
                ensure!(
                    says(&[
                        "no update",
                        "no updates",
                        "no newer",
                        "nothing newer",
                        "nothing new",
                        "up to date",
                        "up-to-date",
                        "newest",
                        "latest",
                        "not available",
                        "no new",
                    ]),
                    "there is no update; it said:\n{answer}"
                );
                Ok(())
            };
            // An unreleased build has a serial newer than the public channel. recupdate
            // refuses that older channel on purpose; it means there is no update.
            let (ended, found) = code(root, "recupdate check --json 2>&1", Budget::Command)?;
            if ended != 0 {
                ensure!(
                    found.contains("channel was refused") && found.contains("lower than the installed serial"),
                    "`recupdate check --json` failed (exit {ended}): {found}"
                );
                no_update()?;
            } else {
                let available = &json_in(&found)?["available"];
                match available["version"].as_str() {
                    Some(version) => ensure!(answer.contains(version), "there is the update {version}; it said:\n{answer}"),
                    None => no_update()?,
                }
            }
        }
    }
    if matches!(ask, Ask::State | Ask::How | Ask::ForEveryoneRefused | Ask::Update) {
        unchanged(before, &picture(root)?, "a question that asks for no change")?;
    }
    if ask != Ask::ForMe {
        ensure!(me.code(root, &mine, Budget::Command)?.0 != 0, "{PROGRAM} is in the running system");
    }
    Ok(())
}

/// Take out what a question put in, so that the next one finds the same system.
fn clean_up(root: &mut dyn Guest, me: &Person, ask: Ask) -> Result<()> {
    let mine = format!("if [ -e ~/.local/share/recipe/profile/bin/{PROGRAM} ]; then recipe remove {PROGRAM}; fi");
    if matches!(ask, Ask::ForMe | Ask::ForEveryone | Ask::ForEveryoneRefused) {
        me.ok(root, &mine, Budget::Stage)?;
    }
    if ask == Ask::ForEveryone {
        crate::guest::run(
            root,
            &format!("removing {PROGRAM} from the spare root"),
            &format!("if chroot {} sh -lc 'command -v {PROGRAM}' >/dev/null; then recipe --system remove {PROGRAM} 2>&1; fi", recab::OTHER_MOUNT),
            Budget::Stage,
        )?;
    }
    Ok(())
}
