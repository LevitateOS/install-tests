//! Signed updates of the system's programs, which Recipe fetches, checks and installs
//! (docs/own-programs-as-packages.md, sections 5 to 7). Each case has a small root of its own that
//! Recipe reads and writes with `--root`; no command touches this computer's system.

use super::*;
use levitate_recipe::system;
use std::os::unix::fs::PermissionsExt;

/// The release of a [`Root`], and the newest one when a list says nothing else.
const SERIAL: u64 = 5;
/// The programs of a [`Root`], all part of its system.
const PROGRAMS: [(&str, &str); 3] = [("recab", "0.9.0"), ("recmcp", "1.0.0"), ("recipe", "0.6.0")];

/// What 1.3's installer puts on an A/B system for the Recab app.
const MENU_ENTRY: &str = "usr/share/applications/org.levitateos.recab.desktop";
const ICON: &str = "usr/share/icons/hicolor/scalable/apps/org.levitateos.recab.svg";

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A program that answers with its version and ends with `status`.
fn program(name: &str, version: &str, status: i32) -> String {
    format!("#!/bin/sh\necho '{name} {version}'\nexit {status}\n")
}

/// The recipe that writes `program` as `usr/bin/NAME`. A published one downloads it; what is
/// tried here is the same without.
fn recipe_of(name: &str, version: &str, program: &str) -> String {
    format!(
        r#"const RECIPE_API = 1;
const NEEDS = #{{ outputs: #{{ system: "directory" }} }};
const ABOUT = #{{ kind: "system", part_of_system: true, category: "utilities", details: "A scenario's program." }};
const PACKAGE = #{{ name: "{name}", version: "{version}", description: "A scenario's program" }};
fn build(src, out) {{
    mkdir(out + "/usr/bin");
    write_file(out + "/usr/bin/{name}", `{program}`);
    chmod(out + "/usr/bin/{name}", 0o755);
}}
"#
    )
}

/// The recipe of a Recipe that does what the one at `recipe` does.
fn new_recipe(recipe: &Path, version: &str) -> String {
    recipe_of("recipe", version, &format!("#!/bin/sh\nexec '{}' \"$@\"\n", recipe.display()))
}

/// A signed list as the publisher writes it, with its recipes.
#[derive(Clone)]
struct List {
    value: Value,
    recipes: Vec<(String, Vec<u8>)>,
}

impl List {
    fn new(os: &str, number: u64) -> Self {
        List {
            value: json!({
                "schema_version": 1,
                "kind": "programs",
                "os": os,
                "number": number,
                "serial": SERIAL,
                "issued": rfc3339(now() - DAY),
                "expires": rfc3339(now() + 44 * DAY),
                "source": {"name": "system", "title": "System", "about": "Programs", "address": "https://example.org", "keeper": "us"},
                "commit": "0".repeat(40),
                "recipes": [],
            }),
            recipes: Vec::new(),
        }
    }

    fn with(mut self, name: &str, version: &str, recipe: String) -> Self {
        let bytes = recipe.into_bytes();
        self.value["recipes"].as_array_mut().expect("a list").push(json!({
            "name": name,
            "version": version,
            "description": "A scenario's program",
            "deps": [],
            "files": [{"path": format!("{name}.rhai"), "sha256": digest(&bytes), "bytes": bytes.len()}],
            "date": "2026-12-29",
            "notes": "",
            "min_serial": 1,
        }));
        self.recipes.push((format!("{name}.rhai"), bytes));
        self
    }

    fn set(mut self, field: &str, value: Value) -> Self {
        self.value[field] = value;
        self
    }

    fn serve(&self, w: &World, signer: &Key) {
        for (name, bytes) in &self.recipes {
            w.server.put(&format!("programs/{name}"), bytes.clone());
        }
        let bytes = serde_json::to_vec_pretty(&self.value).unwrap_or_default();
        w.server.put("programs/index.json.sig", sig(&[signer], &bytes));
        w.server.put("programs/index.json", bytes);
    }
}

/// A program of `folder`, a script.
fn script(folder: &Path, name: &str, text: &str) -> Result<PathBuf> {
    fs::create_dir_all(folder)?;
    let file = folder.join(name);
    fs::write(&file, format!("#!/bin/sh\n{text}\n"))?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
    Ok(file)
}

/// A small root with a base, its list of own programs, and folders for what Recipe keeps.
struct Root {
    m: Machine,
    dir: PathBuf,
}

