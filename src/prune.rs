//! Deletes what the build no longer uses from a profile's directory in `target`, so that an entry saved after a
//! `partial` hit doesn't keep every crate built for an older profile, feature or `Cargo.lock`.
//!
//! What is used comes from cargo itself: the `--message-format=json` of the job's own commands names every file of
//! every unit with the 16 hex digits cargo puts in its name. Only a name that has that shape and a hash that no
//! message mentions is deleted. Anything else stays: if cargo changes its names, the entry gets bigger or the next build
//! compiles more, and no build is ever wrong.
//!
//! Two layouts of a profile's directory are known, and a directory may hold both (an entry saved by one cargo and used by
//! the next): up to cargo 1.99 a unit's files are `deps/<name>-<hash>*`, `.fingerprint/<name>-<hash>/` and, for a build
//! script, `build/<name>-<hash>/`; from 1.100 all of a unit's files are in `build/<package>/<hash>/{fingerprint,out,run}`,
//! with the hash alone as the name. Which one an entry is in is read from the entry, not from cargo's version.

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
    (is_hash(hash) && !crate_name.is_empty()).then_some(hash)
}

/// Whether a name is 16 lowercase hex digits and nothing else: the directory of a unit in the layout of cargo 1.100.
fn is_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A unit that cargo reported by a path with no hash in it, such as `target/debug/ci-setup`, an example uplifted to
/// `target/debug/examples/foo`, a local cdylib or a `cargo doc` page.
#[derive(Debug)]
struct Loose {
    paths: Vec<PathBuf>,
    /// The package's and the target's name, with `-` as `_`.
    names: Vec<String>,
    /// A `cargo doc` unit: only the fingerprint it leaves, `doc-*`, is looked for.
    doc: bool,
}

/// What cargo's messages say the build uses.
#[derive(Default, Debug)]
pub(crate) struct Used {
    hashes: HashSet<String>,
    loose: Vec<Loose>,
}

/// A crate's name as a file name has it: `libfoo-<hash>.rlib` and `foo-<hash>` are both `foo`, and `-` is `_`.
fn crate_of(name: &str) -> Option<String> {
    let stem = name.split('.').next()?;
    let (crate_name, _) = stem.rsplit_once('-')?;
    Some(crate_name.strip_prefix("lib").unwrap_or(crate_name).replace('-', "_"))
}

fn crate_of_entry(name: &std::ffi::OsStr) -> Option<String> {
    name.to_str().and_then(crate_of)
}

/// Whether a fingerprint directory is a doc unit's. A directory that can't be read is not.
fn has_doc(dir: &Path) -> bool {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.into_iter().any(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("doc-")))
}

/// A page of a `cargo doc` unit: cargo names `target/doc/<crate>/index.html`. A directory named `doc` somewhere above a
/// local cdylib's `.so` is no sign, so the file has to be a page too.
fn is_doc_page(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "html") && path.components().any(|c| c.as_os_str() == "doc")
}

/// The package's name in a `package_id`, either `name 0.1.0 (source)` or `source#name@0.1.0` or `source#0.1.0`.
fn package_name(id: &str) -> Option<&str> {
    if let Some((source, rest)) = id.split_once('#') {
        let name = rest.split('@').next().filter(|n| n.chars().next().is_some_and(|c| !c.is_ascii_digit()));
        return name.or_else(|| source.trim_end_matches('/').rsplit('/').next());
    }
    id.split(' ').next()
}

/// What the units reported without a hash come to.
#[derive(Default)]
struct Resolved<'a> {
    hashes: HashSet<String>,
    /// Every entry of these crates stays.
    names: HashSet<&'a str>,
    /// The `doc-*` fingerprints of these crates stay.
    doc_names: HashSet<&'a str>,
}

impl Used {
    pub(crate) fn extend(&mut self, other: Self) {
        self.hashes.extend(other.hashes);
        self.loose.extend(other.loose);
    }

