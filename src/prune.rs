//! Deletes what the build no longer uses from a profile's directory in `target`, so that an entry saved after a
//! `partial` hit doesn't keep every crate built for an older profile, feature or `Cargo.lock`.
//!
//! What is used comes from cargo itself: the `--message-format=json` of the job's own commands names every file of
//! every unit with the 16 hex digits cargo puts in its name. Only a name that has that shape and a hash that no
//! message mentions is deleted. Anything else stays: if cargo changes its names, the entry gets bigger or the next build
//! compiles more, and no build is ever wrong.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::failure::{Failure, Kind};

/// The directories of a profile that hold units, named by a hash. Nothing else in `target` is looked at.
const UNITS: [&str; 3] = ["deps", "build", ".fingerprint"];

/// The hash in a name such as `libfoo-0123456789abcdef.rlib`, `foo-0123456789abcdef` or `foo-0123456789abcdef.d`.
fn hash_of(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?;
    let (crate_name, hash) = stem.rsplit_once('-')?;
    let is_hash = hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (is_hash && !crate_name.is_empty()).then_some(hash)
}

/// What cargo's messages say the build uses.
#[derive(Default, Debug)]
pub(crate) struct Used {
    hashes: HashSet<String>,
    /// Final files that have no hash in their name, such as `target/debug/ci-setup`. Cargo hard links them to
    /// the file in `deps` that has one, and that file is in use too.
    outputs: HashSet<PathBuf>,
}

impl Used {
    pub(crate) fn extend(&mut self, other: Self) {
        self.hashes.extend(other.hashes);
        self.outputs.extend(other.outputs);
    }

    /// The hashes of the files in `deps` that are one of the outputs. A copy instead of a link is not found: the
    /// unit is then built again, and nothing more.
    fn linked(&self, deps: &Path) -> HashSet<String> {
        let ids: HashSet<(u64, u64)> = self.outputs.iter().filter_map(|path| fs::metadata(path).ok()).map(|m| (m.dev(), m.ino())).collect();
        let entries = fs::read_dir(deps).into_iter().flatten().flatten();
        let linked = entries.filter(|e| e.metadata().is_ok_and(|m| ids.contains(&(m.dev(), m.ino()))));
        linked.filter_map(|e| e.file_name().to_str().and_then(hash_of).map(str::to_owned)).collect()
    }
}

/// The hashes one cargo command's messages use. Anything that isn't a message is skipped, as cargo's own output can be
/// mixed in. Errors when no unit is named, as then the command did not run, or cargo's messages are not what this knows.
pub(crate) fn used(source: &str, reader: impl BufRead) -> Result<Used, Failure> {
    let mut used = Used::default();
    let mut units = 0_usize;
    for line in reader.split(b'\n') {
        let line = line.map_err(|e| Failure::new(Kind::Prune, format!("{source}: {e}")))?;
        let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
        let (paths, built): (Vec<&str>, bool) = match message.get("reason").and_then(Value::as_str) {
            Some("compiler-artifact") => {
                let files = message.get("filenames").and_then(Value::as_array).into_iter().flatten();
                (files.chain(message.get("executable")).filter_map(Value::as_str).collect(), true)
            }
            Some("build-script-executed") => (message.get("out_dir").and_then(Value::as_str).into_iter().collect(), false),
            _ => continue,
        };
        units += 1;
        for path in paths {
            for component in path.split(['/', '\\']) {
                used.hashes.extend(hash_of(component).map(str::to_owned));
            }
            let named = path.rsplit(['/', '\\']).next().and_then(hash_of).is_some();
            if built && !named {
                used.outputs.insert(PathBuf::from(path));
            }
        }
    }
    if used.hashes.is_empty() {
        let seen = if units == 0 { "no compiler-artifact or build-script-executed message" } else { "no file named by a hash" };
        return Err(Failure::new(Kind::Prune, format!("{source}: {seen}: nothing was deleted")));
    }
    Ok(used)
}

