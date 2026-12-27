//! What was released last, as the repository of a crate has it.
//!
//! # Which release
//!
//! A release is a tag that ends in a version, such as `v1.2.3` or
//! `notes-v1.2.3`. Two answers count: the newest release that this commit
//! comes after, and the highest version below the one that is made. When the
//! two are different tags that say different things of the crate, nothing here
//! picks one: whoever makes the release does.
//!
//! # Where the crate is
//!
//! Its folder and its workspace can have been others then. `cargo metadata`
//! says which packages the release has. When it has none of the name, each
//! `stored-types.txt` there must be of another crate. One that is of a crate
//! which is not here any more can be this one under its old name.
//!
//! # Which crates are checked
//!
//! Each crate is checked by its own test. So a crate that is taken away, or
//! whose test is, would be checked by nobody. Every check therefore compares
//! the crates of the workspace that had a file at the last release with those
//! that have one now, in [`all_checked`].

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;

use super::file::{File, State};

/// The version that the release will have.
pub(super) const VERSION: &str = "MYKO_STORED_TYPES_VERSION";
/// The tag of the last release, or [`NONE`].
pub(super) const LAST: &str = "MYKO_STORED_TYPES_LAST";
/// The crates that this release takes away for good, with commas between.
const REMOVED: &str = "MYKO_STORED_TYPES_REMOVED";
/// Says that there was no release yet.
const NONE: &str = "none";

/// The test that checks a crate, by its name and by what it calls.
const TEST: &str = "stored_types";
const CALLS: [&str; 2] = ["check_stored_types!", "check_crate("];

/// The file of stored types.
const FILE: &str = "stored-types.txt";

/// The release before the one that is made.
#[derive(Debug, Clone)]
pub(super) struct Last {
    pub tag: String,
    pub version: String,
    /// Whether a later one is out than the one that is made.
    pub is_behind: bool,
    /// What it stores. `None` when the crate did not record that yet.
    pub file: Option<File>,
}

/// The crate that is checked.
pub(super) struct Crate<'a> {
    pub package: &'a str,
    pub directory: &'a str,
    /// The names its types have.
    pub types: BTreeSet<&'a str>,
    /// The crates that it says types came from.
    pub takes_from: BTreeSet<&'a str>,
}

/// Whether `version` is of a build that comes before a release.
pub(super) fn is_canary(version: &str) -> bool {
    version
        .split('+')
        .next()
        .is_some_and(|version| version.contains('-'))
}

type Numbers = [u64; 3];

/// The three numbers of a version, without what follows them.
fn numbers(version: &str) -> Option<Numbers> {
    let plain = version.split(['-', '+']).next()?;
    let parts: Result<Vec<u64>, _> = plain.split('.').map(str::parse).collect();
    parts.ok()?.try_into().ok()
}

/// What stands before the version in the tag of a release, and the version.
/// `None` for the tag of a canary, and for one of something else.
fn release_of(tag: &str) -> Option<(&str, Numbers)> {
    let mut before = None;
    for (at, letter) in tag.char_indices() {
        let is_start = letter.is_ascii_digit()
            && before.is_none_or(|before: char| !before.is_ascii_digit() && before != '.');
        before = Some(letter);
        let (stands, version) = tag.split_at_checked(at)?;
        if is_start && let Some(numbers) = numbers(version) {
            return (!is_canary(version)).then_some((stands, numbers));
        }
    }
    None
}

/// `package` in the spelling that a program has for it.
fn plain(package: &str) -> String {
    package.replace('-', "_")
}

/// Whether tags that begin with `stands` are of releases of `package`, or of
/// the whole repository.
fn is_named(stands: &str, package: &str) -> bool {
    let name = stands.strip_suffix('v').unwrap_or(stands);
    name.is_empty() || {
        let name = name.strip_suffix(['-', '_', '@', '/']);
        name.is_some_and(|name| plain(name) == plain(package))
    }
}

/// One release, by its tag.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    version: Numbers,
    tag: String,
    stands: String,
}

/// A package that a release has.
struct Package {
    name: String,
    /// From the top of the repository, with a slash at its end, or empty.
    folder: String,
}

/// A package as cargo has it.
struct Member {
    name: String,
    folder: PathBuf,
    /// The source of its test [`TEST`].
    test: Option<PathBuf>,
}

impl Member {
    fn is_checked(&self) -> bool {
        let source = self
            .test
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok());
        let source = source.as_deref().map(code_of).unwrap_or_default();
        CALLS.iter().any(|call| source.contains(call))
    }
}

/// `source` without its comments and texts, where a call is none.
fn code_of(source: &str) -> String {
    let mut code = String::new();
    let mut rest = source;
    while let Some(next) = rest.chars().next() {
        let len = if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if rest.starts_with("/*") {
            comment_len(rest)
        } else if next == '"' {
            text_len(rest)
        } else if let Some(len) = raw_text_len(rest) {
            len
        } else if let Some(len) = char_len(rest) {
            len
        } else {
            code.push(next);
            next.len_utf8()
        };
        rest = rest.get(len..).unwrap_or_default();
    }
    code
}

