//! Cache keys, versions and byte ranges. No I/O.

use std::fmt::Write as _;

use ring::digest::{SHA256, digest};

/// How much one request asks for.
pub(crate) const PART: u64 = 4 * 1024 * 1024;

/// The hash GitHub's `hashFiles()` gives for these files, so that a key made here finds an entry
/// `actions/cache` saved under `prefix-${{ hashFiles('file') }}`: the SHA-256 of the files' SHA-256s.
pub(crate) fn hash_files(files: &[&[u8]]) -> String {
    let sums: Vec<u8> = files.iter().flat_map(|f| digest(&SHA256, f).as_ref().to_vec()).collect();
    hex(digest(&SHA256, &sums).as_ref())
}

/// The version `actions/cache` files an entry under: the hash of the paths as they were typed, how it
/// was compressed, and a salt. An entry saved with other paths is a miss.
pub(crate) fn cache_version(paths: &[&str]) -> String {
    let joined = paths.iter().copied().chain(["zstd-without-long", "1.0"]).collect::<Vec<_>>().join("|");
    hex(digest(&SHA256, joined.as_bytes()).as_ref())
}

/// The lines of a `path:` input, as `actions/cache` reads them.
pub(crate) fn path_lines(input: &str) -> Vec<&str> {
    input.lines().map(str::trim).filter(|l| !l.is_empty()).collect()
}

/// What to ask the cache service for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Lookup {
    pub(crate) key: String,
    /// The newest entry whose key starts with one of these will do, the first one's before the next one's.
    pub(crate) fallbacks: Vec<String>,
    pub(crate) version: String,
}

impl Lookup {
    /// What to ask for, and to save under, once the entry under `key` was refused. The service never
    /// overwrites an entry, so each run that replaces it needs a key of its own.
    pub(crate) fn replacement(&self, run: &str) -> Self {
        let prefix = format!("{}-again-", self.key);
        Self { key: format!("{prefix}{run}"), fallbacks: vec![prefix], version: self.version.clone() }
    }
}

/// Only an exact match will do: another toolchain is no use.
pub(crate) fn toolchain_lookup(prefix: &str, paths: &[&str], toolchain_file: &[u8]) -> Lookup {
    Lookup { key: format!("{prefix}{}", hash_files(&[toolchain_file])), fallbacks: Vec::new(), version: cache_version(paths) }
}

/// `lockfile` and `manifests` say what those files are. Falls back to the same lockfile's dependencies, then
/// to any, but never to another toolchain's: cargo would build all of them again.
pub(crate) fn deps_lookup(prefix: &str, paths: &[&str], toolchain_file: &[u8], lockfile: &str, manifests: &str) -> Lookup {
    let toolchain = format!("{prefix}{}-", &hash_files(&[toolchain_file])[..16]);
    let locked = format!("{toolchain}{lockfile}-");
    Lookup { key: format!("{locked}{manifests}"), fallbacks: vec![locked, toolchain], version: cache_version(paths) }
}

/// One hash for the files besides the lockfile that decide how cargo builds the dependencies: features and
/// profiles in any `Cargo.toml`, and flags in any `.cargo/config.toml`. Takes every file's path and git's id.
pub(crate) fn manifests<'a>(files: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let ends = |path: &str, name: &str| path.strip_suffix(name).is_some_and(|dir| dir.is_empty() || dir.ends_with('/'));
    // `.cargo` alone is a directory, whose id stands for all that is in it.
    let names = ["Cargo.toml", ".cargo/config.toml", ".cargo/config", ".cargo"];
    let counts = |path: &str| names.iter().any(|name| ends(path, name));
    let mut lines: Vec<_> = files.filter(|(path, _)| counts(path)).map(|(path, id)| format!("{path}\0{id}\n")).collect();
    lines.sort_unstable();
    hex(digest(&SHA256, lines.concat().as_bytes()).as_ref())[..16].to_owned()
}

/// The first and last byte of part `index`, or `None` past the end of `total` bytes.
pub(crate) fn part(index: u64, total: u64) -> Option<(u64, u64)> {
    let start = index.checked_mul(PART).filter(|s| *s < total)?;
    Some((start, total.min(start.saturating_add(PART)) - 1))
}

/// Reads `bytes 0-4194303/198000000` as first byte, last byte and total.
pub(crate) fn content_range(header: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = header.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some((first.parse().ok()?, last.parse().ok()?, total.parse().ok()?))
}

