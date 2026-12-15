//! `ci-setup recover -- <command…>`: runs a cargo step, and when it fails with a known broken-cache signature,
//! applies that signature's narrow fix once and retries once, instead of `cargo clean` and a cold rebuild. Any other
//! failure, an ordinary compile error or a failing test, ends as it would have, with its own exit status.
//!
//! [`TABLE`] lists the signatures, most fundamental first (a full disk causes the others' symptoms), with each fix and
//! the paths it touches. [`Scan`] matches the step's stderr one line at a time while it streams through, and
//! [`recover`] is the run, fix, retry loop over a [`World`]: both are pure. Only [`Real`] runs commands and removes
//! paths, and only inside the target dir (`CARGO_TARGET_DIR`, else `target` at the repository's root), never through a
//! symlink.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::say;

/// When a fix is followed by a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    /// After the fix, once.
    Once,
    /// Once, and only if the fix freed space.
    IfFreed,
    /// Never: the fix only says what is wrong.
    Never,
}

/// One row of the table: what is matched, what is done, and where.
pub(crate) struct Row {
    pub(crate) name: &'static str,
    pub(crate) signature: &'static str,
    pub(crate) fix: &'static str,
    pub(crate) touches: &'static str,
    pub(crate) retry: Retry,
}

/// The signatures in the order they are matched: the first that matches wins. The README's table is this one.
pub(crate) const TABLE: &[Row] = &[
    Row {
        name: "no-space",
        signature: "No space left on device",
        fix: "prune every incremental/, and each target/<triple>/ untouched since target-cap's stamp",
        touches: "<target>/[<triple>/]<profile>/incremental, <target>/<triple>",
        retry: Retry::IfFreed,
    },
    Row {
        name: "missing-target",
        signature: "error[E0463]: can't find crate for `core`, `std` or `alloc`",
        fix: "none: names `rustup target add <triple>`",
        touches: "nothing",
        retry: Retry::Never,
    },
    Row {
        name: "stale-crate",
        signature: "error[E0460] found possibly newer version of crate, error[E0786] invalid metadata",
        fix: "`cargo clean -p` each crate named, not the toolchain's own, in the step's profile",
        touches: "what `cargo clean -p <crate>` removes",
        retry: Retry::Once,
    },
    Row {
        name: "incremental",
        signature: "an ICE or a panic, with rustc_incremental or the dep graph; failed to write bytecode",
        fix: "delete every incremental/",
        touches: "<target>/[<triple>/]<profile>/incremental",
        retry: Retry::Once,
    },
    Row {
        name: "doc",
        signature: "rustdoc's invalid template, a trait.impl file, an error that failed to modify doc/",
        fix: "delete every doc/",
        touches: "<target>/doc, <target>/<triple>/doc",
        retry: Retry::Once,
    },
    Row {
        name: "lock",
        signature: "Blocking waiting for file lock",
        fix: "none: names who holds the lock, and leaves it",
        touches: "nothing",
        retry: Retry::Never,
    },
];

/// What a failed step's stderr matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Signature {
    NoSpace,
    /// The triple, if the log names it.
    MissingTarget(Option<String>),
    /// The crates named, without the toolchain's own.
    StaleCrate(Vec<String>),
    Incremental,
    Doc,
    Lock,
}

impl Signature {
    pub(crate) fn row(&self) -> &'static Row {
        let index = match self {
            Self::NoSpace => 0,
            Self::MissingTarget(_) => 1,
            Self::StaleCrate(_) => 2,
            Self::Incremental => 3,
            Self::Doc => 4,
            Self::Lock => 5,
        };
        &TABLE[index]
    }
}

/// More than any real error names; past it a crate is not remembered.
const MAX_CRATES: usize = 64;
/// The part of a line that is matched. A longer line still streams through whole.
const MAX_LINE: usize = 64 * 1024;

/// Crates that come with the toolchain: `cargo clean -p` can't touch them.
fn toolchain_crate(name: &str) -> bool {
    matches!(name, "std" | "core" | "alloc" | "proc_macro" | "test" | "compiler_builtins" | "panic_unwind" | "panic_abort")
}

/// What the lines seen so far matched: a few flags, the first triple, and the stale crates. Never the log itself.
#[derive(Debug, Default)]
#[expect(clippy::struct_excessive_bools, reason = "one flag a clue, read in the table's order")]
pub(crate) struct Scan {
    no_space: bool,
    missing_target: bool,
    triple: Option<String>,
    stale: bool,
    crates: Vec<String>,
    incremental_where: bool,
    incremental_what: bool,
    doc: bool,
    lock: bool,
    /// The line that has no end yet, up to `MAX_LINE` bytes.
    partial: Vec<u8>,
}

