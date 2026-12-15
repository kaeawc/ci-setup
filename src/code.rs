//! Fetches and checks out one commit with git.

use std::fs;
use std::io::{self, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use crate::download::{Miss, with_retries};
use crate::failure::{Failure, Kind};
use crate::gitdir;

pub(crate) struct Code<'a> {
    pub(crate) server: &'a str,
    pub(crate) repo: &'a str,
    pub(crate) sha: &'a str,
    pub(crate) depth: u32,
    pub(crate) token: Option<&'a str>,
    pub(crate) workspace: &'a Path,
    pub(crate) limits: Limits,
}

/// When git is stopped.
pub(crate) struct Limits {
    /// After this long without a word. While git gets anywhere, it says so about once a second.
    silence: Duration,
    /// How long it then has to clean up.
    grace: Duration,
    /// For all of git, every try included.
    end: Instant,
}

impl Limits {
    pub(crate) fn from(start: Instant) -> Self {
        Self { silence: Duration::from_mins(2), grace: Duration::from_secs(5), end: start + Duration::from_mins(30) }
    }
}

impl Code<'_> {
    pub(crate) fn fetch(&self) -> Result<(), Failure> {
        fs::create_dir_all(self.workspace).map_err(|e| Failure::new(Kind::Disk, format!("{}: {e}", self.workspace.display())))?;
        let url = format!("{}/{}", self.server, self.repo);
        let depth = format!("--depth={}", self.depth);
        self.git(&["-c", "init.defaultBranch=main", "init", "--quiet"])?;
        self.git(&["config", "remote.origin.url", &url])?;
        self.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"])?;
        // git says nothing while it unpacks fewer objects than this limit, however large they are.
        let mut fetch = vec!["-c", "fetch.unpackLimit=1", "fetch", "--progress", "--no-recurse-submodules", "--no-auto-maintenance"];
        // As actions/checkout: a depth of 0 is all history and every tag, 1 or more is shallow with no tags.
        if self.depth == 0 {
            fetch.extend(["origin", self.sha, "+refs/tags/*:refs/tags/*"]);
        } else {
            fetch.extend(["--no-tags", &depth, "origin", self.sha]);
        }
        let lock = gitdir::dirs(self.workspace).pop().unwrap_or_default().join("shallow.lock");
        let fetched = with_retries(|| {
            let not_ours = lock.exists();
            self.try_git(&fetch).map_err(|why| {
                // Left by a git that was killed, and in the way of the next.
                if !not_ours {
                    let _ = fs::remove_file(&lock);
                }
                Miss::Retry(why)
            })
        });
        fetched.map_err(|why| Failure::new(Kind::Code, why))?;
        self.git(&["checkout", "--quiet", "--progress", "--force", "--detach", self.sha])
    }

    fn git(&self, args: &[&str]) -> Result<(), Failure> {
        self.try_git(args).map_err(|why| Failure::new(Kind::Code, why))
    }

    fn try_git(&self, args: &[&str]) -> Result<(), String> {
        let mut git = Command::new("git");
        git.args(args).current_dir(self.workspace).stdin(Stdio::null());
        git.env("GIT_TERMINAL_PROMPT", "0").env_remove("ACTIONS_RUNTIME_TOKEN").env_remove("GITHUB_TOKEN");
        // As actions/checkout does: LFS files stay pointers, also where git-lfs is installed.
        git.env("GIT_LFS_SKIP_SMUDGE", "1");
        if let Some(token) = self.token {
            // In git's environment only: not in .git/config, and not in the arguments `ps` shows.
            let n: usize = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
            git.env("GIT_CONFIG_COUNT", (n + 1).to_string())
                .env(format!("GIT_CONFIG_KEY_{n}"), format!("http.{}/.extraheader", self.server))
                .env(format!("GIT_CONFIG_VALUE_{n}"), authorization(token));
        }
        finish("git", output_within(&mut git, &self.limits), args)
    }
}

