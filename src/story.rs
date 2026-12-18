//! The install screen's stories (`levitate.inspect.stories` in each app's `package.json`):
//! keys typed in turn and the text the screen must show after each step. `cargo xtask check
//! tui` replays the stand-in stories headlessly and only parses the real ones (`"real": true`);
//! the install scenario's `--driver ui` replays the real ones over `ssh -tt` on a live system,
//! one PTY session per app, with the `{placeholders}` filled in. Both judge a screen with
//! [`shows`]. Design: docs/production-readiness-designs/21-testing-and-ci.md, part 3a.

use crate::pty::{PtySession, Settled, parse_keys, plain_text};
use anyhow::{Context, Result, bail};
use distro_builder::tui_apps::Story;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The placeholders a real story may use in its arguments, keys and expected text, and
/// what the scenario fills in: the disk it installs to, the install mode, the user it
/// creates, that user's password, root's password, and the hostname.
pub const PLACEHOLDERS: &[(&str, &str)] = &[
    (
        "disk",
        "the disk the install scenario installs to (recpart list-disks)",
    ),
    ("mode", "the install mode, ab or mutable"),
    ("user", "the user the install creates, `scenario`"),
    (
        "password",
        "the user's throwaway test password, masked in every log",
    ),
    (
        "root_password",
        "root's password, the one every installed-system scenario logs in with",
    ),
    ("hostname", "the variant's default hostname"),
];

/// What a scenario log shows in place of a secret.
pub const MASK: &str = "***";

/// The install apps' notice for a key they refused because a command still runs. It stays on
/// the screen after that command ends; the apps clear it on the next key they accept.
const BUSY_NOTICE: &str = "wait for the running step to finish";

/// How long a refused Enter waits before it is typed again.
const RETRY_PAUSE: Duration = Duration::from_secs(2);

/// Whether the screen shows `expect`: a plain substring of the screen's text.
pub fn shows(plain: &str, expect: &str) -> bool {
    plain.contains(expect)
}

/// The `{name}` placeholders in `text`, in order.
pub fn placeholders_in(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else { break };
        let name = &after[..close];
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            found.push(name.to_owned());
        }
        rest = &after[close + 1..];
    }
    found
}

/// `text` with every placeholder replaced by its value; a placeholder without a value is
/// an error.
pub fn fill(text: &str, values: &BTreeMap<&str, String>) -> Result<String> {
    let mut out = text.to_owned();
    for name in placeholders_in(text) {
        let value = values
            .get(name.as_str())
            .with_context(|| format!("the story uses {{{name}}}, which this run does not fill"))?;
        out = out.replace(&format!("{{{name}}}"), value);
    }
    Ok(out)
}

