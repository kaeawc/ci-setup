//! Where the workspace's git directories really are.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

/// `.git`. If that is a file, as in a worktree, also the directory it names, and last the one that
/// directory shares with the main checkout.
pub(crate) fn dirs(workspace: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![real(&workspace.join(".git"))];
    if let Some(own) = named(&dirs[0], b"gitdir: ") {
        let own = real(&workspace.join(own));
        let shared = named(&own.join("commondir"), b"").map(|dir| real(&own.join(dir)));
        dirs.push(own);
        dirs.extend(shared);
    }
    dirs
}

/// The path in a one-line file, after `prefix`.
fn named(file: &Path, prefix: &[u8]) -> Option<PathBuf> {
    let text = fs::read(file).ok()?;
    let path = text.strip_prefix(prefix)?.trim_ascii_end();
    (!path.is_empty()).then(|| OsStr::from_bytes(path).into())
}

/// `path` with every symlink in it followed, also one that leads to nothing yet: `canonicalize` fails there,
/// and git may be about to make what is missing.
pub(crate) fn real(path: &Path) -> PathBuf {
    let parts = |path: &Path| path.components().rev().map(|part| part.as_os_str().to_owned()).collect::<Vec<_>>();
    let (mut out, mut todo, mut links) = (PathBuf::new(), parts(path), 0);
    while let Some(part) = todo.pop() {
        match Path::new(&part).components().next() {
            Some(Component::ParentDir) => {
                out.pop();
            }
            Some(Component::CurDir) | None => {}
            Some(_) => match fs::read_link(out.join(&part)) {
                // The system gives up on a circle too.
                Ok(target) if links < 40 => {
                    links += 1;
                    todo.extend(parts(&target));
                }
                _ => out.push(&part),
            },
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_without_links_is_itself() {
        for (path, want) in [("/no-such/a/../b/./c", "/no-such/b/c"), ("/", "/"), ("/..", "/")] {
            assert_eq!(real(Path::new(path)), Path::new(want));
        }
    }
}