/// Runs a command, and gives what it wrote to stderr. One that reaches a limit is stopped with everything it
/// started: git leaves the network to a child, which holds git's stderr open.
fn output_within(command: &mut Command, limits: &Limits) -> io::Result<Output> {
    let mut child = command.stdout(Stdio::null()).stderr(Stdio::piped()).process_group(0).spawn()?;
    let mut pipe = child.stderr.take().ok_or_else(|| io::Error::other("no stderr"))?;
    // Closed once the command and everything that holds its stderr is gone.
    let (says, said) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            if says.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut stderr = Vec::new();
    let why = loop {
        let left = limits.end.saturating_duration_since(Instant::now());
        match said.recv_timeout(limits.silence.min(left)) {
            Ok(bytes) => stderr.extend(bytes),
            Err(RecvTimeoutError::Disconnected) => {
                return Ok(Output { status: child.wait()?, stdout: Vec::new(), stderr: without_progress(&stderr) });
            }
            Err(RecvTimeoutError::Timeout) if left < limits.silence => break "stopped, git's time is up".to_owned(),
            Err(RecvTimeoutError::Timeout) => break format!("stopped, no progress for {} s", limits.silence.as_secs()),
        }
    };

    // The shell's own `kill`: std can't signal a group, and not every image has the program.
    let group = child.id().to_string();
    let signal = |name| Command::new("sh").args(["-c", "kill -s \"$1\" -- \"-$0\"", &group, name]).stderr(Stdio::null()).status();
    // git removes its lock files on SIGTERM, and can't on SIGKILL.
    signal("TERM")?;
    let end = Instant::now() + limits.grace;
    while Instant::now() < end && said.recv_timeout(end.saturating_duration_since(Instant::now())).is_ok() {}
    signal("KILL")?;
    child.wait()?;
    Err(io::Error::new(io::ErrorKind::TimedOut, why))
}

/// What is left of git's stderr without the lines it counts with, such as `Receiving objects:  42% (21/50)`.
fn without_progress(stderr: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(stderr);
    let counts = |line: &str| line.contains("% (") || line.contains(" objects: ") || line.starts_with("remote: Total ");
    let lines = text.split(['\r', '\n']).map(str::trim).filter(|line| !line.is_empty() && !counts(line));
    lines.collect::<Vec<_>>().join("\n").into()
}

