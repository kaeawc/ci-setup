//! Keeps a persistent `target` dir under a size cap without emptying it, the port of rust-build's
//! `scripts/ci/target-cap.sh` (`stamp`, `enforce`, `stale-triples`).
//!
//! `--stamp` marks the job's start in `<target>/.target-cap-stamp`. `--cap` then removes, in order and
//! stopping as soon as the dir is under the cap: each crate's `incremental/` dir not modified since the
//! stamp, every `incremental/` dir, each `target/<triple>/` this job didn't build, and only then
//! everything but `CACHEDIR.TAG`. A dir that is no cargo target dir, and anything through a symlink,
//! is left alone. The cap is checked against the allocated blocks of the regular files in the dir.

use std::env;
use std::fs::{self, FileTimes, OpenOptions};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use crate::failure::{Failure, Kind};
use crate::say;

/// The stamp `--stamp` writes, as `target-cap.sh` did, so a mixed rollout shares it.
pub(crate) const STAMP: &str = ".target-cap-stamp";
/// The file cargo puts in a target dir it made. Without it the dir is not ours to remove from.
const TAG: &str = "CACHEDIR.TAG";

/// A size in bytes: digits (at most nine, as the script's regex allows), then an optional `K`, `M` or
/// `G` suffix in either case, powers of 1024. No suffix is KiB, as in the script. `None` for anything else.
pub(crate) fn parse_size(text: &str) -> Option<u64> {
    let (digits, unit) = if let Some(digits) = text.strip_suffix(['K', 'k']) {
        (digits, 1024)
    } else if let Some(digits) = text.strip_suffix(['M', 'm']) {
        (digits, 1024 * 1024)
    } else if let Some(digits) = text.strip_suffix(['G', 'g']) {
        (digits, 1024 * 1024 * 1024)
    } else {
        (text, 1024)
    };
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// The target dir to work in: the given one, against the current directory when relative; else the
/// `recover` default (`$CARGO_TARGET_DIR`, else `target` at the git root, else `./target`). An empty
/// given dir stays empty, so the guards refuse it instead of meaning the current directory.
pub(crate) fn resolve_target(given: Option<&Path>) -> PathBuf {
    match given {
        None => crate::recover::target_dir(),
        Some(dir) if dir.as_os_str().is_empty() => PathBuf::new(),
        Some(dir) => env::current_dir().unwrap_or_default().join(dir),
    }
}

/// Writes the stamp, making the target dir first. A symlinked target is said so and left alone.
pub(crate) fn stamp(target: &Path) -> Result<(), Failure> {
    if target.as_os_str().is_empty() {
        say::log("not stamping an empty target dir");
        return Ok(());
    }
    if is_symlink(target) {
        say::log(&format!("not stamping {}: a symlink", target.display()));
        return Ok(());
    }
    let disk = |path: &Path, e: std::io::Error| Failure::new(Kind::Disk, format!("{}: {e}", path.display()));
    fs::create_dir_all(target).map_err(|e| disk(target, e))?;
    let stamp = target.join(STAMP);
    let file = OpenOptions::new().create(true).write(true).truncate(false).open(&stamp).map_err(|e| disk(&stamp, e))?;
    file.set_times(FileTimes::new().set_modified(SystemTime::now())).map_err(|e| disk(&stamp, e))
}

/// Prints the stale triple dirs, one per line, for the caller.
#[expect(clippy::print_stdout, reason = "--stale-triples prints the dirs it found, one per line")]
pub(crate) fn print_stale_triples(target: &Path) {
    for path in stale_triples(target) {
        println!("{}", path.display());
    }
}

/// The `target/<triple>` dirs this job didn't build: a direct child dir of the target, holding a
/// fingerprint at `<child>/build/<pkg>/<hash>/fingerprint` or `<child>/<anything>/build/<pkg>/<hash>/fingerprint`,
/// with nothing under it modified after the stamp. No stamp, no stale triples.
pub(crate) fn stale_triples(target: &Path) -> Vec<PathBuf> {
    if !is_real_dir(target) {
        return Vec::new();
    }
    stamp_time(target).map_or_else(Vec::new, |at| stale_triples_at(target, at))
}

fn stale_triples_at(target: &Path, at: SystemTime) -> Vec<PathBuf> {
    real_dirs(target).into_iter().filter(|child| has_fingerprint(child) && !anything_newer(child, at)).collect()
}

/// Gets the target dir under `cap` bytes, in the order the module says, recomputing the size after
/// each stage and stopping as soon as it fits.
pub(crate) fn enforce(target: &Path, cap: u64) -> Result<(), Failure> {
    if let Some(why) = guard(target) {
        say::log(&why);
        return Ok(());
    }
    let mut size = dir_size(target);
    if size <= cap {
        say::log(&format!("{} MiB, under the cap of {} MiB", mib(size), mib(cap)));
        return Ok(());
    }
    say::log(&format!("{} MiB, over the cap of {} MiB", mib(size), mib(cap)));
    let at = stamp_time(target);
    if let Some(at) = at {
        prune_paths(target, "incremental dirs this job didn't touch", &untouched_incremental(target, at))?;
        size = dir_size(target);
    } else {
        say::log("no stamp from this job's setup (ci-setup prune --stamp): can't tell what it touched");
    }
    if size > cap {
        prune_paths(target, "incremental/ dirs, this job's too", &incremental_dirs(target))?;
        size = dir_size(target);
    }
    if size > cap
        && let Some(at) = at
    {
        prune_paths(target, "target triples this job didn't build", &stale_triples_at(target, at))?;
        size = dir_size(target);
    }
    if size <= cap {
        say::log(&format!("{} MiB, under the cap", mib(size)));
        return Ok(());
    }
    say::log(&format!("still {} MiB: emptying {}", mib(size), target.display()));
    let paths: Vec<_> = entries(target).into_iter().filter(|path| !is_tag(path)).collect();
    prune_paths(target, "entries", &paths)
}

/// Why the target dir must not be removed from, if it must not: empty, missing, not a dir, a symlink,
/// `/`, `$HOME`, or no `CACHEDIR.TAG` in it.
fn guard(target: &Path) -> Option<String> {
    if target.as_os_str().is_empty() {
        return Some("not touching an empty target dir".to_owned());
    }
    match fs::symlink_metadata(target) {
        Err(e) => return Some(format!("not touching {}: {e}", target.display())),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Some(format!("not touching {}: a symlink", target.display()));
        }
        Ok(meta) if !meta.is_dir() => {
            return Some(format!("not touching {}: not a directory", target.display()));
        }
        Ok(_) => {}
    }
    let tag = fs::metadata(target.join(TAG)).is_ok_and(|meta| meta.is_file());
    if target == Path::new("/") || is_home(target) || !tag {
        return Some(format!("not touching {}: not a cargo target dir (no CACHEDIR.TAG)", target.display()));
    }
    None
}

