//! `ci-setup services`: Postgres and Valkey for CI's integration job, started by a step rather than as
//! job services, the port of rust-build's `scripts/ci/services.sh`.
//!
//! A service container starts before the job's first step, so its image pull and health checks delay
//! everything after it, even on a pull request that changes no Rust. Started in the background, they
//! overlap the toolchain, cache restore and compile instead.
//!
//! One Postgres per major, side by side, so one build tests them all. Major N is container
//! `ci-postgres-N` on port 54N (17: 5417); Valkey is `ci-valkey` on 6379. `start` replaces any left
//! from an earlier run and returns at once. Postgres is checked over TCP: the image's first-start setup
//! server listens on the Unix socket only, so a TCP answer comes from the real server. `wait` fails as
//! soon as a `docker run` fails or a container stops or turns unhealthy, else after `SERVICES_WAIT`
//! seconds (default 120), naming the containers that aren't healthy. `tls` installs cert.pem and key.pem
//! from the cert directory and reloads; it fails if a server doesn't turn ssl on.

use std::env;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use crate::say;

/// Directory of the start's state, logs and exit codes: `$RUNNER_TEMP/ci-services` or the temp dir.
fn state_dir() -> PathBuf {
    let temp = env::var_os("RUNNER_TEMP")
        .filter(|value| !value.is_empty())
        .or_else(|| env::var_os("TMPDIR").filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "/tmp".into());
    PathBuf::from(temp).join("ci-services")
}

/// Runs a `services` subcommand, giving its exit code: 0 done, 1 a container or the TLS check failed,
/// 2 bad usage. The hidden `launch` runs in the background: it runs `docker run`, keeps its output in
/// the log and writes its exit code beside it.
pub(crate) fn run(command: &crate::ServicesCommand) -> ExitCode {
    match command {
        crate::ServicesCommand::Start { majors } => start(majors),
        crate::ServicesCommand::Wait => wait_healthy(),
        crate::ServicesCommand::Tls { cert_dir } => tls(cert_dir),
        crate::ServicesCommand::Launch { log, rc, name, docker } => launch(log, rc, name, docker),
    }
}

/// One `docker run` in a background process of its own, so `start` can return while it pulls and runs:
/// `docker rm -f NAME` first (ignoring failures), then `docker run ...`, its output in the log; the
/// exit code goes to RC through a temporary beside it, so `wait` never reads a half-written code.
fn launch(log: &Path, rc: &Path, name: &str, docker: &[String]) -> ExitCode {
    let _ = Command::new("docker").args(["rm", "-f", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let code = match File::create(log) {
        Ok(file) => match file.try_clone() {
            Ok(stderr) => {
                match Command::new("docker").args(docker).stdin(Stdio::null()).stdout(Stdio::from(file)).stderr(Stdio::from(stderr)).spawn()
                {
                    Ok(mut child) => child.wait().ok().and_then(|status| status.code()).unwrap_or(1),
                    Err(_) => 127,
                }
            }
            Err(_) => 127,
        },
        Err(_) => 127,
    };
    let tmp = PathBuf::from(format!("{}.tmp", rc.display()));
    if fs::write(&tmp, format!("{code}\n")).is_err() || fs::rename(&tmp, rc).is_err() {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// Starts every Postgres major given and Valkey, each in the background, returning at once.
fn start(majors: &[String]) -> ExitCode {
    if majors.is_empty() || majors.iter().any(|major| major.len() != 2 || !major.bytes().all(|b| b.is_ascii_digit())) {
        return usage();
    }
    let dir = state_dir();
    if let Err(e) = fs::remove_dir_all(&dir).or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) {
        say::log(&format!("services: {}: {e}", dir.display()));
        return ExitCode::from(1);
    }
    if let Err(e) = fs::create_dir_all(&dir) {
        say::log(&format!("services: {}: {e}", dir.display()));
        return ExitCode::from(1);
    }
    let names: Vec<String> = majors.iter().map(|major| format!("ci-postgres-{major}")).collect();
    let mut postgres_list = String::new();
    for name in &names {
        postgres_list.push_str(name);
        postgres_list.push('\n');
    }
    if let Err(e) = fs::write(dir.join("postgres"), postgres_list) {
        say::log(&format!("services: {}: {e}", dir.join("postgres").display()));
        return ExitCode::from(1);
    }
    let exe = match env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            say::log(&format!("services: this executable: {e}"));
            return ExitCode::from(1);
        }
    };
    for major in majors {
        let name = format!("ci-postgres-{major}");
        let mut docker = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--name".to_owned(),
            name.clone(),
            "-p".to_owned(),
            format!("54{major}:5432"),
            "-e".to_owned(),
            "POSTGRES_USER=rb".to_owned(),
            "-e".to_owned(),
            "POSTGRES_PASSWORD=rb".to_owned(),
            "-e".to_owned(),
            "POSTGRES_DB=rb".to_owned(),
            "--health-cmd".to_owned(),
            "pg_isready -U rb -h localhost".to_owned(),
            "--health-interval".to_owned(),
            "2s".to_owned(),
            "--health-timeout".to_owned(),
            "5s".to_owned(),
            "--health-retries".to_owned(),
            "30".to_owned(),
            format!("postgres:{major}"),
        ];
        if let Err(code) = spawn_launch(&exe, &dir, &name, &mut docker) {
            return code;
        }
    }
    let mut valkey = [
        "run",
        "-d",
        "--name",
        "ci-valkey",
        "-p",
        "6379:6379",
        "--health-cmd",
        "valkey-cli ping",
        "--health-interval",
        "2s",
        "--health-timeout",
        "5s",
        "--health-retries",
        "30",
        "valkey/valkey:8",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect::<Vec<_>>();
    if let Err(code) = spawn_launch(&exe, &dir, "ci-valkey", &mut valkey) {
        return code;
    }
    out(&format!("services: starting postgres {} and valkey/valkey:8", majors.join(" ")));
    ExitCode::SUCCESS
}

/// Spawns the hidden `launch` helper for one container, detached from this step's streams so a
/// backgrounded run cannot hold the step open, and returns without waiting for it.
fn spawn_launch(exe: &Path, dir: &Path, name: &str, docker: &mut [String]) -> Result<(), ExitCode> {
    let log = dir.join(format!("{name}.log"));
    let rc = dir.join(format!("{name}.rc"));
    let child = Command::new(exe)
        .arg("services")
        .arg("launch")
        .arg("--log")
        .arg(&log)
        .arg("--rc")
        .arg(&rc)
        .arg("--name")
        .arg(name)
        .arg("--")
        .args(docker.iter())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(_child) => Ok(()),
        Err(e) => {
            say::log(&format!("services: starting {name}: {e}"));
            Err(ExitCode::from(1))
        }
    }
}