/// How long the comment is that `source` starts with. It can hold others.
fn comment_len(source: &str) -> usize {
    let (mut at, mut depth) = (0_usize, 0_usize);
    while let Some(two) = source.as_bytes().get(at..at.saturating_add(2)) {
        let is_mark = matches!(two, b"/*" | b"*/");
        at = at.saturating_add(if is_mark { 2 } else { 1 });
        match two {
            b"/*" => depth = depth.saturating_add(1),
            b"*/" if depth == 1 => return at,
            b"*/" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    source.len()
}

/// How long the text is that `source` starts with.
fn text_len(source: &str) -> usize {
    let mut is_escaped = false;
    for (at, char) in source.char_indices().skip(1) {
        match char {
            '"' if !is_escaped => return at.saturating_add(1),
            _ => is_escaped = char == '\\' && !is_escaped,
        }
    }
    source.len()
}

/// How long the raw text is that `source` starts with, as in `r#"a"#`. `None`
/// when it starts with none.
fn raw_text_len(source: &str) -> Option<usize> {
    let after = source.strip_prefix('r')?;
    let text = after.trim_start_matches('#');
    let hashes = after.len().saturating_sub(text.len());
    let text = text.strip_prefix('"')?;
    let end = format!("\"{}", "#".repeat(hashes));
    let left = text.split_once(&*end).map_or("", |(_, left)| left);
    Some(source.len().saturating_sub(left.len()))
}

/// How long the char is that `source` starts with, as in `'a'`. `None` when it
/// starts with none, or with a lifetime.
fn char_len(source: &str) -> Option<usize> {
    let text = source.strip_prefix('\'')?;
    let mut chars = text.char_indices();
    let end = if chars.next()?.1 == '\\' {
        // What comes after the backslash can be a quote.
        chars.next();
        chars.find(|(_, char)| *char == '\'')?.0
    } else {
        chars.next().filter(|(_, char)| *char == '\'')?.0
    };
    Some(end.saturating_add(2))
}

struct Git<'a>(&'a str);

impl Git<'_> {
    fn command(&self) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(self.0);
        command
    }

    /// What git answers, and `None` when it says no.
    fn ask(&self, asked: &[&str]) -> Result<Option<String>, String> {
        Self::answer(self.command().args(asked))
    }

    fn answer(command: &mut Command) -> Result<Option<String>, String> {
        let out = command
            .output()
            .map_err(|error| format!("git does not run: {error}"))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        Ok(out.status.success().then_some(text))
    }

    fn is_ancestor(&self, older: &str, newer: &str) -> Result<bool, String> {
        let asked = ["merge-base", "--is-ancestor", older, newer];
        Ok(self.ask(&asked)?.is_some())
    }

    /// Whether the release is on the way to `commit`, or was made from one
    /// that is.
    fn is_before(&self, tag: &str, commit: &str) -> Result<bool, String> {
        Ok(self.is_ancestor(&format!("{tag}^{{commit}}"), commit)?
            || self.is_ancestor(&format!("{tag}^{{commit}}^"), commit)?)
    }

    /// The releases of `package` that have a tag here. `told` is a tag whose
    /// form counts too.
    fn releases(&self, package: &str, told: Option<&str>) -> Result<Vec<Release>, String> {
        let tags = self
            .ask(&["tag", "--list"])?
            .ok_or("this is no git repository")?;
        Ok(releases_in(tags.lines(), package, told))
    }

    /// The one of `releases` that comes after all others, as far as the
    /// history orders them.
    fn newest<'r>(&self, releases: &[&'r Release]) -> Result<Option<&'r Release>, String> {
        let mut newest: Option<&Release> = None;
        for release in releases {
            let is_newer = match newest {
                None => true,
                Some(newest) if newest.stands == release.stands => release.version > newest.version,
                Some(newest) => {
                    self.is_before(&newest.tag, &release.tag)?
                        && !self.is_before(&release.tag, &newest.tag)?
                }
            };
            if is_newer {
                newest = Some(*release);
            }
        }
        Ok(newest)
    }

    /// The releases that the remote has and this clone does not. `None` when
    /// the remote does not say.
    fn unfetched(&self, package: &str, told: Option<&str>) -> Result<Option<Vec<Release>>, String> {
        let mut command = self.command();
        command
            .args(["ls-remote", "--tags", "--refs", "origin"])
            .env("GIT_TERMINAL_PROMPT", "0");
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            command.env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes -oConnectTimeout=10");
        }
        let Some(there) = Self::answer(&mut command)? else {
            return Ok(None);
        };
        let tags = there
            .lines()
            .filter_map(|line| line.split_once("refs/tags/"))
            .map(|(_, tag)| tag);
        let here = self.releases(package, told)?;
        let mut there = releases_in(tags, package, told);
        there.retain(|release| !here.contains(release));
        Ok(Some(there))
    }

    /// What the release `tag` has of the crate. `None` when it does not have
    /// it.
    fn at(&self, tag: &str, made: &Crate<'_>) -> Result<Option<Last>, String> {
        let Some((_, version)) = release_of(tag) else {
            return Err(format!(
                "{tag} is not the tag of a release, such as v1.2.3. A canary is none"
            ));
        };
        let commit = format!("{tag}^{{commit}}");
        let is_there = self.ask(&["rev-parse", "--verify", "--quiet", &commit])?;
        if is_there.is_none() {
            return Err(format!("there is no tag {tag} here. Fetch the tags first"));
        }
        let Some(folder) = self.folder(tag, made)? else {
            return Ok(None);
        };
        let version = version.map(|number| number.to_string()).join(".");
        let file = self
            .file(tag, &folder)?
            .map(|mut file| {
                // It is out, whether or not its release closed it.
                for section in file.sections.values_mut() {
                    if section.state == State::Open {
                        section.state = State::Released(format!("in {version}"));
                    }
                }
                file
            })
            .filter(|file| !file.sections.is_empty());
        Ok(Some(Last {
            tag: tag.to_owned(),
            version,
            is_behind: false,
            file,
        }))
    }

    /// The stored types that `tag` has in `folder`.
    fn file(&self, tag: &str, folder: &str) -> Result<Option<File>, String> {
        self.ask(&["show", &format!("{tag}:{folder}{FILE}")])?
            .map(|text| File::parse(&text).map_err(|why| format!("at {tag}, {why}")))
            .transpose()
    }

    /// The folder of this crate, from the top of the repository.
    fn here(&self) -> Result<String, String> {
        let here = self.ask(&["rev-parse", "--show-prefix"])?;
        Ok(here.unwrap_or_default().trim().to_owned())
    }

    /// Each crate that had a file at `tag` in the workspace of this one.
    fn files_at(&self, tag: &str) -> Result<Vec<(String, File)>, String> {
        let tree = Tree::of(self, tag)?;
        if tree.files.is_empty() {
            return Ok(Vec::new());
        }
        let packages = tree
            .workspace(&self.here()?)
            .map_err(|why| format!("cargo does not say which crates {tag} has: {why}"))?;
        let mut found = Vec::new();
        for Package { name, folder } in packages {
            if let Some(file) = self.file(tag, &folder)? {
                found.push((name, file));
            }
        }
        Ok(found)
    }

    /// The folder of the crate at `tag`, from the top of the repository.
    fn folder(&self, tag: &str, made: &Crate<'_>) -> Result<Option<String>, String> {
        let here = self.here()?;
        let tree = Tree::of(self, tag)?;
        let (packages, broken) = tree.packages(&here, made.package);
        let is_same = |package: &&Package| plain(&package.name) == plain(made.package);
        let mut found: Vec<_> = packages.iter().filter(is_same).collect();
        if let Some(same) = found.iter().find(|package| package.folder == here) {
            return Ok(Some(same.folder.clone()));
        }
        if found.len() > 1 {
            let folders: Vec<_> = found.iter().map(|package| &*package.folder).collect();
            return Err(format!(
                "{tag} has {} in more than one folder: {}",
                made.package,
                folders.join(", ")
            ));
        }
        if let Some(found) = found.pop() {
            return Ok(Some(found.folder.clone()));
        }
        // It is new, unless a file there can be its own.
        let known: BTreeSet<_> = packages_here(self.0)?
            .iter()
            .map(|name| plain(name))
            .collect();
        for folder in &tree.files {
            let owner = packages.iter().find(|package| package.folder == *folder);
            let Some(owner) = owner else {
                let why = broken.join("; ");
                return Err(format!(
                    "{tag} has {folder}{FILE}, and cargo does not say which crate it is of there, \
                     so {} may be it. {why}",
                    made.package
                ));
            };
            if known.contains(&plain(&owner.name)) || made.takes_from.contains(&*owner.name) {
                continue;
            }
            let there = self.file(tag, folder)?.unwrap_or_default();
            let there = there.newest();
            let both: Vec<_> = made
                .types
                .iter()
                .filter(|name| there.contains_key(**name))
                .copied()
                .collect();
            if !both.is_empty() {
                return Err(format!(
                    "{tag} has no crate {here}, and its crate {then} is not here any more. Both \
                     have {types}. If {here} is {then} under another name, its rows are under the \
                     old one. Say so on each type, as in `was(\"{then}/{one}\", ...)`",
                    here = made.package,
                    then = owner.name,
                    types = both.join(", "),
                    one = both.first().copied().unwrap_or_default(),
                ));
            }
        }
        Ok(None)
    }
}

