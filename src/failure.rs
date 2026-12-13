//! What can go wrong, each with its own exit code. The codes are the interface.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    /// A bad option, or a variable GitHub sets is missing. clap uses 2 too.
    Usage = 2,
    /// git could not fetch or check out the commit.
    Code = 3,
    /// `rust-toolchain.toml` or `Cargo.lock` could not be read at the commit.
    KeyFile = 4,
    /// The cache service or the download failed. Not a miss: a miss is an answer.
    Cache = 5,
    /// An archive is cut short, corrupt or not what its key promises.
    Damaged = 6,
    /// An archive names a path outside the places it may write.
    Outside = 7,
    /// The toolchain was not cached, and rustup could not install it.
    Rustup = 8,
    /// This machine's disk refused a write.
    Disk = 9,
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) kind: Kind,
    what: String,
}

impl Failure {
    pub(crate) fn new(kind: Kind, what: impl fmt::Display) -> Self {
        Self { kind, what: what.to_string() }
    }

    pub(crate) fn code(&self) -> u8 {
        self.kind as u8
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}