/// A real story's check for `cargo xtask check tui`: it has steps, every placeholder it uses
/// is one the scenario knows, and its keys parse. It is never run against stand-ins.
pub fn check_real(story: &Story) -> Result<()> {
    if !story.real {
        bail!("'{}' is not a real story", story.name);
    }
    if story.steps.is_empty() {
        bail!("the real story '{}' has no steps", story.name);
    }
    let known: Vec<&str> = PLACEHOLDERS.iter().map(|(name, _)| *name).collect();
    let mut texts: Vec<&str> = story.args.iter().map(String::as_str).collect();
    texts.extend(story.env.values().map(String::as_str));
    for step in &story.steps {
        texts.push(&step.keys);
        texts.extend(step.expect.as_deref());
    }
    for text in texts {
        for name in placeholders_in(text) {
            if !known.contains(&name.as_str()) {
                bail!(
                    "the real story '{}' uses {{{name}}}; the install scenario fills only {}",
                    story.name,
                    known
                        .iter()
                        .map(|n| format!("{{{n}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
    }
    for (index, step) in story.steps.iter().enumerate() {
        parse_keys(&step.keys)
            .with_context(|| format!("the real story '{}', step {}", story.name, index + 1))?;
    }
    Ok(())
}

/// `text` with each secret replaced by [`MASK`], for every log a scenario writes.
pub fn mask(text: &str, secrets: &[&str]) -> String {
    secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .fold(text.to_owned(), |text, secret| text.replace(secret, MASK))
}

/// How long a replay waits.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// How long the screen must stay quiet after a key before the next one.
    pub key_quiet: Duration,
    /// How long one step may take to show its expected text.
    pub step: Duration,
    /// How long a step marked `"long": true` (an apply, a copy) may take.
    pub long: Duration,
}

impl Waits {
    /// Ordinary steps wait two minutes for their text; steps marked long wait `long`.
    pub fn with_long(long: Duration) -> Self {
        Self {
            key_quiet: Duration::from_millis(400),
            step: Duration::from_secs(120),
            long,
        }
    }
}

/// One step of a replay as it went: the keys typed (masked), and the screen after it.
pub struct Replayed {
    pub keys: String,
    pub expect: Option<String>,
    pub screen: String,
}

/// Replay `story` on `session`, which already runs the app: for each step, type its keys
/// (placeholders filled), then wait until the screen shows the step's expected text or the
/// step's wait ends. `after_step` runs after each step that passed (the scenario checks the
/// install state file there). Returns every step's screen; a step whose text never shows
/// fails with the screen it ended on.
pub fn replay(
    session: &mut PtySession,
    story: &Story,
    values: &BTreeMap<&str, String>,
    waits: Waits,
    mut after_step: impl FnMut(usize) -> Result<()>,
) -> Result<Vec<Replayed>> {
    // The user's password is masked everywhere. Root's password (the variant id, which every
    // scenario logs in with) is masked in the keys typed, where it is a secret; on the screen
    // the same word is the OS's name and stays readable.
    let secrets: Vec<&str> = values.get("password").map(String::as_str).into_iter().collect();
    let typed: Vec<&str> = ["password", "root_password"]
        .iter()
        .filter_map(|name| values.get(name).map(String::as_str))
        .collect();
    let mut replayed = Vec::new();
    let mut keys_typed: u64 = 0;
    // The first screen: the app has drawn once.
    session.settle(waits.key_quiet, waits.step, true)?;
    for (index, step) in story.steps.iter().enumerate() {
        let keys = fill(&step.keys, values)?;
        let parsed = parse_keys(&keys)?;
        let wait = if step.long { waits.long } else { waits.step };
        // The app says when it has handled every key so far and runs no command
        // (`LEVITATE_TUI_IDLE=1` in the install scenario's UI driver). A key goes in
        // only then, unless the story means to type while a command runs.
        for key in &parsed {
            match session.settle_idle(keys_typed, step.while_running.then_some(""), wait) {
                Ok(Settled::Quiet) => {}
                Ok(Settled::Exited(status)) => {
                    let screen = mask(&plain_text(session.screen()), &secrets);
                    bail!(
                        "step {} of '{}': the app exited ({status:?}) before its keys could be typed; screen:\n{screen}",
                        index + 1,
                        story.name
                    );
                }
                Err(err) => {
                    let screen = mask(&plain_text(session.screen()), &secrets);
                    bail!(
                        "step {} of '{}' (keys '{}'): the app did not become ready for the keys: {err:#}; screen:\n{screen}",
                        index + 1,
                        story.name,
                        mask(&step.keys, &typed)
                    );
                }
            }
            session.send_key(key)?;
            keys_typed += 1;
        }
        let expect = step
            .expect
            .as_deref()
            .map(|e| fill(e, values))
            .transpose()?;
        let deadline = Instant::now() + wait;
        // A lone Enter the app refused as busy is typed again, as a person would; never text
        // or a toggle. An accepted key clears the notice, so it is not repeated.
        let lone_enter = matches!(parsed.as_slice(), [key] if key == b"\r");
        let mut retry_at = Instant::now() + RETRY_PAUSE;
        loop {
            let plain = plain_text(session.screen());
            if expect.as_deref().is_none_or(|e| shows(&plain, e)) {
                break;
            }
            if let Some(failure) = step.fail_on.as_deref() {
                if shows(&plain, failure) {
                    let screen = mask(&plain, &secrets);
                    bail!(
                        "step {} of '{}' (keys '{}'): the app showed '{failure}' while waiting for '{}'; screen:\n{screen}",
                        index + 1,
                        story.name,
                        mask(&step.keys, &typed),
                        mask(expect.as_deref().unwrap_or(""), &secrets),
                    );
                }
            }
            if lone_enter && shows(&plain, BUSY_NOTICE) && Instant::now() >= retry_at {
                session.send_key(b"\r")?;
                keys_typed += 1;
                retry_at = Instant::now() + RETRY_PAUSE;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let ended = left.is_zero()
                || matches!(
                    session.settle(waits.key_quiet, left, false)?,
                    Settled::Exited(_)
                ) && !expect
                    .as_deref()
                    .is_none_or(|e| shows(&plain_text(session.screen()), e));
            if ended {
                let screen = mask(&plain_text(session.screen()), &secrets);
                bail!(
                    "step {} of '{}' (keys '{}'): '{}' did not show within {}s; screen:\n{screen}",
                    index + 1,
                    story.name,
                    mask(&step.keys, &typed),
                    mask(expect.as_deref().unwrap_or(""), &secrets),
                    wait.as_secs()
                );
            }
        }
        replayed.push(Replayed {
            keys: mask(&keys, &typed),
            expect: expect.map(|e| mask(&e, &secrets)),
            screen: mask(&plain_text(session.screen()), &secrets),
        });
        after_step(index)?;
    }
    Ok(replayed)
}

/// A transcript of a replay, masked, for the run folder.
pub fn transcript(app: &str, replayed: &[Replayed]) -> String {
    let mut out = format!("# {app}\n");
    for (index, step) in replayed.iter().enumerate() {
        out.push_str(&format!(
            "\n## step {}: keys '{}', expect '{}'\n{}\n",
            index + 1,
            step.keys,
            step.expect.as_deref().unwrap_or(""),
            step.screen
        ));
    }
    out
}
