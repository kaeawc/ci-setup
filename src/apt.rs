//! `ci-setup apt <package>...`: installs Debian packages on a throwaway CI VM, fast, the port of
//! rust-build's `scripts/ci/apt-install.sh`.
//!
//! No recommends, no fsync per file (the VM is discarded), no pty, no prompts, no needrestart, and no
//! man-db index rebuild after the install (its trigger is most of a small install's time). Says how long
//! it took so the cost stays visible in the log. Installs with the package index the runner image came
//! with first; only when that fails does it run `apt-get update` and install again. The update's exit
//! status is ignored: an unrelated source that is down can make `update` fail while the index for the
//! packages we need is fine. The second install decides the exit status, so a package that can't be found
//! still fails the step.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use crate::say;

const NONINTERACTIVE: &str = "DEBIAN_FRONTEND=noninteractive";
const SUSPEND_NEEDRESTART: &str = "NEEDRESTART_SUSPEND=1";
const APT_OPTIONS: [&str; 8] =
    ["apt-get", "-qq", "-o", "Dpkg::Use-Pty=0", "-o", "Dpkg::Options::=--force-unsafe-io", "-o", "Acquire::Retries=3"];

/// Installs the packages and gives the step's exit code: the failing install's own status, or 1 when
/// a command could not be started or the man-db marker could not be removed, and 2 for no packages.
pub(crate) fn run(packages: &[String]) -> ExitCode {
    if packages.is_empty() {
        say::log("apt: at least one package is needed");
        return ExitCode::from(2);
    }
    let start = Instant::now();
    let root = is_root();
    if let Err(why) = remove_man_db_marker(root) {
        say::log(&why);
        return ExitCode::from(1);
    }
    if let Err(code) = install(root, packages) {
        return ExitCode::from(code);
    }
    out(&format!("apt-install: {} in {} s", packages.join(" "), start.elapsed().as_secs()));
    ExitCode::SUCCESS
}

/// Whether this process runs as root: root needs no sudo, everything else goes through it.
fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .is_some_and(|uid| uid.trim() == "0")
}

/// Removes the file whose existence makes man-db rebuild its whole index after every install. The
/// default is the image's; `MAN_DB_AUTO_UPDATE` says another, for tests.
fn remove_man_db_marker(root: bool) -> Result<(), String> {
    let path = env::var_os("MAN_DB_AUTO_UPDATE")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/var/lib/man-db/auto-update"), PathBuf::from);
    let mut command = if root { Command::new("rm") } else { Command::new("sudo") };
    if !root {
        command.arg("rm");
    }
    let status = command.arg("-f").arg(&path).stdin(Stdio::null()).status().map_err(|e| format!("apt: rm -f {}: {e}", path.display()))?;
    if status.success() { Ok(()) } else { Err(format!("apt: rm -f {} failed: {status}", path.display())) }
}

/// Runs one apt-get command, with the script's environment through sudo (`sudo env ... apt-get`),
/// since sudo does not keep the caller's environment.
fn apt(root: bool, args: &[OsString]) -> Result<Option<u8>, String> {
    let mut command = if root { Command::new("env") } else { Command::new("sudo") };
    if !root {
        command.arg("env");
    }
    command.arg(NONINTERACTIVE).arg(SUSPEND_NEEDRESTART).args(APT_OPTIONS).args(args).stdin(Stdio::null());
    let status = command
        .status()
        .map_err(|e| format!("apt: apt-get {}: {e}", args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ")))?;
    Ok(if status.success() { None } else { Some(status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1)) })
}

fn install(root: bool, packages: &[String]) -> Result<(), u8> {
    let mut args: Vec<OsString> = vec!["install".into(), "-y".into(), "--no-install-recommends".into()];
    args.extend(packages.iter().map(OsString::from));
    match apt(root, &args) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => {
            say::log("apt-install: the install failed with the image's package index; updating it and trying again");
            let update = apt(root, &[OsString::from("update")]);
            match update {
                Ok(None) => {}
                Ok(Some(_)) => say::log("apt-install: apt-get update failed (ignored; the install below decides)"),
                Err(why) => say::log(&format!("{why} (ignored; the install below decides)")),
            }
            match apt(root, &args) {
                Ok(None) => Ok(()),
                Ok(Some(code)) => Err(code),
                Err(why) => {
                    say::log(&why);
                    Err(1)
                }
            }
        }
        Err(why) => {
            say::log(&why);
            Err(1)
        }
    }
}

#[expect(clippy::print_stdout, reason = "apt prints its timing line, as apt-install.sh did")]
fn out(line: &str) {
    println!("{line}");
}