fn releases_in<'a>(
    tags: impl Iterator<Item = &'a str>,
    package: &str,
    told: Option<&str>,
) -> Vec<Release> {
    let told = told.and_then(release_of).map(|(stands, _)| stands);
    tags.filter_map(|tag| {
        let (stands, version) = release_of(tag)?;
        (is_named(stands, package) || told == Some(stands)).then(|| Release {
            version,
            tag: tag.to_owned(),
            stands: stands.to_owned(),
        })
    })
    .collect()
}

/// What cargo says of the workspace that `manifest` is in.
fn metadata(manifest: &Path) -> Result<Vec<Member>, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["metadata", "--no-deps", "--offline", "--format-version=1"])
        .arg("--manifest-path")
        .arg(manifest)
        .output()
        .map_err(|error| format!("cargo does not run: {error}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(why);
    }
    let said: Value = serde_json::from_slice(&out.stdout).map_err(|error| error.to_string())?;
    let packages = said.get("packages").and_then(Value::as_array);
    let named = |package: &Value| {
        let manifest = Path::new(package.get("manifest_path")?.as_str()?);
        let mut targets = package.get("targets")?.as_array()?.iter();
        let test = targets.find(|target| {
            let kinds = target.get("kind").and_then(Value::as_array);
            let is_test = kinds.is_some_and(|kinds| kinds.iter().any(|kind| kind == "test"));
            is_test && target.get("name").is_some_and(|name| name == TEST)
        });
        Some(Member {
            name: package.get("name")?.as_str()?.to_owned(),
            folder: manifest.parent()?.to_owned(),
            test: test.and_then(|test| Some(test.get("src_path")?.as_str()?.into())),
        })
    };
    Ok(packages.into_iter().flatten().filter_map(named).collect())
}

/// The names of the packages in the workspace of `directory`.
fn packages_here(directory: &str) -> Result<Vec<String>, String> {
    let found = metadata(&Path::new(directory).join("Cargo.toml"))?;
    Ok(found.into_iter().map(|package| package.name).collect())
}

/// Refuses a release that leaves a crate unchecked: one that had stored types
/// at `tag` and is not here, or is here without its file or its test.
fn all_checked(
    git: &Git<'_>,
    made: &Crate<'_>,
    tag: Option<&str>,
    removed: &str,
) -> Result<(), String> {
    let here = metadata(&Path::new(git.0).join("Cargo.toml"))?;
    let mut wrong = Vec::new();
    let mut files = BTreeMap::new();
    let mut taken = BTreeSet::new();
    for package in &here {
        let Ok(text) = std::fs::read_to_string(package.folder.join(FILE)) else {
            continue;
        };
        if !package.is_checked() {
            wrong.push(format!(
                "{name} has a {FILE}, and no test `{TEST}` compares its types with it. Put \
                 tests/{TEST}.rs back, with `myko::check_stored_types!({crate_name});`",
                name = package.name,
                crate_name = plain(&package.name),
            ));
        }
        let file = File::parse(&text).map_err(|why| format!("{}: {why}", package.name))?;
        for section in file.sections.values() {
            let was = section.stored.values().flat_map(|entry| &entry.was);
            taken.extend(was.filter_map(|was| Some(was.split_once(" until ")?.0.to_owned())));
        }
        files.insert(plain(&package.name), file);
    }
    let then = tag.map_or_else(|| Ok(Vec::new()), |tag| git.files_at(tag))?;
    let removed: BTreeSet<_> = removed.split(',').map(|name| plain(name.trim())).collect();
    for (name, file) in then {
        if files.contains_key(&plain(&name)) || removed.contains(&plain(&name)) {
            continue;
        }
        let of_this = made.takes_from.contains(&*name);
        let mut left: Vec<_> = file.newest().into_keys().collect();
        left.retain(|ty| !of_this && !taken.contains(&format!("{name}/{ty}")));
        if left.is_empty() {
            continue;
        }
        let tag = tag.unwrap_or_default();
        let is_here = here
            .iter()
            .any(|package| plain(&package.name) == plain(&name));
        wrong.push(if is_here {
            format!("{name} had a {FILE} at {tag}, and it is not there any more. Put it back")
        } else {
            format!(
                "{name} is not here any more, and at {tag} it had the stored types {types}. A \
                 store still has their rows. Put the crate back. If another crate has the types \
                 now, say so there, as in `was(\"{name}/{first}\", ...)`. If they are meant to go, \
                 run the release with {REMOVED}={name}",
                types = left.join(", "),
                first = left.first().copied().unwrap_or_default(),
            )
        });
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(wrong.join("\n- "))
    }
}

/// What cargo needs of a release to say which packages it has: the manifests,
/// and a file with nothing in it for each source file.
struct Tree {
    folder: PathBuf,
    manifests: BTreeSet<String>,
    /// The folders that have a file of stored types.
    files: Vec<String>,
}

impl Drop for Tree {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.folder));
    }
}

