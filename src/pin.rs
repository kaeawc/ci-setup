//! `ci-setup pin <version> <release commit> <dist>`: the release run's pinning commit, made (or a tag's
//! reused) with the git data API only, so nothing is pushed to a branch. The port of `scripts/pin-binary.sh`
//! and `scripts/pin.js`: the tag's commit is the release commit's child whose tree is the release commit's
//! with only `binary.json` replaced by the new version and the three archives' SHA-256s. Every failure is
//! `::error::<msg>` on stderr and exit 1, as the JS said; bad usage is clap's 2.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;

use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use serde_json::{Value, json};

use crate::download::agent;
use crate::github::GitData;
use crate::plan::hex;

/// The archives a release builds, in the order `binary.json` names them.
const TARGETS: [&str; 3] = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"];

/// What a tag `v<version>` is on: a commit (a lightweight tag), or a tag object to peel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tagged {
    Commit(String),
    Tag(String),
}

/// Runs `pin`, saying any failure as the JS did and exiting 1.
pub(crate) fn run(version: &str, release: &str, dist: &Path) -> ExitCode {
    match pin(version, release, dist) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            error_line(&why);
            ExitCode::from(1)
        }
    }
}

/// The failure as a GitHub workflow command, at the start of its line (where `say::log`'s prefix would
/// hide it), with control characters broken out of it as `say` does.
#[expect(clippy::print_stderr, reason = "pin's errors are GitHub workflow commands, which must start the line")]
fn error_line(why: &str) {
    eprintln!("::error::{}", why.replace(char::is_control, " ").replace("##[", "## ["));
}

/// The three archives' checksums, from their `.sha256` files in `dist`.
pub(crate) fn archives(version: &str, dist: &Path) -> Result<[(&'static str, String); 3], String> {
    let mut out: [(&str, String); 3] = [("", String::new()), ("", String::new()), ("", String::new())];
    for (slot, target) in out.iter_mut().zip(TARGETS) {
        let name = format!("ci-setup-{target}-v{version}.tar.gz.sha256");
        let text = match fs::read_to_string(dist.join(&name)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("{} has no {name}", dist.display())),
            Err(e) => return Err(format!("{name}: {e}")),
        };
        let parts: Vec<&str> = text.split_whitespace().collect();
        let archive = name.strip_suffix(".sha256").unwrap_or(&name);
        if parts.len() != 2 || !is_sha256(parts[0]) || parts[1] != archive {
            return Err(format!("{name} is not a checksum of its archive"));
        }
        *slot = (target, parts[0].to_owned());
    }
    Ok(out)
}

