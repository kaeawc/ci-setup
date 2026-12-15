//! What can go wrong, each with its own exit code. The codes are the interface.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    /// `prune --caches` holds more than --budget allows.
    Budget = 1,
    /// A bad option, or a variable GitHub sets is missing. clap uses 2 too.
    Usage = 2,
    /// git could not fetch or check out the commit.
    Code = 3,
    /// `rust-toolchain.toml` or `Cargo.lock` isn't at the commit, or the token can't read it.
    KeyFile = 4,
    /// GitHub's API, the cache service or a download failed. Not a miss: a miss is an answer.
    Cache = 5,
    /// An archive is cut short, corrupt or not what its key promises.
    Damaged = 6,
    /// An archive names a path outside the places it may write.
    Outside = 7,
    /// The toolchain was not cached, and rustup could not install it.
    Rustup = 8,
    /// This machine's disk refused a write.
    Disk = 9,
    /// `prune` got no cargo messages it can use, or none that fit the directory: it deleted nothing.
    Prune = 10,
    /// A sibling tool could not be downloaded, its SHA-256 is not the pinned one, or `tar` could not unpack it.
    /// Never a warning: a check that can't run must not look like one that passed.
    Tool = 11,
}

impl Kind {
    /// Only a cache is missing, and nothing of it is on disk: the job can do what it does after a miss.
    pub(crate) fn leaves_a_miss(self) -> bool {
        matches!(self, Self::Cache) || self.blames_the_entry()
    }

    /// The entry itself is bad, so it will be the next time too.
    pub(crate) fn blames_the_entry(self) -> bool {
        matches!(self, Self::Damaged | Self::Outside)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Failure {
    pub(crate) kind: Kind,
    what: String,
}

impl Failure {
    pub(crate) fn new(kind: Kind, what: impl fmt::Display) -> Self {
        Self { kind, what: what.to_string() }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}