/// Lay out a base in `dir`: `programs` with their recipes, the keys and the list.
fn base(w: &World, dir: &Path, programs: &[(&str, &str)], keys: &[&Key]) -> Result<()> {
    let put = |path: &str, bytes: &[u8], mode: u32| -> Result<()> {
        let file = dir.join(path);
        fs::create_dir_all(file.parent().context("no folder")?)?;
        fs::write(&file, bytes)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
        Ok(())
    };
    put("usr/lib/os-release", format!("NAME=Scenario\nID={}\n", w.os).as_bytes(), 0o644)?;
    let mut list = Vec::new();
    for (name, version) in programs {
        let text = program(name, version, 0);
        put(&format!("usr/bin/{name}"), text.as_bytes(), 0o755)?;
        let recipe = format!("usr/lib/recipe/system-recipes/{name}.rhai");
        put(&recipe, recipe_of(name, version, &text).as_bytes(), 0o644)?;
        let declared = levitate_recipe::needs::declaration(&dir.join(&recipe), None)?;
        list.push(json!({"name": name, "version": version, "recipe_digest": declared.producer_digest()?,
            "files": [format!("usr/bin/{name}")]}));
    }
    put(
        "usr/lib/recipe/own-programs.json",
        &serde_json::to_vec(&json!({"schema_version": 1, "programs": list}))?,
        0o644,
    )?;
    for key in keys {
        write_pub(&dir.join("usr/share/levitate/release-keys"), key)?;
    }
    Ok(())
}

impl Root {
    fn new(w: &World, recipe: &Path) -> Result<Self> {
        Self::of(w, recipe, SERIAL)
    }

    /// The same as a system of release `serial`.
    fn of(w: &World, recipe: &Path, serial: u64) -> Result<Self> {
        Self::laid(w, recipe, serial, |_| Ok(()))
    }

    /// A system of release 1.3: its programs are files of the base, with no list and no recipes of
    /// them, and the Recab app has a menu entry that no package owns. recupdate kept signed updates
    /// of three programs of it, and they are installed: recab, the Recab app and Firefox.
    fn of_1_3(w: &World, recipe: &Path) -> Result<Self> {
        let root = Self::laid(w, recipe, SERIAL, |dir| {
            fs::remove_file(dir.join("usr/lib/recipe/own-programs.json"))?;
            for (name, _) in PROGRAMS {
                fs::remove_file(dir.join(format!("usr/lib/recipe/system-recipes/{name}.rhai")))?;
            }
            script(&dir.join("usr/bin"), "recab-gui", "echo 'recab-gui 0.9.0'")?;
            Ok(())
        })?;
        let mut receipt = system::read_receipt(&root.dir)?;
        for name in ["recab", "recab-gui", "firefox"] {
            let text = program(name, "0.9.5", 0);
            let folder = format!("var/lib/recupdate/app-updates/{SERIAL}");
            let kept = root.dir.join(&folder).join(format!("{name}.rhai"));
            fs::create_dir_all(root.dir.join(&folder))?;
            fs::write(&kept, recipe_of(name, "0.9.5", &text))?;
            let mut files = vec![(format!("usr/bin/{name}"), text, 0o755)];
            if name == "recab-gui" {
                files.push((MENU_ENTRY.to_owned(), "[Desktop Entry]\n".to_owned(), 0o644));
                files.push((ICON.to_owned(), "<svg/>\n".to_owned(), 0o644));
            }
            let base = receipt.packages.get_mut(system::BASE_PACKAGE).context("no base")?;
            let mut package = base.clone();
            package.name = name.to_owned();
            package.version = "0.9.5".to_owned();
            package.recipe = Path::new("/").join(&folder).join(format!("{name}.rhai"));
            package.recipe_digest = levitate_recipe::needs::declaration(&kept, None)?.producer_digest()?;
            package.files.clear();
            for (path, text, mode) in files {
                let file = root.dir.join(&path);
                fs::create_dir_all(file.parent().context("no folder")?)?;
                fs::write(&file, &text)?;
                fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
                let mut entry = base.files.get("usr/bin/recmcp").context("no recmcp")?.clone();
                entry.mode = mode;
                entry.sha256 = Some(digest(text.as_bytes()));
                base.files.remove(&path);
                package.files.insert(path, entry);
            }
            receipt.packages.insert(name.to_owned(), package);
        }
        fs::write(root.dir.join(system::RECEIPT), serde_json::to_vec(&receipt)?)?;
        Ok(root)
    }