/// What a profile's directory holds that no message uses.
pub(crate) struct Stale {
    paths: Vec<PathBuf>,
    kept: usize,
}

/// Finds the entries to delete, and deletes none. Errors when the directory is no profile's, or when none of its
/// entries is one the messages name: then the names are not what they were, and deleting all would be a guess.
pub(crate) fn find(profile: &Path, used: &Used) -> Result<Stale, Failure> {
    let usage = |what: String| Failure::new(Kind::Usage, format!("{}: {what}", profile.display()));
    let disk = |dir: &Path, e: io::Error| Failure::new(Kind::Disk, format!("{}: {e}", dir.display()));
    let dirs: Vec<PathBuf> = UNITS.iter().map(|name| profile.join(name)).filter(|dir| dir.is_dir()).collect();
    if dirs.is_empty() {
        return Err(usage(format!("none of {} is in it: not a cargo profile's directory", UNITS.join(", "))));
    }
    let linked = used.linked(&profile.join("deps"));
    let (mut paths, mut kept, mut matched) = (Vec::new(), 0, 0);
    for dir in dirs {
        for entry in fs::read_dir(&dir).map_err(|e| disk(&dir, e))? {
            let entry = entry.map_err(|e| disk(&dir, e))?;
            // A name that isn't text, or has no hash, is not ours to judge.
            match entry.file_name().to_str().and_then(hash_of) {
                Some(hash) if used.hashes.contains(hash) || linked.contains(hash) => matched += 1,
                Some(_) => {
                    paths.push(entry.path());
                    continue;
                }
                None => {}
            }
            kept += 1;
        }
    }
    if matched == 0 {
        let what = "no entry has a hash that cargo's messages name: the wrong directory, or names that changed";
        return Err(Failure::new(Kind::Prune, format!("{}: {what}: nothing was deleted", profile.display())));
    }
    Ok(Stale { paths, kept })
}

impl Stale {
    /// Deletes them, and says how many and how many bytes.
    pub(crate) fn delete(self) -> Result<(usize, u64), Failure> {
        let mut bytes = 0;
        for path in &self.paths {
            bytes += size(path);
            let removed = match fs::symlink_metadata(path) {
                Ok(m) if m.is_dir() => fs::remove_dir_all(path),
                _ => fs::remove_file(path),
            };
            removed.map_err(|e| Failure::new(Kind::Disk, format!("{}: {e}", path.display())))?;
        }
        Ok((self.paths.len(), bytes))
    }

    pub(crate) fn kept(&self) -> usize {
        self.kept
    }
}

