//! What was released last, as the repository of a crate has it.
//!
//! A release is a tag such as `v1.2.3`. Its commit need not be on a branch.
//! The crate is found there by its name, wherever its folder was.

use std::process::Command;

use super::file::{File, State};

/// The version that the release will have.
pub(super) const VERSION: &str = "MYKO_STORED_TYPES_VERSION";
/// The tag of the last release, or [`NONE`]. Without it, that is the newest
/// `v1.2.3` below the version.
pub(super) const LAST: &str = "MYKO_STORED_TYPES_LAST";
/// Says that there was no release yet.
const NONE: &str = "none";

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
    let at = tag.rfind('v').map_or(0, |at| at.saturating_add(1));
    let (before, version) = tag.split_at_checked(at)?;
    if is_canary(version) {
        return None;
    }
    Some((before, numbers(version)?))
}

struct Git<'a>(&'a str);

impl Git<'_> {
    /// What git answers, and `None` when it says no.
    fn ask(&self, asked: &[&str]) -> Result<Option<String>, String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(self.0)
            .args(asked)
            .output()
            .map_err(|error| format!("git does not run: {error}"))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        Ok(out.status.success().then_some(text))
    }

    /// The tags of releases named as `before` and a version, the newest first.
    fn releases(&self, before: &[&str]) -> Result<Vec<(Numbers, String)>, String> {
        let tags = self
            .ask(&["tag", "--list"])?
            .ok_or("this is no git repository")?;
        let mut found: Vec<_> = tags
            .lines()
            .filter_map(|tag| {
                let (stands, version) = release_of(tag)?;
                before.contains(&stands).then(|| (version, tag.to_owned()))
            })
            .collect();
        found.sort();
        found.reverse();
        Ok(found)
    }

    /// Whether the release is on the way to this commit, or was made from one
    /// that is.
    fn is_before_this(&self, tag: &str) -> Result<bool, String> {
        for commit in [format!("{tag}^{{commit}}"), format!("{tag}^{{commit}}^")] {
            if self
                .ask(&["merge-base", "--is-ancestor", &commit, "HEAD"])?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The folder of `package` at `tag`, from the top of the repository.
    fn folder(&self, tag: &str, package: &str) -> Result<Option<String>, String> {
        let here = self.ask(&["rev-parse", "--show-prefix"])?;
        let here = here.unwrap_or_default().trim().to_owned();
        let named = format!("^name *= *\"{package}\"");
        let manifests = [":(top,glob)**/Cargo.toml"];
        let found = self.ask(
            &[
                &["grep", "-l", "--full-name", "-E", &named, tag, "--"][..],
                &manifests,
            ]
            .concat(),
        )?;
        let mut folders = Vec::new();
        for manifest in found.iter().flat_map(|found| found.lines()) {
            let text = self.ask(&["show", manifest])?.unwrap_or_default();
            let folder = manifest
                .split_once(':')
                .and_then(|(_, path)| path.strip_suffix("Cargo.toml"));
            if let Some(folder) = folder.filter(|_| is_of(&text, package)) {
                folders.push(folder.to_owned());
            }
        }
        if let Some(same) = folders.iter().position(|folder| *folder == here) {
            return Ok(Some(folders.swap_remove(same)));
        }
        if folders.len() > 1 {
            return Err(format!(
                "{tag} has {package} in more than one folder: {}",
                folders.join(", ")
            ));
        }
        Ok(folders.pop())
    }

    /// What the release `tag` has of `package`. `None` when it does not have
    /// the crate.
    fn at(&self, tag: &str, package: &str) -> Result<Option<Last>, String> {
        let Some((_, version)) = release_of(tag) else {
            return Err(format!(
                "{tag} is not the tag of a release, such as v1.2.3. A canary is none"
            ));
        };
        let commit = format!("{tag}^{{commit}}");
        if self
            .ask(&["rev-parse", "--verify", "--quiet", &commit])?
            .is_none()
        {
            return Err(format!("there is no tag {tag} here. Fetch the tags first"));
        }
        let Some(folder) = self.folder(tag, package)? else {
            return Ok(None);
        };
        let version = version.map(|number| number.to_string()).join(".");
        let text = self.ask(&["show", &format!("{tag}:{folder}stored-types.txt")])?;
        let file = text
            .map(|text| File::parse(&text).map_err(|why| format!("at {tag}, {why}")))
            .transpose()?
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
}

/// Whether `manifest` is that of `package`, and not of a program or a
/// dependency of the name.
fn is_of(manifest: &str, package: &str) -> bool {
    manifest
        .lines()
        .skip_while(|line| line.trim() != "[package]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .any(|(key, value)| key.trim() == "name" && value.trim().trim_matches('"') == package)
}

fn told(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|text| !text.is_empty())
}

/// The version that is released and the release before it, which must be found
/// or said not to be.
pub(super) fn asked(package: &str, directory: &str) -> Result<(String, Option<Last>), Vec<String>> {
    let version = told(VERSION)
        .filter(|version| numbers(version).is_some())
        .ok_or_else(|| {
            vec![format!(
                "a release says which version it will have, as in {VERSION}=1.2.3"
            )]
        })?;
    let last = before(package, directory, &version, told(LAST).as_deref());
    last.map(|last| (version, last)).map_err(|why| vec![why])
}

fn before(
    package: &str,
    directory: &str,
    version: &str,
    told: Option<&str>,
) -> Result<Option<Last>, String> {
    let git = Git(directory);
    let made = numbers(version).unwrap_or_default();
    let named = told.and_then(release_of).map(|(before, _)| before);
    let all = git.releases(&named.map_or_else(|| vec!["", "v"], |before| vec![before]))?;
    let newest = all.iter().find(|(version, _)| *version < made);
    let tag = match (told, newest) {
        (Some(NONE), Some((_, tag))) => {
            return Err(format!(
                "{LAST} says that there was no release, and {tag} is one. Take it out"
            ));
        }
        (Some(NONE), None) => {
            let is_whole = git.ask(&["rev-parse", "--is-shallow-repository"])?;
            if is_whole.is_none_or(|is| is.trim() != "false") {
                return Err(
                    "this clone does not have the whole history, so nothing shows that there was \
                     no release. Fetch it with its tags"
                        .to_owned(),
                );
            }
            return Ok(None);
        }
        (Some(tag), _) => tag,
        (None, Some((_, tag))) => tag,
        (None, None) => {
            return Err(format!(
                "no tag of a release before {version} is here, so nothing shows which types are \
                 released. Fetch the tags, as with `fetch-depth: 0`. Name the release with \
                 {LAST}=v1.2.3 if its tag is another one. Before the first release, say \
                 {LAST}={NONE}"
            ));
        }
    };
    let is_behind = all.iter().any(|(version, _)| *version > made);
    let last = git.at(tag, package)?;
    Ok(last.map(|last| Last { is_behind, ..last }))
}

/// The newest release that this commit came after, for whoever records a
/// change. It answers `None` when there is none to be found, since the release
/// looks again.
pub(super) fn before_this(package: &str, directory: &str) -> Result<Option<Last>, Vec<String>> {
    let git = Git(directory);
    let found = || match told(LAST).as_deref() {
        Some(NONE) => Ok(None),
        Some(tag) => git.at(tag, package),
        None => {
            for (_, tag) in git.releases(&["", "v"]).unwrap_or_default() {
                if git.is_before_this(&tag)? {
                    return git.at(&tag, package);
                }
            }
            Ok(None)
        }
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
    use std::path::PathBuf;

    use super::*;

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
                "crates/notes/Cargo.toml",
                "[package]\nname = \"notes\"\nversion.workspace = true\n",
            );
            // Another one has a program of the name.
            made.write(
                "crates/other/Cargo.toml",
                "[package]\nname = \"other\"\n\n[[bin]]\nname = \"notes\"\n",
            );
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

        fn commit(&self) {
            self.git(&["add", "--all"]);
            // Two commits of one second would otherwise be one.
            let message = format!("--message={}", uuid::Uuid::new_v4());
            self.git(&["commit", "--quiet", "--allow-empty", &message]);
        }

        /// A release on a commit that no branch has.
        fn release_aside(&self, tag: &str) {
            self.git(&["switch", "--quiet", "--detach"]);
            self.commit();
            self.git(&["tag", tag]);
            self.git(&["switch", "--quiet", "main"]);
        }

        fn before(&self, version: &str, told: Option<&str>) -> Result<Option<Last>, String> {
            before("notes", &self.at("crates/notes"), version, told)
        }

        fn tag_before(&self, version: &str) -> String {
            self.before(version, None).unwrap().unwrap().tag
        }
    }

    impl Drop for Repository {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn the_last_release_is_found_wherever_its_commit_is() {
        let made = Repository::new("found");
        made.commit();
        let wrong = made.before("1.0.0", None).unwrap_err();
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
        // What was right before the first release is refused after it.
        let wrong = made.before("2.0.0", Some("none")).unwrap_err();
        assert!(wrong.contains("v1.10.0 is one"), "{wrong}");
        for tag in ["v3.0.0", "v2.0.0-canary.1", "vnext"] {
            assert!(made.before("4.0.0", Some(tag)).is_err(), "{tag}");
        }

        // Crates that are released one by one have their name in the tag.
        for tag in ["notes-v3.0.0", "notes-v3.1.0"] {
            made.git(&["tag", tag]);
        }
        let named = made.before("3.1.0", Some("notes-v3.0.0"));
        let named = named.unwrap().unwrap();
        assert_eq!((&*named.version, named.is_behind), ("3.0.0", false));
        assert_eq!(made.tag_before("4.0.0"), "v1.10.0");
    }

    #[test]
    fn a_crate_is_found_by_its_name() {
        let made = Repository::new("moved");
        let text = "major 1\n\nat 1\nnot released\nstored Note\n  id: string\n";
        made.commit();
        made.git(&["tag", "v1.0.0"]);
        assert!(made.before("1.1.0", None).unwrap().unwrap().file.is_none());

        made.write("crates/notes/stored-types.txt", text);
        made.commit();
        made.git(&["tag", "v1.1.0"]);
        // The folder has another name since.
        std::fs::rename(made.0.join("crates/notes"), made.0.join("crates/new")).unwrap();
        made.commit();
        let found = before("notes", &made.at("crates/new"), "1.2.0", None);
        let file = found.unwrap().unwrap().file.unwrap();
        // A release has it, though it did not close it.
        assert!(file.open().is_none());
        assert!(file.to_string().contains("released in 1.1.0"));
        // A crate that is new has nothing to be compared with.
        assert!(
            before("newer", &made.at("crates"), "1.2.0", None)
                .unwrap()
                .is_none()
        );

        // Of two that have the name, the one in the same folder is it.
        made.write("old/Cargo.toml", "[package]\nname = \"notes\"\n");
        made.commit();
        made.git(&["tag", "v1.2.0"]);
        let of = |folder: &str| before("notes", &made.at(folder), "1.3.0", None);
        assert!(of("old").unwrap().unwrap().file.is_none());
        assert!(of("crates/new").unwrap().unwrap().file.is_some());
        assert!(of("crates").unwrap_err().contains("more than one folder"));
    }

    /// Whoever writes the file on a branch goes on from the release that the
    /// branch has, and not from a newer one that it does not know.
    #[test]
    fn a_change_goes_on_from_the_release_before_it() {
        let made = Repository::new("line");
        made.commit();
        let here = made.at("crates/notes");
        let tag = || {
            let last = before_this("notes", &here).unwrap();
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
        let wrong = before("notes", &into, "1.0.0", Some("none")).unwrap_err();
        assert!(wrong.contains("whole history"), "{wrong}");
    }

    #[test]
    fn a_release_has_a_version_of_three_numbers() {
        assert_eq!(numbers("1.20.3-canary.4+build"), Some([1, 20, 3]));
        assert_eq!(numbers("1.2"), None);
        assert_eq!(release_of("v1.2.3+build-7"), Some(("v", [1, 2, 3])));
        assert_eq!(release_of("1.2.3"), Some(("", [1, 2, 3])));
        assert_eq!(release_of("v1.2.3-beta"), None);
        assert!(is_canary("1.0.0-rc.1") && !is_canary("1.0.0+a-b"));
    }
}