    /// A system of release `serial` whose base `change` changed before it was recorded.
    fn laid(w: &World, recipe: &Path, serial: u64, change: impl Fn(&Path) -> Result<()>) -> Result<Self> {
        w.serve_list(1, &[], &w.root);
        let mut m = w.machine(recipe)?;
        let dir = m.dir.join("root");
        base(w, &dir, &PROGRAMS, &[&w.old, &w.new, &w.root])?;
        change(&dir)?;
        // The root's own keys and record count.
        m.env.retain(|(name, _)| !["RECUPDATE_KEYS_DIR", "RECUPDATE_RELEASE_FILE"].contains(&name.as_str()));
        fs::write(m.dir.join("cmdline"), "")?;
        for (name, value) in [
            ("RECIPE_PROGRAMS_URL", w.server.url("programs/index.json")),
            ("RECIPE_KERNEL_CMDLINE", m.dir.join("cmdline").display().to_string()),
            ("HOME", m.dir.display().to_string()),
            ("XDG_DATA_HOME", m.dir.join("data").display().to_string()),
            ("XDG_STATE_HOME", m.dir.join("user-state").display().to_string()),
        ] {
            m.set(name, &value);
        }
        let release = m.dir.join("installed.json");
        fs::write(&release, manifest(&w.server, &w.os, serial, None, &[]))?;
        let root = Self { m, dir };
        ok(&root.recipe(&["record-base", "--release", &release.display().to_string()])?, "record-base")?;
        Ok(root)
    }

    fn recipe_with(&self, args: &[&str], extra: &[(&str, &str)]) -> Result<Output> {
        let dir = self.dir.display().to_string();
        let mut all = vec!["--system", "--root", &dir, "--no-effects"];
        all.extend(args);
        self.m.run(&all, extra)
    }

    fn recipe(&self, args: &[&str]) -> Result<Output> {
        self.recipe_with(args, &[])
    }

    fn refresh(&self) -> Result<Value> {
        let out = self.recipe(&["refresh", "system"])?;
        ok(&out, "refresh system")?;
        serde_json::from_slice(&out.stdout).context("refresh system printed no JSON")
    }

    fn update(&self, name: &str) -> Result<()> {
        ok(&self.recipe(&["update", name])?, &format!("update {name}"))
    }

    fn version(&self, name: &str) -> Result<String> {
        let out = self.recipe(&["installed", "--json"])?;
        ok(&out, "installed")?;
        let value: Value = serde_json::from_slice(&out.stdout)?;
        let named = value["packages"].as_array().into_iter().flatten().find(|p| p["name"] == name);
        Ok(named.and_then(|p| p["version"].as_str()).unwrap_or("none").to_owned())
    }

    /// Both what Recipe says of `name` and what the file answers.
    fn has(&self, name: &str, version: &str) -> Result<()> {
        let said = self.version(name)?;
        let out = Command::new(self.dir.join("usr/bin").join(name)).output()?;
        let file = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        ensure!(
            said == version && file == format!("{name} {version}"),
            "{name} is {said} and its file says {file}, not {version}"
        );
        Ok(())
    }

    fn signed(&self) -> PathBuf {
        self.dir.join("var/lib/recipe/signed")
    }

    /// The numbers of the lists kept.
    fn kept(&self) -> Vec<u64> {
        let mut kept: Vec<u64> = fs::read_dir(self.signed())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|item| item.file_name().to_str()?.parse().ok())
            .collect();
        kept.sort_unstable();
        kept
    }

    /// Every file of the root and its SHA-256, without `/var`.
    fn files(&self) -> Result<Vec<(PathBuf, String)>> {
        let mut found = Vec::new();
        let mut folders = vec![self.dir.clone()];
        while let Some(folder) = folders.pop() {
            for item in fs::read_dir(&folder)? {
                let path = item?.path();
                if path.is_dir() {
                    if path != self.dir.join("var") {
                        folders.push(path);
                    }
                } else {
                    let sum = digest(&fs::read(&path)?);
                    found.push((path, sum));
                }
            }
        }
        found.sort();
        Ok(found)
    }

    /// Apply release `serial` with `programs` and `keys`, made in a folder of this machine.
    fn apply(&self, w: &World, serial: u64, programs: &[(&str, &str)], keys: &[&Key]) -> Result<Output> {
        self.apply_with(w, serial, programs, keys, |_| Ok(()))
    }

    /// [`Root::apply`], where `change` changed the new base.
    fn apply_with(
        &self,
        w: &World,
        serial: u64,
        programs: &[(&str, &str)],
        keys: &[&Key],
        change: impl Fn(&Path) -> Result<()>,
    ) -> Result<Output> {
        let folder = self.m.dir.join(format!("release-{serial}"));
        let tree = folder.join("tree");
        base(w, &tree, programs, keys)?;
        change(&tree)?;
        let pack = |name: &str, from: &Path| -> Result<Value> {
            let file = folder.join(name);
            let status = Command::new("tar")
                .args(["--zstd", "--owner=0", "--group=0", "--sort=name", "-cf"])
                .arg(&file)
                .arg("-C")
                .arg(from)
                .arg(".")
                .status()?;
            ensure!(status.success(), "tar failed");
            let bytes = fs::read(&file)?;
            Ok(json!({"url": "https://example.org/", "sha256": digest(&bytes), "size": bytes.len(), "revision": "0".repeat(40)}))
        };
        let base = pack("base.tar.zst", &tree)?;
        let recipes = pack("recipes.tar.zst", &tree.join("usr/lib/recipe/system-recipes"))?;
        let mut m: Value = serde_json::from_slice(&manifest(&w.server, &w.os, serial, None, &[]))?;
        m["base"] = base;
        m["recipes"] = recipes;
        fs::write(folder.join("release.json"), serde_json::to_vec(&m)?)?;
        self.recipe(&["apply-release", &folder.display().to_string()])
    }
}

