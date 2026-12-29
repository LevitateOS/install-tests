//! What the recmcp scenarios share: a small MCP client (version 2026-07-28)
//! that speaks over the command line an agent program has on record, the person
//! at the computer who answers its questions and types the commands it names,
//! and a picture of the system to lay beside an answer.
//!
//! The server runs in the guest as the person, started from root's serial
//! shell. Its standard input is a FIFO that a holder keeps open, its output a
//! file that is read in pieces: both live in a folder of their own under /run.
//! Nothing here calls recmcp in any other way, and everything here only needs a
//! [`Guest`].

use std::collections::{BTreeMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use distro_contract::profile::InitSystem;
use recqemu::{Guest, Outcome, shell_quote};
use serde_json::{Value, json};

use super::desktop_session::mask_file;
use crate::budget::Budget;
use crate::guest::{run, write_file};
use crate::story::mask;

/// The server's program.
const RECMCP: &str = "/usr/bin/recmcp";
/// The one version the client speaks.
const VERSION: &str = "2026-07-28";
/// The MCP server name `recmcp` registers for `variant_id`.
pub(super) fn server_name(variant_id: &str) -> &str {
    variant_id
}
/// How long one call may take. A change that takes longer is a run.
const CALL: Duration = Duration::from_secs(180);
/// Root's recipes' lock, held while Recipe changes the system.
pub(super) const RECIPE_LOCK: &str = "/var/lib/recipe/system-producer/change.lock";
/// recab's lock, held while something writes the other root.
pub(super) const RECAB_LOCK: &str = "/run/lock/recab.lock";
/// Where [`picture`] keeps its script.
const PICTURE: &str = "/run/mcp-picture.sh";

/// Run `command` in the guest: its exit code and what it printed.
pub(super) fn code(guest: &mut dyn Guest, command: &str, budget: Budget) -> Result<(i32, String)> {
    match guest.exec(command, budget.get())? {
        Outcome::Exited { code, output, stderr } => Ok((code, format!("{output}{stderr}"))),
        outcome => bail!("`{command}` was still running after {}s: {}", budget.get().as_secs(), outcome.output()),
    }
}

/// Run a short `command` that must exit 0, and what it printed, trimmed.
pub(super) fn sh(guest: &mut dyn Guest, command: &str) -> Result<String> {
    Ok(run(guest, &format!("`{command}`"), command, Budget::Command)?.trim().to_owned())
}

// ------------------------------------------------------------------ the system's words

/// What differs between the systems in what a person types and in what stands
/// under recmcp: systemd with sudo, or AcornOS's OpenRC with doas.
#[derive(Clone, Copy)]
pub(super) struct Host(pub InitSystem);

impl Host {
    pub fn openrc(self) -> bool {
        self.0 == InitSystem::Openrc
    }

    /// `command` as a person types it who has to be root for it.
    pub fn root(self, command: &str) -> String {
        format!("{} {command}", if self.openrc() { "doas" } else { "sudo" })
    }

    /// Root's helper, as the rule of a grant allows it.
    pub fn helper(self) -> String {
        self.root("-n /usr/bin/recmcp root-helper")
    }

    /// The command a refused `action` on a service names.
    pub fn service(self, action: &str, name: &str) -> String {
        if !self.openrc() {
            return self.root(&format!("systemctl {action} {name}"));
        }
        let name = name.strip_suffix(".service").unwrap_or(name);
        self.root(&match action {
            "enable" => format!("rc-update add {name} default"),
            "disable" => format!("rc-update del {name} default"),
            _ => format!("rc-service {name} {action}"),
        })
    }

    /// On AcornOS no text for a person names what it does not have.
    pub fn speaks(self, text: &str) -> Result<()> {
        ensure!(
            !self.openrc() || !(text.contains("sudo") || text.contains("systemctl")),
            "a text of AcornOS names sudo or systemctl: {text}"
        );
        Ok(())
    }
}

// ------------------------------------------------------------------ the person

/// An account of the system, and what its owner knows.
#[derive(Clone)]
pub(super) struct Person {
    pub name: String,
    pub password: String,
}

impl Person {
    pub fn new(name: &str, password: &str) -> Self {
        Self { name: name.to_owned(), password: password.to_owned() }
    }

    /// Make the account, in `wheel` when it may use sudo.
    pub fn add(&self, guest: &mut dyn Guest, admin: bool) -> Result<()> {
        sh(
            guest,
            &format!(
                "if command -v useradd >/dev/null 2>&1; then useradd -m -s /bin/bash {group} {name}; else adduser -D -s /bin/bash {name}{wheel}; fi && printf '%s\\n' {secret} | chpasswd 2>&1",
                group = if admin { "-G wheel" } else { "" },
                name = self.name,
                wheel = if admin { format!(" && addgroup {} wheel", self.name) } else { String::new() },
                secret = shell_quote(&format!("{}:{}", self.name, self.password))
            ),
        )
        .with_context(|| format!("making the account {}", self.name))?;
        Ok(())
    }

    /// `command` in a login shell of the person's, as root's shell starts it.
    /// Where the person is logged in, with the session's own two variables.
    fn line(&self, command: &str) -> String {
        let session = "r=/run/user/$(id -u); if [ -d $r ]; then export XDG_RUNTIME_DIR=$r DBUS_SESSION_BUS_ADDRESS=unix:path=$r/bus; fi";
        format!("su - {} -c {}", self.name, shell_quote(&format!("{session}; {command}")))
    }

    /// Run `command` as the person, with nothing on its standard input.
    pub fn code(&self, guest: &mut dyn Guest, command: &str, budget: Budget) -> Result<(i32, String)> {
        code(guest, &format!("{} </dev/null 2>&1", self.line(command)), budget)
    }

    /// Run `command` as the person; it must exit 0. What it printed, trimmed.
    pub fn ok(&self, guest: &mut dyn Guest, command: &str, budget: Budget) -> Result<String> {
        let (code, output) = self.code(guest, command, budget)?;
        ensure!(code == 0, "{} ran `{command}`; it exited {code}:\n{output}", self.name);
        Ok(output.trim().to_owned())
    }

    /// Type a `doas …` command and the password it asks for. doas reads it from
    /// a terminal only and drops what was typed before it asked.
    fn doas(&self, guest: &mut dyn Guest, command: &str) -> Result<(i32, String)> {
        self.typing(guest, &format!("{command} 2>&1"))
    }

    /// Type a command whose program asks for the password on its terminal, as
    /// `recagent run` does at each start. `su -c` leaves no controlling terminal,
    /// so `script` makes one inside it.
    pub fn at_terminal(&self, guest: &mut dyn Guest, command: &str) -> Result<(i32, String)> {
        self.typing(guest, &format!("script -qec {} /dev/null 2>&1", shell_quote(command)))
    }

    /// Run `command` as the person on a terminal, and type their password when it
    /// is asked for.
    fn typing(&self, guest: &mut dyn Guest, command: &str) -> Result<(i32, String)> {
        const DIR: &str = "/run/mcp-doas";
        let typed = shell_quote(&format!("{}; echo $? > {DIR}/rc", self.line(command)));
        let script = format!(
            "d={DIR}; rm -rf $d; mkdir -m 700 $d; : > $d/out\n\
             {{ i=0; while [ $i -lt 600 ] && [ ! -e $d/rc ] && ! grep -qi 'password:' $d/out; do sleep 0.1; i=$((i+1)); done\n\
             [ -e $d/rc ] || {{ sleep 0.5; printf '%s\\n' {password}; }}\n\
             i=0; while [ $i -lt 600 ] && [ ! -e $d/rc ]; do sleep 0.1; i=$((i+1)); done; }} | script -qc {typed} /dev/null > $d/out 2>&1\n\
             cat $d/out; r=$(cat $d/rc); rm -rf $d; exit ${{r:-1}}\n",
            password = shell_quote(&self.password)
        );
        write_file(guest, &script, "/run/mcp-doas.sh")?;
        let (status, said) = code(guest, "sh /run/mcp-doas.sh", Budget::Evidence)?;
        Ok((status, said.replace('\r', "")))
    }

    /// Type a `sudo …` or `doas …` command, word for word, and the password it
    /// asks for.
    pub fn sudo(&self, guest: &mut dyn Guest, command: &str) -> Result<(i32, String)> {
        if command.starts_with("doas ") {
            return self.doas(guest, command);
        }
        let rest = command.strip_prefix("sudo ").with_context(|| format!("`{command}` is no sudo command"))?;
        let line = self.line(&format!("sudo -k; sudo -S -p '' {rest} 2>&1"));
        code(guest, &format!("printf '%s\\n' {} | {line}", shell_quote(&self.password)), Budget::Evidence)
    }

    /// Type the one command an answer names, which must be `wanted`.
    pub fn types_what_it_names(&self, guest: &mut dyn Guest, answer: &str, wanted: &str) -> Result<()> {
        let named = named_command(answer)?;
        ensure!(named == wanted, "the answer names `{named}`, `{wanted}` was expected:\n{answer}");
        let (code, output) = self.sudo(guest, &named)?;
        ensure!(code == 0, "{} typed the command the answer names, `{named}`; it exited {code}:\n{output}", self.name);
        Ok(())
    }

    pub fn uid(&self, guest: &mut dyn Guest) -> Result<String> {
        sh(guest, &format!("id -u {}", self.name))
    }

    /// The level and the end of the grant on file, as root reads it.
    pub fn grant(&self, guest: &mut dyn Guest) -> Result<Option<(String, Option<u64>)>> {
        let file = format!("/var/lib/recmcp/grants/{}.json", self.uid(guest)?);
        let text = sh(guest, &format!("if [ -e {file} ]; then cat {file}; fi"))?;
        if text.is_empty() {
            return Ok(None);
        }
        let grant: Value = serde_json::from_str(&text).with_context(|| format!("{file} is not JSON: {text}"))?;
        let level = grant["level"].as_str().with_context(|| format!("{file} names no level: {text}"))?;
        Ok(Some((level.to_owned(), grant["until"].as_u64())))
    }

    /// The grant on file must be of `level`; `none` is no grant.
    pub fn has_grant(&self, guest: &mut dyn Guest, level: &str) -> Result<()> {
        let found = self.grant(guest)?.map_or_else(|| "none".to_owned(), |(level, _)| level);
        ensure!(found == level, "the grant on file of {} is `{found}`, `{level}` was expected", self.name);
        Ok(())
    }
}

/// The one `sudo …` or `doas …` command between backticks in an answer.
pub(super) fn named_command(answer: &str) -> Result<String> {
    let mut named: Vec<&str> =
        answer.split('`').skip(1).step_by(2).filter(|each| each.starts_with("sudo ") || each.starts_with("doas ")).collect();
    named.sort_unstable();
    named.dedup();
    match named[..] {
        [one] => {
            if one.starts_with("doas ") {
                Host(InitSystem::Openrc).speaks(answer)?;
            }
            Ok(one.to_owned())
        }
        _ => bail!("the answer must name exactly one command for the person, it names {}: {answer}", named.len()),
    }
}

// ------------------------------------------------------------------ the system

/// What a refused call must leave as it was: the start this is, the roots and
/// what starts next, what is installed in each root, the grants, the services
/// and the firewall the tests touch, and the settings. The state of a spare
/// root's checks is left out: they run beside this.
const PICTURE_SCRIPT: &str = r#"o=/run/recab/other
part() { echo "== $1"; shift; "$@" 2>&1; }
part boot cat /proc/sys/kernel/random/boot_id
echo "== recab"; recab --json status 2>&1 | grep -v '"other_healthy"'
part software sha256sum /usr/lib/recipe/system.json $o/usr/lib/recipe/system.json
part programs ls /usr/lib/recipe/profile/bin
part spare-programs ls $o/usr/lib/recipe/profile/bin
echo "== grants"; (cd /var/lib/recmcp/grants 2>/dev/null && sha256sum *) 2>&1; ls -l /etc/sudoers.d 2>&1
if [ -d /run/systemd/system ]; then
    for unit in sshd recfirewall chronyd NetworkManager reclogin recab-started systemd-journald mcptest-home mcptest-pulls mcptest-plain; do
        part $unit systemctl --no-pager show -p LoadState,ActiveState,MainPID,UnitFileState,InvocationID $unit.service
    done
    echo "== enabled"; systemctl list-unit-files --state=enabled --no-legend --no-pager
fi
if [ -d /run/openrc ]; then
    echo "== services"; ls /run/openrc/started /run/openrc/inactive /run/openrc/failed 2>&1
    for name in sshd recfirewall chronyd; do [ -f /run/$name.pid ] && part $name-pid cat /run/$name.pid; done
    echo "== enabled"; ls /etc/runlevels/* 2>&1
    echo "== doas"; ls -l /etc/doas.d 2>&1; sha256sum /etc/doas.conf /etc/doas.d/* /etc/init.d/* /etc/conf.d/* 2>&1
fi
if command -v recfirewall >/dev/null 2>&1; then
    part firewall cat /etc/recfirewall.toml
    part firewall-in-force nft list chain inet recfirewall input
fi
part settings sha256sum /etc/motd /etc/reclogin.conf /etc/sudoers /etc/shadow
echo "== end"
"#;

/// The picture of the system now.
pub(super) fn picture(guest: &mut dyn Guest) -> Result<String> {
    if code(guest, &format!("test -s {PICTURE}"), Budget::Command)?.0 != 0 {
        write_file(guest, PICTURE_SCRIPT, PICTURE)?;
    }
    let seen = run(guest, "taking a picture of the system", &format!("sh {PICTURE}"), Budget::Evidence)?;
    ensure!(
        seen.contains("== boot") && seen.contains("== settings") && seen.contains("== end"),
        "the picture of the system is not whole:\n{seen}"
    );
    Ok(seen)
}

/// The two pictures must be the same.
pub(super) fn unchanged(before: &str, after: &str, what: &str) -> Result<()> {
    if before == after {
        return Ok(());
    }
    let gone: Vec<&str> = before.lines().filter(|line| !after.lines().any(|each| each == *line)).collect();
    let new: Vec<&str> = after.lines().filter(|line| !before.lines().any(|each| each == *line)).collect();
    bail!("{what} changed the system.\nBefore:\n{}\nAfter:\n{}", gone.join("\n"), new.join("\n"))
}

/// Wait until `test` exits 0 in the guest.
pub(super) fn wait_for(guest: &mut dyn Guest, what: &str, test: &str, secs: u64) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(secs);
    let mut said = String::new();
    while Instant::now() < end {
        let (code, output) = code(guest, test, Budget::Evidence)?;
        if code == 0 {
            return Ok(());
        }
        said = output;
        std::thread::sleep(Duration::from_secs(1));
    }
    bail!("{what} did not happen within {secs}s. `{test}` last printed:\n{said}")
}

/// A command of root's that changes the system, stopped in the middle: it holds
/// `lock` until [`Writer::goes_on`].
pub(super) struct Writer {
    command: String,
    holder: String,
}

const WRITER_LOG: &str = "/run/mcp-writer.log";
const WRITER_END: &str = "/run/mcp-writer.ended";

impl Writer {
    /// Start `command` and stop the process that holds `lock` as soon as one does.
    /// /proc/locks is read, so that looking never takes the lock itself.
    pub fn start(guest: &mut dyn Guest, command: &str, lock: &str) -> Result<Self> {
        let script = format!(
            "rm -f {WRITER_END}\n\
             setsid sh -c {} >/dev/null 2>&1 </dev/null &\n\
             i=0\n\
             while [ $i -lt 3000 ]; do\n\
             \x20   n=$(stat -c %i {lock} 2>/dev/null)\n\
             \x20   [ -n \"$n\" ] && p=$(awk -v n=\":$n\" '$2 != \"->\" && substr($6, length($6) - length(n) + 1) == n {{ print $5; exit }}' /proc/locks) && [ -n \"$p\" ] && kill -STOP \"$p\" && {{ echo \"$p\"; exit 0; }}\n\
             \x20   [ -e {WRITER_END} ] && exit 3\n\
             \x20   sleep 0.1; i=$((i+1))\n\
             done\n\
             exit 4\n",
            shell_quote(&format!("{command} > {WRITER_LOG} 2>&1; echo $? > {WRITER_END}"))
        );
        write_file(guest, &script, "/run/mcp-writer.sh")?;
        let (status, output) = code(guest, "sh /run/mcp-writer.sh", Budget::Stage)?;
        if status != 0 {
            let log = code(guest, &format!("tail -n 20 {WRITER_LOG}"), Budget::Command)?.1;
            bail!("`{command}` was never seen holding {lock} (exit {status}), so a restart during it was not tested. It said:\n{log}");
        }
        Ok(Self { command: command.to_owned(), holder: output.trim().to_owned() })
    }

    /// It must still hold the lock; then it goes on, and must end well.
    pub fn goes_on(self, guest: &mut dyn Guest) -> Result<()> {
        let Self { command, holder } = self;
        let state = sh(guest, &format!("awk '/^State:/ {{ print $2 }}' /proc/{holder}/status"))?;
        ensure!(state == "T", "`{command}` did not stand still while the restart was asked for (state {state})");
        sh(guest, &format!("kill -CONT {holder}"))?;
        run(
            guest,
            &format!("waiting for `{command}`"),
            &format!("while [ ! -s {WRITER_END} ]; do sleep 0.5; done"),
            Budget::Stage,
        )?;
        let end = sh(guest, &format!("cat {WRITER_END}; tail -n 20 {WRITER_LOG}"))?;
        ensure!(end.lines().next() == Some("0"), "`{command}` did not end well after the refused restart:\n{end}");
        Ok(())
    }
}

// ------------------------------------------------------------------ the client

/// What came back for a call.
#[derive(Debug)]
pub(super) enum Answer {
    /// It was done, or begun: the structured answer.
    Done(Value),
    /// It was refused or went wrong: the words.
    Refused(String),
    /// The person must be asked first.
    Asked(Question),
}

#[derive(Debug)]
pub(super) struct Question {
    pub text: String,
    choices: Vec<String>,
    state: String,
}

/// One connection to the server.
pub(super) struct Mcp {
    /// The server's folder in the guest.
    dir: String,
    command: String,
    log: PathBuf,
    last_id: u64,
    /// Whether this host says that it knows tasks. Only [`Mcp::task`] does.
    knows_tasks: bool,
    /// How many bytes of the server's output were read, and the line that has
    /// not ended yet.
    read: usize,
    partial: Vec<u8>,
    answers: BTreeMap<u64, Value>,
    notes: VecDeque<Value>,
}

impl Mcp {
    /// Start `command` as `person`, in their home. What is said goes into
    /// `log` on the host.
    pub fn open(guest: &mut dyn Guest, person: &Person, command: &str, log: &Path) -> Result<Self> {
        let dir = sh(guest, "mktemp -d /run/mcp.XXXXXX")?;
        let server = person.line(&format!("cd && {{ {command}; }} < {dir}/in > {dir}/out 2> {dir}/err"));
        let script = format!(
            "cd {dir}\nmkfifo in && : > out && : > err && chown {name} . in out err || exit 1\n\
             setsid sh -c 'echo $$ > holder; exec sleep 100000 > in' >/dev/null 2>&1 </dev/null &\n\
             setsid sh -c {server} >/dev/null 2>&1 </dev/null &\n",
            name = person.name,
            server = shell_quote(&format!("{server}; echo $? > ended"))
        );
        write_file(guest, &script, &format!("{dir}/start"))?;
        sh(guest, &format!("sh {dir}/start"))?;
        let mut mcp = Self {
            dir,
            command: command.to_owned(),
            log: log.to_owned(),
            last_id: 0,
            knows_tasks: false,
            read: 0,
            partial: Vec::new(),
            answers: BTreeMap::new(),
            notes: VecDeque::new(),
        };
        mcp.note(&format!("== {} starts `{command}`", person.name))?;
        let found = mcp.request(guest, "server/discover", json!({}))?;
        ensure!(
            found["supportedVersions"].as_array().is_some_and(|all| all.iter().any(|each| each == VERSION)),
            "`{command}` does not speak MCP {VERSION}: {found}"
        );
        ensure!(found["capabilities"]["tools"].is_object(), "`{command}` has no tools: {found}");
        Ok(mcp)
    }

    fn note(&self, line: &str) -> Result<()> {
        let mut file = OpenOptions::new().create(true).append(true).open(&self.log)
            .with_context(|| format!("opening '{}'", self.log.display()))?;
        writeln!(file, "{line}").with_context(|| format!("writing '{}'", self.log.display()))
    }

    /// Send a request and return its number.
    pub fn send(&mut self, guest: &mut dyn Guest, method: &str, mut params: Value) -> Result<u64> {
        self.last_id += 1;
        let mut abilities = json!({ "elicitation": { "form": {} } });
        if self.knows_tasks {
            abilities["extensions"] = json!({ "io.modelcontextprotocol/tasks": {} });
        }
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": VERSION,
            "io.modelcontextprotocol/clientCapabilities": abilities,
        });
        let line = json!({ "jsonrpc": "2.0", "id": self.last_id, "method": method, "params": params }).to_string();
        self.note(&format!("-> {line}"))?;
        let dir = self.dir.clone();
        write_file(guest, &format!("{line}\n"), &format!("{dir}/request"))?;
        // Without a reader the FIFO would block for ever. The first request also
        // waits for the login that starts the server.
        let (status, _) = code(guest, &format!("timeout 90 sh -c 'cat {dir}/request > {dir}/in'"), Budget::Evidence)?;
        if status != 0 {
            bail!("`{}` took no request (exit {status}). {}", self.command, self.last_words(guest));
        }
        Ok(self.last_id)
    }

    fn last_words(&self, guest: &mut dyn Guest) -> String {
        let look = format!("cat {d}/ended {d}/err 2>/dev/null | tail -n 20", d = self.dir);
        code(guest, &look, Budget::Command).map_or_else(|err| format!("{err:#}"), |(_, said)| format!("It ended with and said:\n{said}"))
    }

    /// Read what the server wrote since, waiting for it at most until `end`.
    fn receive(&mut self, guest: &mut dyn Guest, end: Instant) -> Result<()> {
        let left = end.saturating_duration_since(Instant::now()).as_secs().clamp(1, 20);
        // The piece is cut first, so that its length and its bytes are of one
        // moment. Another program's line on the console can land in between:
        // then the length is wrong, and the same piece is read again.
        let look = format!(
            "cd {}; i=0; while [ $i -lt {} ]; do [ $(wc -c < out) -gt {} ] && break; [ -e ended ] && break; sleep 0.2; i=$((i+1)); done; e=no; [ -e ended ] && e=yes; tail -c +{} out | head -c 60000 > piece; echo \"=ended $e\"; echo \"=size $(wc -c < piece)\"; base64 -w 1000 piece | sed 's/^/=b /'",
            self.dir, left * 5, self.read, self.read + 1
        );
        let mut output = String::new();
        let mut read = None;
        for _ in 0..5 {
            output = code(guest, &look, Budget::Evidence)?.1;
            let lines = |start: &str| output.lines().filter_map(|line| line.trim().strip_prefix(start).map(str::to_owned)).collect::<Vec<_>>();
            let bytes = STANDARD.decode(lines("=b ").concat()).unwrap_or_default();
            if let ([size], [ended]) = (&lines("=size ")[..], &lines("=ended ")[..]) {
                if size.parse() == Ok(bytes.len()) {
                    read = Some((bytes, ended == "yes"));
                    break;
                }
            }
        }
        let (bytes, ended) = read.with_context(|| format!("the server's output came back broken five times:\n{output}"))?;
        if bytes.is_empty() && ended {
            bail!("`{}` ended by itself. {}", self.command, self.last_words(guest));
        }
        self.read += bytes.len();
        self.partial.extend(bytes);
        while let Some(at) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=at).collect();
            let line = String::from_utf8_lossy(&line).trim().to_owned();
            self.note(&format!("<- {line}"))?;
            let message: Value = serde_json::from_str(&line)
                .with_context(|| format!("`{}` wrote a line that is not JSON: {line}", self.command))?;
            match (message["id"].as_u64(), message["method"].is_null()) {
                (Some(id), true) => {
                    self.answers.insert(id, message);
                }
                (None, false) => self.notes.push_back(message),
                _ => bail!("`{}` wrote what is neither an answer nor a notification: {line}", self.command),
            }
        }
        Ok(())
    }

    /// The answer to request `id`; an error of the protocol is a failure.
    pub fn result(&mut self, guest: &mut dyn Guest, id: u64, within: Duration) -> Result<Value> {
        let end = Instant::now() + within;
        loop {
            if let Some(message) = self.answers.remove(&id) {
                ensure!(message["error"].is_null(), "request {id} was answered with an error: {}", message["error"]);
                return Ok(message["result"].clone());
            }
            ensure!(Instant::now() < end, "request {id} got no answer within {}s", within.as_secs());
            self.receive(guest, end)?;
        }
    }

    pub fn request(&mut self, guest: &mut dyn Guest, method: &str, params: Value) -> Result<Value> {
        let id = self.send(guest, method, params)?;
        self.result(guest, id, CALL)
    }

    /// The next notification of the stream that request `id` opened, or None
    /// when none came `within` that time.
    pub fn event(&mut self, guest: &mut dyn Guest, id: u64, within: Duration) -> Result<Option<Value>> {
        let end = Instant::now() + within;
        loop {
            let ours = |note: &Value| note["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == json!(id);
            if let Some(at) = self.notes.iter().position(ours) {
                return Ok(self.notes.remove(at));
            }
            if let Some(answer) = self.answers.get(&id) {
                bail!("the stream of request {id} ended: {answer}");
            }
            if Instant::now() >= end {
                return Ok(None);
            }
            self.receive(guest, end)?;
        }
    }

    /// Call several tools, in one go, and give the answers in their order.
    pub fn call_all(&mut self, guest: &mut dyn Guest, calls: &[(&str, Value)]) -> Result<Vec<Answer>> {
        let ids = calls
            .iter()
            .map(|(tool, arguments)| self.send(guest, "tools/call", json!({ "name": tool, "arguments": arguments })))
            .collect::<Result<Vec<_>>>()?;
        ids.into_iter().map(|id| read_answer(&self.result(guest, id, CALL)?)).collect()
    }

    /// The words of a call's answer, refused or not.
    pub fn words(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value) -> Result<String> {
        let result = self.request(guest, "tools/call", json!({ "name": tool, "arguments": arguments }))?;
        let words: Vec<&str> = result["content"].as_array().into_iter().flatten().filter_map(|each| each["text"].as_str()).collect();
        Ok(words.join("\n"))
    }

    /// A call that is done, after the person's yes where it asks for one.
    pub fn consented(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value) -> Result<Value> {
        let answer = match self.call(guest, tool, &arguments)? {
            Answer::Asked(asked) => self.choose(guest, tool, &arguments, &asked, true)?,
            other => other,
        };
        match answer {
            Answer::Done(answer) => Ok(answer),
            other => bail!("`{tool}` with {arguments} was not done: {other:?}"),
        }
    }

    pub fn call(&mut self, guest: &mut dyn Guest, tool: &str, arguments: &Value) -> Result<Answer> {
        read_answer(&self.request(guest, "tools/call", json!({ "name": tool, "arguments": arguments }))?)
            .with_context(|| format!("calling `{tool}` with {arguments}"))
    }

    /// Bring the person's choice back, with the same call.
    fn choose(&mut self, guest: &mut dyn Guest, tool: &str, arguments: &Value, asked: &Question, yes: bool) -> Result<Answer> {
        let choice = if yes { asked.choices.first() } else { asked.choices.last() };
        read_answer(&self.request(
            guest,
            "tools/call",
            json!({
                "name": tool,
                "arguments": arguments,
                "requestState": asked.state,
                "inputResponses": { "question": { "action": "accept", "content": { "choice": choice } } },
            }),
        )?)
        .with_context(|| format!("answering the question of `{tool}` with {arguments}"))
    }

    /// The question a call asks; it must hold `says`.
    fn asks(&mut self, guest: &mut dyn Guest, tool: &str, arguments: &Value, says: &str) -> Result<Question> {
        match self.call(guest, tool, arguments)? {
            Answer::Asked(asked) => {
                ensure!(asked.text.contains(says), "the question of `{tool}` does not say '{says}': {}", asked.text);
                Ok(asked)
            }
            other => bail!("`{tool}` with {arguments} must ask the person first; it answered {other:?}"),
        }
    }

    /// A call that asks, the question holding `says`; the person says yes, and
    /// it is done.
    pub fn yes(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value, says: &str) -> Result<Value> {
        let asked = self.asks(guest, tool, &arguments, says)?;
        match self.choose(guest, tool, &arguments, &asked, true)? {
            Answer::Done(answer) => Ok(answer),
            other => bail!("after the person's yes, `{tool}` with {arguments} answered {other:?}"),
        }
    }

    /// A call that asks; the person says no, and nothing changes.
    pub fn no(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value, says: &str) -> Result<()> {
        let before = picture(guest)?;
        let asked = self.asks(guest, tool, &arguments, says)?;
        // A no that comes faster than a person reads counts as not shown.
        std::thread::sleep(Duration::from_secs(2));
        if let Answer::Asked(_) = self.choose(guest, tool, &arguments, &asked, false)? {
            bail!("after the person's no, `{tool}` with {arguments} asked again");
        }
        unchanged(&before, &picture(guest)?, &format!("`{tool}` with {arguments}, which the person said no to,"))
    }

    /// A call that is done without a question.
    pub fn plain(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value) -> Result<Value> {
        match self.call(guest, tool, &arguments)? {
            Answer::Done(answer) => Ok(answer),
            other => bail!("`{tool}` with {arguments} must be done without a question; it answered {other:?}"),
        }
    }

    /// A call that is refused without a question, and leaves the system as it
    /// was. The words of the refusal.
    pub fn refused(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value) -> Result<String> {
        let before = picture(guest)?;
        let Answer::Refused(text) = self.call(guest, tool, &arguments)? else {
            bail!("`{tool}` with {arguments} was not refused");
        };
        unchanged(&before, &picture(guest)?, &format!("the refused `{tool}` with {arguments}"))?;
        Ok(text)
    }

    /// The same for a call whose last check comes after the person's yes.
    pub fn refused_after_yes(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value) -> Result<String> {
        let before = picture(guest)?;
        let text = match self.call(guest, tool, &arguments)? {
            Answer::Refused(text) => text,
            Answer::Asked(asked) => match self.choose(guest, tool, &arguments, &asked, true)? {
                Answer::Refused(text) => text,
                other => bail!("`{tool}` with {arguments} was not refused after the yes: {other:?}"),
            },
            Answer::Done(answer) => bail!("`{tool}` with {arguments} was not refused: {answer}"),
        };
        unchanged(&before, &picture(guest)?, &format!("the refused `{tool}` with {arguments}"))?;
        Ok(text)
    }

    /// Follow the run an answer names until it ends; it must end well.
    pub fn follow(&mut self, guest: &mut dyn Guest, begun: &Value) -> Result<Value> {
        let run = begun["run"].as_str().or_else(|| begun["runs"][0].as_str())
            .with_context(|| format!("the answer names no run: {begun}"))?
            .to_owned();
        let end = Instant::now() + Budget::Stage.get();
        while Instant::now() < end {
            let now = self.plain(guest, "run_status", json!({ "run": run, "wait_secs": 45 }))?;
            match now["state"].as_str() {
                Some("running") => {}
                Some("finished") => return Ok(now),
                _ => bail!("the run {run} did not end well: {now}"),
            }
        }
        bail!("the run {run} was still running after {}s", Budget::Stage.get().as_secs())
    }

    /// The same work for a host that knows tasks: a call without a question that
    /// goes on for longer than three seconds must come back as a task. A call
    /// that finishes within the quick look may come back as its ordinary
    /// answer naming the run; either way it is followed to its end, which must
    /// be good, and `run_status` must know it.
    pub fn task(&mut self, guest: &mut dyn Guest, tool: &str, arguments: Value) -> Result<()> {
        self.knows_tasks = true;
        let begun = self.request(guest, "tools/call", json!({ "name": tool, "arguments": arguments }))?;
        let done = if begun["resultType"] == "task" {
            self.task_ends_well(guest, &begun)
        } else {
            ensure!(
                begun["resultType"] == "complete",
                "it came back as neither a task nor a complete answer: {begun}"
            );
            ensure!(begun["isError"] == false, "the call failed: {begun}");
            let answer = begun["structuredContent"].clone();
            ensure!(answer.is_object(), "an answer without a structured part: {begun}");
            self.knows_tasks = false;
            self.follow(guest, &answer).map(|_| ())
        };
        done.with_context(|| format!("`{tool}` with {arguments}"))
    }

    fn task_ends_well(&mut self, guest: &mut dyn Guest, begun: &Value) -> Result<()> {
        ensure!(begun["resultType"] == "task", "it came back as no task: {begun}");
        let id = begun["taskId"].as_str().with_context(|| format!("a task without a number: {begun}"))?.to_owned();
        let end = Instant::now() + Budget::Stage.get();
        let ended = loop {
            let now = self.request(guest, "tasks/get", json!({ "taskId": id }))?;
            if now["status"] != "working" {
                break now;
            }
            ensure!(Instant::now() < end, "the task {id} was still working after {}s", Budget::Stage.get().as_secs());
            std::thread::sleep(Duration::from_secs(3));
        };
        ensure!(ended["status"] == "completed" && ended["result"]["isError"] == false, "the task {id} did not end well: {ended}");
        self.knows_tasks = false;
        self.follow(guest, &json!({ "run": id })).map(|_| ())
    }

    /// Hang up: the server must end by itself when nobody talks to it.
    pub fn close(self, guest: &mut dyn Guest) -> Result<()> {
        let dir = &self.dir;
        sh(guest, &format!("kill $(cat {dir}/holder)"))?;
        wait_for(guest, &format!("the end of `{}` after its input was closed", self.command), &format!("test -s {dir}/ended"), 30)?;
        Ok(())
    }
}

/// Read what a call brought.
fn read_answer(result: &Value) -> Result<Answer> {
    if result["resultType"] == "input_required" {
        let params = &result["inputRequests"]["question"]["params"];
        let choices: Vec<String> = params["requestedSchema"]["properties"]["choice"]["enum"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|each| each.as_str().map(str::to_owned))
            .collect();
        ensure!(choices.len() >= 2, "a question without a yes and a no: {result}");
        return Ok(Answer::Asked(Question {
            text: params["message"].as_str().context("a question without words")?.to_owned(),
            choices,
            state: result["requestState"].as_str().context("a question without a state")?.to_owned(),
        }));
    }
    if result["isError"] == true {
        let words: Vec<&str> = result["content"].as_array().into_iter().flatten().filter_map(|each| each["text"].as_str()).collect();
        return Ok(Answer::Refused(words.join("\n")));
    }
    ensure!(result["structuredContent"].is_object(), "an answer without a structured part: {result}");
    Ok(Answer::Done(result["structuredContent"].clone()))
}

// ------------------------------------------------------- what the cells ask of it

/// The passwords went over the serial console, whose log libvirt writes: mask
/// them in the log of every boot and in the error, however the run ended.
pub(super) fn masked(result: Result<String>, run_dir: &Path, boots: usize, secrets: &[&str]) -> Result<String> {
    for boot in 1..=boots {
        mask_file(&run_dir.join(format!("boot-{boot:02}.serial.log")), secrets)?;
    }
    result.map_err(|err| anyhow::anyhow!(mask(&format!("{err:#}"), secrets)))
}

/// The command line the image itself records for agent programs: Codex's file
/// for every account. For the cells without an agent program.
pub(super) fn shipped_command(guest: &mut dyn Guest) -> Result<String> {
    let file = "/etc/codex/config.toml";
    let command = sh(guest, &format!("sed -n 's/^command = \"\\(.*\\)\"$/\\1/p' {file}"))
        .with_context(|| format!("{file} does not record recmcp for agent programs"))?;
    ensure!(command == RECMCP, "{file} records `{command}`, {RECMCP} was expected");
    Ok(command)
}

/// The tool `system` tells the truth: the level, the name, version and kernel
/// of the system, and the roots as recab knows them. Its whole answer.
pub(super) fn system_is_true(guest: &mut dyn Guest, mcp: &mut Mcp, level: &str) -> Result<Value> {
    let said = mcp.plain(guest, "system", json!({}))?;
    ensure!(said["level"] == level, "`system` says the level is {}, it is {level}", said["level"]);
    let os = sh(guest, ". /etc/os-release && echo \"$NAME ${VERSION_ID:-$VERSION}\"")?;
    let kernel = sh(guest, "uname -r")?;
    let lines = said["message"].as_str().context("`system` answered without its words")?.to_owned();
    let version = os.rsplit(' ').next().unwrap_or_default();
    let name = os.split(' ').next().unwrap_or_default();
    for fact in [name, version, &kernel] {
        ensure!(!fact.is_empty() && lines.contains(fact), "`system` does not say '{fact}' ({os}, kernel {kernel}): {lines}");
    }
    let roots = &lines;
    // A look-level account cannot read the private ESP, so recab status may be
    // unreadable; `system` must say so truthfully rather than invent roots.
    if level == "look" {
        if let Some(why) = lines.lines().find_map(|line| line.strip_prefix("Roots: could not be read. ")) {
            let why = why.to_lowercase();
            ensure!(
                why.contains("permission") || why.contains("denied") || why.contains("may not"),
                "`system` could not read the roots for an unexpected reason: {why}"
            );
            return Ok(said);
        }
    }
    let (two, status) = code(guest, "recab --json status 2>/dev/null", Budget::Command)?;
    if two == 0 {
        let start = status.find('{').context("recab --json status printed no JSON")?;
        let status: Value = serde_json::from_str(&status[start..])?;
        let (booted, other) = (status["booted"].as_str().unwrap_or("?"), status["other"].as_str().unwrap_or("?"));
        ensure!(
            roots.contains(&format!("Running: root {booted}.")) && roots.contains(&format!("Spare: root {other}.")),
            "recab says root {booted} runs and {other} is the spare one; `system` says {roots}"
        );
    } else {
        ensure!(roots.contains("This computer has one root"), "this installation has one root; `system` says {roots}");
    }
    Ok(said)
}

/// The journal of recmcp for this start (0) or the one before (-1) has a line
/// with each of `wanted`. Without a journal, recmcp's own log has them, which
/// keeps every start.
pub(super) fn journal_has(guest: &mut dyn Guest, boot: i32, wanted: &[&str]) -> Result<()> {
    let command = format!(
        "if command -v journalctl >/dev/null 2>&1; then journalctl -b {boot} -t recmcp -o cat --no-pager; else cat /var/log/recmcp.log; fi"
    );
    let lines = run(guest, "reading recmcp's lines in the journal", &command, Budget::Evidence)?;
    for each in wanted {
        ensure!(lines.lines().any(|line| line.contains(each)), "`{command}` has no line with '{each}':\n{lines}");
    }
    Ok(())
}