fn is_home(target: &Path) -> bool {
    let Some(home) = env::var_os("HOME").filter(|home| !home.is_empty()) else { return false };
    let home = PathBuf::from(home);
    target == home || fs::canonicalize(target).is_ok_and(|real| fs::canonicalize(&home).is_ok_and(|h| real == h))
}

fn is_tag(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == TAG)
}

fn mib(bytes: u64) -> u64 {
    bytes / 1024 / 1024
}

/// The stamp's time, if the stamp is there to read.
fn stamp_time(target: &Path) -> Option<SystemTime> {
    let meta = fs::metadata(target.join(STAMP)).ok()?;
    meta.is_file().then(|| meta.modified().ok()).flatten()
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// A real directory, not a symlink to one.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The entries of a dir, in name order. None when it can't be read.
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

/// The entries of a dir that are real dirs: never through a symlink.
fn real_dirs(dir: &Path) -> Vec<PathBuf> {
    entries(dir).into_iter().filter(|path| is_real_dir(path)).collect()
}

/// Bytes allocated to the regular files under a path: `blocks` in 512-byte units, reached without
/// following symlinks and without descending into a symlinked dir.
pub(crate) fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if meta.is_dir() {
        return entries(path).iter().map(|entry| dir_size(entry)).sum();
    }
    if meta.is_file() { meta.blocks() * 512 } else { 0 }
}

/// Every `incremental` dir at depth 2 or 3 below the target: `<target>/<profile>/incremental` and
/// `<target>/<triple>/<profile>/incremental`, never descending into one found.
pub(crate) fn incremental_dirs(target: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for level1 in real_dirs(target) {
        for level2 in real_dirs(&level1) {
            if level2.file_name().is_some_and(|name| name == "incremental") {
                found.push(level2);
            } else {
                for level3 in real_dirs(&level2) {
                    if level3.file_name().is_some_and(|name| name == "incremental") {
                        found.push(level3);
                    }
                }
            }
        }
    }
    found
}