impl Scan {
    /// Takes the next bytes of the stream, in pieces of any size.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) {
        while let Some(end) = bytes.iter().position(|&b| b == b'\n') {
            self.keep(&bytes[..end]);
            self.end_line();
            bytes = &bytes[end + 1..];
        }
        self.keep(bytes);
    }

    fn keep(&mut self, bytes: &[u8]) {
        let room = MAX_LINE.saturating_sub(self.partial.len());
        self.partial.extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    fn end_line(&mut self) {
        let partial = std::mem::take(&mut self.partial);
        let text = String::from_utf8_lossy(&partial);
        self.line(text.strip_suffix('\r').unwrap_or(&text));
        self.partial = partial;
        self.partial.clear();
    }

    /// The stream ended: a last line without a newline counts too.
    pub(crate) fn finish(&mut self) -> Option<Signature> {
        if !self.partial.is_empty() {
            self.end_line();
        }
        self.signature()
    }

    fn line(&mut self, line: &str) {
        self.no_space |= line.contains("No space left on device");
        self.missing_target |= ["core", "std", "alloc"].iter().any(|name| {
            line.strip_prefix("error[E0463]: can't find crate for `").is_some_and(|rest| rest.starts_with(&format!("{name}`")))
        });
        if self.triple.is_none() {
            self.triple = uninstalled_triple(line);
        }
        if line.starts_with("error[E0460]") || line.starts_with("error[E0786]") {
            self.stale = true;
            for name in quoted_names(line) {
                if !toolchain_crate(name) && !self.crates.iter().any(|c| c == name) && self.crates.len() < MAX_CRATES {
                    self.crates.push(name.to_owned());
                }
            }
        }
        let bytecode = line.contains("failed to write bytecode");
        self.incremental_where |= bytecode || ["rustc_incremental", "dep graph", "dep_graph", "dep-graph"].iter().any(|s| line.contains(s));
        self.incremental_what |= bytecode || ["internal compiler error", "panicked"].iter().any(|s| line.contains(s));
        self.doc |= line.contains("invalid template") || line.contains("trait.impl") || failed_on_doc(line);
        self.lock |= line.contains("Blocking waiting for file lock");
    }

    /// The first row of the table that the lines so far match.
    pub(crate) fn signature(&self) -> Option<Signature> {
        if self.no_space {
            Some(Signature::NoSpace)
        } else if self.missing_target {
            Some(Signature::MissingTarget(self.triple.clone()))
        } else if self.stale {
            Some(Signature::StaleCrate(self.crates.clone()))
        } else if self.incremental_where && self.incremental_what {
            Some(Signature::Incremental)
        } else if self.doc {
            Some(Signature::Doc)
        } else if self.lock {
            Some(Signature::Lock)
        } else {
            None
        }
    }
}

/// What a whole stderr matches.
#[cfg(test)]
pub(crate) fn classify(text: &str) -> Option<Signature> {
    let mut scan = Scan::default();
    scan.feed(text.as_bytes());
    scan.finish()
}

/// The `x` of "the `x` target may not be installed".
fn uninstalled_triple(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(start) = rest.find("the `") {
        rest = &rest[start + 5..];
        let end = rest.find('`')?;
        if end > 0 && rest[end..].starts_with("` target may not be installed") {
            return Some(rest[..end].to_owned());
        }
    }
    None
}

/// Each `` `name` `` of letters, digits, `_` and `-`, left to right, as `grep -o` finds them.
fn quoted_names(line: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut from = 0;
    while let Some(open) = line[from..].find('`').map(|i| from + i) {
        let Some(close) = line[open + 1..].find('`').map(|i| open + 1 + i) else { break };
        let name = &line[open + 1..close];
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            names.push(name);
            from = close + 1;
        } else {
            from = close;
        }
    }
    names
}

/// An error line that failed to do something to a path with a `doc` directory, after saying so.
fn failed_on_doc(line: &str) -> bool {
    if !line.starts_with("error") {
        return false;
    }
    let said = ["failed to", "couldn't", "could not"].iter().filter_map(|p| line.find(p).map(|i| i + p.len())).min();
    let Some(said) = said else { return false };
    line.as_bytes()[said..].windows(5).any(|w| matches!(w[0], b'/' | b'\\') && &w[1..4] == b"doc" && matches!(w[4], b'/' | b'\\'))
}

/// What the loop needs from the world: a run of the step, and a fix.
pub(crate) trait World {
    /// Runs the step: its exit status, and the signature its stderr matched.
    fn run(&mut self) -> (u8, Option<Signature>);
    /// Applies a signature's fix, or says what is wrong. Whether it is worth a retry.
    fn fix(&mut self, signature: &Signature) -> bool;
}

