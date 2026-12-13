//! Where an archive may write. No I/O.
//!
//! `actions/cache` packs paths relative to the workspace, so a real entry is named
//! `../../../.rustup/toolchains/1.100.1-x86_64-unknown-linux-gnu/bin/rustc`: `..` is normal. What an
//! archive may touch is therefore the paths the job asked for, and nothing else.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

/// One line of a `path:` input: a path, or a path ending in `*`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Place {
    parent: PathBuf,
    name: OsString,
    /// The line ended in `*`: any name that starts with `name`.
    any_ending: bool,
}

pub(crate) struct Places {
    places: Vec<Place>,
    workspace: PathBuf,
}

/// Where an entry goes: `inner` is the place's own name and what is below it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Spot {
    pub(crate) parent: PathBuf,
    pub(crate) inner: PathBuf,
}

impl Places {
    pub(crate) fn parse(lines: &[&str], home: &Path, workspace: &Path) -> Result<Self, String> {
        let places = lines.iter().map(|l| parse(l, home, workspace)).collect::<Result<_, _>>()?;
        Ok(Self { places, workspace: workspace.to_owned() })
    }

    /// Where the entry `name` goes, or `None` if that is outside every place.
    pub(crate) fn locate(&self, name: &Path) -> Option<Spot> {
        let path = normal(&self.workspace.join(name));
        self.places.iter().find_map(|place| {
            let inner = path.strip_prefix(&place.parent).ok()?;
            let Some(Component::Normal(first)) = inner.components().next() else { return None };
            place.covers(first).then(|| Spot { parent: place.parent.clone(), inner: inner.to_owned() })
        })
    }

    /// Whether a symlink at `spot` with this target points into a place. `..` counts only at the front
    /// of the target: after a name, that name may be a symlink itself, and lead anywhere.
    pub(crate) fn link_stays(&self, spot: &Spot, target: &Path) -> bool {
        let mut named = false;
        for part in target.components() {
            match part {
                Component::ParentDir if named => return false,
                Component::Normal(_) => named = true,
                _ => {}
            }
        }
        let link = spot.parent.join(&spot.inner);
        link.parent().is_some_and(|dir| self.locate(&dir.join(target)).is_some())
    }
}

impl Place {
    fn covers(&self, name: &OsStr) -> bool {
        if self.any_ending { name.as_encoded_bytes().starts_with(self.name.as_encoded_bytes()) } else { name == self.name }
    }
}

fn parse(line: &str, home: &Path, workspace: &Path) -> Result<Place, String> {
    let (stem, any_ending) = line.strip_suffix('*').map_or((line, false), |s| (s, true));
    if stem.contains(['*', '?', '[', ']']) || line.starts_with(['!', '#']) {
        return Err(format!("{line}: only a path, or a path ending in one `*`, works here"));
    }
    let full = match stem.strip_prefix('~') {
        Some("") => home.to_owned(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => workspace.join(stem),
    };
    let full = if any_ending && stem.ends_with('/') {
        return Err(format!("{line}: name at least the start of what `*` stands for"));
    } else {
        normal(&full)
    };
    let (Some(parent), Some(name)) = (full.parent(), full.file_name()) else {
        return Err(format!("{line}: not a path a cache can fill"));
    };
    let place = Place { parent: parent.to_owned(), name: name.to_owned(), any_ending };
    if workspace.starts_with(&full) {
        return Err(format!("{line}: holds the workspace, which git is writing at the same time"));
    }
    Ok(place)
}

/// Applies `.` and `..` by text. Right here because nothing is ever written through a symlink.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(lines: &[&str]) -> Places {
        Places::parse(lines, Path::new("/home/runner"), Path::new("/home/runner/work/app/app")).expect("places")
    }

    /// The place's parent and the rest, with a `|` between them.
    fn located(places: &Places, name: &str) -> Option<String> {
        places.locate(Path::new(name)).map(|s| format!("{}|{}", s.parent.display(), s.inner.display()))
    }

    #[test]
    fn places_entries_as_actions_cache_names_them() {
        let p = places(&["~/.rustup/toolchains/1.*", "target"]);
        for (name, spot) in [
            ("../../../.rustup/toolchains/1.100.1-x/bin/rustc", "/home/runner/.rustup/toolchains|1.100.1-x/bin/rustc"),
            ("/home/runner/.rustup/toolchains/1.9/x", "/home/runner/.rustup/toolchains|1.9/x"),
            ("target/debug/app", "/home/runner/work/app/app|target/debug/app"),
            ("target/", "/home/runner/work/app/app|target"),
        ] {
            assert_eq!(located(&p, name).as_deref(), Some(spot), "{name}");
        }
    }

    #[test]
    fn refuses_everything_else() {
        let p = places(&["~/.rustup/toolchains/1.*", "target"]);
        for name in [
            "src/main.rs",
            ".git/hooks/post-checkout",
            "../../../.ssh/authorized_keys",
            "../../../.rustup/settings.toml",
            "../../../.rustup/toolchains",
            "../../../.rustup/toolchains/stable-x/bin/rustc",
            "target/../../app2/x",
            "target/../src/main.rs",
            "targets/x",
            "/etc/passwd",
            "/",
            "",
            "../../../../../../../../etc/passwd",
        ] {
            assert_eq!(located(&p, name), None, "{name}");
        }
    }

    #[test]
    fn a_symlink_stays_inside() {
        let p = places(&["target", "~/.cargo/bin"]);
        let spot = p.locate(Path::new("target/debug/link")).unwrap();
        for ok in ["app", "./app", "../release/app", "deps/app", "/home/runner/.cargo/bin/rustup", "/home/runner/work/app/app/target/x"] {
            assert!(p.link_stays(&spot, Path::new(ok)), "{ok}");
        }
        for bad in ["../../src/main.rs", "/etc/passwd", "../../../../../.ssh", "deps/../../../x", "deps/../app", "../.."] {
            assert!(!p.link_stays(&spot, Path::new(bad)), "{bad}");
        }
    }

    #[test]
    fn refuses_a_path_it_cannot_restore() {
        let parse = |line| Places::parse(&[line], Path::new("/home/runner"), Path::new("/home/runner/work/app/app")).is_ok();
        for bad in ["**/target", "!target", "target/[ab]", "~/.rustup/toolchains/*", "/", "~", ".", "..", "/home/*/x"] {
            assert!(!parse(bad), "{bad}");
        }
        for ok in ["target", "./target", "~/.cargo/registry/index", "/opt/tool", "../sibling", "~/.rustup/toolchains/1.*"] {
            assert!(parse(ok), "{ok}");
        }
    }
}
