//! Which source files under `scenarios/` only one scenario runs, so a change to one of them
//! leaves the other scenarios' results standing.
//!
//! Worked out from the sources each time, never listed by hand. `scenarios/<name>.rs` is
//! private when nothing outside it can reach its code except the arms of `match scenario` in
//! `scenarios/mod.rs`; the scenarios those arms name own it. Whatever this cannot tell for
//! certain counts as shared, and a shared file is part of every scenario's fingerprint.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const SOURCES: &str = "testing/install-tests/src";

/// The private files of the checkout at `repo`, each with the `ScenarioId` variants that own it.
pub(crate) fn private_files(repo: &Path) -> Result<BTreeMap<PathBuf, BTreeSet<String>>> {
    let scenarios = repo.join(SOURCES).join("scenarios");
    let mut files = BTreeMap::new();
    let mut pending = vec![repo.join(SOURCES)];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("reading '{}'", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = fs::read_to_string(&path).with_context(|| format!("reading '{}'", path.display()))?;
                // Source this reader does not follow: nothing is private.
                let Some(tokens) = tokens(&text) else { return Ok(BTreeMap::new()) };
                files.insert(path, tokens);
            }
        }
    }
    let root = scenarios.join("mod.rs");
    // A module loaded from a path, pasted in, or exporting macros is reached without its name.
    let hidden = |tokens: &[String]| {
        tokens.iter().any(|t| matches!(t.as_str(), "macro_use" | "macro_export" | "cfg_attr"))
            || tokens.windows(2).any(|w| w[0] == "include" && w[1] == "!")
            || tokens.windows(3).any(|w| w[0] == "[" && w[1] == "path" && w[2] == "=")
    };
    let Some(dispatch) = files.get(&root) else { return Ok(BTreeMap::new()) };
    if files.values().any(|tokens| hidden(tokens)) {
        return Ok(BTreeMap::new());
    }
    let modules: BTreeMap<&str, &PathBuf> = files
        .keys()
        .filter(|path| path.parent() == Some(&scenarios) && **path != root)
        .filter_map(|path| Some((path.file_stem()?.to_str()?, path)))
        .collect();
    let arms = arms(dispatch);
    let mut private = BTreeMap::new();
    for (&name, &path) in &modules {
        let refers = |tokens: &[String]| references(tokens, name, &modules);
        let elsewhere = files
            .iter()
            .any(|(other, tokens)| other != path && *other != root && !refers(tokens).is_empty());
        if elsewhere || !declared_plainly(dispatch, name) || implements_foreign(&files[path]) {
            continue;
        }
        // Every mention in mod.rs must be inside an arm that names its scenarios.
        let mut owners = BTreeSet::new();
        let attributed = refers(dispatch).into_iter().all(|at| {
            arms.iter().find(|arm| arm.body.contains(&at)).is_some_and(|arm| {
                owners.extend(arm.scenarios.iter().cloned());
                true
            })
        });
        if attributed && !owners.is_empty() {
            private.insert(path.clone(), owners);
        }
    }
    Ok(private)
}

/// Where `tokens` refer to the scenario module `name`: `name::`, `…::name` (unless `…` is
/// another scenario module, whose item it then is), `use name`, and `name` in a `{…}` group of a
/// `use`.
fn references(tokens: &[String], name: &str, modules: &BTreeMap<&str, &PathBuf>) -> Vec<usize> {
    let is = |at: usize, text: &str| tokens.get(at).is_some_and(|t| t == text);
    // Whether what stands before the `::` that ends at `end` is a path to `name`'s parent.
    let parent = |end: usize| {
        !(end >= 2 && modules.contains_key(tokens[end - 2].as_str()) && tokens[end - 2] != name)
    };
    (0..tokens.len())
        .filter(|&at| tokens[at] == name)
        .filter(|&at| {
            if is(at + 1, "::") || (at >= 1 && is(at - 1, "use")) {
                return true;
            }
            if at >= 1 && is(at - 1, "::") {
                return parent(at);
            }
            // The group around it: back to its unmatched `{`, over nothing but a use tree.
            let mut depth = 0;
            for before in (0..at).rev() {
                match tokens[before].as_str() {
                    "}" => depth += 1,
                    "{" if depth > 0 => depth -= 1,
                    "{" if before >= 1 && is(before - 1, "::") => return parent(before),
                    "{" => return before >= 1 && is(before - 1, "use"),
                    "," | "::" | "*" => {}
                    word if word.starts_with(|c: char| c.is_alphanumeric() || c == '_') => {}
                    _ => return false,
                }
            }
            false
        })
        .collect()
}

/// Whether `mod.rs` declares the module once as `mod name;`, with no visibility or attribute.
fn declared_plainly(tokens: &[String], name: &str) -> bool {
    let at: Vec<usize> = tokens
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] == "mod" && w[1] == name)
        .map(|(at, _)| at)
        .collect();
    matches!(at[..], [at] if tokens.get(at + 2).is_some_and(|t| t == ";") && (at == 0 || tokens[at - 1] == ";"))
}