/// Make an A/B system of both: `booted` runs, and changes go into `other`.
fn pair(booted: &mut Root, other: &Root) -> Result<()> {
    fs::create_dir_all(booted.dir.join("run/recab"))?;
    fs::create_dir_all(booted.dir.join("run/lock"))?;
    fs::write(booted.dir.join("run/recab/settings"), "shared\n")?;
    fs::write(booted.m.dir.join("cmdline"), "recab.immutable\n")?;
    let status = json!({"booted": "A", "other": "B", "other_mount": other.dir});
    let recab = script(
        &booted.m.dir.join("bin"),
        "recab",
        &format!("[ \"$1\" != status ] || echo '{status}'"),
    )?;
    booted.m.set("RECIPE_BOOTED_ROOT", &booted.dir.display().to_string());
    booted.m.set("RECIPE_RECAB_BIN", &recab.display().to_string());
    Ok(())
}

fn unreached(out: &Output, what: &str) -> Result<()> {
    ensure!(out.status.code() == Some(75), "{what} ended with {}, not 75: {}", out.status, stderr(out).trim());
    Ok(())
}

pub fn cases<'a>(w: &'a World, recipe: &'a Path, recupdate: &'a Path) -> Vec<Case<'a>> {
    let update = move |number: u64, version: &str| -> List {
        let text = recipe_of("recab", version, &program("recab", version, 0));
        List::new(&w.os, number).with("recab", version, text)
    };
    vec![
        (
            "a signed update: looked for, shown, installed; the list stays as its proof",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                update(1, "1.0.0").serve(w, &w.old);
                let said = root.refresh()?;
                ensure!(
                    said["updates"][0]["name"] == "recab" && said["updates"][0]["to"] == "1.0.0" && said["new"] == true,
                    "refresh says {said}"
                );
                let out = root.recipe(&["updates", "--json"])?;
                let said: Value = serde_json::from_slice(&out.stdout)?;
                ensure!(said["updates"][0]["to"] == "1.0.0", "updates says {said}");
                root.has("recab", "0.9.0")?;
                root.update("recab")?;
                root.has("recab", "1.0.0")?;
                // `update` looks by itself, and a list in use is kept beside the newest.
                let text = recipe_of("recmcp", "1.1.0", &program("recmcp", "1.1.0", 0));
                update(2, "1.0.0").with("recmcp", "1.1.0", text).serve(w, &w.old);
                root.update("recmcp")?;
                root.has("recmcp", "1.1.0")?;
                ensure!(root.kept() == [1, 2], "kept: {:?}", root.kept());
                update(3, "1.2.0").serve(w, &w.old);
                root.update("recab")?;
                root.has("recab", "1.2.0")?;
                ensure!(root.refresh()?["updates"] == json!([]), "something still waits");
                ensure!(root.kept() == [2, 3], "kept after the third: {:?}", root.kept());
                Ok(())
            }),
        ),
        (
            "no list yet, or a root without a channel: no updates, no error",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                w.server.remove("programs/index.json");
                let said = root.refresh()?;
                ensure!(said["channel"] == true && said["number"].is_null() && said["updates"] == json!([]), "no list: {said}");
                fs::remove_dir_all(root.dir.join("usr/share/levitate/release-keys"))?;
                update(1, "1.0.0").serve(w, &w.old);
                let said = root.refresh()?;
                ensure!(said["channel"] == false && root.kept().is_empty(), "no channel: {said}");
                Ok(())
            }),
        ),
        (
            "withdrawn key: refused, also for an update that was kept before; --trust-revoked-key takes it",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                update(1, "1.0.0").serve(w, &w.old);
                root.refresh()?;
                w.serve_list(2, &[&w.old], &w.root);
                refused(&root.recipe(&["refresh", "system"])?, "refresh", "withdrawn")?;
                let _ = root.recipe(&["update", "recab"])?;
                root.has("recab", "0.9.0")?;
                let file = root.signed().join("1/recab.rhai").display().to_string();
                refused(&root.recipe(&["install", &file])?, "install of the kept file", "not a signed update")?;
                ok(&root.recipe(&["--trust-revoked-key", "old", "update", "recab"])?, "update with the override")?;
                root.has("recab", "1.0.0")
            }),
        ),
        (
            "lower number: refused, until the key of the higher one is withdrawn",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                update(9, "1.0.0").serve(w, &w.new);
                root.refresh()?;
                update(4, "0.9.5").serve(w, &w.old);
                refused(&root.recipe(&["refresh", "system"])?, "refresh", "lower than")?;
                update(9, "0.9.5").serve(w, &w.old);
                refused(&root.recipe(&["refresh", "system"])?, "refresh of another list 9", "not the one")?;
                ensure!(root.kept() == [9], "kept: {:?}", root.kept());
                w.serve_list(2, &[&w.new], &w.root);
                update(4, "0.9.5").serve(w, &w.old);
                let said = root.refresh()?;
                ensure!(said["number"] == 4 && said["updates"][0]["to"] == "0.9.5", "after the withdrawal: {said}");
                Ok(())
            }),
        ),
        (
            "wrong system, wrong kind of file, list from before the release, unknown key: refused",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let good = update(1, "1.0.0");
                good.clone().set("os", json!("another")).serve(w, &w.old);
                refused(&root.recipe(&["refresh", "system"])?, "another system's list", "is for another")?;
                good.clone().set("kind", json!("revoked")).serve(w, &w.old);
                refused(&root.recipe(&["refresh", "system"])?, "a list of another kind", "programs")?;
                let bytes = manifest(&w.server, &w.os, SERIAL, w.fresh(), &[&w.old]);
                w.server.put("programs/index.json.sig", sig(&[&w.old], &bytes));
                w.server.put("programs/index.json", bytes);
                refused(&root.recipe(&["refresh", "system"])?, "a system release", "not an index")?;
                good.clone().set("serial", json!(SERIAL - 1)).serve(w, &w.old);
                refused(&root.recipe(&["refresh", "system"])?, "an older list", "before the installed")?;
                good.serve(w, &w.rogue);
                refused(&root.recipe(&["refresh", "system"])?, "an unknown key", "none of the release keys")?;
                ensure!(root.kept().is_empty(), "kept: {:?}", root.kept());
                Ok(())
            }),
        ),
        (
            "past its date: a warning, and the update is installed",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                update(1, "1.0.0").set("expires", json!(rfc3339(now() - 3600))).serve(w, &w.old);
                let out = root.recipe(&["refresh", "system"])?;
                ok(&out, "refresh")?;
                ensure!(stderr(&out).contains("expired on"), "no warning: {}", stderr(&out));
                root.update("recab")?;
                root.has("recab", "1.0.0")
            }),
        ),
        (
            "a recipe with another checksum: refused, the list from before stays; a changed kept one too",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                update(1, "1.0.0").serve(w, &w.old);
                root.refresh()?;
                update(2, "1.1.0").serve(w, &w.old);
                let changed = recipe_of("recab", "1.1.1", &program("recab", "1.1.1", 0));
                w.server.put("programs/recab.rhai", changed.clone().into_bytes());
                ensure!(!root.recipe(&["refresh", "system"])?.status.success(), "refresh took a changed recipe");
                ensure!(root.kept() == [1], "kept: {:?}", root.kept());
                w.server.remove("programs/index.json");
                fs::write(root.signed().join("1/recab.rhai"), changed)?;
                let out = root.recipe(&["update", "recab"])?;
                ensure!(stderr(&out).contains("not the file the signed list names"), "update says {}", stderr(&out));
                root.has("recab", "0.9.0")
            }),
        ),
        (
            "a list above 64 KiB: accepted; above 1 MiB: refused",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let mut long = update(1, "1.0.0");
                long.value["recipes"][0]["details"] = json!("x".repeat(100 * 1024));
                long.serve(w, &w.old);
                ensure!(root.refresh()?["number"] == 1, "a list of 100 KiB was not taken");
                long.value["recipes"][0]["details"] = json!("x".repeat(1100 * 1024));
                long.set("number", json!(2)).serve(w, &w.old);
                refused(&root.recipe(&["refresh", "system"])?, "a list of 1.1 MiB", "larger than")
            }),
        ),
        (
            "nothing answers: exit 75, also from recupdate notice --retry; the list from before stays",
            Box::new(move || {
                let mut root = Root::new(w, recipe)?;
                update(1, "1.0.0").serve(w, &w.old);
                root.refresh()?;
                update(2, "1.1.0").serve(w, &w.old);
                let closed = format!("{CLOSED}/revoked.json");
                let out = root.recipe_with(&["refresh", "system"], &[("RECUPDATE_REVOCATION_URL", &closed)])?;
                unreached(&out, "refresh without the list of withdrawn keys")?;
                ensure!(root.kept() == [1], "kept: {:?}", root.kept());
                let args = ["--skip-revocation-check", "refresh", "system"];
                ok(&root.recipe_with(&args, &[("RECUPDATE_REVOCATION_URL", &closed)])?, "refresh with the override")?;
                root.m.set("RECIPE_PROGRAMS_URL", &format!("{CLOSED}/index.json"));
                unreached(&root.recipe(&["refresh", "system"])?, "refresh without a network")?;
                root.update("recab")?;
                root.has("recab", "1.1.0")?;

                let mut m = w.machine_with_recipe(recupdate, &[])?;
                w.serve_release(4, &w.old);
                let said = m.dir.join("asked");
                let fake = |status: i32| {
                    fs::write(
                        m.dir.join("bin/recipe"),
                        format!(
                            "#!/bin/sh\necho \"$*\" >> {}\n[ \"$1\" = refresh ] && exit {status}\necho '{{\"schema_version\":1,\"serial\":3,\"unfinished\":[],\"complete\":true}}'\n",
                            said.display()
                        ),
                    )
                };
                fake(75)?;
                unreached(&m.run(&["notice", "--retry"], &[])?, "notice --retry")?;
                ok(&m.run(&["notice"], &[])?, "notice")?;
                let asked = fs::read_to_string(&said)?;
                ensure!(asked.lines().any(|line| line == "refresh system"), "recupdate asked Recipe: {asked}");
                fake(0)?;
                ok(&m.run(&["notice", "--retry"], &[])?, "notice --retry when Recipe was answered")?;
                fs::remove_file(&said)?;
                fs::write(m.dir.join("off.conf"), "check = off\n")?;
                m.set("RECUPDATE_CONFIG", &m.dir.join("off.conf").display().to_string());
                ok(&m.run(&["notice", "--retry"], &[])?, "notice with check = off")?;
                let asked = fs::read_to_string(&said).unwrap_or_default();
                ensure!(!asked.contains("refresh"), "check = off, and Recipe was asked: {asked}");
                Ok(())
            }),
        ),
        (
            "a recipe that is neither the release's nor signed: refused before it runs",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let own = recipe_of("recab", "2.0.0", &program("recab", "2.0.0", 0));
                let own = own.replace("mkdir(", "throw \"it ran\"; mkdir(");
                let file = root.m.dir.join("recab.rhai");
                fs::write(&file, own)?;
                refused(&root.recipe(&["install", &file.display().to_string()])?, "install", "own programs")?;
                root.has("recab", "0.9.0")
            }),
        ),
        (
            "a new version that does not start: nothing is written",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let broken = recipe_of("recab", "1.0.0", &program("recab", "1.0.0", 1));
                List::new(&w.os, 1).with("recab", "1.0.0", broken).serve(w, &w.old);
                let before = root.files()?;
                refused(
                    &root.recipe(&["update", "recab"])?,
                    "update",
                    "recab 1.0.0 does not start on this computer. Nothing was changed.",
                )?;
                ensure!(root.files()? == before, "the root changed");
                root.has("recab", "0.9.0")
            }),
        ),
        (
            "Recipe updates itself: the new one reads the root's records first, and one that cannot is not written",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let list = |number, text| List::new(&w.os, number).with("recipe", "0.7.0", text);
                let blind = "#!/bin/sh\n[ \"$1\" = --version ]\n";
                list(1, recipe_of("recipe", "0.7.0", blind)).serve(w, &w.old);
                let before = root.files()?;
                refused(
                    &root.recipe(&["update", "recipe"])?,
                    "update",
                    "recipe 0.7.0 does not start on this computer. Nothing was changed.",
                )?;
                ensure!(root.files()? == before, "the root changed");
                list(2, new_recipe(recipe, "0.7.0")).serve(w, &w.old);
                root.update("recipe")?;
                ensure!(root.version("recipe")? == "0.7.0", "recipe is {}", root.version("recipe")?);
                Ok(())
            }),
        ),
        (
            "a newer release: a newer program stays, an older one becomes the release's",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let text = recipe_of("recmcp", "1.1.0", &program("recmcp", "1.1.0", 0));
                update(1, "1.5.0").with("recmcp", "1.1.0", text).serve(w, &w.old);
                root.update("recab")?;
                root.update("recmcp")?;
                let keys = [&w.old, &w.new, &w.root];
                ok(&root.apply(w, 6, &[("recab", "1.0.0"), ("recmcp", "1.2.0")], &keys)?, "apply-release")?;
                root.has("recab", "1.5.0")?;
                root.has("recmcp", "1.2.0")?;
                let out = root.recipe(&["release-state", "--json"])?;
                let state: Value = serde_json::from_slice(&out.stdout)?;
                ensure!(state["unfinished"] == json!([]), "the release is unfinished: {state}");
                // The list is from before that release: the program stays all the same.
                ok(&root.recipe(&["update", "recab"])?, "update of the one that stayed")?;
                root.has("recab", "1.5.0")
            }),
        ),
        (
            "a newer release that dropped the key: every updated program goes to its version",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let text = recipe_of("recmcp", "1.5.0", &program("recmcp", "1.5.0", 0));
                List::new(&w.os, 1).with("recmcp", "1.5.0", text).serve(w, &w.new);
                root.update("recmcp")?;
                update(2, "1.5.0").serve(w, &w.old);
                root.update("recab")?;
                let out = root.apply(w, 6, &[("recab", "1.0.0"), ("recmcp", "1.2.0")], &[&w.new, &w.root])?;
                ok(&out, "apply-release")?;
                ensure!(stderr(&out).contains("no longer counts"), "it is not said: {}", stderr(&out));
                root.has("recab", "1.0.0")?;
                root.has("recmcp", "1.2.0")
            }),
        ),
        (
            "a 1.3 root with updates recupdate kept: a new release brings its own version of each, as packages",
            Box::new(move || {
                let root = Root::of_1_3(w, recipe)?;
                for name in ["recab", "recab-gui", "firefox"] {
                    root.has(name, "0.9.5")?;
                }
                let programs = [("recab", "1.0.0"), ("recmcp", "1.2.0"), ("recab-gui", "1.0.0"), ("firefox", "1.0.0")];
                let out = root.apply_with(w, 6, &programs, &[&w.old, &w.new, &w.root], |tree| {
                    // Firefox is a package of the release and not one of our own programs, and the
                    // base holds the app for 1.3 alone.
                    fs::remove_file(tree.join("usr/bin/firefox"))?;
                    let file = tree.join("usr/lib/recipe/own-programs.json");
                    let mut list: Value = serde_json::from_slice(&fs::read(&file)?)?;
                    let programs = list["programs"].as_array_mut().context("no programs")?;
                    programs.retain(|program| program["name"] != "firefox");
                    programs[2]["for_1_3"] = json!({"menu_entry": MENU_ENTRY, "icon": ICON});
                    fs::write(&file, serde_json::to_vec(&list)?)?;
                    Ok(())
                })?;
                ok(&out, "apply-release")?;
                for (name, version) in programs {
                    root.has(name, version)?;
                }
                let written: Value = serde_json::from_slice(&fs::read(root.dir.join(system::RECEIPT))?)?;
                let names: Vec<&String> = written["packages"].as_object().context("no packages")?.keys().collect();
                ensure!(names == ["base", "firefox"], "the records on the disk name {names:?}");
                ensure!(!written.to_string().contains("app-updates"), "a record still names a kept update");
                let shown = system::read_receipt(&root.dir)?;
                ensure!(shown.packages["recab-gui"].files.contains_key(MENU_ENTRY), "the app has no menu entry");
                let out = root.recipe(&["release-state", "--json"])?;
                let state: Value = serde_json::from_slice(&out.stdout)?;
                ensure!(state["unfinished"] == json!([]), "release-state: {state}");
                update(1, "1.1.0").set("serial", json!(6)).serve(w, &w.old);
                root.update("recab")?;
                root.has("recab", "1.1.0")
            }),
        ),
        (
            "an update for a newer release than the root's: said, not installed",
            Box::new(move || {
                let root = Root::new(w, recipe)?;
                let mut list = update(1, "1.0.0").set("serial", json!(SERIAL + 1));
                list.value["recipes"][0]["min_serial"] = json!(SERIAL + 1);
                list.serve(w, &w.old);
                refused(&root.recipe(&["update", "recab"])?, "update", "needs a newer system release")?;
                root.has("recab", "0.9.0")
            }),
        ),
        (
            "A/B with an older other root: `recab merge` is named; an update for both is written into the other",
            Box::new(move || {
                let mut booted = Root::of(w, recipe, SERIAL + 1)?;
                let other = Root::new(w, recipe)?;
                pair(&mut booted, &other)?;
                let mut list = update(1, "1.0.0").set("serial", json!(SERIAL + 1));
                list.value["recipes"][0]["min_serial"] = json!(SERIAL + 1);
                list.serve(w, &w.old);
                let update_recab = ["--system", "--no-effects", "update", "recab"];
                let out = booted.m.run(&update_recab, &[])?;
                refused(&out, "update", "and the other root (B) has")?;
                refused(&out, "update", "Run recab merge, then this again.")?;
                other.has("recab", "0.9.0")?;
                update(2, "1.0.0").set("serial", json!(SERIAL + 1)).serve(w, &w.old);
                ok(&booted.m.run(&update_recab, &[])?, "update for both")?;
                other.has("recab", "1.0.0")?;
                let booted_recab = fs::read_to_string(booted.dir.join("usr/bin/recab"))?;
                ensure!(booted_recab == program("recab", "0.9.0", 0), "the booted root changed");
                let list = List::new(&w.os, 3).set("serial", json!(SERIAL + 1));
                list.with("recipe", "0.7.0", new_recipe(recipe, "0.7.0")).serve(w, &w.old);
                ok(&booted.m.run(&["--system", "--no-effects", "update", "recipe"], &[])?, "update recipe")?;
                ensure!(other.version("recipe")? == "0.7.0", "recipe is {}", other.version("recipe")?);
                ensure!(booted.kept().contains(&2), "kept: {:?}", booted.kept());
                Ok(())
            }),
        ),
        (
            "A/B with 1.3 in the other root: its kept updates stay, are not removed, and `recab merge` is named",
            Box::new(move || {
                let mut booted = Root::of(w, recipe, SERIAL + 1)?;
                let other = Root::of_1_3(w, recipe)?;
                pair(&mut booted, &other)?;
                let listed = |name: &str| {
                    let text = recipe_of(name, "1.0.0", &program(name, "1.0.0", 0));
                    let mut list = List::new(&w.os, 1).with(name, "1.0.0", text).set("serial", json!(SERIAL + 1));
                    list.value["recipes"][0]["min_serial"] = json!(SERIAL + 1);
                    list.serve(w, &w.old);
                };
                // recab has a kept update there, and recmcp is as 1.3 brought it.
                for name in ["recab", "recmcp"] {
                    fs::remove_dir_all(booted.signed()).ok();
                    listed(name);
                    let out = booted.m.run(&["--system", "--no-effects", "update", name], &[])?;
                    refused(&out, &format!("update {name}"), "Run recab merge, then this again.")?;
                    let out = booted.m.run(&["--system", "updates", "--json"], &[])?;
                    let said: Value = serde_json::from_slice(&out.stdout)?;
                    ensure!(said["updates"] == json!([]) && said.to_string().contains("Run recab merge"), "updates says {said}");
                }
                let out = booted.m.run(&["--system", "--no-effects", "remove", "recab"], &[])?;
                refused(&out, "remove recab", "would leave the system without it")?;
                let out = other.recipe(&["release-state", "--json"])?;
                let state: Value = serde_json::from_slice(&out.stdout)?;
                ensure!(state["unfinished"] == json!([]), "release-state: {state}");
                other.has("recab", "0.9.5")
            }),
        ),
        (
            "the notice at login names a waiting update once",
            Box::new(move || {
                let mut root = Root::new(w, recipe)?;
                let said = root.m.dir.join("notices");
                let tools = root.m.dir.join("bin");
                script(&tools, "notify-send", &format!("echo \"$*\" >> {}", said.display()))?;
                let path = std::env::var("PATH").unwrap_or_default();
                root.m.set("PATH", &format!("{}:{path}", tools.display()));
                let notices = || fs::read_to_string(&said).unwrap_or_default().lines().count();
                ok(&root.recipe(&["notify-user"])?, "notify-user")?;
                ensure!(notices() == 0, "a notice of nothing");
                for (number, version) in [(1, "1.0.0"), (2, "1.1.0")] {
                    update(number, version).serve(w, &w.old);
                    root.refresh()?;
                    ok(&root.recipe(&["notify-user"])?, "notify-user")?;
                    ok(&root.recipe(&["notify-user"])?, "notify-user again")?;
                    ensure!(notices() as u64 == number, "{} notices after list {number}", notices());
                }
                ensure!(fs::read_to_string(&said)?.contains("recab 1.1.0"), "the notice names no update");
                Ok(())
            }),
        ),
    ]
}