impl Tree {
    fn of(git: &Git<'_>, tag: &str) -> Result<Self, String> {
        let listed = ["ls-tree", "-r", "-z", "--name-only", "--full-tree", tag];
        let listed = git
            .ask(&listed)?
            .ok_or_else(|| format!("git does not list {tag}"))?;
        let folder = std::env::temp_dir().join(format!("myko-release-{}", uuid::Uuid::new_v4()));
        let mut tree = Self {
            folder,
            manifests: BTreeSet::new(),
            files: Vec::new(),
        };
        let failed = |error: std::io::Error| format!("{}: {error}", tree.folder.display());
        for path in listed.split('\0') {
            let (_, name) = path.rsplit_once('/').unwrap_or(("", path));
            let is_source = Path::new(name).extension().is_some_and(|kind| kind == "rs");
            let text = if name == "Cargo.toml" {
                git.ask(&["show", &format!("{tag}:{path}")])?
                    .ok_or_else(|| format!("git does not give {path} at {tag}"))?
            } else if is_source {
                String::new()
            } else {
                if name == FILE {
                    tree.files.push(parent(path).to_owned());
                }
                continue;
            };
            if name == "Cargo.toml" {
                tree.manifests.insert(parent(path).to_owned());
            }
            let to = tree.folder.join(path);
            let made = to.parent().map_or(Ok(()), std::fs::create_dir_all);
            made.and_then(|()| std::fs::write(&to, text))
                .map_err(failed)?;
        }
        Ok(tree)
    }

    /// The packages in the workspace of the folder `here`, or of the top when
    /// the release does not have that.
    fn workspace(&self, here: &str) -> Result<Vec<Package>, String> {
        let is_there = self.manifests.contains(here);
        let folder = self.folder.join(if is_there { here } else { "" });
        let found = metadata(&folder.join("Cargo.toml"))?.into_iter();
        let package = |package: Member| {
            let folder = self.inside(&package.folder)?;
            let name = package.name;
            Some(Package { name, folder })
        };
        Ok(found.filter_map(package).collect())
    }

    /// The packages of the release, and why cargo does not read a manifest.
    /// The workspace of the folder `here` comes first, then that of the top,
    /// and the others only while no `package` is found.
    fn packages(&self, here: &str, package: &str) -> (Vec<Package>, Vec<String>) {
        let mut found: BTreeMap<String, String> = BTreeMap::new();
        let mut broken = Vec::new();
        let is_same = |name: &String| plain(name) == plain(package);
        let first = [here, ""].into_iter().map(str::to_owned);
        let all = first.chain(self.manifests.iter().cloned());
        for (step, folder) in all.enumerate() {
            if step == 2 && found.values().any(is_same) {
                break;
            }
            if !self.manifests.contains(&folder) || found.contains_key(&folder) {
                continue;
            }
            match metadata(&self.folder.join(&folder).join("Cargo.toml")) {
                Ok(packages) => {
                    for package in packages {
                        if let Some(folder) = self.inside(&package.folder) {
                            found.insert(folder, package.name);
                        }
                    }
                }
                Err(why) => broken.push(why),
            }
        }
        let package = |(folder, name)| Package { name, folder };
        (found.into_iter().map(package).collect(), broken)
    }

    /// `path` from the top of the repository.
    fn inside(&self, path: &Path) -> Option<String> {
        let top = self.folder.canonicalize().ok()?;
        let path = path.canonicalize().ok()?;
        let path = path.strip_prefix(top).ok()?.to_str()?;
        Some(if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        })
    }
}

/// The folder of `path` with a slash at its end, or nothing for the top.
fn parent(path: &str) -> &str {
    let end = path.rfind('/').map_or(0, |at| at.saturating_add(1));
    path.get(..end).unwrap_or_default()
}

fn told(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|text| !text.is_empty())
}

/// Says something to whoever runs the check. A test that passes shows nothing
/// of what it prints, so this does not go through `eprintln!`.
fn say(made: &Crate<'_>, what: &str) {
    let line = format!("stored types of {}: {what}\n", made.package);
    drop(std::io::stderr().write_all(line.as_bytes()));
}

/// The version that is released and the release before it, which must be found
/// or said not to be.
pub(super) fn asked(made: &Crate<'_>) -> Result<(String, Option<Last>), Vec<String>> {
    let version = told(VERSION)
        .filter(|version| numbers(version).is_some())
        .ok_or_else(|| {
            vec![format!(
                "a release says which version it will have, as in {VERSION}=1.2.3"
            )]
        })?;
    let found = before(made, &version, told(LAST).as_deref()).map_err(|why| vec![why])?;
    let removed = told(REMOVED).unwrap_or_default();
    all_checked(&Git(made.directory), made, found.tag.as_deref(), &removed)
        .map_err(|why| vec![why])?;
    say(made, &found.said);
    Ok((version, found.last))
}

/// The release before one, and why it is that one.
struct Found {
    /// Its tag, also when it does not have the crate.
    tag: Option<String>,
    last: Option<Last>,
    said: String,
}

/// The file and the tag of a release that can be the last one.
struct Candidate {
    tag: String,
    why: &'static str,
    last: Option<Last>,
}

impl Candidate {
    fn file(&self) -> Option<&File> {
        self.last.as_ref()?.file.as_ref()
    }

