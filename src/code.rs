//! Fetches and checks out one commit with git.

use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use crate::download::{Miss, with_retries};
use crate::failure::{Failure, Kind};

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
        if let Some(token) = self.token {
            // In git's environment only: not in .git/config, and not in the arguments `ps` shows.
            let n: usize = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
            git.env("GIT_CONFIG_COUNT", (n + 1).to_string())
                .env(format!("GIT_CONFIG_KEY_{n}"), format!("http.{}/.extraheader", self.server))
                .env(format!("GIT_CONFIG_VALUE_{n}"), authorization(token));
        }
        finish("git", git.output(), args)
    }
}

/// What a command that failed said, or nothing.
pub(crate) fn finish(program: &str, ran: io::Result<Output>, args: &[&str]) -> Result<(), String> {
    let what = args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).unwrap_or(&"");
    match ran {
        Err(e) => Err(format!("{program}: {e}")),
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
    #[test]
    fn makes_the_header_actions_checkout_sends() {
        // printf 'x-access-token:abc' | base64
        assert_eq!(super::authorization("abc"), "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46YWJj");
    }
}