/// `binary.json` at `old_text`, pinning `version` and the archives in `dist`: the other keys, and their
/// order, kept, with two-space indent and a trailing newline.
pub(crate) fn render(version: &str, dist: &Path, old_text: &str) -> Result<String, String> {
    let mut pin: Value = serde_json::from_str(old_text).map_err(|e| e.to_string())?;
    let object = pin.as_object_mut().ok_or_else(|| "the old binary.json is not an object".to_owned())?;
    object.insert("version".to_owned(), Value::String(version.to_owned()));
    let mut sums = serde_json::Map::new();
    for (target, hash) in archives(version, dist)? {
        sums.insert(target.to_owned(), Value::String(hash));
    }
    object.insert("sha256".to_owned(), Value::Object(sums));
    let mut text = serde_json::to_string_pretty(&pin).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

/// What a `git/matching-refs/tags/v<version>` answer names for exactly that tag, or nothing.
pub(crate) fn tag(version: &str, refs_json: &str) -> Result<Option<Tagged>, String> {
    let refs: Value = serde_json::from_str(refs_json).map_err(|e| e.to_string())?;
    let list = refs.as_array().ok_or_else(|| "the matching-refs answer is not a list".to_owned())?;
    let Some(found) = list.iter().find(|entry| shown(entry, "ref") == format!("refs/tags/v{version}")) else { return Ok(None) };
    let object = found.get("object");
    let (kind, sha) = (
        object.and_then(|o| o.get("type")).and_then(Value::as_str).unwrap_or_default(),
        object.and_then(|o| o.get("sha")).and_then(Value::as_str).unwrap_or_default(),
    );
    if (kind != "commit" && kind != "tag") || !is_sha1(sha) {
        return Err(format!("tag v{version} is on {kind} {sha}, not on a commit or a tag object"));
    }
    Ok(Some(if kind == "tag" { Tagged::Tag(sha.to_owned()) } else { Tagged::Commit(sha.to_owned()) }))
}

/// The commit an annotated tag `v<version>` is on, from a `git/tags/<sha>` answer: never another tag object.
pub(crate) fn peel(version: &str, tag_json: &str) -> Result<String, String> {
    let object: Value = serde_json::from_str(tag_json).map_err(|e| e.to_string())?;
    if shown(&object, "tag") != format!("v{version}") {
        return Err(format!("the tag object {} is {}, not v{version}", shown(&object, "sha"), shown(&object, "tag")));
    }
    let inner = object.get("object");
    let (kind, sha) = (
        inner.and_then(|o| o.get("type")).and_then(Value::as_str).unwrap_or_default(),
        inner.and_then(|o| o.get("sha")).and_then(Value::as_str).unwrap_or_default(),
    );
    if kind != "commit" || !is_sha1(sha) {
        return Err(format!("tag v{version} is on {kind} {sha}, not on a commit"));
    }
    Ok(sha.to_owned())
}

/// The SHA of a git tree object with these entries (mode, type, path, sha), as git computes it: names sort
/// as if a directory's ended in `/`, and a mode loses its leading zeros.
pub(crate) fn tree_sha(entries: &[(&str, &str, &str, &str)]) -> [u8; 20] {
    let key =
        |(.., _mode, kind, path, _sha): &(&str, &str, &str, &str)| if *kind == "tree" { format!("{path}/") } else { (*path).to_owned() };
    let mut body: Vec<u8> = Vec::new();
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by_key(|a| key(a));
    for (mode, _kind, path, sha) in sorted {
        body.extend_from_slice(format!("{} {path}\0", mode.trim_start_matches('0')).as_bytes());
        body.extend_from_slice(&bytes20(sha));
    }
    git_hash("tree", &body)
}

/// The tree of the pinning commit of a release commit: its root tree (`tree_json`, the API's answer for it)
/// with only `binary.json` replaced by what `render` makes of `old_text`.
pub(crate) fn expected_tree(version: &str, dist: &Path, tree_json: &str, old_text: &str) -> Result<String, String> {
    let root: Value = serde_json::from_str(tree_json).map_err(|e| e.to_string())?;
    let Some(list) = root.get("tree").and_then(Value::as_array) else {
        return Err("the release commit's tree is incomplete".to_owned());
    };
    if root.get("truncated") == Some(&Value::Bool(true)) {
        return Err("the release commit's tree is incomplete".to_owned());
    }
    let blob = hex(&git_hash("blob", render(version, dist, old_text)?.as_bytes()));
    let mut found = false;
    let mut owned: Vec<(String, String, String, String)> = Vec::with_capacity(list.len());
    for entry in list {
        let path = shown(entry, "path");
        let sha = if path == "binary.json" {
            found = true;
            blob.clone()
        } else {
            shown(entry, "sha")
        };
        owned.push((shown(entry, "mode"), shown(entry, "type"), path, sha));
    }
    if !found {
        return Err("the release commit has no binary.json".to_owned());
    }
    let entries: Vec<(&str, &str, &str, &str)> =
        owned.iter().map(|(m, t, p, s)| (m.as_str(), t.as_str(), p.as_str(), s.as_str())).collect();
    Ok(hex(&tree_sha(&entries)))
}

/// A tag that already exists is reused only if it is the pinning commit of this release commit and these
/// archives: its one parent is `release`, and its tree is the expected one.
pub(crate) fn reuse(version: &str, dist: &Path, release: &str, commit_json: &str, tree_json: &str, old_text: &str) -> Result<(), String> {
    let commit: Value = serde_json::from_str(commit_json).map_err(|e| e.to_string())?;
    let parents: Vec<String> =
        commit.get("parents").and_then(Value::as_array).map_or_default(|list| list.iter().map(|parent| shown(parent, "sha")).collect());
    let sha = shown(&commit, "sha");
    if parents.len() != 1 || !parents[0].eq_ignore_ascii_case(release) {
        return Err(format!("tag v{version} is on {sha}, whose parents are [{}], not the release commit {release}", parents.join(",")));
    }
    let expected = expected_tree(version, dist, tree_json, old_text)?;
    let tree = commit.get("tree").map_or_else(String::new, |t| shown(t, "sha"));
    if !tree.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "tag v{version} is on {sha}, whose tree is {tree}, not {expected}: the release commit's with only binary.json pinning these archives"
        ));
    }
    Ok(())
}