/// Runs, and on a listed signature fixes once and retries once. The status is the step's, or the retry's.
pub(crate) fn recover(world: &mut impl World) -> u8 {
    let (status, signature) = world.run();
    if status == 0 {
        return status;
    }
    let Some(signature) = signature else { return status };
    let fixed = world.fix(&signature);
    if !fixed || signature.row().retry == Retry::Never {
        return status;
    }
    world.run().0
}

/// The cargo profile the step builds with, or none for `dev`: `cargo clean -p` cleans only `dev` unless given
/// `--profile`. Stops at `--` (rustc's flags follow); in nextest `--profile` is nextest's own, so there only
/// `--cargo-profile` counts.
pub(crate) fn step_profile(args: &[OsString]) -> Option<String> {
    let (mut profile, mut nextest, mut prev) = (None, false, String::new());
    for arg in args {
        let arg = arg.to_string_lossy();
        if arg == "--" {
            break;
        }
        nextest |= arg == "nextest";
        match prev.as_str() {
            "--cargo-profile" => profile = Some(arg.to_string()),
            "--profile" if !nextest => profile = Some(arg.to_string()),
            _ => {}
        }
        if let Some(value) = arg.strip_prefix("--cargo-profile=") {
            profile = Some(value.to_owned());
        } else if let Some(value) = arg.strip_prefix("--profile=").filter(|_| !nextest) {
            profile = Some(value.to_owned());
        } else if arg == "--release" || arg == "-r" {
            profile = Some("release".to_owned());
        }
        prev = arg.into_owned();
    }
    profile
}

/// The step as it really runs, and the fixes as they really touch the target dir.
pub(crate) struct Real {
    pub(crate) command: Vec<OsString>,
    pub(crate) target: PathBuf,
}

impl Real {
    pub(crate) fn new(command: Vec<OsString>) -> Self {
        Self { command, target: target_dir() }
    }

    fn shown(&self) -> String {
        self.command.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ")
    }
}

impl World for Real {
    /// Stdout goes straight through; stderr goes through as it comes and is matched on the way.
    fn run(&mut self) -> (u8, Option<Signature>) {
        let Some((program, args)) = self.command.split_first() else { return (2, None) };
        let child = Command::new(program).args(args).stderr(Stdio::piped()).spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                say::log(&format!("recover: can't run {}: {e}", program.to_string_lossy()));
                // What a shell gives for a command it can't run.
                return (127, None);
            }
        };
        let mut scan = Scan::default();
        if let Some(mut stderr) = child.stderr.take() {
            let (mut buf, mut out) = ([0; 8192], io::stderr().lock());
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        // Ours fails only if our own stderr is gone: the step still runs to its end.
                        drop(out.write_all(&buf[..n]).and_then(|()| out.flush()));
                        scan.feed(&buf[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let status = match child.wait() {
            Ok(status) => exit_status(status),
            Err(e) => {
                say::log(&format!("recover: waiting for {}: {e}", program.to_string_lossy()));
                1
            }
        };
        (status, if status == 0 { None } else { scan.finish() })
    }

    fn fix(&mut self, signature: &Signature) -> bool {
        let row = signature.row();
        let name = row.name;
        say::log(&format!("recover: {name} ({}): {}; touches {}", row.signature, row.fix, row.touches));
        let retry = match signature {
            Signature::MissingTarget(triple) => {
                let triple = triple.as_deref().unwrap_or("<triple>");
                say::log(&format!(
                    "recover: the standard library for {triple} is missing: rustup target add {triple}; not cleaning, not retrying"
                ));
                false
            }
            Signature::Lock => {
                say::log("recover: a cargo file lock was held; holders:");
                lock_holders(&self.target);
                say::log("recover: the lock is left in place; not retrying");
                false
            }
            Signature::StaleCrate(crates) if crates.is_empty() => {
                say::log("recover: stale metadata in toolchain crates only: rustup toolchain install; not retrying");
                false
            }
            Signature::StaleCrate(crates) => {
                clean(step_profile(&self.command).as_deref(), crates);
                true
            }
            Signature::Incremental | Signature::Doc => {
                let dir = if *signature == Signature::Doc { "doc" } else { "incremental" };
                let found = dirs_named(&self.target, dir);
                if found.is_empty() {
                    say::log(&format!("recover: no {dir} dir under {}; not retrying", self.target.display()));
                    return false;
                }
                remove(&self.target, &found)
            }
            Signature::NoSpace => free_space(&self.target),
        };
        if retry {
            say::log(&format!("recover: {name}: retrying once: {}", self.shown()));
        }
        retry
    }
}

/// A code that fits an exit status as it is; anything out of range (Windows allows more than 255) is 1, never masked
/// into a smaller number: 256 must not become 0.
fn exit_code(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}

/// The step's exit code, or a shell's 128 + the signal that ended it.
fn exit_status(status: std::process::ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return exit_code(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return u8::try_from(128 + (signal & 0x7f)).unwrap_or(1);
        }
    }
    1
}

