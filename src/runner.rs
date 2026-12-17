//! `ci-setup runner <id> <hosted-label>`: picks a job's runner, the port of rust-build's
//! `scripts/ci/runner.sh`. Writes `<id>=<runs-on as JSON>` to `$GITHUB_OUTPUT` (or stdout).
//!
//! Env: `POOL` the pool's labels as a JSON array, from a repository variable
//! (`vars.MACOS_RUNNER_POOL = ["self-hosted","macOS","ARM64"]`); empty: hosted. `REPO`
//! `github.repository`. `HEAD_REPO` the pull request head's repository; empty for other events.
//! `HOME_REPO` the repository the pool serves; default: `.github/home-repository` in the current
//! directory. The pool is used only when `POOL` is set, `REPO` is the home repository, and the code
//! is the repository's own. A pull request from a fork stays on hosted runners: its code doesn't run
//! on the pool's machines. When `POOL` is set and `REPO` isn't home (a transfer, a rename, a fork),
//! the run says so with a warning that names both, so the fallback shows on the run instead of only
//! on the bill.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::process::ExitCode;

use serde_json::Value;

use crate::say;

/// Chooses the runner for `<id>` and writes the output line, giving exit code 0 when a runner was
/// chosen and 1 on a malformed pool or an unreadable home repository file. Bad command-line usage is
/// clap's 2.
pub(crate) fn run(id: &str, hosted: &str) -> ExitCode {
    let hosted_json = Value::String(hosted.to_owned()).to_string();
    let pick = |value: &str| -> Result<(), ()> { write_pick(id, value) };
    let pool = env::var("POOL").unwrap_or_default();
    if pool.is_empty() {
        return finish(pick(&hosted_json));
    }
    let parsed: Value = match serde_json::from_str(&pool) {
        Ok(value) => value,
        Err(_) => return pool_error(id, &pool),
    };
    let valid = parsed.as_array().is_some_and(|labels| !labels.is_empty() && labels.iter().all(Value::is_string));
    if !valid {
        return pool_error(id, &pool);
    }
    let pool_json = parsed.to_string();
    let home = match home_repo() {
        Ok(home) => home,
        Err(why) => {
            say::log(&format!("runner: {why}"));
            return ExitCode::from(1);
        }
    };
    let repo = env::var("REPO").unwrap_or_default();
    let head_repo = env::var("HEAD_REPO").unwrap_or_default();
    if repo != home {
        let actual = if repo.is_empty() { "unknown" } else { repo.as_str() };
        out(&format!(
            "::warning title=Runner pool skipped::{id} runs on {hosted}: the pool serves {home} and this is {actual}. After a transfer or rename, update .github/home-repository (docs/template.md, \"Transferring the repository\")."
        ));
        finish(pick(&hosted_json))
    } else if !head_repo.is_empty() && head_repo != repo {
        out(&format!(
            "::notice title=Runner pool skipped::{id} runs on {hosted}: a pull request from {head_repo} doesn't run on self-hosted runners."
        ));
        finish(pick(&hosted_json))
    } else {
        out(&format!("::notice title=Runner pool::{id} runs on the pool {pool_json}"));
        finish(pick(&pool_json))
    }
}

fn home_repo() -> Result<String, String> {
    if let Ok(home) = env::var("HOME_REPO")
        && !home.is_empty()
    {
        return Ok(home);
    }
    let text = fs::read_to_string(".github/home-repository").map_err(|e| format!(".github/home-repository: {e}"))?;
    Ok(text.chars().filter(|c| !c.is_whitespace()).collect())
}

fn pool_error(id: &str, pool: &str) -> ExitCode {
    out(&format!(
        "::error title=Runner pool::{id}: the pool variable must be a JSON array of runner labels, e.g. [\"self-hosted\",\"macOS\"]; got: {pool}"
    ));
    ExitCode::from(1)
}

fn finish(picked: Result<(), ()>) -> ExitCode {
    if picked.is_ok() { ExitCode::SUCCESS } else { ExitCode::from(1) }
}

/// Appends `<id>=<value>` to `$GITHUB_OUTPUT` when set, else prints it; a failed write fails the job.
fn write_pick(id: &str, value: &str) -> Result<(), ()> {
    let line = format!("{id}={value}\n");
    if let Some(file) = env::var_os("GITHUB_OUTPUT").filter(|value| !value.is_empty()) {
        let written = OpenOptions::new().append(true).create(true).open(&file).and_then(|mut f| f.write_all(line.as_bytes()));
        if let Err(e) = written {
            say::log(&format!("runner: {}: {e}", std::path::Path::new(&file).display()));
            return Err(());
        }
        Ok(())
    } else {
        let mut stdout = io::stdout().lock();
        stdout.write_all(line.as_bytes()).and_then(|()| stdout.flush()).map_err(|_| ())
    }
}

#[expect(clippy::print_stdout, reason = "runner prints its annotation and, with no GITHUB_OUTPUT, its output line, as runner.sh did")]
fn out(text: &str) {
    println!("{text}");
}