    /// Whether this knows all that `other` does, and more.
    fn is_after(&self, other: Option<&File>) -> bool {
        match (self.file(), other) {
            (Some(here), Some(other)) => here.goes_on_from(other) && !other.goes_on_from(here),
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    fn says_as(&self, other: &Self) -> bool {
        match (self.file(), other.file()) {
            (Some(here), Some(other)) => here.goes_on_from(other) && other.goes_on_from(here),
            (here, other) => here.is_none() && other.is_none(),
        }
    }
}

const ANCESTOR: &str = "the newest release that this commit comes after";
const HIGHEST: &str = "the highest version below the one that is made";

/// The tags that can be of the last release before `made`: the newest that
/// this commit comes after, and the highest version below it.
fn last_tags(
    git: &Git<'_>,
    all: &[Release],
    made: Option<Numbers>,
) -> Result<Vec<(String, &'static str)>, String> {
    let is_below = |release: &&Release| made.is_none_or(|made| release.version < made);
    let stands: BTreeSet<_> = all.iter().map(|release| &*release.stands).collect();
    let mut highest = Vec::new();
    let mut ancestors = Vec::new();
    for stands in stands {
        let of_form = all.iter().filter(|release| release.stands == stands);
        let mut below: Vec<_> = of_form.filter(is_below).collect();
        below.sort_by_key(|release| release.version);
        highest.extend(below.last().copied());
        for release in below.into_iter().rev() {
            if git.is_before(&release.tag, "HEAD")? {
                ancestors.push(release);
                break;
            }
        }
    }
    let mut found = Vec::new();
    if let Some(ancestor) = git.newest(&ancestors)? {
        found.push((ancestor.tag.clone(), ANCESTOR));
    }
    if let Some(highest) = git.newest(&highest)?
        && found.iter().all(|(tag, _)| *tag != highest.tag)
    {
        found.push((highest.tag.clone(), HIGHEST));
    }
    Ok(found)
}

fn before(made: &Crate<'_>, version: &str, told: Option<&str>) -> Result<Found, String> {
    let git = Git(made.directory);
    let this = numbers(version).unwrap_or_default();
    let all = git.releases(made.package, told.filter(|told| *told != NONE))?;
    if told == Some(NONE) {
        return none_before(&git, &all, this);
    }
    let remote = is_fetched(&git, made, &all, this, told)?;

    let mut candidates = Vec::new();
    for (tag, why) in last_tags(&git, &all, Some(this))? {
        let last = git.at(&tag, made)?;
        candidates.push(Candidate { tag, why, last });
    }
    let chosen = if let Some(told) = told {
        let last = git.at(told, made)?;
        let file = last.as_ref().and_then(|last| last.file.as_ref());
        if let Some(newer) = candidates.iter().find(|one| one.is_after(file)) {
            return Err(format!(
                "{LAST} names {told}, and {} came after it and knows more stored types. It is {}. \
                 Name that one, or leave {LAST} out",
                newer.tag, newer.why
            ));
        }
        Candidate {
            tag: told.to_owned(),
            why: "named by whoever runs this",
            last,
        }
    } else {
        if let [one, two, ..] = candidates.as_slice()
            && !one.says_as(two)
        {
            return Err(format!(
                "two releases can be the last one, and they do not have the same stored types: \
                 {} is {}, and {} is {}. Name the one that this release goes on from: \
                 {LAST}={} or {LAST}={}",
                one.tag, one.why, two.tag, two.why, one.tag, two.tag
            ));
        }
        if candidates.is_empty() {
            return Err(none_found(&all, version));
        }
        candidates.swap_remove(0)
    };

    let stands = release_of(&chosen.tag).map(|(stands, _)| stands);
    let mut of_form = all.iter().filter(|one| Some(&*one.stands) == stands);
    let is_behind = of_form.any(|one| one.version > this);
    let what = match &chosen.last {
        None => "which does not have the crate, so all its types are new",
        Some(last) if last.file.is_none() => "which has no file for the crate yet",
        Some(_) => "which has its file",
    };
    Ok(Found {
        tag: Some(chosen.tag.clone()),
        said: format!(
            "compared with {}, {}, {what}{remote}",
            chosen.tag, chosen.why
        ),
        last: chosen.last.map(|last| Last { is_behind, ..last }),
    })
}

fn none_found(all: &[Release], version: &str) -> String {
    let above = all.iter().max_by_key(|release| release.version);
    let above = above.map_or_else(String::new, |release| {
        format!(
            " There is {}, which has a higher version. If the versions began again after it, name \
             it.",
            release.tag
        )
    });
    format!(
        "no tag of a release before {version} is here, so nothing shows which types are released. \
         Fetch the tags, as with `fetch-depth: 0`. Name the release with {LAST}=v1.2.3 if its tag \
         is another one.{above} Before the first release, say {LAST}={NONE}"
    )
}

/// Whoever says that there was no release is right only when no tag shows one.
fn none_before(git: &Git<'_>, all: &[Release], this: Numbers) -> Result<Found, String> {
    for release in all {
        if release.version < this || git.is_before(&release.tag, "HEAD")? && release.version != this
        {
            return Err(format!(
                "{LAST} says that there was no release, and {} is one. Take it out",
                release.tag
            ));
        }
    }
    let is_whole = git.ask(&["rev-parse", "--is-shallow-repository"])?;
    if is_whole.is_none_or(|is| is.trim() != "false") {
        return Err(
            "this clone does not have the whole history, so nothing shows that there was no \
             release. Fetch it with its tags"
                .to_owned(),
        );
    }
    Ok(Found {
        tag: None,
        last: None,
        said: "compared with nothing, because this is said to be the first release".to_owned(),
    })
}

/// Refuses when the remote has a release before this one that is newer than
/// all that are here. Returns what to say when the remote gives no answer.
fn is_fetched(
    git: &Git<'_>,
    made: &Crate<'_>,
    all: &[Release],
    this: Numbers,
    told: Option<&str>,
) -> Result<&'static str, String> {
    let Some(there) = git.unfetched(made.package, told)? else {
        return Ok(". The remote `origin` did not say whether it has a newer tag");
    };
    let is_newer = |release: &&Release| {
        let mut here = all.iter().filter(|one| one.stands == release.stands);
        release.version < this
            && !here.any(|one| one.version < this && one.version > release.version)
    };
    there.iter().find(is_newer).map_or(Ok(""), |release| {
        Err(format!(
            "the remote has the release {}, which is not here. Fetch the tags first, as with \
             `git fetch --tags`",
            release.tag
        ))
    })
}

/// The newest release that this commit came after, for whoever records a
/// change. It answers `None` when there is none to be found, since the release
/// looks again.
pub(super) fn before_this(made: &Crate<'_>) -> Result<Option<Last>, Vec<String>> {
    let git = Git(made.directory);
    let found = || {
        let told = told(LAST);
        match told.as_deref() {
            Some(NONE) => return Ok(None),
            Some(tag) => return git.at(tag, made),
            None => {}
        }
        let all = git.releases(made.package, None).unwrap_or_default();
        let tags = last_tags(&git, &all, None)?;
        let ancestor = tags.iter().find(|(_, why)| *why == ANCESTOR);
        ancestor.map_or(Ok(None), |(tag, _)| git.at(tag, made))
    };
    found().map_err(|why: String| vec![why])
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic_in_result_fn,
    reason = "tests"
)]
mod tests {
    use super::*;

    const NOTE: &str = "major 1\n\nat 1\nnot released\nstored Note\n  id: string\n";

    /// [`NOTE`] as its release closed it, and what changed after it.
    fn changed() -> String {
        let mut file = File::parse(NOTE).unwrap();
        for section in file.sections.values_mut() {
            section.state = State::Released("in 0.9.0".to_owned());
        }
        let then = file.to_string();
        let (_, then) = then.split_once("at 1\n").unwrap();
        format!(
            "major 2\n\nat 2\nnot released\nstored Note\n  id: string\n  text: string?\n\nat \
             1\n{then}"
        )
    }

