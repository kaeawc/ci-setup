//! Unpacks a cache archive beside where it belongs, then moves it in place. Until the last byte has
//! been checked nothing is visible under its real name, so a bad archive leaves no trace.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, FileTimes, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use tar::{Archive, Entry, EntryType};

use crate::failure::{Failure, Kind};
use crate::place::{Places, Spot};

/// One directory per place's parent, on the same disk, so that moving out of it is a rename. Removed
/// with whatever is left in it when dropped.
#[derive(Default)]
pub(crate) struct Stage {
    dirs: BTreeMap<PathBuf, PathBuf>,
    /// Directories made here. Nothing is written into any other, so never through a symlink.
    made: HashSet<PathBuf>,
}

impl Drop for Stage {
    fn drop(&mut self) {
        for dir in self.dirs.values() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Stage {
    /// Unpacks a tar.zst to its end. `name` keeps two stages of one run apart.
    pub(crate) fn unpack(archive: impl BufRead, places: &Places, name: &str) -> Result<Self, Failure> {
        let mut stage = Self::default();
        let decoder = zstd::Decoder::with_buffer(archive).map_err(damaged)?;
        let mut tar = Archive::new(BufReader::with_capacity(1 << 20, decoder));
        let mut dirs = Vec::new();
        let mut buf = vec![0; 1 << 18];
        for entry in tar.entries().map_err(damaged)? {
            stage.entry(entry.map_err(damaged)?, places, name, &mut dirs, &mut buf)?;
        }
        // tar stops at its end marker. Whether zstd's checksum holds is known only at the end of all of it.
        io::copy(&mut tar.into_inner(), &mut io::sink()).map_err(damaged)?;
        if stage.dirs.is_empty() {
            return Err(Failure::new(Kind::Damaged, "nothing is in the archive"));
        }
        // Last and innermost first: writing into a directory changes its time, and needs its mode.
        for (path, mode, times) in dirs.into_iter().rev() {
            let set = |dir: File| {
                dir.set_permissions(Permissions::from_mode(mode | 0o700))?;
                times.map_or(Ok(()), |t| dir.set_times(t))
            };
            File::open(&path).and_then(set).map_err(|e| disk(&path, &e))?;
        }
        Ok(stage)
    }

    /// What was unpacked that goes into a directory called `toolchains`, whichever path above or below it
    /// the job named: `~/.rustup`, `~/.rustup/toolchains` or `~/.rustup/toolchains/1.*`.
    pub(crate) fn toolchains(&self) -> Result<Vec<PathBuf>, Failure> {
        let list = |dir: &Path| match fs::read_dir(dir) {
            Ok(entries) => entries.map(|e| Ok(e?.path())).collect::<io::Result<Vec<_>>>().map_err(|e| disk(dir, &e)),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(Vec::new()),
            Err(e) => Err(disk(dir, &e)),
        };
        let mut all = Vec::new();
        for (parent, dir) in &self.dirs {
            if parent.ends_with("toolchains") {
                all.extend(list(dir)?);
                continue;
            }
            for top in list(dir)? {
                let below = if top.ends_with("toolchains") { top } else { top.join("toolchains") };
                all.extend(list(&below)?);
            }
        }
        Ok(all)
    }

    /// Moves everything in place. Directories that exist are filled, and files in them replaced.
    pub(crate) fn commit(self) -> Result<(), Failure> {
        for (parent, dir) in &self.dirs {
            merge(dir, parent).map_err(|e| disk(parent, &e))?;
        }
        Ok(())
    }

    fn entry<R: Read>(
        &mut self,
        mut entry: Entry<'_, R>,
        places: &Places,
        name: &str,
        dirs: &mut Vec<(PathBuf, u32, Option<FileTimes>)>,
        buf: &mut [u8],
    ) -> Result<(), Failure> {
        let path = PathBuf::from(OsStr::from_bytes(&entry.path_bytes()));
        let spot = places.locate(&path).ok_or_else(|| outside(path.display()))?;
        let to = self.path(&spot, name)?;
        let mode = entry.header().mode().map_err(damaged)? & 0o777;
        let times = times(&mut entry)?;
        match entry.header().entry_type() {
            EntryType::Directory => {
                self.dir(&to, &path)?;
                dirs.push((to, mode, times));
            }
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                self.clear(&to, &path)?;
                let mut file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&to).map_err(|e| disk(&to, &e))?;
                loop {
                    let n = entry.read(buf).map_err(damaged)?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buf[..n]).map_err(|e| disk(&to, &e))?;
                }
                let set = || {
                    file.set_permissions(Permissions::from_mode(mode))?;
                    times.map_or(Ok(()), |t| file.set_times(t))
                };
                set().map_err(|e| disk(&to, &e))?;
            }
            EntryType::Symlink => {
                let target = link_name(&entry, &path)?;
                if !places.link_stays(&spot, &target) {
                    return Err(outside(format_args!("{} -> {}", path.display(), target.display())));
                }
                self.clear(&to, &path)?;
                symlink(&target, &to).map_err(|e| disk(&to, &e))?;
            }
            EntryType::Link => {
                let target = link_name(&entry, &path)?;
                let from = places.locate(&target).ok_or_else(|| outside(target.display()))?;
                let from = self.path(&from, name)?;
                if !from.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    let what = format!("{} links to {}, which is not in it", path.display(), target.display());
                    return Err(Failure::new(Kind::Damaged, what));
                }
                self.clear(&to, &path)?;
                fs::hard_link(&from, &to).map_err(|e| disk(&to, &e))?;
            }
            other => {
                return Err(Failure::new(Kind::Damaged, format!("{} is of type {other:?}", path.display())));
            }
        }
        Ok(())
    }

    /// The staged path for `spot`. Its parent is a real directory when this returns.
    fn path(&mut self, spot: &Spot, name: &str) -> Result<PathBuf, Failure> {
        if !self.dirs.contains_key(&spot.parent) {
            let dir = spot.parent.join(format!(".ci-setup-{name}-{}", std::process::id()));
            fs::create_dir_all(&spot.parent).and_then(|()| fs::create_dir(&dir)).map_err(|e| disk(&dir, &e))?;
            self.made.insert(dir.clone());
            self.dirs.insert(spot.parent.clone(), dir);
        }
        let to = self.dirs[&spot.parent].join(&spot.inner);
        if let Some(parent) = to.parent() {
            self.dir(parent, &spot.inner)?;
        }
        Ok(to)
    }

    /// Makes `dir` and what leads to it, one directory at a time: one that exists but wasn't made here is
    /// a file or a symlink from the archive.
    fn dir(&mut self, dir: &Path, entry: &Path) -> Result<(), Failure> {
        if self.made.contains(dir) {
            return Ok(());
        }
        if let Some(parent) = dir.parent() {
            self.dir(parent, entry)?;
        }
        match fs::create_dir(dir) {
            Ok(()) => {
                self.made.insert(dir.to_owned());
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                Err(outside(format_args!("{}, through a link or a file", entry.display())))
            }
            Err(e) => Err(disk(dir, &e)),
        }
    }

    /// A path can be in an archive twice, when two places overlap: the last one counts.
    fn clear(&self, to: &Path, entry: &Path) -> Result<(), Failure> {
        if self.made.contains(to) {
            return Err(Failure::new(Kind::Damaged, format!("{} is a directory and a file", entry.display())));
        }
        match fs::remove_file(to) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(disk(to, &e)),
            _ => Ok(()),
        }
    }
}