    /// What the units reported without a hash use. Cargo hard links such a file to the one in `deps`, `examples` or a unit's
    /// `out` that has a hash, and that hash is in use. A unit with no such link keeps every entry of its name: more than
    /// needed, never less.
    fn resolve(&self, profile: &Path) -> Resolved<'_> {
        let mut found = Resolved::default();
        if self.loose.is_empty() {
            return found;
        }
        // The file's identity, and the hash of the unit it belongs to.
        let mut files: Vec<((u64, u64), String)> = Vec::new();
        let mut add = |entry: &fs::DirEntry, hash: Option<&str>| {
            let name = entry.file_name();
            let hash = hash.or_else(|| name.to_str().and_then(hash_of)).map(str::to_owned);
            if let (Some(hash), Ok(meta)) = (hash, entry.metadata()) {
                files.push(((meta.dev(), meta.ino()), hash));
            }
        };
        for dir in ["deps", "examples"] {
            fs::read_dir(profile.join(dir)).into_iter().flatten().flatten().for_each(|entry| add(&entry, None));
        }
        for (_, unit) in split_units(&profile.join("build")) {
            fs::read_dir(unit.join("out")).into_iter().flatten().flatten().for_each(|entry| {
                add(&entry, unit.file_name().and_then(|n| n.to_str()));
            });
        }
        for unit in &self.loose {
            let ids: HashSet<(u64, u64)> =
                unit.paths.iter().filter_map(|path| fs::metadata(path).ok()).map(|m| (m.dev(), m.ino())).collect();
            let hashes: Vec<&String> = files.iter().filter(|(id, _)| ids.contains(id)).map(|(_, hash)| hash).collect();
            if hashes.is_empty() {
                let names = if unit.doc { &mut found.doc_names } else { &mut found.names };
                names.extend(unit.names.iter().map(String::as_str));
            }
            found.hashes.extend(hashes.into_iter().cloned());
        }
        found
    }
}

/// The units of the layout of cargo 1.100 under a profile's `build`: `build/<package>/<hash>`, each a real directory, with
/// the package's directory. A symlink is neither.
fn split_units(build: &Path) -> Vec<(PathBuf, PathBuf)> {
    let real_dir = |entry: &fs::DirEntry| entry.file_type().is_ok_and(|t| t.is_dir());
    // `build` itself, too: a symlink there may lead out of `target`.
    if !fs::symlink_metadata(build).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let packages = fs::read_dir(build).into_iter().flatten().flatten().filter(real_dir);
    let mut units = Vec::new();
    for package in packages {
        let children = fs::read_dir(package.path()).into_iter().flatten().flatten();
        for unit in children.filter(real_dir).filter(|unit| unit.file_name().to_str().is_some_and(is_hash)) {
            units.push((package.path(), unit.path()));
        }
    }
    units
}