/// Each crate's dir in an `incremental/` dir that the stamp predates: rustc starts a new session dir
/// per compile, so an untouched one is a crate this job didn't compile.
pub(crate) fn untouched_incremental(target: &Path, at: SystemTime) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for inc in incremental_dirs(target) {
        for child in real_dirs(&inc) {
            if modified(&child).is_some_and(|time| time <= at) {
                found.push(child);
            }
        }
    }
    found
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path).ok().and_then(|meta| meta.modified().ok())
}

/// Whether a fingerprint of cargo 1.100's layout is under `base/build/<pkg>/<hash>/`.
fn build_has_fingerprint(base: &Path) -> bool {
    real_dirs(&base.join("build"))
        .iter()
        .any(|pkg| real_dirs(pkg).iter().any(|hash| fs::symlink_metadata(hash.join("fingerprint")).is_ok()))
}

/// Whether the dir holds a fingerprint at `build/<pkg>/<hash>/fingerprint`, or under a profile dir.
fn has_fingerprint(child: &Path) -> bool {
    build_has_fingerprint(child) || real_dirs(child).iter().any(|profile| build_has_fingerprint(profile))
}

/// Whether anything under a path, the path itself included, was modified after `at`. A path that
/// can't be read counts as newer: what can't be seen staying is safer than what can't.
/// Symlinked dirs are not descended into, as in the script's `find`.
fn anything_newer(path: &Path, at: SystemTime) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return true };
    if meta.modified().is_ok_and(|time| time > at) {
        return true;
    }
    if !meta.is_dir() {
        return false;
    }
    // `entries` swallows a read error as an empty dir; here unreadable is newer, so nothing unseen is removed.
    match fs::read_dir(path) {
        Ok(entries) => entries.flatten().any(|entry| anything_newer(&entry.path(), at)),
        Err(_) => true,
    }
}

/// Whether a path is strictly inside the target dir, with no `..` in it: the only paths removed.
pub(crate) fn strictly_inside(target: &Path, path: &Path) -> bool {
    path != target && path.starts_with(target) && !path.components().any(|component| matches!(component, Component::ParentDir))
}

