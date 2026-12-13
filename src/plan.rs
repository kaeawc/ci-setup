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
    /// An older entry whose key starts with this will do.
    pub(crate) fallback: Option<String>,
    pub(crate) version: String,
}

/// Only an exact match will do: another toolchain is no use.
pub(crate) fn toolchain_lookup(prefix: &str, paths: &[&str], toolchain_file: &[u8]) -> Lookup {
    Lookup { key: format!("{prefix}{}", hash_files(&[toolchain_file])), fallback: None, version: cache_version(paths) }
}

/// Falls back to an older lockfile's dependencies, but never to another toolchain's: cargo would build
/// all of them again.
pub(crate) fn deps_lookup(prefix: &str, paths: &[&str], toolchain_file: &[u8], lockfile: &[u8]) -> Lookup {
    let toolchain = hash_files(&[toolchain_file]);
    let fallback = format!("{prefix}{}-", &toolchain[..16]);
    Lookup { key: format!("{fallback}{}", hash_files(&[lockfile])), fallback: Some(fallback), version: cache_version(paths) }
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
    fn a_new_lockfile_falls_back_and_a_new_toolchain_does_not() {
        let old = deps_lookup("deps-", &["target"], b"1.99", b"old");
        let lock = deps_lookup("deps-", &["target"], b"1.99", b"new");
        let toolchain = deps_lookup("deps-", &["target"], b"1.100", b"old");
        assert_ne!(old.key, lock.key);
        assert!(old.key.starts_with(lock.fallback.as_deref().unwrap()));
        assert!(!old.key.starts_with(toolchain.fallback.as_deref().unwrap()));
        assert_eq!(toolchain_lookup("t-", &["x"], b"1.99").fallback, None);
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