/// `pin-binary.sh`, step by step, over the git data API.
fn pin(version: &str, release: &str, dist: &Path) -> Result<(), String> {
    let repo = env::var("GITHUB_REPOSITORY").ok().filter(|v| !v.is_empty()).ok_or_else(|| "$GITHUB_REPOSITORY is not set".to_owned())?;
    let api = env::var("GITHUB_API_URL").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "https://api.github.com".to_owned());
    let token = env::var("GH_TOKEN").ok().filter(|v| !v.is_empty()).or_else(|| env::var("GITHUB_TOKEN").ok().filter(|v| !v.is_empty()));
    let agent = agent();
    let client = GitData { agent: &agent, api: &api, name: &repo, token: token.as_deref() };
    let get = |path: &str, accept: &str| -> Result<String, String> {
        client.get(path, accept).map(|body| String::from_utf8_lossy(&body).into_owned())
    };

    let refs = get(&format!("git/matching-refs/tags/v{version}"), "application/vnd.github+json")?;
    let tagged = match tag(version, &refs)? {
        None => None,
        Some(Tagged::Commit(sha)) => Some(sha),
        Some(Tagged::Tag(object)) => Some(peel(version, &get(&format!("git/tags/{object}"), "application/vnd.github+json")?)?),
    };

    let release_commit: Value =
        serde_json::from_str(&get(&format!("git/commits/{release}"), "application/vnd.github+json")?).map_err(|e| e.to_string())?;
    let tree = release_commit
        .get("tree")
        .and_then(|t| t.get("sha"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the release commit {release} has no tree"))?
        .to_owned();
    let tree_json = get(&format!("git/trees/{tree}"), "application/vnd.github+json")?;
    let old_text = get(&format!("contents/binary.json?ref={release}"), "application/vnd.github.raw+json")?;

    if let Some(tagged) = tagged {
        let commit_json = get(&format!("git/commits/{tagged}"), "application/vnd.github+json")?;
        reuse(version, dist, release, &commit_json, &tree_json, &old_text)?;
        print_line(&format!("tag v{version} is already on {tagged}, the pinning commit of {release}"));
        write_output(&tagged)?;
        return Ok(());
    }

    let rendered = render(version, dist, &old_text)?;
    let new_tree = posted_sha(&client.post(
        "git/trees",
        &json!({"base_tree": tree, "tree": [{"path": "binary.json", "mode": "100644", "type": "blob", "content": rendered}]}).to_string(),
    )?)?;
    let sha = posted_sha(&client.post(
        "git/commits",
        &json!({"message": format!("Pin ci-setup {version} in binary.json"), "tree": new_tree, "parents": [release]}).to_string(),
    )?)?;
    print_line(&format!("pinning commit {sha} of {release} made for v{version}"));
    write_output(&sha)
}

/// The `sha` of a `git/trees` or `git/commits` answer.
fn posted_sha(body: &[u8]) -> Result<String, String> {
    let answer: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    answer.get("sha").and_then(Value::as_str).map(ToOwned::to_owned).ok_or_else(|| "the server's answer names no sha".to_owned())
}

/// Appends `sha=<sha>` to `$GITHUB_OUTPUT` when it is set, creating the file if needed.
fn write_output(sha: &str) -> Result<(), String> {
    let Some(file) = env::var("GITHUB_OUTPUT").ok().filter(|v| !v.is_empty()) else { return Ok(()) };
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(&file)
        .and_then(|mut f| f.write_all(format!("sha={sha}\n").as_bytes()))
        .map_err(|e| format!("{file}: {e}"))
}

#[expect(clippy::print_stdout, reason = "pin prints the commit it made, as pin-binary.sh did")]
fn print_line(text: &str) {
    println!("{text}");
}

/// A field as text: its string, or nothing when it isn't one.
fn shown(value: &Value, field: &str) -> String {
    value.get(field).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_sha1(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Git's id for an object: the SHA-1 of `<kind> <len>\0` and its body. Ring's legacy SHA-1, for git's ids.
fn git_hash(kind: &str, body: &[u8]) -> [u8; 20] {
    let mut input = format!("{kind} {}\0", body.len()).into_bytes();
    input.extend_from_slice(body);
    let mut sha = [0_u8; 20];
    sha.copy_from_slice(digest(&SHA1_FOR_LEGACY_USE_ONLY, &input).as_ref());
    sha
}

/// Twenty bytes from a hex id; a bad pair is 0, as the API's ids are taken on trust here.
fn bytes20(text: &str) -> [u8; 20] {
    let mut bytes = [0_u8; 20];
    for (slot, pair) in bytes.iter_mut().zip(text.as_bytes().chunks(2)) {
        let text = std::str::from_utf8(pair).unwrap_or_default();
        *slot = u8::from_str_radix(text, 16).unwrap_or_default();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    fn tempdir(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found as `prune.rs`'s tests do.
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/pin-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("tempdir");
        dir
    }

    /// A dist dir of `version`'s three `.sha256` files (hashes "0"*64, "1"*64, "2"*64), and the old
    /// `binary.json` the node tests used.
    fn fixture(name: &str) -> (PathBuf, String) {
        let dir = tempdir(name);
        let dist = dir.join("dist");
        fs::create_dir_all(&dist).expect("mkdir");
        for (n, target) in TARGETS.iter().enumerate() {
            let archive = format!("ci-setup-{target}-v1.2.3.tar.gz");
            fs::write(dist.join(format!("{archive}.sha256")), format!("{}  {archive}\n", n.to_string().repeat(64))).expect("write");
        }
        (dist, r#"{"releases": "https://example.invalid", "version": "1.2.2", "sha256": {}}"#.to_owned())
    }

    fn expected_rendered() -> String {
        format!(
            "{{\n  \"releases\": \"https://example.invalid\",\n  \"version\": \"1.2.3\",\n  \"sha256\": {{\n    \"x86_64-unknown-linux-musl\": \"{}\",\n    \"aarch64-unknown-linux-musl\": \"{}\",\n    \"aarch64-apple-darwin\": \"{}\"\n  }}\n}}\n",
            "0".repeat(64),
            "1".repeat(64),
            "2".repeat(64)
        )
    }

    #[test]
    fn render_pins_the_version_and_archives_and_keeps_the_rest_in_order() {
        let (dist, old) = fixture("render");
        assert_eq!(render("1.2.3", &dist, &old).expect("render"), expected_rendered());

        // Another key order is kept, and a `sha256` the old file lacked goes last.
        let old = r#"{"version": "1.2.2", "extra": [1, 2], "releases": "https://example.invalid"}"#;
        let expected = format!(
            "{{\n  \"version\": \"1.2.3\",\n  \"extra\": [\n    1,\n    2\n  ],\n  \"releases\": \"https://example.invalid\",\n  \"sha256\": {{\n    \"x86_64-unknown-linux-musl\": \"{}\",\n    \"aarch64-unknown-linux-musl\": \"{}\",\n    \"aarch64-apple-darwin\": \"{}\"\n  }}\n}}\n",
            "0".repeat(64),
            "1".repeat(64),
            "2".repeat(64)
        );
        assert_eq!(render("1.2.3", &dist, old).expect("render"), expected);
    }

    #[test]
    fn render_refuses_a_missing_archive_and_a_bad_checksum_file() {
        let (dist, old) = fixture("render-bad");
        assert_eq!(
            render("1.2.4", &dist, &old),
            Err(format!("{} has no ci-setup-x86_64-unknown-linux-musl-v1.2.4.tar.gz.sha256", dist.display()))
        );
        let name = "ci-setup-x86_64-unknown-linux-musl-v1.2.3.tar.gz.sha256";
        let file = dist.join(name);
        for content in [
            format!("xyz  {}\n", name.strip_suffix(".sha256").expect("a checksum file")),
            format!("{}  other.tar.gz\n", "0".repeat(64)),
            format!("{}  {} extra\n", "0".repeat(64), name.strip_suffix(".sha256").expect("a checksum file")),
        ] {
            fs::write(&file, &content).expect("write");
            assert_eq!(render("1.2.3", &dist, &old), Err(format!("{name} is not a checksum of its archive")), "{content}");
        }
    }

    #[test]
    fn a_tag_is_found_by_its_exact_ref_or_refused() {
        let sha = "a".repeat(40);
        let refs_to = |kind: &str, on: &str| format!(r#"[{{"ref": "refs/tags/v1.2.3", "object": {{"type": "{kind}", "sha": "{on}"}}}}]"#);
        // v1.2.30 is not v1.2.3, and neither is nothing.
        assert_eq!(tag("1.2.3", r#"[{"ref": "refs/tags/v1.2.30", "object": {"type": "commit", "sha": "bbbb"}}]"#), Ok(None));
        assert_eq!(tag("1.2.3", "[]"), Ok(None));
        assert_eq!(tag("1.2.3", &refs_to("commit", &sha)), Ok(Some(Tagged::Commit(sha.clone()))));
        let object = "d".repeat(40);
        assert_eq!(tag("1.2.3", &refs_to("tag", &object)), Ok(Some(Tagged::Tag(object))));
        for (kind, bad) in [("tree", sha.as_str()), ("commit", "bbbb")] {
            assert_eq!(tag("1.2.3", &refs_to(kind, bad)), Err(format!("tag v1.2.3 is on {kind} {bad}, not on a commit or a tag object")));
        }
    }

    #[test]
    fn an_annotated_tag_peels_only_to_its_own_commit() {
        let sha = "a".repeat(40);
        let object = "d".repeat(40);
        let tag_object = |name: &str, kind: &str, on: &str| {
            format!(
                r#"{{"sha": "{object}", "tag": "{name}", "message": "release: run 42\n", "object": {{"type": "{kind}", "sha": "{on}"}}}}"#
            )
        };
        assert_eq!(peel("1.2.3", &tag_object("v1.2.3", "commit", &sha)), Ok(sha.clone()));
        assert_eq!(peel("1.2.3", &tag_object("v1.2.4", "commit", &sha)), Err(format!("the tag object {object} is v1.2.4, not v1.2.3")));
        assert_eq!(peel("1.2.3", &tag_object("v1.2.3", "tag", &sha)), Err(format!("tag v1.2.3 is on tag {sha}, not on a commit")));
    }

    #[test]
    fn tree_sha_is_gits_and_reuse_takes_only_the_pinning_commit() {
        let (dist, old_text) = fixture("tree");
        let rendered = render("1.2.3", &dist, &old_text).expect("render");
        assert_eq!(rendered, expected_rendered());

        // The trees are made by git itself, so the SHA computed here is git's.
        let repo = tempdir("tree-repo").join("repo");
        fs::create_dir_all(&repo).expect("mkdir");
        let git = |args: &[&str], input: &str| {
            let mut child = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("git");
            child.stdin.take().expect("stdin").write_all(input.as_bytes()).expect("write");
            let out = child.wait_with_output().expect("git");
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).expect("utf8").trim().to_owned()
        };
        git(&["init", "-q"], "");
        let (old_blob, new_blob) = (git(&["hash-object", "-w", "--stdin"], &old_text), git(&["hash-object", "-w", "--stdin"], &rendered));
        let (other, nested) = (git(&["hash-object", "-w", "--stdin"], "other\n"), git(&["hash-object", "-w", "--stdin"], "nested\n"));
        let sub = git(&["mktree"], &format!("100644 blob {nested}\tfile\n"));
        // `a.b` sorts before the directory `a` (as `a/`) in git, which is where a naive sort differs.
        let entries = |binary: &str, extra: &str| {
            format!(
                "100644 blob {binary}\tbinary.json\n100644 blob {other}\ta.b\n040000 tree {sub}\ta\n100755 blob {other}\trun.sh\n{extra}"
            )
        };
        let tree_of = |text: String| git(&["mktree"], &text);
        let tree_json = |binary: &str| {
            let list: Vec<String> = [
                ("binary.json", "100644", "blob", binary),
                ("a.b", "100644", "blob", &other),
                ("a", "040000", "tree", &sub),
                ("run.sh", "100755", "blob", &other),
            ]
            .iter()
            .map(|(path, mode, kind, sha)| format!(r#"{{"path": "{path}", "mode": "{mode}", "type": "{kind}", "sha": "{sha}"}}"#))
            .collect();
            format!(r#"{{"truncated": false, "tree": [{}]}}"#, list.join(","))
        };
        let (release_tree, pinned_tree) = (tree_of(entries(&old_blob, "")), tree_of(entries(&new_blob, "")));
        let extra_tree = tree_of(entries(&new_blob, &format!("100644 blob {other}\tEXTRA\n")));
        let wrong_blob = git(&["hash-object", "-w", "--stdin"], &rendered.replace(&"1".repeat(64), &"f".repeat(64)));
        let wrong_tree = tree_of(entries(&wrong_blob, ""));
        assert_ne!(release_tree, pinned_tree);

        for (binary, want) in [(&old_blob, &release_tree), (&new_blob, &pinned_tree)] {
            let entries: [(&str, &str, &str, &str); 4] = [
                ("100644", "blob", "binary.json", binary),
                ("100644", "blob", "a.b", &other),
                ("040000", "tree", "a", &sub),
                ("100755", "blob", "run.sh", &other),
            ];
            assert_eq!(hex(&tree_sha(&entries)), *want);
        }

        assert_eq!(expected_tree("1.2.3", &dist, &tree_json(&old_blob), &old_text), Ok(pinned_tree.clone()));
        assert_eq!(
            expected_tree(
                "1.2.3",
                &dist,
                r#"{"truncated": false, "tree": [{"path": "a.b", "mode": "100644", "type": "blob", "sha": "x"}]}"#,
                &old_text
            ),
            Err("the release commit has no binary.json".to_owned())
        );
        assert_eq!(
            expected_tree("1.2.3", &dist, r#"{"truncated": true, "tree": []}"#, &old_text),
            Err("the release commit's tree is incomplete".to_owned())
        );

        let (release, sha) = ("c".repeat(40), "a".repeat(40));
        let commit_json =
            |parent: &str, tree: &str| format!(r#"{{"sha": "{sha}", "parents": [{{"sha": "{parent}"}}], "tree": {{"sha": "{tree}"}}}}"#);
        let tree_file = tree_json(&old_blob);
        assert_eq!(reuse("1.2.3", &dist, &release, &commit_json(&release, &pinned_tree), &tree_file, &old_text), Ok(()));
        let parent = "b".repeat(40);
        assert_eq!(
            reuse("1.2.3", &dist, &release, &commit_json(&parent, &pinned_tree), &tree_file, &old_text),
            Err(format!("tag v1.2.3 is on {sha}, whose parents are [{parent}], not the release commit {release}"))
        );
        // Another file changed too, binary.json pinning other checksums, or the release commit's own tree.
        for tree in [&extra_tree, &wrong_tree, &release_tree] {
            assert_eq!(
                reuse("1.2.3", &dist, &release, &commit_json(&release, tree), &tree_file, &old_text),
                Err(format!(
                    "tag v1.2.3 is on {sha}, whose tree is {tree}, not {pinned_tree}: the release commit's with only binary.json pinning these archives"
                ))
            );
        }
        assert_eq!(
            reuse("1.2.3", &dist, &release, &commit_json(&release, &pinned_tree), r#"{"truncated": true, "tree": []}"#, &old_text),
            Err("the release commit's tree is incomplete".to_owned())
        );
    }
}