/// Removes the paths, when they are strictly inside the target, and says how much that freed. Nothing
/// is said for no paths. A failed removal is an error that says what had already gone.
fn prune_paths(target: &Path, what: &str, paths: &[PathBuf]) -> Result<(), Failure> {
    if paths.is_empty() {
        return Ok(());
    }
    let before = dir_size(target);
    let mut removed = 0_usize;
    for path in paths {
        if !strictly_inside(target, path) {
            say::log(&format!("not removing {}: outside {}", path.display(), target.display()));
            continue;
        }
        if fs::symlink_metadata(path).is_err() {
            continue;
        }
        let result = if is_real_dir(path) { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        if let Err(e) = result {
            let progress = if removed == 0 {
                "nothing was deleted".to_owned()
            } else {
                format!("removed {removed} of {} {what} before it", paths.len())
            };
            return Err(Failure::new(Kind::Disk, format!("{}: {e}: {progress}", path.display())));
        }
        removed += 1;
    }
    let freed = mib(before.saturating_sub(dir_size(target)));
    say::log(&format!("removed {removed} {what}: freed {freed} MiB"));
    Ok(())
}

/// Opens the file `touch`-style, for the tests' mtimes.
#[cfg(test)]
fn set_modified(path: &Path, time: SystemTime) {
    let file = fs::File::open(path).expect("open");
    file.set_times(FileTimes::new().set_modified(time)).expect("set times");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const HASH: &str = "0123456789abcdef";
    /// 2020-01-01 and 2021-01-01: everything, then the stamp.
    const OLD: u64 = 1_577_836_800;
    const AT: u64 = 1_609_459_200;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn cap_sizes_parse_and_reject() {
        for (text, bytes) in [
            ("0", 0),
            ("0K", 0),
            ("1", 1024),
            ("1K", 1024),
            ("1k", 1024),
            ("0010", 10 * 1024),
            ("2M", 2 * 1024 * 1024),
            ("2m", 2 * 1024 * 1024),
            ("1G", 1024 * 1024 * 1024),
            ("1g", 1024 * 1024 * 1024),
            ("999999999", 999_999_999 * 1024),
        ] {
            assert_eq!(parse_size(text), Some(bytes), "{text:?}");
        }
        assert_eq!(parse_size("999999999G"), Some(999_999_999 * 1024 * 1024 * 1024));
        for text in ["", "K", "10T", "-5", "+5", "1.5G", "1.0", "1MB", " 1M", "1M ", "1000000000", "99999999999"] {
            assert_eq!(parse_size(text), None, "{text:?}");
        }
    }

    /// The fake target the stage selection is judged on, as in the script's test: one crate's
    /// incremental dir untouched, one touched; one triple untouched, one touched.
    fn fake_target(root: &Path) -> PathBuf {
        let target = root.join("target");
        let blob = |path: &Path, kib: usize| {
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, vec![0_u8; kib * 1024]).expect("write");
        };
        blob(&target.join("CACHEDIR.TAG"), 0);
        blob(&target.join("debug/incremental/old_crate-1/blob"), 3072);
        blob(&target.join("debug/incremental/new_crate-2/blob"), 1024);
        blob(&target.join(format!("debug/build/new_crate/{HASH}/out/libnew_crate.rlib")), 512);
        fs::create_dir_all(target.join(format!("debug/build/new_crate/{HASH}/fingerprint"))).expect("mkdir");
        blob(&target.join(format!("wasm32-unknown-unknown/debug/build/x/{HASH}/out/libx.rlib")), 2048);
        fs::create_dir_all(target.join(format!("wasm32-unknown-unknown/debug/build/x/{HASH}/fingerprint"))).expect("mkdir");
        blob(&target.join(format!("aarch64-apple-darwin/ci/build/y/{HASH}/out/liby.rlib")), 512);
        fs::create_dir_all(target.join(format!("aarch64-apple-darwin/ci/build/y/{HASH}/fingerprint"))).expect("mkdir");
        blob(&target.join("doc/index.html"), 4);
        let mut all = Vec::new();
        collect(&target, &mut all);
        for path in &all {
            set_modified(path, at(OLD));
        }
        let stamp = target.join(STAMP);
        fs::write(&stamp, []).expect("write");
        set_modified(&stamp, at(AT));
        set_modified(&target.join("debug/incremental/new_crate-2"), SystemTime::now());
        set_modified(&target.join(format!("aarch64-apple-darwin/ci/build/y/{HASH}/out/liby.rlib")), SystemTime::now());
        target
    }

    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        out.push(dir.to_owned());
        if is_real_dir(dir) {
            for entry in entries(dir) {
                collect(&entry, out);
            }
        }
    }

    #[test]
    fn cap_stages_pick_only_what_the_stamp_predates() {
        let root = tempdir("stages");
        let target = fake_target(&root);
        let stamp = stamp_time(&target).expect("the stamp");
        assert_eq!(incremental_dirs(&target), [target.join("debug/incremental")]);
        assert_eq!(untouched_incremental(&target, stamp), [target.join("debug/incremental/old_crate-1")]);
        assert_eq!(stale_triples(&target), [target.join("wasm32-unknown-unknown")]);
        fs::remove_file(target.join(STAMP)).expect("remove the stamp");
        assert!(stale_triples(&target).is_empty(), "no stamp, no stale triples");
    }

    #[test]
    fn cap_dir_size_counts_blocks_and_never_follows_a_link() {
        let root = tempdir("size");
        let dir = root.join("sub");
        fs::create_dir_all(&dir).expect("mkdir");
        let blob = dir.join("blob");
        fs::write(&blob, vec![0_u8; 1024 * 1024]).expect("write");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).expect("mkdir");
        fs::write(outside.join("blob"), vec![0_u8; 1024 * 1024]).expect("write");
        std::os::unix::fs::symlink(&outside, dir.join("link")).expect("symlink");
        let blocks = fs::symlink_metadata(&blob).expect("metadata").blocks() * 512;
        assert_eq!(dir_size(&dir), blocks, "the linked dir's blocks are not counted");
    }

    fn tempdir(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found as `prune.rs`'s tests do.
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/cap-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("tempdir");
        dir
    }
}