/// Whether the file has an `impl` for a type it does not define: that code is reached through
/// the type, without the module's name.
fn implements_foreign(tokens: &[String]) -> bool {
    let defined: BTreeSet<&str> = tokens
        .windows(2)
        .filter(|w| matches!(w[0].as_str(), "struct" | "enum" | "union"))
        .map(|w| w[1].as_str())
        .collect();
    (0..tokens.len()).filter(|&at| tokens[at] == "impl").any(|at| {
        // `impl` in a type (`-> impl Fn`) follows none of these.
        if at > 0 && !matches!(tokens[at - 1].as_str(), ";" | "}" | "{" | "]" | "unsafe") {
            return false;
        }
        let header: Vec<&str> = tokens[at + 1..].iter().map(String::as_str).take_while(|t| *t != "{").collect();
        // The type is after the last `for`, else after the generics.
        let mut kind = match header.iter().rposition(|t| *t == "for") {
            Some(at) => &header[at + 1..],
            None if header.first() == Some(&"<") => return true,
            None => &header[..],
        };
        while let ["&" | "mut", rest @ ..] = kind {
            kind = rest;
        }
        !matches!(kind, [name, rest @ ..] if defined.contains(name) && rest.first() != Some(&"::"))
    })
}

/// An arm of a `match scenario { … }`: the variants its pattern names, and where its body is.
struct Arm {
    scenarios: BTreeSet<String>,
    body: std::ops::Range<usize>,
}

/// The arms of every `match scenario { … }`; those whose pattern is not only `ScenarioId::X`
/// alternatives are left out.
fn arms(tokens: &[String]) -> Vec<Arm> {
    let mut arms = Vec::new();
    let starts = tokens
        .windows(3)
        .enumerate()
        .filter(|(_, w)| w[0] == "match" && w[1] == "scenario" && w[2] == "{")
        .map(|(at, _)| at + 3);
    for start in starts {
        let mut at = start;
        while at < tokens.len() && tokens[at] != "}" {
            let Some(arrow) = (at..tokens.len()).find(|&i| tokens[i] == "=>") else { break };
            let pattern = &tokens[at..arrow];
            let mut depth = 0;
            let block = tokens.get(arrow + 1).is_some_and(|t| t == "{");
            let mut end = arrow + 1;
            while end < tokens.len() {
                match tokens[end].as_str() {
                    "(" | "[" | "{" => depth += 1,
                    "}" if depth == 0 => break,
                    ")" | "]" | "}" => {
                        depth -= 1;
                        if depth == 0 && block {
                            end += 1;
                            break;
                        }
                    }
                    "," if depth == 0 => break,
                    _ => {}
                }
                end += 1;
            }
            let scenarios: BTreeSet<String> = pattern
                .split(|t| t == "|")
                .filter_map(|one| match one {
                    [id, colons, variant] if id == "ScenarioId" && colons == "::" => Some(variant.clone()),
                    _ => None,
                })
                .collect();
            if scenarios.len() == pattern.split(|t| t == "|").count() {
                arms.push(Arm { scenarios, body: arrow + 1..end });
            }
            at = if tokens.get(end).is_some_and(|t| t == ",") { end + 1 } else { end };
        }
    }
    arms
}

/// The identifiers and punctuation of Rust source, without comments, literals' contents and
/// lifetimes; `::` and `=>` are one token. `None` when the brackets do not match up, so a
/// misread is noticed.
fn tokens(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let get = |at: usize| chars.get(at).copied().unwrap_or('\0');
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut tokens: Vec<String> = Vec::new();
    let mut open = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c.is_whitespace() {
            at += 1;
        } else if c == '/' && get(at + 1) == '/' {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
        } else if c == '/' && get(at + 1) == '*' {
            let mut depth = 0;
            loop {
                match (get(at), get(at + 1)) {
                    ('/', '*') => (depth, at) = (depth + 1, at + 2),
                    ('*', '/') => (depth, at) = (depth - 1, at + 2),
                    _ if at >= chars.len() => return None,
                    _ => at += 1,
                }
                if depth == 0 {
                    break;
                }
            }
        } else if c == '"' {
            at += 1;
            while get(at) != '"' {
                if at >= chars.len() {
                    return None;
                }
                at += if chars[at] == '\\' { 2 } else { 1 };
            }
            at += 1;
            tokens.push("\"".into());
        } else if c == '\'' {
            if get(at + 1) == '\\' {
                at += 3;
                while get(at) != '\'' {
                    if at >= chars.len() {
                        return None;
                    }
                    at += 1;
                }
                at += 1;
            } else if get(at + 2) == '\'' {
                at += 3;
            } else {
                // A lifetime or a loop label.
                at += 1;
                while word(get(at)) {
                    at += 1;
                }
            }
        } else if word(c) {
            let start = at;
            while word(get(at)) {
                at += 1;
            }
            let name: String = chars[start..at].iter().collect();
            let hashes = (at..).take_while(|&i| get(i) == '#').count();
            if matches!(name.as_str(), "r" | "br" | "cr") && get(at + hashes) == '"' {
                at += hashes + 1;
                while get(at) != '"' || (1..=hashes).any(|i| get(at + i) != '#') {
                    if at >= chars.len() {
                        return None;
                    }
                    at += 1;
                }
                at += hashes + 1;
                tokens.push("\"".into());
            } else {
                tokens.push(name);
            }
        } else {
            let pair = matches!((c, get(at + 1)), (':', ':') | ('=', '>'));
            match c {
                '(' => open.push(')'),
                '[' => open.push(']'),
                '{' => open.push('}'),
                ')' | ']' | '}' if open.pop() != Some(c) => return None,
                _ => {}
            }
            let length = if pair { 2 } else { 1 };
            tokens.push(chars[at..at + length].iter().collect());
            at += length;
        }
    }
    open.is_empty().then_some(tokens)
}
