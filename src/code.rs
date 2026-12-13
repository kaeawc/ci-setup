//! Fetches and checks out one commit with git.

use std::fs;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use crate::download::{Miss, with_retries};
use crate::failure::{Failure, Kind};

/// For one run of git. A fetch that takes longer has stalled, and gets its other tries.
const LIMIT: Duration = Duration::from_mins(2);

pub(crate) struct Code<'a> {
    pub(crate) server: &'a str,
    pub(crate) repo: &'a str,
    pub(crate) sha: &'a str,
    pub(crate) depth: u32,
    pub(crate) token: Option<&'a str>,
    pub(crate) workspace: &'a Path,
}

impl Code<'_> {
    pub(crate) fn fetch(&self) -> Result<(), Failure> {
        fs::create_dir_all(self.workspace).map_err(|e| Failure::new(Kind::Disk, format!("{}: {e}", self.workspace.display())))?;
        let url = format!("{}/{}", self.server, self.repo);
        let depth = format!("--depth={}", self.depth);
        self.git(&["-c", "init.defaultBranch=main", "init", "--quiet"])?;
        self.git(&["config", "remote.origin.url", &url])?;
        self.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"])?;
        let fetch = ["fetch", "--quiet", "--no-tags", "--no-recurse-submodules", "--no-auto-maintenance", &depth, "origin", self.sha];
        with_retries(|| self.try_git(&fetch).map_err(Miss::Retry)).map_err(|why| Failure::new(Kind::Code, why))?;
        self.git(&["checkout", "--quiet", "--force", "--detach", self.sha])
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
        finish("git", output_within(&mut git, LIMIT), args)
    }
}

/// `Command::output`, but a command that takes longer is killed, with everything it started: git leaves
/// the network to a child, which holds git's output open.
fn output_within(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn()?;
    let group = child.id().to_string();
    let (done, ended) = mpsc::channel();
    thread::spawn(move || done.send(child.wait_with_output()));
    ended.recv_timeout(limit).unwrap_or_else(|_| {
        // The shell's own `kill`: std can't signal a group, and not every image has the program.
        Command::new("sh").args(["-c", "kill -9 \"-$0\"", &group]).status()?;
        Err(io::Error::new(io::ErrorKind::TimedOut, format!("stopped, not done after {} s", limit.as_secs())))
    })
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
    use std::io::Read as _;

    use super::*;

    #[test]
    fn makes_the_header_actions_checkout_sends() {
        // printf 'x-access-token:abc' | base64
        assert_eq!(authorization("abc"), "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46YWJj");
    }

    #[test]
    fn a_git_that_never_ends_is_killed_with_its_children() {
        let (mut alive, held) = io::pipe().expect("pipe");
        let mut git = Command::new("sh");
        git.args(["-c", "sleep 1000 | cat"]).stdin(held);
        let ran = output_within(&mut git, Duration::from_millis(100));
        drop(git);
        let why = finish("git", ran, &["fetch"]).unwrap_err();
        assert_eq!(why, "git fetch: stopped, not done after 0 s");
        // `sleep` holds the other end for as long as it lives.
        assert_eq!(alive.read(&mut [0]).expect("read"), 0);
    }
}