/// What a command that failed said, or nothing.
pub(crate) fn finish(program: &str, ran: io::Result<Output>, args: &[&str]) -> Result<(), String> {
    let what = args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).unwrap_or(&"");
    match ran {
        Err(e) => Err(format!("{program} {what}: {e}")),
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(format!("{program} {what}: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())),
    }
}

/// The header actions/checkout sends.
fn authorization(token: &str) -> String {
    format!("AUTHORIZATION: basic {}", BASE64_STANDARD.encode(format!("x-access-token:{token}")))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn limits(silence: u64, grace: u64, all: u64) -> Limits {
        let [silence, grace, all] = [silence, grace, all].map(Duration::from_millis);
        Limits { silence, grace, end: Instant::now() + all }
    }

    /// Runs real git against a server whose first answer stops inside the pack and then does `then`. Later
    /// answers are whole. Gives the result and how often git asked.
    fn fetch(name: &str, then: &str, limits: Limits) -> (Result<(), Failure>, usize) {
        // `CARGO_TARGET_TMPDIR`, found from target/debug/deps/<test>: cargo names it only to integration tests.
        let exe = std::env::current_exe().expect("the test's path");
        let dir: PathBuf = exe.ancestors().nth(3).expect("target").join(format!("tmp/{name}-{}", std::process::id()));
        let (repo, workspace, script) = (dir.join("server/owner/app"), dir.join("workspace"), dir.join("upload"));
        let git = |dir: &Path, args: &[&str]| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
            let out = Command::new("git").args(who).args(args).current_dir(dir).output().expect("run git");
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).expect("UTF-8").trim().to_owned()
        };
        fs::create_dir_all(&repo).and_then(|()| fs::create_dir_all(&workspace)).expect("mkdir");
        let mut noise = Vec::new();
        fs::File::open("/dev/urandom").and_then(|f| f.take(400_000).read_to_end(&mut noise)).expect("noise");
        fs::write(repo.join("noise"), &noise).expect("write");
        git(&repo, &["init", "--quiet"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "--quiet", "--message=one"]);
        let sha = git(&repo, &["rev-parse", "HEAD"]);

        // One byte at a time: git and the server still have questions for each other before the pack.
        let text = format!(
            "echo >>\"$0.asked\"\n[ $(wc -l <\"$0.asked\") = 1 ] || exec git upload-pack \"$@\"\n\
             git upload-pack \"$@\" | {{ dd bs=1 count=50000 2>/dev/null; {then}; }}\n"
        );
        fs::write(&script, text).expect("write");
        git(&workspace, &["init", "--quiet"]);
        git(&workspace, &["config", "remote.origin.uploadpack", &format!("sh '{}'", script.display())]);

        let server = format!("file://{}", dir.join("server").display());
        let code = Code { server: &server, repo: "owner/app", sha: &sha, depth: 1, token: None, workspace: &workspace, limits };
        let result = code.fetch();
        if result.is_ok() {
            assert!(fs::read(workspace.join("noise")).expect("the code") == noise, "the code differs");
        }
        let asked = fs::read(dir.join("upload.asked")).expect("git asked").len();
        fs::remove_dir_all(&dir).expect("clean up");
        (result, asked)
    }

    #[test]
    fn makes_the_header_actions_checkout_sends() {
        // printf 'x-access-token:abc' | base64
        assert_eq!(authorization("abc"), "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46YWJj");
    }

    #[test]
    fn a_fetch_that_stalls_inside_the_pack_is_tried_again() {
        let (result, asked) = fetch("stalls", "sleep 1000", limits(2_000, 5_000, 25_000));
        result.expect("the second try");
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_killed_fetch_leaves_no_lock_for_the_next_try() {
        // Takes git and all it started, at once.
        let (result, asked) = fetch("killed", "kill -9 0", limits(20_000, 5_000, 25_000));
        result.expect("the second try");
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_slow_fetch_that_gets_somewhere_is_left_alone() {
        let slowly = "for i in 1 2 3 4 5 6 7 8 9 10; do dd bs=20000 count=1 2>/dev/null; sleep 0.5; done; cat";
        let (result, asked) = fetch("slow", slowly, limits(3_000, 5_000, 25_000));
        result.expect("the first try");
        assert_eq!(asked, 1);
    }

    #[test]
    fn progress_has_an_end_too() {
        let mut git = Command::new("sh");
        git.args(["-c", "while echo 1 >&2; do sleep 0.05; done"]).stdin(Stdio::null());
        let why = output_within(&mut git, &limits(20_000, 5_000, 300)).unwrap_err();
        assert_eq!(why.to_string(), "stopped, git's time is up");
    }

    #[test]
    fn a_stalled_git_may_clean_up() {
        let (mut heard, says) = io::pipe().expect("pipe");
        let mut git = Command::new("sh");
        git.args(["-c", "trap 'echo cleaned >&0; exit 1' TERM; echo ready >&0; sleep 1000 & wait"]).stdin(says);
        let ran = output_within(&mut git, &limits(1_000, 10_000, 20_000));
        drop(git);
        assert_eq!(finish("git", ran, &["fetch"]).unwrap_err(), "git fetch: stopped, no progress for 1 s");
        let mut text = String::new();
        heard.read_to_string(&mut text).expect("read");
        assert_eq!(text, "ready\ncleaned\n");
    }

    #[test]
    fn a_git_that_never_ends_is_killed_with_its_children() {
        let (mut alive, held) = io::pipe().expect("pipe");
        let mut git = Command::new("sh");
        git.args(["-c", "trap '' TERM; echo ready >&0; sleep 1000 | cat"]).stdin(held);
        output_within(&mut git, &limits(1_000, 100, 20_000)).unwrap_err();
        drop(git);
        // `sleep` holds the other end for as long as it lives.
        let mut text = String::new();
        alive.read_to_string(&mut text).expect("read");
        assert_eq!(text, "ready\n");
    }

    #[test]
    fn an_error_is_shown_without_the_counting() {
        let said = b"remote: Enumerating objects: 5, done.\nremote: Total 5 (delta 0)\nReceiving objects:  20% (1/5)\r\
                     Receiving objects: 100% (5/5), done.\nremote: Repository not found.\nfatal: early EOF\n";
        assert_eq!(String::from_utf8_lossy(&without_progress(said)), "remote: Repository not found.\nfatal: early EOF");
    }
}