/// The Postgres containers `start` launched, from the file it wrote. Fails before `start` did.
fn read_postgres(dir: &Path, action: &str) -> Result<Vec<String>, ExitCode> {
    if let Ok(text) = fs::read_to_string(dir.join("postgres")) {
        Ok(text.lines().map(ToOwned::to_owned).collect())
    } else {
        say::log(&format!("services: {action} before start"));
        Err(ExitCode::from(1))
    }
}

/// The container's state, from the file `launch` writes and then `docker inspect`: pulling while no
/// exit code is there, failed when the run failed, else running's health, created/missing, or stopped.
fn status(dir: &Path, name: &str) -> String {
    let rc = dir.join(format!("{name}.rc"));
    if let Ok(code) = fs::read_to_string(&rc) {
        if code.trim() != "0" {
            return "failed".to_owned();
        }
        let out = Command::new("docker")
            .args(["inspect", "-f", "{{.State.Status}} {{.State.Health.Status}}", name])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map_or_else(|| "missing".to_owned(), |out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
        let mut words = out.split_whitespace();
        let state = words.next().unwrap_or_default();
        let health = words.next().unwrap_or_default();
        match state {
            "running" => health.to_owned(),
            "created" | "missing" => state.to_owned(),
            _ => "stopped".to_owned(),
        }
    } else {
        "pulling".to_owned()
    }
}

/// Waits until every container is healthy, failing at once by name on a failed run, an unhealthy or
/// stopped container, or at the deadline.
fn wait_healthy() -> ExitCode {
    let dir = state_dir();
    let mut names = match read_postgres(&dir, "wait") {
        Ok(names) => names,
        Err(code) => return code,
    };
    names.push("ci-valkey".to_owned());
    let limit_text = env::var("SERVICES_WAIT").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| "120".to_owned());
    let limit = if limit_text.bytes().all(|b| b.is_ascii_digit()) { limit_text.parse::<u64>().ok() } else { None };
    let Some(limit) = limit else {
        say::log(&format!("services: SERVICES_WAIT is whole seconds, not '{limit_text}'"));
        return ExitCode::from(2);
    };
    let deadline = Instant::now().checked_add(Duration::from_secs(limit));
    loop {
        let mut pending = Vec::new();
        for name in &names {
            let state = status(&dir, name);
            match state.as_str() {
                "healthy" => {}
                "failed" | "unhealthy" | "stopped" => {
                    say::log(&format!("services: {name} {state}"));
                    show_log(&dir, name);
                    docker_logs_tail(name);
                    return ExitCode::from(1);
                }
                other => pending.push(format!("{name} ({other})")),
            }
        }
        if pending.is_empty() {
            out("services: healthy");
            return ExitCode::SUCCESS;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            say::log(&format!("services: not healthy after {limit}s: {}", pending.join(" ")));
            for name in &names {
                docker_logs_tail(name);
            }
            return ExitCode::from(1);
        }
        sleep_half();
    }
}

