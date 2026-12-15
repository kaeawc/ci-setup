//! A runner and a GitHub of our own: directories under `CARGO_TARGET_TMPDIR`, and a server on this
//! machine that has the key files, the cache service and the archives.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ring::digest::{SHA256, digest};
use serde_json::{Value, json};

// What the action calls this machine: the binary's own table, so that a machine it has no build for is not guessed.
#[path = "../../src/target.rs"]
mod target;
pub(crate) use target::TARGET;

pub(crate) const TOOLCHAIN_FILE: &str = "[toolchain]\nchannel = \"1.99.1\"\n";
pub(crate) const TOKEN: &str = "ghs_code-token";
pub(crate) const CACHE_TOKEN: &str = "cache-token";

/// What a request for a part of an archive gets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Network {
    Good,
    /// Every part fails once, cut short.
    FailsOnce,
    /// The first part comes, then nothing does.
    Dies,
}

pub(crate) struct Entry {
    pub(crate) key: String,
    pub(crate) archive: Vec<u8>,
    pub(crate) network: Network,
}

/// One row of the Actions caches list, as `prune --caches` reads it.
#[derive(Clone)]
pub(crate) struct CacheRow {
    pub(crate) id: u64,
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) ref_: String,
    pub(crate) accessed: String,
}

#[derive(Default)]
pub(crate) struct Server {
    /// The releases' archives.
    pub(crate) files: BTreeMap<String, Vec<u8>>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) service_down: bool,
    /// What the API answers instead of a file or the list of files, if anything: a status, a header and a body.
    pub(crate) api_refuses: Option<(u16, &'static str, &'static str)>,
    /// The repository is too large for the API to list whole.
    pub(crate) large: bool,
    /// The questions asked of the API, without the repository's name.
    pub(crate) api_asked: Vec<String>,
    /// The repository's directory.
    repo: PathBuf,
    /// No archive is sent before this exists.
    pub(crate) waits_for: Option<PathBuf>,
    /// The bodies of the questions asked of the cache service.
    pub(crate) asked: Vec<Value>,
    /// The Actions caches list, served two a page however many were asked for, so a list
    /// of more than two takes more than one page.
    pub(crate) cache_list: Vec<CacheRow>,
    /// The Actions cache ids a DELETE named, in the order they came.
    pub(crate) cache_deleted: Vec<u64>,
    /// The caches list page that fails, if any.
    pub(crate) cache_fail_page: Option<u64>,
    /// `pin`'s git-data fixtures: the matching-refs answer, and tag objects, commits, trees and
    /// `binary.json` contents by the sha or ref asked for. Anything absent is a 404, as GitHub's is.
    pub(crate) pin_refs: Option<String>,
    pub(crate) pin_tags: BTreeMap<String, String>,
    pub(crate) pin_commits: BTreeMap<String, String>,
    pub(crate) pin_trees: BTreeMap<String, String>,
    pub(crate) pin_binary: BTreeMap<String, String>,
    /// The bodies `pin` posted to `git/trees` and to `git/commits`, in the order they came.
    pub(crate) pin_tree_posts: Vec<Value>,
    pub(crate) pin_commit_posts: Vec<Value>,
    /// The shas the posted-to answers name.
    pub(crate) pin_new_tree: String,
    pub(crate) pin_new_commit: String,
    served: BTreeMap<String, u32>,
}

/// One job: its home, its workspace, and the GitHub it talks to.
pub(crate) struct Job {
    pub(crate) dir: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) sha: String,
    pub(crate) server: Arc<Mutex<Server>>,
    url: String,
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .output()
        .expect("run git");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("UTF-8").trim().to_owned()
}

fn commit_all(repo: &Path) -> String {
    git(repo, &["add", "."]);
    git(repo, &["commit", "--quiet", "--message=one"]);
    git(repo, &["rev-parse", "HEAD"])
}

impl Job {
    /// A repository with one commit, and empty caches.
    pub(crate) fn new(name: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}-{n}", std::process::id()));
        let (home, repo) = (dir.join("home"), dir.join("server/owner/app"));
        let workspace = home.join("work/app/app");
        for d in [&home, &repo, &dir.join("bin")] {
            fs::create_dir_all(d).expect("make the directories");
        }
        fs::write(repo.join("rust-toolchain.toml"), TOOLCHAIN_FILE).expect("write");
        fs::write(repo.join("Cargo.lock"), "lock 1").expect("write");
        fs::write(repo.join("Cargo.toml"), "manifest 1").expect("write");
        git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        let sha = commit_all(&repo);