/// Bytes in a file or a tree, without following symlinks.
fn size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let entries = fs::read_dir(path).into_iter().flatten().flatten();
    entries.map(|entry| size(&entry.path())).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef";
    const B: &str = "fedcba9876543210";

    #[test]
    fn reads_the_hash_in_a_name() {
        for (name, hash) in [
            ("libfoo-0123456789abcdef.rlib", Some(A)),
            ("foo-0123456789abcdef", Some(A)),
            ("foo_bar-0123456789abcdef.d", Some(A)),
            ("libfoo-0123456789abcdef.so", Some(A)),
            ("foo-0123456789abcdef.dSYM", Some(A)),
            ("a-b-0123456789abcdef", Some(A)),
            ("foo-0123456789ABCDEF", None),
            ("foo-0123456789abcde", None),
            ("foo-0123456789abcdef0", None),
            ("foo-0123456789abcdeg", None),
            ("-0123456789abcdef", None),
            (".fingerprint", None),
            ("0123456789abcdef", None),
            (".lock", None),
            ("output", None),
        ] {
            assert_eq!(hash_of(name), hash, "{name}");
        }
    }

    fn messages(text: &str) -> Result<Used, Failure> {
        used("test", text.as_bytes())
    }

    #[test]
    fn collects_hashes_from_artifacts_and_build_scripts() {
        let text = format!(
            "Compiling foo\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/deps/libfoo-{A}.rlib\",\"/t/debug/deps/libfoo-{A}.rmeta\"],\"executable\":null}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/deps/t-{B}\"],\"executable\":\"/t/debug/deps/t-{B}\"}}\n\
             {{\"reason\":\"build-script-executed\",\"out_dir\":\"/t/debug/build/bar-1111111111111111/out\"}}\n\
             {{\"reason\":\"compiler-message\",\"message\":{{}}}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        let used = messages(&text).expect("hashes");
        assert_eq!(used.outputs.len(), 0);
        assert_eq!(used.hashes, HashSet::from([A.to_owned(), B.to_owned(), "1111111111111111".to_owned()]));
    }

    #[test]
    fn no_message_is_no_answer() {
        for text in [
            "",
            "not json\n",
            "{\"reason\":\"build-finished\",\"success\":true}\n",
            "{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo.rlib\"]}\n",
        ] {
            assert_eq!(messages(text).expect_err(text).kind, Kind::Prune, "{text}");
        }
    }

    fn profile(root: &Path) -> PathBuf {
        let profile = root.join("debug");
        for (dir, name) in [
            ("deps", format!("libfoo-{A}.rlib")),
            ("deps", format!("libfoo-{B}.rlib")),
            ("deps", "mystery".to_owned()),
            ("build", format!("foo-{B}")),
            (".fingerprint", format!("foo-{A}")),
            (".fingerprint", format!("foo-{B}")),
            (".fingerprint", "new-style-name".to_owned()),
        ] {
            let path = profile.join(dir).join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(&path, "x").expect("write");
        }
        profile
    }

    #[test]
    fn finds_what_has_another_hash_and_keeps_what_it_cannot_read() {
        let root = tempdir("finds");
        let profile = profile(&root);
        let stale = find(&profile, &hashes([A])).expect("find");
        let mut names: Vec<_> = stale.paths.iter().map(|p| p.strip_prefix(&profile).expect("under").display().to_string()).collect();
        names.sort();
        assert_eq!(names, [format!(".fingerprint/foo-{B}"), format!("build/foo-{B}"), format!("deps/libfoo-{B}.rlib")]);
        assert_eq!(stale.kept(), 4);
        assert_eq!(stale.delete().expect("delete"), (3, 3));
        assert!(profile.join("deps/mystery").exists() && profile.join(".fingerprint/new-style-name").exists());
        assert!(!profile.join(format!("build/foo-{B}")).exists());
    }

    #[test]
    fn refuses_to_guess_when_nothing_matches() {
        let root = tempdir("nothing");
        let profile = profile(&root);
        let err = find(&profile, &hashes(["2222222222222222"])).err().expect("refused");
        assert_eq!(err.kind, Kind::Prune);
        let err = find(&root, &hashes([])).err().expect("not a profile");
        assert_eq!(err.kind, Kind::Usage);
    }

    fn hashes<const N: usize>(hashes: [&str; N]) -> Used {
        Used { hashes: hashes.map(str::to_owned).into(), outputs: HashSet::new() }
    }

    #[test]
    fn a_binary_without_a_hash_keeps_the_file_it_links_to() {
        let root = tempdir("linked");
        let profile = profile(&root);
        fs::write(profile.join("deps/app-2222222222222222"), "bin").expect("write");
        fs::write(profile.join("deps/app-3333333333333333"), "old").expect("write");
        fs::hard_link(profile.join("deps/app-2222222222222222"), profile.join("app")).expect("link");
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"{0}/app\"],\"executable\":\"{0}/app\"}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n",
            profile.display()
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.outputs.len(), 1);
        let names: Vec<_> = find(&profile, &used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"app-3333333333333333".to_owned()) && !names.contains(&"app-2222222222222222".to_owned()), "{names:?}");
    }

    fn tempdir(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found as `code.rs` does.
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/prune-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("tempdir");
        dir
    }
}