/// `CARGO_TARGET_DIR`, else `target` at the repository's root, else in the current directory. Absolute.
/// Shared with `prune --cap` (`cap.rs`).
pub(crate) fn target_dir() -> PathBuf {
    let here = std::env::current_dir().unwrap_or_default();
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR").filter(|d| !d.is_empty()) {
        return here.join(dir);
    }
    let top = Command::new("git").args(["rev-parse", "--show-toplevel"]).stderr(Stdio::null()).output();
    let top = top.ok().filter(|o| o.status.success()).and_then(|o| String::from_utf8(o.stdout).ok());
    let root = top.map(|t| PathBuf::from(t.trim_end_matches(['\n', '\r']))).filter(|t| !t.as_os_str().is_empty());
    root.unwrap_or(here).join("target")
}

/// A real directory, not a symlink to one.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Every directory of this name one to three levels down: `target/<name>`, `target/<profile>/<name>`,
/// `target/<triple>/<profile>/<name>`. Not inside one found, and never through a symlink.
fn dirs_named(target: &Path, name: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, name: &str, depth: u32, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if !is_real_dir(&path) {
                continue;
            }
            if path.file_name().is_some_and(|n| n == name) {
                found.push(path);
            } else if depth < 3 {
                walk(&path, name, depth + 1, found);
            }
        }
    }
    let mut found = Vec::new();
    if is_real_dir(target) {
        walk(target, name, 1, &mut found);
    }
    found
}

/// Removes each path that lies inside the target dir, when that is a real directory. Whether any was removed.
fn remove(target: &Path, paths: &[PathBuf]) -> bool {
    if !is_real_dir(target) {
        say::log(&format!("recover: not touching {}: not a directory, or a symlink", target.display()));
        return false;
    }
    let mut removed = false;
    for path in paths {
        let inside = path.strip_prefix(target).is_ok_and(|rest| rest.components().all(|c| matches!(c, Component::Normal(_))));
        if !inside || path == target {
            say::log(&format!("recover: not removing {}: outside {}", path.display(), target.display()));
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(path) else { continue };
        say::log(&format!("recover: removing {}", path.display()));
        // `remove_dir_all` doesn't follow symlinks.
        let result = if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        match result {
            Ok(()) => removed = true,
            Err(e) => say::log(&format!("recover: could not remove {}: {e}", path.display())),
        }
    }
    removed
}

/// `cargo clean -p` for each crate, in the step's profile. A crate's name has `_` where its package may have `-`.
fn clean(profile: Option<&str>, crates: &[String]) {
    let mut base = vec!["clean".to_owned()];
    if let Some(profile) = profile {
        base.extend(["--profile".to_owned(), profile.to_owned()]);
    }
    for name in crates {
        say::log(&format!("recover: cargo {} -p {name}", base.join(" ")));
        let cleaned = |package: &str| {
            let mut cargo = Command::new("cargo");
            cargo.args(&base).args(["-p", package]).stdout(Stdio::null()).stderr(Stdio::null());
            cargo.status().is_ok_and(|s| s.success())
        };
        if !(cleaned(name) || name.contains('_') && cleaned(&name.replace('_', "-"))) {
            say::log(&format!("recover: could not clean {name}"));
        }
    }
}

/// The bytes under a path, without following symlinks.
fn size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let entries = fs::read_dir(path).into_iter().flatten().filter_map(Result::ok);
    entries.map(|e| size(&e.path())).fold(0, u64::saturating_add)
}

/// Prunes every `incremental/` and each cross target this job didn't build. Whether that freed space.
fn free_space(target: &Path) -> bool {
    if !is_real_dir(target) {
        say::log(&format!("recover: not touching {}: not a directory, or a symlink; not retrying", target.display()));
        return false;
    }
    let before = size(target);
    let mut paths = dirs_named(target, "incremental");
    paths.extend(stale_triples(target));
    if !paths.is_empty() {
        remove(target, &paths);
    }
    let after = size(target);
    let df = Command::new("df").arg("-h").arg(target).stdin(Stdio::null()).stdout(Stdio::from(io::stderr())).status();
    drop(df);
    if after >= before {
        say::log("recover: the disk is full and pruning freed nothing; not retrying");
        return false;
    }
    say::log(&format!("recover: freed {} MiB", (before - after) / (1024 * 1024)));
    true
}