    /// A repository with one crate in `crates/notes`.
    struct Repository(PathBuf);

    impl Repository {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("myko-release-{name}-{}", std::process::id()));
            drop(std::fs::remove_dir_all(&folder));
            std::fs::create_dir_all(&folder).unwrap();
            let made = Self(folder);
            made.git(&["init", "--quiet", "--initial-branch=main"]);
            made.git(&["config", "user.name", "test"]);
            made.git(&["config", "user.email", "test@example.com"]);
            made.git(&["config", "commit.gpgsign", "false"]);
            made.git(&["config", "tag.gpgsign", "false"]);
            made.write(
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n\n\
                 [workspace.package]\nversion = \"1.0.0\"\n",
            );
            made.package("crates/notes", "name = \"notes\"\nversion.workspace = true");
            // Another one has a program of the name.
            made.package(
                "crates/other",
                "name = \"other\"\n\n[[bin]]\nname = \"notes\"",
            );
            made.write("crates/other/src/main.rs", "");
            made
        }

        fn git(&self, asked: &[&str]) {
            assert!(Git(&self.at("")).ask(asked).unwrap().is_some(), "{asked:?}");
        }

        fn at(&self, path: &str) -> String {
            self.0.join(path).to_string_lossy().into_owned()
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn package(&self, folder: &str, lines: &str) {
            self.write(
                &format!("{folder}/Cargo.toml"),
                &format!("[package]\n{lines}\n"),
            );
            self.write(&format!("{folder}/src/lib.rs"), "");
        }

        fn rename(&self, from: &str, to: &str) {
            std::fs::rename(self.0.join(from), self.0.join(to)).unwrap();
        }

        fn commit(&self) {
            self.git(&["add", "--all"]);
            // Two commits of one second would otherwise be one.
            let message = format!("--message={}", uuid::Uuid::new_v4());
            self.git(&["commit", "--quiet", "--allow-empty", &message]);
        }

        fn release(&self, tag: &str) {
            self.commit();
            self.git(&["tag", tag]);
        }

        /// A release on a commit that no branch has.
        fn release_aside(&self, tag: &str) {
            self.git(&["switch", "--quiet", "--detach"]);
            self.release(tag);
            self.git(&["switch", "--quiet", "main"]);
        }

        fn found(&self, version: &str, told: Option<&str>) -> Result<Found, String> {
            before(&notes(&self.at("crates/notes")), version, told)
        }

        fn before(&self, version: &str, told: Option<&str>) -> Result<Option<Last>, String> {
            self.found(version, told).map(|found| found.last)
        }

        fn tag_before(&self, version: &str) -> String {
            self.before(version, None).unwrap().unwrap().tag
        }

        fn wrong(&self, version: &str, told: Option<&str>) -> String {
            self.before(version, told).unwrap_err()
        }
    }

    impl Drop for Repository {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    /// Every way in which a crate can come to be checked by nobody.
    #[test]
    fn a_crate_that_nobody_checks_any_more_is_named() {
        let made = Repository::new("unchecked");
        let test = "myko::check_stored_types!(it);";
        let is_checked = |name: &str| {
            made.write(&format!("crates/{name}/{FILE}"), NOTE);
            made.write(&format!("crates/{name}/tests/{TEST}.rs"), test);
        };
        is_checked("notes");
        is_checked("other");
        made.release("v1.0.0");
        let here = made.at("crates/notes");
        let checked = |tag: Option<&str>, removed: &str| {
            all_checked(&Git(&here), &notes(&here), tag, removed)
        };
        let last = Some("v1.0.0");
        assert_eq!(checked(last, ""), Ok(()));

        // Its test is gone, or checks nothing.
        for text in [
            None,
            Some("// later"),
            Some("// myko::check_stored_types!(it);"),
            Some("/* /* now */ myko::check_stored_types!(it); */ fn main() {}"),
            Some("const LATER: &str = \"\\\"myko::check_stored_types!(it);\";"),
            Some("const A: char = '\"'; // \" myko::check_stored_types!(it);"),
            Some("const A: &str = r#\"\" myko::check_stored_types!(it); \"#;"),
            Some("const A: &[u8] = br\"\\\"; // \" myko::check_stored_types!(it);"),
        ] {
            std::fs::remove_file(made.0.join("crates/other/tests/stored_types.rs")).unwrap();
            if let Some(text) = text {
                made.write("crates/other/tests/stored_types.rs", text);
            }
            for tag in [last, None] {
                let wrong = checked(tag, "").unwrap_err();
                assert!(
                    wrong.contains("other has a stored-types.txt, and no test"),
                    "{wrong}"
                );
                assert!(!wrong.contains("notes has"), "{wrong}");
            }
            is_checked("other");
        }
        // What stands beside the call is in nobody's way.
        let test =
            "//! It's \"one\n/* */ const A: &str = \"/*\"; myko::check_stored_types!(it); // *";
        for before in [
            "'\"'",
            "b'\"'",
            r"'\''",
            r"'\\'",
            r"'\u{22}'",
            r#"r"C:\""#,
            r##"r#"one " more"#"##,
            r##"br#"""#"##,
            "a::<'_>(\"\")",
        ] {
            let test = format!("const A: () = {before}; myko::check_stored_types!(it);");
            made.write("crates/other/tests/stored_types.rs", &test);
            assert_eq!(checked(last, ""), Ok(()), "{before}");
        }
        made.write("crates/other/tests/stored_types.rs", test);
        assert_eq!(checked(last, ""), Ok(()));
        // Its file is gone.
        std::fs::remove_file(made.0.join("crates/other/stored-types.txt")).unwrap();
        let wrong = checked(last, "").unwrap_err();
        assert!(
            wrong.contains("other had a stored-types.txt at v1.0.0"),
            "{wrong}"
        );

        // It is gone whole.
        std::fs::remove_dir_all(made.0.join("crates/other")).unwrap();
        let wrong = checked(last, "notes").unwrap_err();
        assert!(
            wrong.contains("other is not here any more") && wrong.contains("types Note."),
            "{wrong}"
        );
        assert_eq!(checked(last, "more, other"), Ok(()));
        // Another crate has its type now, and so says its file.
        made.package("crates/pages", "name = \"pages\"");
        let page = "stored Note\n  was other/Note until 2\n  id: string\n";
        let page = NOTE.replace("stored Note\n  id: string\n", page);
        made.write("crates/pages/stored-types.txt", &page);
        made.write("crates/pages/tests/stored_types.rs", test);
        assert_eq!(checked(last, ""), Ok(()));
    }

    fn a_crate<'a>(package: &'a str, directory: &'a str) -> Crate<'a> {
        Crate {
            package,
            directory,
            types: BTreeSet::from(["Note"]),
            takes_from: BTreeSet::new(),
        }
    }

    fn notes(directory: &str) -> Crate<'_> {
        a_crate("notes", directory)
    }

    #[test]
    fn the_last_release_is_found_wherever_its_commit_is() {
        let made = Repository::new("found");
        made.commit();
        let wrong = made.wrong("1.0.0", None);
        assert!(
            wrong.contains("no tag of a release before 1.0.0"),
            "{wrong}"
        );
        assert!(made.before("1.0.0", Some("none")).unwrap().is_none());

        // Neither a canary nor another tag is a release.
        for tag in ["v1.0.0-canary.4", "vnext", "later", "v1.0"] {
            made.git(&["tag", tag]);
        }
        assert!(made.before("1.0.0", None).is_err());
        for tag in ["v1.9.0", "v1.10.0", "v2.0.0-canary.1"] {
            made.release_aside(tag);
        }
        assert_eq!(made.tag_before("2.0.0"), "v1.10.0");
        // A release that is run again is not compared with itself.
        assert_eq!(made.tag_before("1.10.0"), "v1.9.0");
        assert!(made.before("1.9.1", None).unwrap().unwrap().is_behind);
        assert!(!made.before("1.10.1", None).unwrap().unwrap().is_behind);
        // What was right before the first release is refused after it, also
        // when the versions began again.
        for version in ["2.0.0", "0.1.0"] {
            let wrong = made.wrong(version, Some("none"));
            assert!(wrong.contains("is one. Take it out"), "{wrong}");
        }
        let wrong = made.wrong("0.1.0", None);
        assert!(wrong.contains("v1.10.0, which has a higher"), "{wrong}");
        for tag in ["v3.0.0", "v2.0.0-canary.1", "vnext"] {
            assert!(made.before("4.0.0", Some(tag)).is_err(), "{tag}");
        }
        let said = made.found("2.0.0", None).unwrap().said;
        assert!(
            said.contains("compared with v1.10.0, the newest release that"),
            "{said}"
        );
    }

    /// The tags of one crate count beside those of the whole repository, and
    /// not those of another crate.
    #[test]
    fn a_newer_tag_with_the_name_of_the_crate_is_not_passed_over() {
        let made = Repository::new("named");
        made.write("crates/notes/stored-types.txt", NOTE);
        made.release("v0.9.0");
        made.write("crates/notes/stored-types.txt", &changed());
        for (tag, version) in [
            ("notes-v1.0.0", "1.0.1"),
            ("notes@1.1.0", "1.1.1"),
            ("notes/v1.2.0", "1.2.1"),
            ("notes-1.3.0", "1.3.1"),
        ] {
            made.release(tag);
            made.commit();
            assert_eq!(made.tag_before(version), tag);
        }
        made.release("other-v1.3.0");
        assert_eq!(made.tag_before("1.4.0"), "notes-1.3.0");

        // An older one is not taken because somebody names it.
        let wrong = made.wrong("1.4.0", Some("v0.9.0"));
        assert!(wrong.contains("notes-1.3.0 came after it"), "{wrong}");
        assert!(made.before("1.4.0", Some("notes-1.3.0")).is_ok());
        assert!(made.before("1.4.0", Some("notes-v1.0.0")).is_ok());
    }

    /// The highest version is of a line that this commit does not come after.
    #[test]
    fn two_releases_that_disagree_are_both_named() {
        let made = Repository::new("two");
        made.write("crates/notes/stored-types.txt", NOTE);
        made.release("v1.0.0");
        made.git(&["switch", "--quiet", "--create", "side"]);
        made.commit();
        made.release("v2.0.0");
        made.git(&["switch", "--quiet", "main"]);
        made.commit();
        // They say the same.
        assert_eq!(made.tag_before("2.1.0"), "v1.0.0");
        made.git(&["switch", "--quiet", "side"]);
        made.write("crates/notes/stored-types.txt", &changed());
        made.commit();
        made.release("v2.1.0");
        made.git(&["switch", "--quiet", "main"]);
        let wrong = made.wrong("2.2.0", None);
        assert!(
            wrong.contains("v1.0.0 is") && wrong.contains("v2.1.0 is"),
            "{wrong}"
        );
        assert!(made.wrong("2.2.0", Some("v1.0.0")).contains("v2.1.0"));
        assert!(made.before("2.2.0", Some("v2.1.0")).is_ok());
    }

    #[test]
    fn a_release_that_was_not_fetched_is_named() {
        let made = Repository::new("remote");
        made.release("v1.0.0");
        let from = made.at("");
        let into = Repository::new("local");
        into.git(&["clone", "--quiet", &from, &into.at("clone")]);
        let here = into.at("clone/crates/notes");
        let found = |version: &str| before(&notes(&here), version, None);
        assert_eq!(found("2.0.0").unwrap().last.unwrap().tag, "v1.0.0");
        for tag in ["v1.1.0", "v2.0.0", "v1.2.0-canary.1", "other-v1.3.0"] {
            made.release(tag);
        }
        let wrong = found("2.0.0").err().unwrap();
        assert!(
            wrong.contains("the release v1.1.0, which is not here"),
            "{wrong}"
        );
        // A later one than the one that is made changes nothing for it.
        assert!(found("1.0.1").is_ok());
        // A remote that does not answer is said, and stops nothing.
        std::fs::rename(made.0.join(".git"), made.0.join("gone")).unwrap();
        let said = found("2.0.0").unwrap().said;
        assert!(said.contains("did not say"), "{said}");
        std::fs::rename(made.0.join("gone"), made.0.join(".git")).unwrap();
    }

    /// However its manifest spells the name, and wherever its folder was.
    #[test]
    fn a_crate_is_found_by_its_name() {
        let made = Repository::new("moved");
        made.release("v1.0.0");
        assert!(made.before("1.1.0", None).unwrap().unwrap().file.is_none());
        made.write("crates/notes/stored-types.txt", NOTE);
        for (step, name) in ["'notes'", "\"notes\" # the notes", "\"no\\u0074es\""]
            .into_iter()
            .enumerate()
        {
            made.package("crates/notes", &format!("name = {name}"));
            made.release(&format!("v1.1.{step}"));
            let file = made.before("1.2.0", None).unwrap().unwrap().file.unwrap();
            // A release has it, though it did not close it.
            assert!(file.open().is_none());
            assert!(
                file.to_string()
                    .contains(&format!("released in 1.1.{step}"))
            );
        }
        // The folder has another name since, and the name another dash.
        made.rename("crates/notes", "crates/new");
        made.package("crates/new", "name = \"no-tes\"");
        made.release("v1.2.0");
        made.package("crates/new", "name = \"no_tes\"");
        made.rename("crates/new", "crates/newer");
        made.commit();
        let found = before(&a_crate("no_tes", &made.at("crates/newer")), "1.3.0", None);
        assert!(found.unwrap().last.unwrap().file.is_some());
        // A crate that is new has nothing to be compared with.
        let mut new = a_crate("brand-new", "");
        let here = made.at("crates/brand");
        new.directory = &here;
        new.types = BTreeSet::from(["Other"]);
        made.package("crates/brand", "name = \"brand-new\"");
        let found = before(&new, "1.3.0", None).unwrap();
        assert!(found.last.is_none() && found.said.contains("all its types are new"));
    }

    /// Of two that have the name, the one in the same folder is it.
    #[test]
    fn a_name_that_two_crates_have_is_settled_by_the_folder() {
        let made = Repository::new("twice");
        made.write("crates/notes/stored-types.txt", NOTE);
        for folder in ["old", "older"] {
            made.package(folder, "name = \"twice\"\n\n[workspace]");
        }
        made.write("old/stored-types.txt", NOTE);
        made.release("v1.2.0");
        let of = |folder: &str| before(&a_crate("twice", &made.at(folder)), "1.3.0", None);
        assert!(of("old").unwrap().last.unwrap().file.is_some());
        assert!(of("older").unwrap().last.unwrap().file.is_none());
        made.package("crates/twice", "name = \"twice\"");
        let wrong = of("crates/twice").err().unwrap();
        assert!(wrong.contains("more than one folder"), "{wrong}");
    }

    /// A crate with another name is not a new one with nothing to compare.
    #[test]
    fn a_crate_that_took_another_name_is_not_new() {
        let made = Repository::new("renamed");
        made.write("crates/notes/stored-types.txt", NOTE);
        made.release("v1.0.0");
        made.package("crates/notes", "name = \"pages\"");
        made.commit();
        let here = made.at("crates/notes");
        let mut pages = a_crate("pages", &here);
        let wrong = before(&pages, "1.1.0", None).err().unwrap();
        assert!(
            wrong.contains("its crate notes is not here any more")
                && wrong.contains("Both have Note"),
            "{wrong}"
        );
        assert!(wrong.contains("was(\"notes/Note\""), "{wrong}");
        // It says so of its types, or it has none of those.
        pages.takes_from.insert("notes");
        assert!(before(&pages, "1.1.0", None).unwrap().last.is_none());
        pages.takes_from.clear();
        pages.types = BTreeSet::from(["Page"]);
        assert!(before(&pages, "1.1.0", None).unwrap().last.is_none());
    }

    #[test]
    fn a_file_that_cargo_gives_to_no_crate_stops_the_release() {
        let made = Repository::new("nobody");
        // It is in the workspace by its folder, and no member of it.
        made.package("lost", "name = \"lost\"");
        made.write("lost/stored-types.txt", NOTE);
        made.release("v1.0.0");
        made.package("crates/fresh", "name = \"fresh\"");
        let fresh = made.at("crates/fresh");
        let wrong = before(&a_crate("fresh", &fresh), "1.1.0", None)
            .err()
            .unwrap();
        assert!(wrong.contains("lost/stored-types.txt"), "{wrong}");
        assert!(made.before("1.1.0", None).is_ok());
    }

    /// Whoever writes the file on a branch goes on from the release that the
    /// branch has, and not from a newer one that it does not know.
    #[test]
    fn a_change_goes_on_from_the_release_before_it() {
        let made = Repository::new("line");
        made.commit();
        let here = made.at("crates/notes");
        let tag = || {
            let last = before_this(&notes(&here)).unwrap();
            last.map(|last| last.tag)
        };
        assert_eq!(tag(), None);
        made.release_aside("v1.0.0");
        assert_eq!(tag().as_deref(), Some("v1.0.0"));
        made.git(&["switch", "--quiet", "--create", "old"]);
        made.commit();
        made.git(&["switch", "--quiet", "main"]);
        made.commit();
        made.release_aside("v2.0.0");
        assert_eq!(tag().as_deref(), Some("v2.0.0"));
        made.git(&["switch", "--quiet", "old"]);
        assert_eq!(tag().as_deref(), Some("v1.0.0"));
    }

    /// Its tags are not all there, so nothing shows that there is none.
    #[test]
    fn a_clone_without_its_history_says_nothing_of_releases() {
        let made = Repository::new("whole");
        made.commit();
        made.commit();
        let shallow = Repository::new("shallow");
        let from = format!("file://{}", made.at(""));
        let into = shallow.at("clone");
        shallow.git(&["clone", "--quiet", "--depth=1", &from, &into]);
        let wrong = before(&notes(&into), "1.0.0", Some("none")).err().unwrap();
        assert!(wrong.contains("whole history"), "{wrong}");
    }

    #[test]
    fn a_release_has_a_version_of_three_numbers() {
        assert_eq!(numbers("1.20.3-canary.4+build"), Some([1, 20, 3]));
        assert_eq!(numbers("1.2"), None);
        assert_eq!(release_of("v1.2.3+build-7"), Some(("v", [1, 2, 3])));
        assert_eq!(release_of("1.2.3"), Some(("", [1, 2, 3])));
        assert_eq!(release_of("server-10.2.3"), Some(("server-", [10, 2, 3])));
        assert_eq!(release_of("h264-v1.2.3"), Some(("h264-v", [1, 2, 3])));
        assert_eq!(release_of("v1.2.3-beta"), None);
        assert_eq!(release_of("v1.2.3.4"), None);
        assert!(is_canary("1.0.0-rc.1") && !is_canary("1.0.0+a-b"));
        assert!(is_named("v", "a-b") && is_named("a_b-v", "a-b") && !is_named("a-v", "a-b"));
        // The name of a crate can end as the mark of a version does.
        assert!(is_named("dev-", "dev") && !is_named("dev", "de"));
    }
}