/// Turns TLS on in every Postgres `start` launched, from `<cert-dir>/{cert,key}.pem`, and fails by
/// name when a server doesn't turn ssl on.
fn tls(cert_dir: &str) -> ExitCode {
    let certs = Path::new(cert_dir);
    if !certs.join("cert.pem").is_file() || !certs.join("key.pem").is_file() {
        say::log(&format!("services: no cert.pem and key.pem in '{cert_dir}'"));
        return ExitCode::from(2);
    }
    let dir = state_dir();
    let names = match read_postgres(&dir, "tls") {
        Ok(names) => names,
        Err(code) => return code,
    };
    let source = format!("{cert_dir}/.");
    for name in &names {
        if let Err(code) = run_docker(&["cp", &source, &format!("{name}:/var/lib/postgresql/tls")]) {
            return code;
        }
        if let Err(code) = run_docker(&[
            "exec",
            "-u",
            "root",
            name,
            "sh",
            "-c",
            "chown -R postgres:postgres /var/lib/postgresql/tls && chmod 600 /var/lib/postgresql/tls/key.pem",
        ]) {
            return code;
        }
        let mut psql = vec![
            "exec".to_owned(),
            "-u".to_owned(),
            "postgres".to_owned(),
            name.clone(),
            "psql".to_owned(),
            "-U".to_owned(),
            "rb".to_owned(),
            "-d".to_owned(),
            "rb".to_owned(),
        ];
        for sql in [
            "ALTER SYSTEM SET ssl_cert_file = '/var/lib/postgresql/tls/cert.pem'",
            "ALTER SYSTEM SET ssl_key_file = '/var/lib/postgresql/tls/key.pem'",
            "ALTER SYSTEM SET ssl = on",
            "SELECT pg_reload_conf()",
        ] {
            psql.push("-c".to_owned());
            psql.push(sql.to_owned());
        }
        let mut command = Command::new("docker");
        command.args(&psql).stdin(Stdio::null()).stdout(Stdio::null());
        match command.status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                say::log(&format!("services: {name} psql failed: {status}"));
                return ExitCode::from(1);
            }
            Err(e) => {
                say::log(&format!("services: docker exec {name}: {e}"));
                return ExitCode::from(1);
            }
        }
    }
    for name in &names {
        if !tls_on(name) {
            say::log(&format!("services: {name} did not turn ssl on"));
            docker_logs_tail(name);
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}

/// Asks until Postgres says ssl is on, for 10 s; the reload is asynchronous.
fn tls_on(name: &str) -> bool {
    for _ in 0..20 {
        let out = Command::new("docker")
            .args(["exec", "-u", "postgres", name, "psql", "-U", "rb", "-d", "rb", "-Atc", "SHOW ssl"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(out) = out
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).trim_end_matches(['\n', '\r']) == "on"
        {
            return true;
        }
        sleep_half();
    }
    false
}

fn run_docker(args: &[&str]) -> Result<(), ExitCode> {
    match Command::new("docker").args(args).stdin(Stdio::null()).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            say::log(&format!("services: docker {} failed: {status}", args.join(" ")));
            Err(ExitCode::from(1))
        }
        Err(e) => {
            say::log(&format!("services: docker {}: {e}", args.join(" ")));
            Err(ExitCode::from(1))
        }
    }
}

/// The `docker run` log that `launch` kept, printed whole when its container failed.
fn show_log(dir: &Path, name: &str) {
    if let Ok(text) = fs::read_to_string(dir.join(format!("{name}.log"))) {
        eprint_raw(&text);
    }
}

/// The last 20 lines of a container's own log, as `docker logs NAME | tail -20`, on stderr.
fn docker_logs_tail(name: &str) {
    let Ok(out) = Command::new("docker").args(["logs", name]).stdin(Stdio::null()).output() else { return };
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    if !tail.is_empty() {
        eprint_raw(&tail);
    }
}

fn usage() -> ExitCode {
    say::log("services: usage: ci-setup services start <postgres-major>... | wait | tls <cert-dir>");
    ExitCode::from(2)
}

/// Half a second between polls, as the script's `sleep 0.5`: run through the PATH so a test's
/// stand-in can answer at once.
fn sleep_half() {
    let _ = Command::new("sleep").arg("0.5").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[expect(clippy::print_stdout, reason = "services prints its state line, as services.sh did")]
fn out(line: &str) {
    println!("{line}");
}

fn eprint_raw(text: &str) {
    let stderr = io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(text.as_bytes());
    if !text.ends_with('\n') {
        let _ = lock.write_all(b"\n");
    }
}