/// With target-cap.sh's stamp from the job's setup, each `target/<triple>` (a child holds a profile's `.fingerprint`)
/// with nothing in it modified since: a cross target this job didn't build.
fn stale_triples(target: &Path) -> Vec<PathBuf> {
    fn newer(path: &Path, stamp: std::time::SystemTime) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else { return false };
        if meta.modified().is_ok_and(|t| t > stamp) {
            return true;
        }
        meta.is_dir() && fs::read_dir(path).into_iter().flatten().filter_map(Result::ok).any(|e| newer(&e.path(), stamp))
    }
    let Ok(stamp) = fs::metadata(target.join(".target-cap-stamp")).and_then(|m| m.modified()) else { return Vec::new() };
    let Ok(entries) = fs::read_dir(target) else { return Vec::new() };
    let mut dirs: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).filter(|d| is_real_dir(d)).collect();
    dirs.sort();
    dirs.retain(|d| {
        let is_profile = fs::symlink_metadata(d.join(".fingerprint")).is_ok();
        let holds_profile =
            fs::read_dir(d).into_iter().flatten().filter_map(Result::ok).any(|e| fs::metadata(e.path().join(".fingerprint")).is_ok());
        !is_profile && holds_profile && !newer(d, stamp)
    });
    dirs
}