/// The hashes one cargo command's messages use. Anything that isn't a message is skipped, as cargo's own output can be
/// mixed in. Errors when the stream has no `build-finished`, or one that isn't `success: true`, as a failed or cut-short
/// command doesn't name every unit; and when no unit is named, as then the command did not run, or cargo's messages are not
/// what this knows.
pub(crate) fn used(source: &str, reader: impl BufRead) -> Result<Used, Failure> {
    let mut used = Used::default();
    let mut units = 0_usize;
    let (mut finished, mut failed) = (false, false);
    for line in reader.split(b'\n') {
        let line = line.map_err(|e| Failure::new(Kind::Prune, format!("{source}: {e}")))?;
        let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
        let (paths, built): (Vec<&str>, bool) = match message.get("reason").and_then(Value::as_str) {
            Some("compiler-artifact") => {
                let files = message.get("filenames").and_then(Value::as_array).into_iter().flatten();
                (files.chain(message.get("executable")).filter_map(Value::as_str).collect(), true)
            }
            Some("build-script-executed") => (message.get("out_dir").and_then(Value::as_str).into_iter().collect(), false),
            Some("build-finished") => {
                finished = true;
                failed |= message.get("success").and_then(Value::as_bool) != Some(true);
                continue;
            }
            _ => continue,
        };
        units += 1;
        let (mut loose, mut hashed) = (Vec::new(), false);
        for path in paths {
            let components: Vec<&str> = path.split(['/', '\\']).collect();
            for (at, component) in components.iter().enumerate() {
                // `build/<package>/<hash>/...` is a unit of cargo 1.100; a bare hash elsewhere is no unit's.
                let bare = (at >= 2 && components[at - 2] == "build" && is_hash(component)).then_some(*component);
                let hash = hash_of(component).or(bare);
                hashed |= hash.is_some();
                used.hashes.extend(hash.map(str::to_owned));
            }
            if built && path.rsplit(['/', '\\']).next().and_then(hash_of).is_none() {
                loose.push(PathBuf::from(path));
            }
        }
        // A unit with a hash in any file name is found by it; the rest by a link, or else by name.
        if !loose.is_empty() && !hashed {
            let package = message.get("package_id").and_then(Value::as_str).and_then(package_name);
            let target = message.get("target").and_then(|t| t.get("name")).and_then(Value::as_str);
            let names = package.into_iter().chain(target).map(|n| n.replace('-', "_")).collect();
            let doc = loose.iter().all(|path| is_doc_page(path));
            used.loose.push(Loose { paths: loose, names, doc });
        }
    }
    if failed {
        return Err(Failure::new(Kind::Prune, format!("{source}: a build failed: nothing was deleted")));
    }
    if !finished {
        return Err(Failure::new(Kind::Prune, format!("{source}: no build-finished message: cut short? nothing was deleted")));
    }
    if used.hashes.is_empty() && used.loose.iter().all(|unit| unit.names.is_empty()) {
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
    // A symlink is never followed: it may lead out of `target`, to what isn't ours to delete from.
    let real_dir = |dir: &Path| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
    if fs::symlink_metadata(profile).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(usage("a symlink: not followed".to_owned()));
    }
    let dirs: Vec<PathBuf> = UNITS.iter().map(|name| profile.join(name)).filter(|dir| real_dir(dir)).collect();
    if dirs.is_empty() {
        return Err(usage(format!("none of {} is in it: not a cargo profile's directory", UNITS.join(", "))));
    }
    let resolved = used.resolve(profile);
    let (mut paths, mut kept, mut matched) = (Vec::new(), 0, 0);
    let split = split_units(&profile.join("build"));
    for dir in dirs {
        for entry in fs::read_dir(&dir).map_err(|e| disk(&dir, e))? {
            let entry = entry.map_err(|e| disk(&dir, e))?;
            // A package's directory of cargo 1.100's layout is judged unit by unit, below.
            if split.iter().any(|(package, _)| *package == entry.path()) {
                continue;
            }
            // A name that isn't text, or has no hash, is not ours to judge.
            let name = entry.file_name();
            // Only a fingerprint says nothing of its unit's files: a `deps` or `build` entry of another hash is an old one.
            let by_name = || {
                if dir.file_name() != Some(std::ffi::OsStr::new(".fingerprint")) {
                    return None;
                }
                let krate = crate_of_entry(&name)?;
                Some(resolved.names.contains(krate.as_str()) || (resolved.doc_names.contains(krate.as_str()) && has_doc(&entry.path())))
            };
            match name.to_str().and_then(hash_of) {
                Some(hash) if used.hashes.contains(hash) || resolved.hashes.contains(hash) || by_name() == Some(true) => matched += 1,
                Some(_) => {
                    paths.push(entry.path());
                    continue;
                }
                None => {}
            }
            kept += 1;
        }
    }
    let mut packages: Vec<&PathBuf> = split.iter().map(|(package, _)| package).collect();
    packages.dedup();
    for package in packages {
        let (mut stale, mut all) = (Vec::new(), 0);
        let package_name = package.file_name().and_then(|n| n.to_str()).unwrap_or_default().replace('-', "_");
        for (_, unit) in split.iter().filter(|(p, _)| p == package) {
            all += 1;
            let hash = unit.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            // A unit that cargo reported by no hash and no link is known by its package's name; only a doc unit says what it is.
            let by_name = resolved.names.contains(package_name.as_str())
                || (resolved.doc_names.contains(package_name.as_str()) && has_doc(&unit.join("fingerprint")));
            if used.hashes.contains(hash) || resolved.hashes.contains(hash) || by_name {
                matched += 1;
            } else {
                stale.push(unit.clone());
            }
        }
        kept += all - stale.len();
        // Nothing else in it: the package's directory goes with its units.
        let others = fs::read_dir(package).map_err(|e| disk(package, e))?.count();
        if stale.len() == all && others == all {
            paths.push(package.clone());
        } else {
            paths.extend(stale);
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
        assert!(used.loose.is_empty());
        assert_eq!(used.hashes, HashSet::from([A.to_owned(), B.to_owned(), "1111111111111111".to_owned()]));
    }

    #[test]
    fn no_message_is_no_answer() {
        for text in [
            "",
            "not json\n",
            "{\"reason\":\"build-finished\",\"success\":true}\n",
            "{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo.rlib\"]}\n{\"reason\":\"build-finished\",\"success\":true}\n",
        ] {
            assert_eq!(messages(text).expect_err(text).kind, Kind::Prune, "{text}");
        }
    }

    #[test]
    fn a_failed_or_cut_short_stream_is_no_answer() {
        let artifact = format!("{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n");
        let failed = format!("{artifact}{{\"reason\":\"build-finished\",\"success\":false}}\n");
        for text in [failed, artifact.clone(), format!("{artifact}{{\"reason\":\"build-fini")] {
            assert_eq!(messages(&text).expect_err(&text).kind, Kind::Prune, "{text}");
        }
    }

    #[test]
    fn reads_a_package_name() {
        for (id, name) in [
            ("path+file:///w/ci-setup#0.2.0", Some("ci-setup")),
            ("path+file:///w/ci-setup#ci-setup@0.2.0", Some("ci-setup")),
            ("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0", Some("serde")),
            ("serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)", Some("serde")),
        ] {
            assert_eq!(package_name(id), name, "{id}");
        }
    }

    /// Cargo reports an example's, a doc unit's and a cdylib's files by a path with no hash. Their fingerprints stay,
    /// and a unit of another name with another hash still goes.
    #[test]
    fn units_reported_without_a_hash_keep_their_entries() {
        let root = tempdir("loose");
        let profile = root.join("debug");
        for path in [
            format!("deps/ex-{B}"),
            format!("deps/ex-{A}"),
            format!("deps/libplug-{B}.so"),
            format!(".fingerprint/ex-{B}/example-ex"),
            format!(".fingerprint/my-docs-{B}/doc-my-docs"),
            format!(".fingerprint/plug-{B}/lib-plug"),
            format!(".fingerprint/other-{B}/lib-other"),
            ".fingerprint/my-docs-3333333333333333/lib-my-docs".to_owned(),
            format!(".fingerprint/keep-{A}/lib-keep"),
        ] {
            fs::create_dir_all(profile.join(&path).parent().expect("parent")).expect("dir");
            fs::write(profile.join(path), "x").expect("write");
        }
        let unit = |package: &str, target: &str, file: &str| {
            format!(
                "{{\"reason\":\"compiler-artifact\",\"package_id\":\"{package}\",\"target\":{{\"name\":\"{target}\"}},\"filenames\":[\"{file}\"]}}\n"
            )
        };
        let text = format!(
            "{}{}{}{}{{\"reason\":\"build-finished\",\"success\":true}}\n",
            unit("path+file:///w/p#0.1.0", "ex", &format!("{}/examples/ex", profile.display())),
            unit("path+file:///w/p#my-docs@0.1.0", "my-docs", "/w/target/doc/my_docs/index.html"),
            unit("path+file:///w/p#plug@0.1.0", "plug", "/w/target/debug/libplug.so"),
            unit("registry+https://x/index#keep@1.0.0", "keep", &format!("/w/target/debug/deps/libkeep-{A}.rlib")),
        );
        let used = messages(&text).expect("used");
        let stale = find(&profile, &used).expect("find");
        let mut names: Vec<_> = stale.paths.iter().map(|p| p.strip_prefix(&profile).expect("under").display().to_string()).collect();
        names.sort();
        // `deps` is judged by hash alone: with no link, a file of these units that nothing else names goes.
        let want = [".fingerprint/my-docs-3333333333333333".to_owned(), format!(".fingerprint/other-{B}")];
        assert_eq!(names, [&want[..], &[format!("deps/ex-{B}"), format!("deps/libplug-{B}.so")]].concat());
    }

    /// A cdylib's old files in `deps` and `build` go; only its `.fingerprint` is kept by name. Its current file in
    /// `deps` is the one the `target/debug` file links to.
    #[test]
    fn a_name_keeps_only_a_fingerprint() {
        let root = tempdir("by-name");
        let profile = root.join("debug");
        for path in [
            format!("deps/libplug-{A}.so"),
            format!("deps/libplug-{B}.so"),
            format!("deps/plug-{B}"),
            format!("build/plug-{B}/output"),
            format!(".fingerprint/plug-{B}/lib-plug"),
        ] {
            fs::create_dir_all(profile.join(&path).parent().expect("parent")).expect("dir");
            fs::write(profile.join(path), "x").expect("write");
        }
        // Not linked, as on a disk that can't: the unit is known by name.
        let unit = format!(
            "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#plug@0.1.0\",\"target\":{{\"name\":\"plug\"}},\"filenames\":[\"{}/libplug.so\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n",
            profile.display()
        );
        let used = messages(&format!("{unit}{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n")).expect("used");
        let mut names: Vec<_> = find(&profile, &used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.strip_prefix(&profile).expect("under").display().to_string())
            .collect();
        names.sort();
        assert_eq!(names, [format!("build/plug-{B}"), format!("deps/libplug-{B}.so"), format!("deps/plug-{B}")]);
        assert!(profile.join(format!(".fingerprint/plug-{B}")).exists());
    }

    /// A cdylib built in a directory called `doc` is a library, not a page.
    #[test]
    fn a_directory_called_doc_does_not_make_a_doc_unit() {
        for (path, doc) in [
            ("/w/doc/app/target/debug/libplug.so", false),
            ("/w/doc/app/target/debug/plug.dll", false),
            ("/w/target/doc/plug/index.html", true),
            ("/w/target/x86_64-unknown-linux-gnu/doc/plug/index.html", true),
            ("/w/target/debug/plug/index.html", false),
        ] {
            assert_eq!(is_doc_page(Path::new(path)), doc, "{path}");
        }
        let unit = "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#plug@0.1.0\",\"target\":{\"name\":\"plug\"},\"filenames\":[\"/w/doc/app/target/debug/libplug.so\"]}\n";
        let text = format!(
            "{unit}{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n{{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        assert!(!messages(&text).expect("used").loose[0].doc);
    }

    /// Every command's `build-finished` counts, not the last one's.
    #[test]
    fn every_command_of_a_stream_must_have_succeeded() {
        let artifact = format!("{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n");
        let (ok, bad) = ("{\"reason\":\"build-finished\",\"success\":true}\n", "{\"reason\":\"build-finished\",\"success\":false}\n");
        assert!(messages(&format!("{artifact}{ok}{artifact}{ok}")).is_ok());
        for text in [
            format!("{artifact}{bad}{artifact}{ok}"),
            format!("{artifact}{ok}{artifact}{bad}"),
            format!("{artifact}{ok}{artifact}{bad}{ok}"),
        ] {
            assert_eq!(messages(&text).expect_err(&text).kind, Kind::Prune, "{text}");
        }
    }

    /// An example is uplifted to `examples/` as a hard link of the file in `deps`.
    #[test]
    fn an_example_keeps_the_file_it_links_to() {
        let root = tempdir("example");
        let profile = profile(&root);
        fs::create_dir_all(profile.join("examples")).expect("dir");
        fs::write(profile.join(format!("deps/ex-{B}")), "new").expect("write");
        fs::write(profile.join("deps/ex-3333333333333333"), "old").expect("write");
        fs::hard_link(profile.join(format!("deps/ex-{B}")), profile.join("examples/ex")).expect("link");
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#0.1.0\",\"target\":{{\"name\":\"ex\"}},\"filenames\":[\"{0}/examples/ex\"],\"executable\":\"{0}/examples/ex\"}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n",
            profile.display()
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.loose.len(), 1);
        let names: Vec<_> = find(&profile, &used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"ex-3333333333333333".to_owned()), "{names:?}");
        assert!(!names.contains(&format!("ex-{B}")), "{names:?}");
    }

    #[test]
    fn a_symlink_is_never_followed() {
        let root = tempdir("symlink");
        let profile = profile(&root);
        let outside = root.join("outside");
        fs::create_dir_all(&outside).expect("dir");
        fs::write(outside.join(format!("libfoo-{B}.rlib")), "x").expect("write");
        fs::remove_dir_all(profile.join("build")).expect("remove");
        std::os::unix::fs::symlink(&outside, profile.join("build")).expect("symlink");
        let stale = find(&profile, &hashes([A])).expect("find");
        assert!(stale.paths.iter().all(|p| !p.starts_with(profile.join("build"))));
        stale.delete().expect("delete");
        assert!(outside.join(format!("libfoo-{B}.rlib")).exists());
        let link = root.join("link");
        std::os::unix::fs::symlink(&profile, &link).expect("symlink");
        assert_eq!(find(&link, &hashes([A])).err().expect("refused").kind, Kind::Usage);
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
        Used { hashes: hashes.map(str::to_owned).into(), loose: Vec::new() }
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
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n",
            profile.display()
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.loose.len(), 1);
        let names: Vec<_> = find(&profile, &used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"app-3333333333333333".to_owned()) && !names.contains(&"app-2222222222222222".to_owned()), "{names:?}");
    }

    /// Makes files, and their directories.
    fn touch(profile: &Path, paths: &[String]) {
        for path in paths {
            fs::create_dir_all(profile.join(path).parent().expect("parent")).expect("dir");
            fs::write(profile.join(path), "x").expect("write");
        }
    }

    fn deleted(profile: &Path, used: &Used) -> Vec<String> {
        let mut names: Vec<_> = find(profile, used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.strip_prefix(profile).expect("under").display().to_string())
            .collect();
        names.sort();
        names
    }

    const C: &str = "2222222222222222";

    /// Cargo 1.100: `build/<package>/<hash>/{fingerprint,out,run}`, with no `deps` and no `.fingerprint`.
    #[test]
    fn the_layout_of_cargo_1_100_is_judged_by_the_hash_dir() {
        let root = tempdir("split");
        let profile = root.join("debug");
        touch(
            &profile,
            &[
                format!("build/foo/{A}/out/libfoo-{A}.rlib"),
                format!("build/foo/{A}/fingerprint/lib-foo"),
                format!("build/foo/{B}/out/libfoo-{B}.rlib"),
                format!("build/foo/{C}/run/stdout"),
                format!("build/old/{B}/out/libold-{B}.rlib"),
                format!("build/old-too/{B}/out/x"),
                format!("build/old-too/{C}/out/x"),
                "build/foo/notes".to_owned(),
                "build/loose-file".to_owned(),
                "incremental/foo-1abc/s-1.lock".to_owned(),
                "examples/ex".to_owned(),
            ],
        );
        // `build/foo` has a file of its own, so only its stale units go; `old` has nothing else and goes whole.
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/build/foo/{A}/out/libfoo-{A}.rlib\"]}}\n\
             {{\"reason\":\"build-script-executed\",\"out_dir\":\"/t/debug/build/foo/{C}/out\"}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/build/old-too/{C}/out/x\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.hashes, HashSet::from([A.to_owned(), C.to_owned()]));
        let stale = find(&profile, &used).expect("find");
        let mut names: Vec<_> = stale.paths.iter().map(|p| p.strip_prefix(&profile).expect("under").display().to_string()).collect();
        names.sort();
        assert_eq!(names, [format!("build/foo/{B}"), "build/old".to_owned(), format!("build/old-too/{B}")]);
        // `notes`, `loose-file` and the units in use; `incremental` and `examples` are not looked at.
        assert_eq!(stale.kept(), 4);
        let (count, bytes) = stale.delete().expect("delete");
        assert_eq!((count, bytes), (3, 3));
        assert!(profile.join(format!("build/foo/{A}/out")).exists() && profile.join("build/foo/notes").exists());
        assert!(profile.join(format!("build/old-too/{C}")).exists() && !profile.join("build/old").exists());
        assert!(profile.join("incremental/foo-1abc/s-1.lock").exists() && profile.join("examples/ex").exists());
    }

    /// A bare hash is a unit's only under `build/<package>/`: a project directory named like one is not.
    #[test]
    fn a_bare_hash_outside_a_unit_directory_names_nothing() {
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/{B}/target/debug/libfoo-{A}.rlib\",\"/w/build/{B}/x\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.hashes, HashSet::from([A.to_owned()]));
        let only_bare = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/{B}/target/debug/foo\"]}}\n{{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        assert_eq!(messages(&only_bare).expect_err("no unit is named").kind, Kind::Prune);
    }

    /// Both layouts in one directory, as when an entry saved by one cargo is used by the next.
    #[test]
    fn a_directory_may_hold_both_layouts() {
        let root = tempdir("both");
        let profile = root.join("debug");
        touch(
            &profile,
            &[
                format!("deps/libfoo-{A}.rlib"),
                format!("deps/libfoo-{B}.rlib"),
                format!(".fingerprint/foo-{B}/lib-foo"),
                format!("build/foo-{B}/output"),
                format!("build/foo/{A}/out/x"),
                format!("build/foo/{B}/out/x"),
            ],
        );
        let names = deleted(&profile, &hashes([A]));
        assert_eq!(
            names,
            [format!(".fingerprint/foo-{B}"), format!("build/foo-{B}"), format!("build/foo/{B}"), format!("deps/libfoo-{B}.rlib")]
        );
    }

    /// Detected from the directory, so a layout of one profile doesn't decide for another.
    #[test]
    fn each_profile_directory_has_its_own_layout() {
        let root = tempdir("per-profile");
        touch(&root.join("debug"), &[format!("deps/libfoo-{A}.rlib"), format!("deps/libfoo-{B}.rlib")]);
        touch(&root.join("release"), &[format!("build/foo/{A}/out/x"), format!("build/foo/{B}/out/x")]);
        assert_eq!(deleted(&root.join("debug"), &hashes([A])), [format!("deps/libfoo-{B}.rlib")]);
        assert_eq!(deleted(&root.join("release"), &hashes([A])), [format!("build/foo/{B}")]);
    }

    #[test]
    fn nothing_that_matches_in_the_new_layout_is_exit_10() {
        let root = tempdir("split-nothing");
        touch(&root.join("debug"), &[format!("build/foo/{A}/out/x"), format!("build/bar/{B}/out/x")]);
        let err = find(&root.join("debug"), &hashes([C])).err().expect("refused");
        assert_eq!(err.kind, Kind::Prune);
        assert!(root.join(format!("debug/build/foo/{A}/out/x")).exists());
    }

    /// A symlink as a package, a unit or `build` itself is not followed: the target outside is never deleted.
    #[test]
    fn symlinks_in_the_new_layout_are_not_followed() {
        let root = tempdir("split-symlink");
        let profile = root.join("debug");
        touch(&profile, &[format!("build/foo/{A}/out/x"), format!("build/foo/{B}/out/x")]);
        touch(&root, &[format!("outside/foo/{B}/out/x"), "outside-unit/out/x".to_owned()]);
        std::os::unix::fs::symlink(root.join("outside"), profile.join("build/linked")).expect("symlink");
        std::os::unix::fs::symlink(root.join("outside-unit"), profile.join(format!("build/foo/{C}"))).expect("symlink");
        let stale = find(&profile, &hashes([A])).expect("find");
        assert_eq!(stale.paths, [profile.join(format!("build/foo/{B}"))]);
        stale.delete().expect("delete");
        assert!(root.join(format!("outside/foo/{B}/out/x")).exists() && root.join("outside-unit/out/x").exists());
        let linked = root.join("release");
        std::os::unix::fs::symlink(&profile, &linked).expect("symlink");
        assert_eq!(find(&linked, &hashes([A])).err().expect("refused").kind, Kind::Usage);
        // `build` as a symlink is skipped, and what is in `deps` is still judged.
        let other = root.join("other");
        touch(&other, &[format!("deps/libfoo-{A}.rlib"), format!("deps/libfoo-{B}.rlib")]);
        std::os::unix::fs::symlink(root.join("outside"), other.join("build")).expect("symlink");
        assert_eq!(deleted(&other, &hashes([A])), [format!("deps/libfoo-{B}.rlib")]);
        find(&other, &hashes([A])).expect("find").delete().expect("delete");
        assert!(root.join(format!("outside/foo/{B}/out/x")).exists());
    }

    /// A binary, an example and a cdylib are reported by a path with no hash: found through the hard link into `out`.
    #[test]
    fn a_file_without_a_hash_keeps_the_unit_it_links_to_in_the_new_layout() {
        let root = tempdir("split-link");
        let profile = root.join("debug");
        touch(
            &profile,
            &[format!("build/app/{A}/out/app-{A}"), format!("build/app/{B}/out/app-{B}"), format!("build/plug/{C}/out/libplug.so")],
        );
        fs::hard_link(profile.join(format!("build/app/{A}/out/app-{A}")), profile.join("app")).expect("link");
        fs::hard_link(profile.join(format!("build/plug/{C}/out/libplug.so")), profile.join("libplug.so")).expect("link");
        let unit = |package: &str, target: &str, file: &str| {
            format!(
                "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#{package}@0.1.0\",\"target\":{{\"name\":\"{target}\"}},\"filenames\":[\"{}/{file}\"]}}\n",
                profile.display()
            )
        };
        let text = format!(
            "{}{}{{\"reason\":\"build-finished\",\"success\":true}}\n",
            unit("app", "app", "app"),
            unit("plug", "plug", "libplug.so")
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.loose.len(), 2);
        assert_eq!(deleted(&profile, &used), [format!("build/app/{B}")]);
    }

    /// With no link, and for a doc unit, the package's name decides: a package keeps all its units, a doc unit its doc ones.
    #[test]
    fn a_unit_with_no_hash_and_no_link_is_kept_by_its_package_name() {
        let root = tempdir("split-name");
        let profile = root.join("debug");
        touch(
            &profile,
            &[
                format!("build/cd-lib/{A}/out/libcd_lib.so"),
                format!("build/cd-lib/{B}/out/x"),
                format!("build/my-docs/{A}/fingerprint/doc-lib-my_docs"),
                format!("build/my-docs/{B}/fingerprint/lib-my_docs"),
                format!("build/other/{B}/out/x"),
                format!("build/keep/{C}/out/x"),
            ],
        );
        let unit = |package: &str, file: &str| {
            format!(
                "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#{package}@0.1.0\",\"target\":{{\"name\":\"{package}\"}},\"filenames\":[\"{file}\"]}}\n"
            )
        };
        let text = format!(
            "{}{}{}{{\"reason\":\"build-finished\",\"success\":true}}\n",
            unit("cd-lib", "/w/target/debug/libcd_lib.so"),
            unit("my-docs", "/w/target/doc/my_docs/index.html"),
            unit("keep", &format!("/w/target/debug/build/keep/{C}/out/libkeep-{C}.rlib")),
        );
        let used = messages(&text).expect("used");
        // Not linked: `cd-lib` is known by its name, so its units stay; a doc unit keeps only its `doc-*` one.
        assert_eq!(deleted(&profile, &used), [format!("build/my-docs/{B}"), "build/other".to_owned()]);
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