/// A full commit id. A branch name could move between the fetch and the key files' reads.
pub(crate) fn is_commit(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_files_as_github_does() {
        // printf 'abc' | sha256sum | xxd -r -p | sha256sum
        assert_eq!(hash_files(&[b"abc"]), "4f8b42c22dd3729b519ba6f68d2da7cc5b2d606d05daed5ad5128cc03e6c6358");
        assert_ne!(hash_files(&[b"a", b"b"]), hash_files(&[b"ab"]));
    }

    #[test]
    fn versions_paths_as_actions_cache_does() {
        // The version GitHub shows for an entry that actions/cache v6.1.0 saved with this path.
        assert_eq!(cache_version(&["~/.rustup/toolchains/1.*"]), "cbf632414662b166cf570a48f20a2f6a8a3aa56bc47a259c1d079fdd9574ea6a");
        assert_ne!(cache_version(&["a", "b"]), cache_version(&["b", "a"]));
    }

    #[test]
    fn reads_a_path_input() {
        assert_eq!(path_lines("  ~/.cargo/git/db \n\n target\n"), ["~/.cargo/git/db", "target"]);
    }

    #[test]
    fn falls_back_to_the_nearest_but_not_to_another_toolchain() {
        let key = |toolchain: &[u8], lock, manifests| deps_lookup("deps-", &["target"], toolchain, lock, manifests);
        let old = key(b"1.99", "old", "old");
        // Which fallbacks find `old`, in the order the service tries them.
        let finds = |new: &Lookup| new.fallbacks.iter().map(|f| old.key.starts_with(f)).collect::<Vec<_>>();
        for (new, found) in [
            (key(b"1.99", "old", "new"), [true, true]),
            (key(b"1.99", "new", "old"), [false, true]),
            (key(b"1.100", "old", "old"), [false, false]),
        ] {
            assert_ne!(old.key, new.key);
            assert_eq!(finds(&new), found, "{new:?}");
        }
        assert_eq!(toolchain_lookup("t-", &["x"], b"1.99").fallbacks.len(), 0);
    }

    #[test]
    fn a_manifest_is_what_changes_how_cargo_builds() {
        let hash = |files: &[(&str, &str)]| manifests(files.iter().copied());
        let none = hash(&[]);
        assert_eq!(none.len(), 16);
        for path in ["Cargo.toml", "crates/a/Cargo.toml", ".cargo/config.toml", "a/.cargo/config", ".cargo"] {
            assert_ne!(hash(&[(path, "1")]), none, "{path}");
            assert_ne!(hash(&[(path, "1")]), hash(&[(path, "2")]), "{path}");
        }
        for path in ["README.md", "src/main.rs", "Cargo.lock", "NotCargo.toml", "Cargo.toml.orig", ".cargo/audit.toml", "x.cargo/config"] {
            assert_eq!(hash(&[(path, "1")]), none, "{path}");
        }
        assert_eq!(hash(&[("a/Cargo.toml", "1"), ("b/Cargo.toml", "2")]), hash(&[("b/Cargo.toml", "2"), ("a/Cargo.toml", "1")]));
        assert_ne!(hash(&[("a/Cargo.toml", "1"), ("b/Cargo.toml", "2")]), hash(&[("a/Cargo.toml", "2"), ("b/Cargo.toml", "1")]));
    }

    #[test]
    fn parts_cover_every_byte_once() {
        for total in [1, PART - 1, PART, PART + 1, 3 * PART, 3 * PART + 7] {
            let parts: Vec<_> = (0..).map_while(|i| part(i, total)).collect();
            assert_eq!(parts[0].0, 0);
            assert_eq!(parts.last().unwrap().1, total - 1);
            assert!(parts.windows(2).all(|w| w[1].0 == w[0].1 + 1), "{total}: {parts:?}");
            assert!(parts.iter().all(|(a, b)| b - a < PART));
        }
        assert_eq!(part(0, 0), None);
        assert_eq!(part(u64::MAX, u64::MAX), None);
    }

    #[test]
    fn reads_a_content_range() {
        assert_eq!(content_range("bytes 0-9/100"), Some((0, 9, 100)));
        for bad in ["", "bytes 0-9/*", "0-9/100", "bytes 9/100", "bytes a-b/c"] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn takes_only_a_full_commit_id() {
        assert!(is_commit(&"a1".repeat(20)));
        assert!(is_commit(&"0".repeat(64)));
        for bad in ["", "main", "a1b2c3d", &"g".repeat(40)] {
            assert!(!is_commit(bad), "{bad}");
        }
    }
}