/// Never goes through a symlink: the code being checked out could have one named `target`.
fn merge(from: &Path, to: &Path) -> io::Result<()> {
    for child in fs::read_dir(from)? {
        let child = child?;
        let to = to.join(child.file_name());
        if child.file_type()?.is_dir() && to.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            merge(&child.path(), &to)?;
        } else {
            fs::rename(child.path(), &to)?;
        }
    }
    Ok(())
}

fn link_name<R: Read>(entry: &Entry<'_, R>, path: &Path) -> Result<PathBuf, Failure> {
    match entry.link_name_bytes() {
        Some(name) if !name.is_empty() => Ok(PathBuf::from(OsStr::from_bytes(&name))),
        _ => Err(Failure::new(Kind::Damaged, format!("{} links to nothing", path.display()))),
    }
}

/// The modification time, with the fraction of a second `tar --posix` keeps beside the header: cargo
/// compares these.
fn times<R: Read>(entry: &mut Entry<'_, R>) -> Result<Option<FileTimes>, Failure> {
    let mut mtime = Some(Duration::from_secs(entry.header().mtime().map_err(damaged)?));
    if let Some(extensions) = entry.pax_extensions().map_err(damaged)? {
        for extension in extensions {
            let extension = extension.map_err(damaged)?;
            if extension.key_bytes() == b"mtime" {
                mtime = extension.value().ok().and_then(pax_time);
            }
        }
    }
    Ok(mtime.and_then(|d| UNIX_EPOCH.checked_add(d)).map(|t| FileTimes::new().set_modified(t)))
}

/// Reads `1765584000.123456789`. A time before 1970 is none.
fn pax_time(text: &str) -> Option<Duration> {
    let (seconds, fraction) = text.split_once('.').unwrap_or((text, ""));
    let nanos = format!("{fraction:0<9}").get(..9)?.parse().ok()?;
    Some(Duration::new(seconds.parse().ok()?, nanos))
}

fn damaged(e: io::Error) -> Failure {
    Failure::new(Kind::Damaged, e)
}

fn disk(path: &Path, e: &io::Error) -> Failure {
    Failure::new(Kind::Disk, format!("{}: {e}", path.display()))
}

fn outside(what: impl fmt::Display) -> Failure {
    Failure::new(Kind::Outside, format!("it names {what}, outside the paths it may fill"))
}