        let server = Arc::new(Mutex::new(Server { repo, ..Server::default() }));
        let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let (shared, at) = (Arc::clone(&server), url.clone());
        // Ends with the test's process.
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (shared, at) = (Arc::clone(&shared), at.clone());
                thread::spawn(move || answer(stream, &shared, &at));
            }
        });
        let job = Self { dir, home, workspace, sha, server, url };
        job.program("rustup", "echo \"$PWD: $*\" >>\"$HOME/rustup.log\"");
        job
    }

    /// Puts a shell script first on the job's `PATH`.
    pub(crate) fn program(&self, name: &str, script: &str) {
        let path = self.dir.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// Adds a commit with one more file to the repository, and gives its id.
    pub(crate) fn commit(&self, name: &str, text: &str) -> String {
        let repo = self.dir.join("server/owner/app");
        let file = repo.join(name);
        fs::create_dir_all(file.parent().expect("a directory")).and_then(|()| fs::write(file, text)).expect("write");
        commit_all(&repo)
    }

    /// The same without a file that was there.
    pub(crate) fn commit_removal(&self, name: &str) -> String {
        let repo = self.dir.join("server/owner/app");
        fs::remove_file(repo.join(name)).expect("remove");
        commit_all(&repo)
    }

    /// The same with a symlink.
    pub(crate) fn commit_link(&self, name: &str, target: &str) -> String {
        let repo = self.dir.join("server/owner/app");
        symlink(target, repo.join(name)).expect("link");
        commit_all(&repo)
    }

    /// Makes the workspace a worktree of a repository in the home.
    pub(crate) fn worktree(&self, name: &str) {
        let main = self.home.join(name);
        fs::create_dir_all(&main).and_then(|()| fs::write(main.join("file"), "")).expect("write");
        git(&main, &["init", "--quiet"]);
        commit_all(&main);
        git(&main, &["worktree", "add", "--quiet", "--detach", self.workspace.to_str().expect("UTF-8")]);
    }

    /// Adds a cache entry.
    pub(crate) fn cache(&self, key: &str, archive: Vec<u8>, network: Network) {
        self.server.lock().expect("lock").entries.push(Entry { key: key.to_owned(), archive, network });
    }

    /// Puts the given rows in the Actions caches list, and clears what was deleted from it.
    pub(crate) fn caches(&self, rows: Vec<CacheRow>) {
        let mut server = self.server.lock().expect("lock");
        server.cache_list = rows;
        server.cache_deleted.clear();
        server.cache_fail_page = None;
    }

    /// Makes one page of the Actions caches list fail.
    pub(crate) fn fail_cache_page(&self, page: u64) {
        self.server.lock().expect("lock").cache_fail_page = Some(page);
    }

    /// The Actions cache ids deleted so far, in the order they were deleted.
    pub(crate) fn deleted_caches(&self) -> Vec<u64> {
        self.server.lock().expect("lock").cache_deleted.clone()
    }

    /// Puts a file where `{url}/releases` and then `path` lead, as a release's download does.
    pub(crate) fn release(&self, path: &str, file: Vec<u8>) {
        self.server.lock().expect("lock").files.insert(format!("/releases/{path}"), file);
    }

    /// Where the releases of `release` are.
    pub(crate) fn releases(&self) -> String {
        format!("{}/releases", self.url)
    }

    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut command = self.on_runner(env!("CARGO_BIN_EXE_ci-setup"));
        command.args(args).env("GITHUB_TOKEN", TOKEN);
        command
    }

    /// `node index.js` as the runner starts it, with `sha256` as the pinned hash of the real binary's archive
    /// unless it is given.
    pub(crate) fn action(&self, sha256: Option<&str>, inputs: &[(&str, &str)]) -> Ran {
        self.action_of("9.9.9", "9.9.9", sha256, inputs)
    }

    /// The same at a commit whose `Cargo.toml` says `source` and whose `binary.json` pins `version`.
    pub(crate) fn action_of(&self, source: &str, version: &str, sha256: Option<&str>, inputs: &[(&str, &str)]) -> Ran {
        let target = TARGET.expect("a build for this machine");
        let (action, temp) = (self.dir.join("action"), self.dir.join("temp"));
        fs::create_dir_all(&temp).and_then(|()| fs::create_dir_all(&action)).expect("mkdir");
        fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("index.js"), action.join("index.js")).expect("copy");
        fs::write(action.join("Cargo.toml"), format!("[package]\nversion = \"{source}\"\n")).expect("write");
        // The pins of the tools that the job published, if it did.
        if self.dir.join("tools.json").is_file() {
            fs::copy(self.dir.join("tools.json"), action.join("tools.json")).expect("copy");
        }
        let binary = Path::new(env!("CARGO_BIN_EXE_ci-setup"));
        let mut tar = Command::new("tar");
        tar.args(["-czf", "-", "-C"]).arg(binary.parent().expect("a directory")).arg("ci-setup");
        let archive = tar.output().expect("run tar").stdout;
        // ring shows a digest as `SHA256:59fc…`.
        let sum = format!("{:?}", digest(&SHA256, &archive)).replace("SHA256:", "");
        let pin = json!({
            "releases": format!("{}/releases", self.url),
            "version": version,
            "sha256": {target: sha256.unwrap_or(&sum)},
        });
        fs::write(action.join("binary.json"), pin.to_string()).expect("write");
        let name = format!("/releases/v{version}/ci-setup-{target}-v{version}.tar.gz");
        self.server.lock().expect("lock").files.insert(name, archive);

        let mut node = self.on_runner("node");
        node.arg(action.join("index.js")).env("RUNNER_TEMP", temp).env("INPUT_TOKEN", TOKEN);
        node.envs(inputs.iter().map(|(name, value)| (format!("INPUT_{}", name.to_uppercase()), value)));
        Ran::new(node.output().expect("run node"))
    }

    fn on_runner(&self, program: &str) -> Command {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", format!("{}:{path}", self.dir.join("bin").display()))
            .env("HOME", &self.home)
            .env("GITHUB_WORKSPACE", &self.workspace)
            .env("GITHUB_SERVER_URL", format!("file://{}", self.dir.join("server").display()))
            .env("GITHUB_API_URL", format!("{}/api", self.url))
            .env("GITHUB_REPOSITORY", "owner/app")
            .env("GITHUB_SHA", &self.sha)
            .env("GITHUB_JOB", "test")
            .env("GITHUB_OUTPUT", self.dir.join("output"))
            .env("GITHUB_PATH", self.dir.join("path"))
            .env("RUNNER_OS", "Linux")
            .env("RUNNER_ARCH", "X64")
            .env("RUNNER_TEMP", self.dir.join("temp"))
            .env("ACTIONS_RESULTS_URL", format!("{}/", self.url))
            .env("ACTIONS_RUNTIME_TOKEN", CACHE_TOKEN);
        command
    }

    pub(crate) fn run(&self, args: &[&str]) -> Ran {
        Ran::new(self.command(args).output().expect("run ci-setup"))
    }

    pub(crate) fn toolchain(&self) -> PathBuf {
        self.home.join(".rustup/toolchains")
    }

    /// What the runner added to the `PATH` of the job's later steps.
    pub(crate) fn path_additions(&self) -> String {
        fs::read_to_string(self.dir.join("path")).unwrap_or_default()
    }

    pub(crate) fn outputs(&self) -> String {
        fs::read_to_string(self.dir.join("output")).unwrap_or_default()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(crate) struct Ran {
    pub(crate) code: Option<i32>,
    pub(crate) said: String,
}

impl Ran {
    pub(crate) fn new(out: Output) -> Self {
        let said = [out.stdout, out.stderr].map(|s| String::from_utf8(s).expect("UTF-8")).concat();
        Self { code: out.status.code(), said }
    }

    #[track_caller]
    pub(crate) fn expect(&self, code: i32, says: &[&str]) {
        assert_eq!(self.code, Some(code), "{}", self.said);
        for text in says {
            assert!(self.said.contains(text), "{text:?} is not in:\n{}", self.said);
        }
        for secret in [TOKEN, CACHE_TOKEN, "sig=secret"] {
            assert!(!self.said.contains(secret), "{secret} is in:\n{}", self.said);
        }
    }
}

fn answer(stream: TcpStream, shared: &Mutex<Server>, url: &str) {
    let mut reader = BufReader::new(&stream);
    let mut head = String::new();
    while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
    let header =
        |name: &str| head.lines().find_map(|l| l.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case(name))).map(|(_, v)| v.to_owned());
    let length = header("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("the request's body");
    let path = head.split(' ').nth(1).unwrap_or_default();
    let method = head.split(' ').next().unwrap_or_default();
    let bearer = header("authorization").unwrap_or_default();
    let mut server = shared.lock().expect("lock");
    let (status, range, reply, send) = if let Some(asked) = path.strip_prefix("/api/repos/owner/app/") {
        assert_eq!(bearer, format!("Bearer {TOKEN}"));
        server.api_asked.push(asked.to_owned());
        if let Some((status, header, body)) = server.api_refuses {
            let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{header}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = (&stream).write_all(head.as_bytes());
            return;
        }
        let (status, reply) = if let Some(pair) = pin_answer(&mut server, asked, method, &body) {
            pair
        } else if method == "DELETE" {
            match asked.strip_prefix("actions/caches/").and_then(|id| id.parse::<u64>().ok()) {
                Some(id) => {
                    server.cache_deleted.push(id);
                    (204, Vec::new())
                }
                None => (404, b"{}".to_vec()),
            }
        } else if let Some(query) = asked.strip_prefix("actions/caches?") {
            let page = query.split('&').find_map(|part| part.strip_prefix("page=")).and_then(|page| page.parse::<u64>().ok()).unwrap_or(1);
            if server.cache_fail_page == Some(page) {
                (502, b"bad gateway".to_vec())
            } else {
                // Two a page, whatever was asked for, so more than two rows take more than one page.
                let start = usize::try_from(page.saturating_sub(1) * 2).unwrap_or(usize::MAX);
                let rows: Vec<Value> = server
                    .cache_list
                    .iter()
                    .skip(start)
                    .take(2)
                    .map(|row| {
                        json!({
                            "id": row.id,
                            "key": row.key,
                            "size_in_bytes": row.size,
                            "ref": row.ref_,
                            "last_accessed_at": row.accessed,
                        })
                    })
                    .collect();
                let total = server.cache_list.len();
                (200, json!({"total_count": total, "actions_caches": rows}).to_string().into_bytes())
            }
        } else {
            api(&server, asked).map_or_else(|| (404, b"{}".to_vec()), |reply| (200, reply))
        };
        let length = reply.len();
        (status, None, reply, length)
    } else if path.starts_with("/releases/") {
        let (status, file) = server.files.get(path).map_or((404, Vec::new()), |file| (200, file.clone()));
        let length = file.len();
        (status, None, file, length)
    } else if path.starts_with("/twirp/") {
        assert_eq!(path, "/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL");
        assert_eq!(bearer, format!("Bearer {CACHE_TOKEN}"));
        let ask: Value = serde_json::from_slice(&body).expect("JSON");
        let reply = find(&server, &ask, url).to_string().into_bytes();
        server.asked.push(ask);
        let status = if server.service_down { 500 } else { 200 };
        let length = reply.len();
        (status, None, reply, length)
    } else {
        // An archive's URL needs no token: its signature is in it.
        assert_eq!(bearer, "");
        while server.waits_for.as_ref().is_some_and(|path| !path.exists()) {
            #[expect(clippy::disallowed_methods, reason = "a file says nothing when it appears")]
            thread::sleep(Duration::from_millis(5));
        }
        part(&mut server, path, &header("range").expect("a range"))
    };
    drop(server);
    let range = range.map_or_default(|r| format!("Content-Range: {r}\r\n"));
    let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{range}Connection: close\r\n\r\n", reply.len());
    let mut to = &stream;
    let _ = to.write_all(head.as_bytes()).and_then(|()| to.write_all(&reply[..send]));
}

/// `pin`'s git-data endpoints, when they answer: the trees and commits it posts (recorded, with the fixed
/// shas answered), and its fixtures. `None` leaves the request to the file-and-list API below.
fn pin_answer(server: &mut Server, asked: &str, method: &str, body: &[u8]) -> Option<(u16, Vec<u8>)> {
    if method == "POST" {
        return Some(if asked == "git/trees" {
            server.pin_tree_posts.push(serde_json::from_slice(body).expect("JSON"));
            (201, json!({"sha": server.pin_new_tree}).to_string().into_bytes())
        } else if asked == "git/commits" {
            server.pin_commit_posts.push(serde_json::from_slice(body).expect("JSON"));
            (201, json!({"sha": server.pin_new_commit}).to_string().into_bytes())
        } else {
            (404, b"{}".to_vec())
        });
    }
    if method != "GET" {
        return None;
    }
    if asked.starts_with("git/matching-refs/tags/") {
        Some((200, server.pin_refs.clone().unwrap_or_else(|| "[]".to_owned()).into_bytes()))
    } else if let Some(object) = asked.strip_prefix("git/tags/") {
        Some(fixture(&server.pin_tags, object))
    } else if let Some(commit) = asked.strip_prefix("git/commits/") {
        Some(fixture(&server.pin_commits, commit))
    } else if let Some(tree) = asked.strip_prefix("git/trees/").map(|t| t.split('?').next().expect("a tree")) {
        server.pin_trees.contains_key(tree).then(|| fixture(&server.pin_trees, tree))
    } else if let Some(reference) =
        asked.strip_prefix("contents/binary.json?ref=").filter(|reference| server.pin_binary.contains_key(*reference))
    {
        Some(fixture(&server.pin_binary, reference))
    } else {
        None
    }
}

/// A `pin` fixture by the sha or ref asked for, or the 404 GitHub gives for one it hasn't.
fn fixture(fixtures: &BTreeMap<String, String>, asked: &str) -> (u16, Vec<u8>) {
    fixtures.get(asked).map_or((404, b"{}".to_vec()), |text| (200, text.clone().into_bytes()))
}

/// A file at a commit, or the list of files there, from the repository itself.
fn api(server: &Server, asked: &str) -> Option<Vec<u8>> {
    let read = |args: &[&str]| {
        let out = Command::new("git").args(args).current_dir(&server.repo).output().expect("run git");
        out.status.success().then_some(out.stdout)
    };
    if let Some((name, sha)) = asked.strip_prefix("contents/").and_then(|file| file.split_once("?ref=")) {
        // Like the API, this follows a symlink.
        let listed = String::from_utf8(read(&["ls-tree", sha, name])?).expect("UTF-8");
        let file = read(&["show", &format!("{sha}:{name}")])?;
        let target = String::from_utf8_lossy(&file).into_owned();
        return if listed.starts_with("120000") { read(&["show", &format!("{sha}:{target}")]) } else { Some(file) };
    }
    let sha = asked.strip_prefix("git/trees/").expect("a tree");
    let (sha, whole) = sha.strip_suffix("?recursive=1").map_or((sha, false), |sha| (sha, true));
    // `-t` lists directories too, as the API does.
    let args = ["ls-tree", sha, "-r", "-t"];
    let listed = String::from_utf8(read(&args[..if whole { 4 } else { 2 }])?).expect("UTF-8");
    let entry = |line: &str| {
        let (what, path) = line.split_once('\t').expect("a path");
        let what: Vec<_> = what.split(' ').collect();
        json!({"path": path, "mode": what[0], "type": what[1], "sha": what[2]})
    };
    // A list that was cut off isn't one to count on.
    let cut = if whole && server.large { 1 } else { usize::MAX };
    let tree: Vec<_> = listed.lines().take(cut).map(entry).collect();
    Some(json!({"tree": tree, "truncated": cut == 1}).to_string().into_bytes())
}

/// As GitHub does: the key itself, else the newest entry whose key starts with one of the keys.
fn find(server: &Server, ask: &Value, url: &str) -> Value {
    let text = |v: &Value| v.as_str().expect("text").to_owned();
    let mut keys = vec![text(&ask["key"])];
    keys.extend(ask["restore_keys"].as_array().expect("keys").iter().map(text));
    let exact = server.entries.iter().position(|e| e.key == keys[0]);
    let found = exact.or_else(|| keys.iter().find_map(|k| server.entries.iter().rposition(|e| e.key.starts_with(k))));
    match found {
        Some(i) => {
            json!({"ok": true, "matched_key": server.entries[i].key, "signed_download_url": format!("{url}/blob/{i}?sig=secret")})
        }
        None => json!({"ok": false, "matched_key": "", "signed_download_url": ""}),
    }
}

/// Status, `Content-Range`, body, and how much of the body to send before hanging up.
fn part(server: &mut Server, path: &str, range: &str) -> (u16, Option<String>, Vec<u8>, usize) {
    let index: usize = path.strip_prefix("/blob/").and_then(|p| p.strip_suffix("?sig=secret")).expect("a blob").parse().expect("index");
    let (first, last) = range.strip_prefix("bytes=").and_then(|r| r.split_once('-')).expect("a range");
    let (first, last): (usize, usize) = (first.parse().expect("first"), last.parse().expect("last"));
    let times = server.served.entry(format!("{path} {first}")).or_default();
    *times += 1;
    let again = *times > 1;
    let entry = &server.entries[index];
    let last = last.min(entry.archive.len() - 1);
    let body = entry.archive[first..=last].to_vec();
    let send = match entry.network {
        Network::FailsOnce if !again => body.len() / 2,
        Network::Dies if first > 0 => 0,
        _ => body.len(),
    };
    (206, Some(format!("bytes {first}-{last}/{}", entry.archive.len())), body, send)
}