/// Says who holds cargo's locks under the target dir: `fuser`, else the cargo processes.
fn lock_holders(target: &Path) {
    let mut locks = Vec::new();
    let mut dirs = vec![(target.to_owned(), 1)];
    while let Some((dir, depth)) = dirs.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().filter_map(Result::ok) {
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == ".cargo-lock") {
                locks.push(path);
            } else if depth < 3 && is_real_dir(&path) {
                dirs.push((path, depth + 1));
            }
        }
    }
    let to_stderr = || Stdio::from(io::stderr());
    if !locks.is_empty() && Command::new("fuser").arg("-v").args(&locks).stdout(to_stderr()).status().is_ok() {
        return;
    }
    let pgrep = Command::new("pgrep").args(["-a", "-x", "cargo"]).stdout(to_stderr()).status();
    if !pgrep.is_ok_and(|s| s.success()) {
        say::log("recover: no cargo process found");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn is(text: &str, want: Option<Signature>) {
        assert_eq!(classify(text), want, "{text}");
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_table_is_in_the_order_of_the_signatures() {
        let all = [
            Signature::NoSpace,
            Signature::MissingTarget(None),
            Signature::StaleCrate(Vec::new()),
            Signature::Incremental,
            Signature::Doc,
            Signature::Lock,
        ];
        assert_eq!(all.len(), TABLE.len());
        for (i, signature) in all.iter().enumerate() {
            assert_eq!(signature.row().name, TABLE[i].name);
        }
        let names: Vec<_> = TABLE.iter().map(|r| r.name).collect();
        assert_eq!(names, ["no-space", "missing-target", "stale-crate", "incremental", "doc", "lock"]);
    }

    // One test per row of rust-build's table, "A broken target dir", with recover.test.sh's captured stderr.

    #[test]
    fn stale_crate_e0460_names_both_crates() {
        is(
            "   Compiling demo-core v0.1.0 (/w/crates/demo-core)\n\
             error[E0460]: found possibly newer version of crate `serde` which `demo_core` depends on\n  \
             --> crates/demo-server/src/lib.rs:3:5\n   |\n   = note: perhaps that crate needs to be recompiled?\n\
             error: could not compile `demo-server` (lib) due to 1 previous error\n",
            Some(Signature::StaleCrate(vec!["serde".into(), "demo_core".into()])),
        );
    }

    #[test]
    fn stale_crate_e0786_names_the_crate() {
        is(
            "error[E0786]: found invalid metadata files for crate `tokio`\n  |\n  \
             = note: failed to mmap file '/w/target/debug/deps/libtokio-0f3c.rlib'\n",
            Some(Signature::StaleCrate(vec!["tokio".into()])),
        );
    }

    #[test]
    fn stale_crate_of_the_toolchain_names_none() {
        is("error[E0460]: found possibly newer version of crate `std` which `core` depends on\n", Some(Signature::StaleCrate(vec![])));
    }

    #[test]
    fn incremental_from_a_panic_in_rustc_incremental() {
        is(
            "thread 'rustc' panicked at compiler/rustc_incremental/src/persist/save.rs:57:9:\nassertion failed: dep graph\n\
             error: the compiler unexpectedly panicked. this is a bug.\nnote: we would appreciate a bug report\n",
            Some(Signature::Incremental),
        );
    }

    #[test]
    fn incremental_from_an_ice() {
        is(
            "error: internal compiler error: encountered incremental compilation error with mir_built(...)\n  \
             = note: please follow the instructions below to create a bug report with the provided information\n  \
             = note: rustc_incremental: the dep-graph node was not found\n",
            Some(Signature::Incremental),
        );
    }

    #[test]
    fn incremental_from_bytecode() {
        is(
            "error: failed to write bytecode to /w/target/debug/deps/demo_core-9a1.demo_core.3c2-cgu.0.rcgu.bc: \
             No such file or directory (os error 2)\n",
            Some(Signature::Incremental),
        );
    }

    #[test]
    fn an_incremental_mention_without_a_crash_is_not() {
        is("note: rustc_incremental was here\n", None);
        is("thread 'main' panicked at src/lib.rs:1:1\n", None);
    }

    #[test]
    fn missing_target_with_and_without_its_triple() {
        is(
            "error[E0463]: can't find crate for `core`\n  |\n  = note: the `aarch64-apple-darwin` target may not be installed\n  \
             = help: consider downloading the target with `rustup target add aarch64-apple-darwin`\n",
            Some(Signature::MissingTarget(Some("aarch64-apple-darwin".into()))),
        );
        is("error[E0463]: can't find crate for `std`\n", Some(Signature::MissingTarget(None)));
        is("error[E0463]: can't find crate for `alloc`\n", Some(Signature::MissingTarget(None)));
    }

    #[test]
    fn doc_from_a_template_or_a_doc_dir() {
        // simee #1507: a truncated trait.impl file left rustdoc unable to parse it on the next run.
        is("error: invalid template: \"/w/target/doc/trait.impl/core/clone/trait.Clone.js\"\n", Some(Signature::Doc));
        is(
            "error: failed to create or modify \"/w/target/ci/doc/search-index.js\": Permission denied (os error 13)\n",
            Some(Signature::Doc),
        );
        is("error: couldn't read C:\\w\\target\\doc\\x.js\n", Some(Signature::Doc));
        is("error: /w/target/doc/x.js: failed to\n", None);
    }

    #[test]
    fn no_space() {
        is(
            "error: failed to write /w/target/debug/deps/libdemo_core-1.rmeta: No space left on device (os error 28)\n",
            Some(Signature::NoSpace),
        );
    }

    #[test]
    fn lock() {
        is("    Blocking waiting for file lock on build directory\nError: The operation was canceled.\n", Some(Signature::Lock));
    }

    #[test]
    fn the_most_fundamental_wins() {
        is(
            "error[E0460]: found possibly newer version of crate `a` which `b` depends on\nNo space left on device\n",
            Some(Signature::NoSpace),
        );
        is("    Blocking waiting for file lock\nerror: invalid template\n", Some(Signature::Doc));
    }

    #[test]
    fn ordinary_failures_are_none() {
        is(
            "error[E0308]: mismatched types\n --> crates/demo-core/src/lib.rs:1:14\n\
             error: could not compile `demo-core` (lib) due to 1 previous error\n",
            None,
        );
        is("error[E0463]: can't find crate for `serde_json`\n", None);
        is("error[E0463]: can't find crate for `core_foo`\n", None);
        is("        FAIL [   0.012s] demo-core clock::tests::advances\nerror: test run failed\n", None);
        is("", None);
        // Anchored at the line's start, as in recover.sh.
        is("  error[E0460]: found possibly newer version of crate `serde`\n", None);
    }

    #[test]
    fn names_in_backticks_as_grep_finds_them() {
        assert_eq!(quoted_names("`a` x `b-c` `d::e` `f`"), ["a", "b-c", "f"]);
        assert_eq!(quoted_names("`` `a`"), ["a"]);
        assert_eq!(quoted_names("`open"), Vec::<&str>::new());
    }

    #[test]
    fn a_line_is_matched_once_whole_and_kept_short() {
        let mut scan = Scan::default();
        scan.feed(&vec![b'x'; MAX_LINE * 3]);
        assert_eq!(scan.partial.len(), MAX_LINE);
        scan.feed(b" No space left on device\r\nerror[E0786]: `tokio`");
        assert!(scan.partial.starts_with(b"error"), "a new line starts empty");
        assert_eq!(scan.finish(), Some(Signature::StaleCrate(vec!["tokio".into()])));
    }

    #[test]
    fn remembers_a_bounded_number_of_crates() {
        let text = (0..MAX_CRATES * 2).map(|i| format!("error[E0786]: invalid metadata for crate `c{i}`")).collect::<Vec<_>>().join("\n");
        let Some(Signature::StaleCrate(crates)) = classify(&text) else { panic!("stale-crate") };
        assert_eq!(crates.len(), MAX_CRATES);
    }

    #[test]
    fn the_profile_of_the_step() {
        assert_eq!(step_profile(&os(&["cargo", "clippy", "--all-targets"])), None);
        assert_eq!(step_profile(&os(&["cargo", "clippy", "--profile", "ci", "--", "-D", "warnings"])).as_deref(), Some("ci"));
        assert_eq!(step_profile(&os(&["cargo", "build", "--profile=ci"])).as_deref(), Some("ci"));
        assert_eq!(
            step_profile(&os(&["cargo", "nextest", "run", "--cargo-profile", "ci", "--profile", "nextest-ci"])).as_deref(),
            Some("ci")
        );
        assert_eq!(step_profile(&os(&["cargo", "nextest", "run", "--profile=nextest-ci"])), None);
        assert_eq!(step_profile(&os(&["cargo", "nextest", "run", "--cargo-profile=ci"])).as_deref(), Some("ci"));
        assert_eq!(step_profile(&os(&["cargo", "build", "--release"])).as_deref(), Some("release"));
        assert_eq!(step_profile(&os(&["cargo", "build", "-r"])).as_deref(), Some("release"));
        assert_eq!(step_profile(&os(&["cargo", "clippy", "--", "--profile", "not-cargo"])), None);
    }

    #[test]
    fn finds_dirs_by_name_up_to_three_levels_and_not_through_a_link() {
        let dir = scratch("dirs-named");
        let target = dir.join("target");
        for path in ["debug/incremental/a", "x86_64-unknown-linux-gnu/ci/incremental", "a/b/c/incremental", "doc"] {
            fs::create_dir_all(target.join(path)).expect("mkdir");
        }
        fs::create_dir_all(dir.join("outside/incremental")).expect("mkdir");
        std::os::unix::fs::symlink(dir.join("outside"), target.join("linked")).expect("symlink");
        let found = dirs_named(&target, "incremental");
        assert_eq!(found, [target.join("debug/incremental"), target.join("x86_64-unknown-linux-gnu/ci/incremental")]);
        assert!(!remove(&target, &[dir.join("outside/incremental"), target.join("debug/../doc")]));
        assert!(dir.join("outside/incremental").is_dir() && target.join("doc").is_dir(), "nothing outside, nothing through ..");
        std::os::unix::fs::symlink(&target, dir.join("link")).expect("symlink");
        assert!(dirs_named(&dir.join("link"), "incremental").is_empty(), "never through a symlinked target dir");
        assert!(!remove(&dir.join("link"), &[dir.join("link/debug/incremental")]));
        assert!(target.join("debug/incremental").is_dir());
    }

    fn scratch(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found from target/debug/deps/<test>: cargo names it only to integration tests.
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/recover-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn an_exit_code_is_kept_or_is_1_never_masked() {
        for code in [0, 1, 42, 101, 255] {
            assert_eq!(exit_code(code), u8::try_from(code).expect("fits"));
        }
        for code in [256, 512, 0x1_0000, -1, i32::MAX, i32::MIN] {
            assert_eq!(exit_code(code), 1, "{code}");
        }
    }

    /// The loop and the matcher against a model: random runs, random logs, cut at random places.
    mod model {
        use super::*;

        struct Rng(u64);

        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }

            fn below(&mut self, n: usize) -> usize {
                usize::try_from(self.next() % n as u64).expect("small")
            }

            fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
                &items[self.below(items.len())]
            }
        }

        /// A world that does what it is told and counts what it is asked.
        struct Fake {
            statuses: Vec<u8>,
            signatures: Vec<Option<Signature>>,
            fixes_work: bool,
            runs: usize,
            fixes: usize,
        }

        impl World for Fake {
            fn run(&mut self) -> (u8, Option<Signature>) {
                let i = self.runs;
                self.runs += 1;
                let status = self.statuses[i];
                (status, if status == 0 { None } else { self.signatures[i].clone() })
            }

            fn fix(&mut self, _: &Signature) -> bool {
                self.fixes += 1;
                self.fixes_work
            }
        }

        const SIGNATURES: &[Option<Signature>] = &[
            None,
            Some(Signature::NoSpace),
            Some(Signature::MissingTarget(None)),
            Some(Signature::StaleCrate(Vec::new())),
            Some(Signature::Incremental),
            Some(Signature::Doc),
            Some(Signature::Lock),
        ];

        #[test]
        fn a_failed_retry_exits_with_its_own_status() {
            for (first, second) in [(101, 2), (1, 137), (101, 255), (2, 1)] {
                let mut fake = Fake {
                    statuses: vec![first, second],
                    signatures: vec![Some(Signature::Incremental), None],
                    fixes_work: true,
                    runs: 0,
                    fixes: 0,
                };
                assert_eq!(recover(&mut fake), second, "{first} then {second}");
                assert_eq!(fake.runs, 2);
            }
        }

        #[test]
        fn the_loop() {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
            for _ in 0..10_000 {
                let status = |rng: &mut Rng| *rng.pick(&[0, 0, 1, 2, 101, 137, 255]);
                let mut fake = Fake {
                    statuses: vec![status(&mut rng), status(&mut rng)],
                    signatures: vec![rng.pick(SIGNATURES).clone(), rng.pick(SIGNATURES).clone()],
                    fixes_work: rng.below(2) == 0,
                    runs: 0,
                    fixes: 0,
                };
                let got = recover(&mut fake);
                let (first, signature) = (fake.statuses[0], fake.signatures[0].clone());
                assert!(fake.runs <= 2 && fake.fixes <= 1, "each fix at most once, one retry at most");
                if first == 0 {
                    assert_eq!((got, fake.runs, fake.fixes), (0, 1, 0), "a success never retries");
                    continue;
                }
                let Some(signature) = signature else {
                    assert_eq!((got, fake.runs, fake.fixes), (first, 1, 0), "no match: the command's own status");
                    continue;
                };
                assert_eq!(fake.fixes, 1, "a listed signature gets its fix");
                if fake.fixes_work && signature.row().retry != Retry::Never {
                    assert_eq!((got, fake.runs), (fake.statuses[1], 2), "the retry's status");
                } else {
                    assert_eq!((got, fake.runs), (first, 1), "no retry: the first status");
                }
            }
        }

        /// Lines of ordinary build output, none a signature.
        const PLAIN: &[&str] = &[
            "   Compiling demo-core v0.1.0 (/w/crates/demo-core)",
            "error[E0308]: mismatched types",
            "error[E0463]: can't find crate for `serde_json`",
            "error: could not compile `demo-core` (lib) due to 1 previous error",
            "        FAIL [   0.012s] demo-core clock::tests::advances",
            "thread 'main' panicked at src/lib.rs:3:5:",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
            "warning: unused variable: `x`",
            "  --> crates/demo-doc/src/lib.rs:1:1",
            "error: test failed, to rerun pass `-p demo-core --lib`",
            "",
            "\u{fffd}\u{1b}[31merror\u{1b}[0m",
        ];

        /// One line of each signature, and what it alone matches.
        fn marked() -> Vec<(&'static str, Signature)> {
            vec![
                ("error: No space left on device (os error 28)", Signature::NoSpace),
                ("error[E0463]: can't find crate for `core`", Signature::MissingTarget(None)),
                (
                    "error[E0460]: found possibly newer version of crate `serde` which `x` depends on",
                    Signature::StaleCrate(vec!["serde".into(), "x".into()]),
                ),
                ("error: failed to write bytecode to /w/x.bc", Signature::Incremental),
                ("error: invalid template: \"/w/target/doc/x.js\"", Signature::Doc),
                ("    Blocking waiting for file lock on package cache", Signature::Lock),
            ]
        }

        #[test]
        fn only_a_listed_signature_matches_wherever_the_stream_is_cut() {
            let mut rng = Rng(0x2545_f491_4f6c_dd1d);
            let marked = marked();
            for _ in 0..5_000 {
                let mut lines: Vec<&str> = (0..rng.below(40)).map(|_| *rng.pick(PLAIN)).collect();
                let inserted = (rng.below(3) > 0).then(|| rng.pick(&marked).clone());
                if let Some((line, _)) = &inserted {
                    lines.insert(rng.below(lines.len() + 1), line);
                }
                let text = lines.join(if rng.below(2) == 0 { "\n" } else { "\r\n" });
                let want = inserted.map(|(_, signature)| signature);
                assert_eq!(classify(&text), want, "{text:?}");

                // Fed in pieces of any size, the same answer.
                let (bytes, mut scan, mut at) = (text.as_bytes(), Scan::default(), 0);
                while at < bytes.len() {
                    let end = (at + 1 + rng.below(64)).min(bytes.len());
                    scan.feed(&bytes[at..end]);
                    at = end;
                }
                assert_eq!(scan.finish(), classify(&text), "{text:?}");
            }
        }
    }
}
