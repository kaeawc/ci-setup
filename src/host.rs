//! The low-disk, low-memory mode for small machines, the port of rust-build's `scripts/low-disk.sh`:
//! `status`, `enabled`, `env`, `preflight`, `cargo-config` and `prune`, with the same environment
//! names, so a repository can drop its own copy.
//!
//! The decision is pure: [`Facts`] in, [`mode`] and [`jobs`] out. Probing the machine (`df`,
//! `/proc/meminfo` or `sysctl`, cgroup limits, the CPU count) is the thin edge around it, and the
//! `RB_LOW_DISK_*` overrides replace its numbers in tests, as the script's did.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::cap;
use crate::failure::{Failure, Kind};
use crate::say;

/// KiB in a GiB.
const GIB_KIB: u64 = 1024 * 1024;

/// What `ci-setup host` was asked to do.
pub(crate) enum Action {
    Status,
    Enabled,
    Env,
    CargoConfig,
    Preflight(Option<String>),
    Prune,
}

/// The numbers the mode is judged on.
#[derive(Clone, Copy)]
pub(crate) struct Facts {
    pub(crate) free_kb: u64,
    pub(crate) mem_kb: u64,
    pub(crate) cpus: u64,
}

/// What the environment says about the mode, before this machine is looked at.
#[derive(Clone, Copy)]
pub(crate) struct Settings {
    pub(crate) forced: Option<bool>,
    pub(crate) min_free_gb: u64,
    pub(crate) min_ram_gb: u64,
}

/// The environment variable names of the mode: rust-build's `RB_` prefix by default, or another
/// repository's own (`TOT_`, `MEK_`, ...), so a copy in a repository whose low-disk script was
/// renamed for it can drop that copy without renaming its interface.
pub(crate) struct Names {
    low_disk: String,
    free_gb: String,
    ram_gb: String,
    min_free_gb: String,
    free_kb: String,
    mem_kb: String,
    nproc: String,
    cgroup_root: String,
    cgroup_self: String,
}

impl Names {
    /// The names under `prefix` (such as `TOT_`): ASCII letters, digits or underscores, not empty.
    pub(crate) fn new(prefix: &str) -> Result<Self, Failure> {
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(Failure::new(Kind::Usage, format!("--prefix must be ASCII letters, digits or underscores, got: {prefix:?}")));
        }
        Ok(Self {
            low_disk: format!("{prefix}LOW_DISK"),
            free_gb: format!("{prefix}LOW_DISK_FREE_GB"),
            ram_gb: format!("{prefix}LOW_DISK_RAM_GB"),
            min_free_gb: format!("{prefix}MIN_FREE_GB"),
            free_kb: format!("{prefix}LOW_DISK_FREE_KB"),
            mem_kb: format!("{prefix}LOW_DISK_MEM_KB"),
            nproc: format!("{prefix}LOW_DISK_NPROC"),
            cgroup_root: format!("{prefix}LOW_DISK_CGROUP_ROOT"),
            cgroup_self: format!("{prefix}LOW_DISK_CGROUP_SELF"),
        })
    }
}

/// KiB as GiB with one decimal, `printf %.1f` on `kb / 1048576` (round half to even on an exact
/// tie, as `printf` does; the script's awk may differ from both only beyond exact binary values).
fn gb(kb: u64) -> String {
    gb_signed(i128::from(kb))
}

fn gb_signed(kb: i128) -> String {
    let sign = if kb < 0 { "-" } else { "" };
    let scaled = kb.unsigned_abs() * 10;
    let gib = u128::from(GIB_KIB);
    let mut tenths = scaled / gib;
    let rest = scaled % gib;
    if rest * 2 > gib || (rest * 2 == gib && tenths % 2 == 1) {
        tenths += 1;
    }
    format!("{sign}{}.{}", tenths / 10, tenths % 10)
}

/// The mode and why, as `low-disk.sh`'s `mode` printed it: a forced `<prefix>LOW_DISK` wins, else too
/// little free disk, else too little RAM, else off. The thresholds are exclusive: exactly
/// `min_free_gb` free is not under it. `low_disk` is the forced variable's name for the reason.
pub(crate) fn mode(facts: &Facts, settings: &Settings, low_disk: &str) -> (bool, String) {
    if let Some(on) = settings.forced {
        return (on, format!("{low_disk}={}", u8::from(on)));
    }
    if u128::from(facts.free_kb) < u128::from(settings.min_free_gb) * u128::from(GIB_KIB) {
        (true, format!("{} GB free, under {}", gb(facts.free_kb), settings.min_free_gb))
    } else if u128::from(facts.mem_kb) < u128::from(settings.min_ram_gb) * u128::from(GIB_KIB) {
        (true, format!("{} GB RAM, under {}", gb(facts.mem_kb), settings.min_ram_gb))
    } else {
        (false, format!("{} GB free, {} GB RAM", gb(facts.free_kb), gb(facts.mem_kb)))
    }
}

/// Parallel rustc and linker processes: one per 1.5 GiB of RAM, at least 1, at most the CPU count.
/// An explicit `CARGO_BUILD_JOBS` wins and is not clamped, as in the script.
pub(crate) fn jobs(mem_kb: u64, cpus: u64, explicit: Option<u64>) -> u64 {
    if let Some(jobs) = explicit {
        return jobs;
    }
    let wanted = u128::from(mem_kb) * 2 / (3 * u128::from(GIB_KIB));
    let most = u128::from(cpus.max(1));
    u64::try_from(wanted.clamp(1, most)).unwrap_or(u64::MAX)
}

/// A whole number of at most 15 digits, as the script's `number` checked before any arithmetic.
pub(crate) fn parse_number(name: &str, value: &str) -> Result<u64, Failure> {
    if value.is_empty() || value.len() > 15 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Failure::new(Kind::Usage, format!("{name} must be a whole number, got: {value}")));
    }
    value.parse::<u64>().map_err(|_| Failure::new(Kind::Usage, format!("{name} must be a whole number, got: {value}")))
}

/// An environment variable, nothing when unset or empty: what `${VAR:-default}` gives in the script.
fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn parse_env_number(name: &str, default: u64) -> Result<u64, Failure> {
    match env_nonempty(name) {
        Some(value) => parse_number(name, &value),
        None => Ok(default),
    }
}

fn parse_settings(names: &Names) -> Result<Settings, Failure> {
    let forced = match env_nonempty(&names.low_disk).as_deref() {
        None => None,
        Some("1") => Some(true),
        Some("0") => Some(false),
        Some(other) => {
            return Err(Failure::new(Kind::Usage, format!("{} must be 0 or 1, got: {other}", names.low_disk)));
        }
    };
    Ok(Settings { forced, min_free_gb: parse_env_number(&names.free_gb, 20)?, min_ram_gb: parse_env_number(&names.ram_gb, 8)? })
}

fn explicit_jobs() -> Result<Option<u64>, Failure> {
    env_nonempty("CARGO_BUILD_JOBS").map_or(Ok(None), |value| parse_number("CARGO_BUILD_JOBS", &value).map(Some))
}

/// The target dir whose filesystem holds the build: `$CARGO_TARGET_DIR`, else `target`, relative
/// meaning against the current directory, as the script's `${CARGO_TARGET_DIR:-target}` (unlike
/// `--cap`'s git-root default).
fn target_dir() -> PathBuf {
    env_nonempty("CARGO_TARGET_DIR").map_or_else(|| PathBuf::from("target"), PathBuf::from)
}

/// KiB free on the filesystem holding `target` (its parent while it doesn't exist yet), from
/// `df -Pk` as the script ran it, field 4 of the second line.
fn probe_free_kb(target: &Path, names: &Names) -> Result<u64, Failure> {
    if let Some(value) = env_nonempty(&names.free_kb) {
        return parse_number(&names.free_kb, &value);
    }
    let dir = if target.is_dir() {
        target.to_path_buf()
    } else {
        match target.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        }
    };
    let failed = |why: String| Failure::new(Kind::Disk, format!("df -Pk {}: {why}", dir.display()));
    let out = Command::new("df").arg("-Pk").arg(&dir).output().map_err(|e| failed(e.to_string()))?;
    if !out.status.success() {
        return Err(failed(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|field| field.parse::<u64>().ok())
        .ok_or_else(|| failed("no free KiB in its second line".to_owned()))
}

/// The cgroup memory limit in KiB for this process, the lower of the v2 `memory.max` and the v1
/// `memory.limit_in_bytes` entries `/proc/self/cgroup` names, or nothing when no limit is set or
/// readable. A value is a limit only as 1 to 18 digits: `max` and the 19-digit v1 sentinel are
/// skipped, as the script's regex skipped them.
pub(crate) fn cgroup_limit_kb(root: &Path, self_file: &Path) -> Option<u64> {
    let self_text = fs::read_to_string(self_file).ok()?;
    let mut least: Option<u64> = None;
    for line in self_text.lines() {
        let mut parts = line.splitn(3, ':');
        let _hierarchy = parts.next();
        let (Some(controllers), Some(path)) = (parts.next(), parts.next()) else { continue };
        let file = if controllers.is_empty() {
            root.join(path.trim_start_matches('/')).join("memory.max")
        } else if controllers.split(',').any(|controller| controller == "memory") {
            root.join("memory").join(path.trim_start_matches('/')).join("memory.limit_in_bytes")
        } else {
            continue;
        };
        let Ok(text) = fs::read_to_string(&file) else { continue };
        let value = text.trim_end_matches(['\n', '\r']);
        if value.is_empty() || value.len() > 18 || !value.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(bytes) = value.parse::<u64>() else { continue };
        let kb = bytes / 1024;
        least = Some(least.map_or(kb, |min: u64| min.min(kb)));
    }
    least
}

/// KiB of RAM: the override, else `/proc/meminfo`'s `MemTotal` lowered by this process's cgroup
/// limit when that is under it, else `sysctl -n hw.memsize` / 1024, as the script did.
fn probe_mem_kb(names: &Names) -> Result<u64, Failure> {
    if let Some(value) = env_nonempty(&names.mem_kb) {
        return parse_number(&names.mem_kb, &value);
    }
    let failed = |why: String| Failure::new(Kind::Disk, why);
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
        let mut mem = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|field| field.parse::<u64>().ok())
            .ok_or_else(|| failed("/proc/meminfo has no MemTotal".to_owned()))?;
        let root = env_nonempty(&names.cgroup_root).unwrap_or_else(|| "/sys/fs/cgroup".to_owned());
        let self_file = env_nonempty(&names.cgroup_self).unwrap_or_else(|| "/proc/self/cgroup".to_owned());
        if let Some(limit) = cgroup_limit_kb(Path::new(&root), Path::new(&self_file))
            && limit < mem
        {
            mem = limit;
        }
        return Ok(mem);
    }
    let out = Command::new("sysctl").args(["-n", "hw.memsize"]).output().map_err(|e| failed(format!("sysctl -n hw.memsize: {e}")))?;
    if !out.status.success() {
        return Err(failed(format!("sysctl -n hw.memsize: exit {}", out.status)));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse::<u64>().map(|bytes| bytes / 1024).map_err(|_| failed("sysctl -n hw.memsize gave no number".to_owned()))
}

fn probe_cpus(names: &Names) -> Result<u64, Failure> {
    if let Some(value) = env_nonempty(&names.nproc) {
        return parse_number(&names.nproc, &value);
    }
    Ok(std::thread::available_parallelism().map_or(1, |cpus| u64::try_from(cpus.get()).unwrap_or(u64::MAX)))
}

fn probe_facts(target: &Path, names: &Names) -> Result<Facts, Failure> {
    Ok(Facts { free_kb: probe_free_kb(target, names)?, mem_kb: probe_mem_kb(names)?, cpus: probe_cpus(names)? })
}

/// One line of the answer, on stdout: status lines are the product, as `--stale-triples` is.
#[expect(clippy::print_stdout, reason = "host prints its answer, as low-disk.sh did")]
fn out(line: &str) {
    println!("{line}");
}

/// Preflight's failure, on stderr exactly as the script printed it: the line is the message a job
/// reads, so it carries no `ci-setup:` prefix. Control characters are broken out of it, as `say` does.
#[expect(clippy::print_stderr, reason = "preflight's message is printed exactly as low-disk.sh printed it")]
fn out_err(line: &str) {
    eprintln!("{}", line.replace(char::is_control, " ").replace("##[", "## ["));
}

/// The exit code for a failure of the read-only subcommands: bad usage is 2, a probe that could
/// not give its number is 1.
fn exit_for(failure: &Failure) -> ExitCode {
    say::log(&failure.to_string());
    ExitCode::from(if failure.kind == Kind::Usage { 2 } else { 1 })
}

/// Runs `host`: the read-only subcommands judge the facts, `prune` removes what the script removed.
/// `prefix` is the environment prefix of the mode's names (`RB_`, or another repository's own).
pub(crate) fn run(action: Action, prefix: &str) -> ExitCode {
    let names = match Names::new(prefix) {
        Ok(names) => names,
        Err(failure) => return exit_for(&failure),
    };
    if let Action::Prune = action {
        return prune(&names);
    }
    let target = target_dir();
    let settings = match parse_settings(&names) {
        Ok(settings) => settings,
        Err(failure) => return exit_for(&failure),
    };
    let facts = match probe_facts(&target, &names) {
        Ok(facts) => facts,
        Err(failure) => return exit_for(&failure),
    };
    let explicit = match explicit_jobs() {
        Ok(explicit) => explicit,
        Err(failure) => return exit_for(&failure),
    };
    let (on, reason) = mode(&facts, &settings, &names.low_disk);
    let jobs = jobs(facts.mem_kb, facts.cpus, explicit);
    match action {
        Action::Status => {
            out(&format!("low-disk mode: {} ({reason})", if on { "on" } else { "off" }));
            out(&format!("free disk: {} GB at {}", gb(facts.free_kb), target.display()));
            out(&format!("RAM: {} GB, {} CPUs", gb(facts.mem_kb), facts.cpus));
            if on {
                out(&format!("build jobs: {jobs}"));
            }
            ExitCode::SUCCESS
        }
        Action::Enabled => ExitCode::from(u8::from(!on)),
        Action::Env => {
            if on {
                out(&format!("export {}=1", names.low_disk));
                out("export CARGO_INCREMENTAL=0");
                out("export CARGO_PROFILE_DEV_DEBUG=0");
                out(&format!("export CARGO_BUILD_JOBS={jobs}"));
            } else {
                out(&format!("export {}=0", names.low_disk));
            }
            ExitCode::SUCCESS
        }
        Action::CargoConfig => {
            out("[build]");
            out("incremental = false");
            out(&format!("jobs = {jobs}"));
            out("[profile.dev]");
            out("debug = 0");
            ExitCode::SUCCESS
        }
        Action::Preflight(arg) => preflight(arg, &target, &facts, on, &names),
        Action::Prune => unreachable!("prune is handled above"),
    }
}

fn preflight(arg: Option<String>, target: &Path, facts: &Facts, on: bool, names: &Names) -> ExitCode {
    let need = match arg {
        Some(value) => match parse_number("GB", &value) {
            Ok(need) => need,
            Err(failure) => return exit_for(&failure),
        },
        None => match parse_env_number(&names.min_free_gb, if on { 3 } else { 6 }) {
            Ok(need) => need,
            Err(failure) => return exit_for(&failure),
        },
    };
    if u128::from(facts.free_kb) < u128::from(need) * u128::from(GIB_KIB) {
        out_err(&format!(
            "low-disk: {} GB free, need {need} (at {}). Free space with `ci-setup host prune`, then `cargo clean` if that isn't enough.",
            gb(facts.free_kb),
            target.display()
        ));
        return ExitCode::from(1);
    }
    out(&format!("low-disk: {} GB free, need {need}", gb(facts.free_kb)));
    ExitCode::SUCCESS
}

/// Runs `rustc` from `/`, so any Rust answers: in a repository, rustup would first download the
/// toolchain it pins. An answer that cannot be had is an error said with exit 1 by the caller.
fn rustc_output(args: &[&str]) -> Result<String, String> {
    let shown = args.join(" ");
    let out = Command::new("rustc").args(args).current_dir("/").output().map_err(|e| format!("rustc {shown}: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if why.is_empty() { format!("rustc {shown}: exit {}", out.status) } else { format!("rustc {shown}: {why}") });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn rustc_host() -> Result<String, String> {
    let text = rustc_output(&["-vV"])?;
    text.lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|host| host.trim().to_owned())
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "rustc -vV: no host line".to_owned())
}

fn rustc_target_list() -> Result<HashSet<String>, String> {
    let text = rustc_output(&["--print", "target-list"])?;
    Ok(text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect())
}

/// The top-level dirs named for a known target triple other than the host, as the script's
/// `target/*-*-*/` glob held only those: real dirs, never through a symlink.
fn foreign_triples(target: &Path, host: &str, known: &HashSet<String>) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(target) else { return Vec::new() };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
        .into_iter()
        .filter(|path| {
            let real_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
            let named = path.file_name().and_then(|name| name.to_str());
            real_dir && named.is_some_and(|name| name != host && name.matches('-').count() >= 2 && known.contains(name))
        })
        .collect()
}

/// `host prune`: every profile's `incremental/`, and the output of every target triple but the
/// host's. Nothing is removed until rustc has answered and every path is known.
fn prune(names: &Names) -> ExitCode {
    let target = target_dir();
    if !target.is_dir() {
        out(&format!("low-disk: nothing to prune (no {})", target.display()));
        return ExitCode::SUCCESS;
    }
    // From /, so any Rust answers, as in the script.
    let host = match rustc_host() {
        Ok(host) => host,
        Err(why) => {
            say::log(&format!("low-disk: host prune needs rustc: {why}"));
            return ExitCode::from(1);
        }
    };
    let known = match rustc_target_list() {
        Ok(known) => known,
        Err(why) => {
            say::log(&format!("low-disk: host prune needs rustc: {why}"));
            return ExitCode::from(1);
        }
    };
    let mut gone = cap::incremental_dirs(&target);
    gone.extend(foreign_triples(&target, &host, &known));
    if gone.is_empty() {
        out("low-disk: nothing to prune");
        return ExitCode::SUCCESS;
    }
    let before = match probe_free_kb(&target, names) {
        Ok(before) => before,
        Err(failure) => return exit_for(&failure),
    };
    let mut removed = 0_usize;
    for path in &gone {
        if !cap::strictly_inside(&target, path) || !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        out(&format!("low-disk: removing {}", path.display()));
        if let Err(e) = fs::remove_dir_all(path) {
            say::log(&format!("{}: {e}", path.display()));
            return ExitCode::from(1);
        }
        removed += 1;
    }
    if removed == 0 {
        out("low-disk: nothing to prune");
        return ExitCode::SUCCESS;
    }
    let after = match probe_free_kb(&target, names) {
        Ok(after) => after,
        Err(failure) => return exit_for(&failure),
    };
    out(&format!("low-disk: {} GB freed", gb_signed(i128::from(after) - i128::from(before))));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = GIB_KIB;

    fn settings(forced: Option<bool>, min_free_gb: u64, min_ram_gb: u64) -> Settings {
        Settings { forced, min_free_gb, min_ram_gb }
    }

    fn facts(free_gib: u64, mem_gib: u64, cpus: u64) -> Facts {
        Facts { free_kb: free_gib * GIB, mem_kb: mem_gib * GIB, cpus }
    }

    const RB: &str = "RB_LOW_DISK";

    #[test]
    fn low_disk_mode_table() {
        let roomy = facts(100, 16, 4);
        assert_eq!(mode(&roomy, &settings(None, 20, 8), RB), (false, "100.0 GB free, 16.0 GB RAM".to_owned()));
        assert_eq!(mode(&facts(9, 16, 4), &settings(None, 20, 8), RB), (true, "9.0 GB free, under 20".to_owned()));
        let low_ram = Facts { mem_kb: 3_984_588, ..roomy };
        assert_eq!(mode(&low_ram, &settings(None, 20, 8), RB), (true, "3.8 GB RAM, under 8".to_owned()));
        // The thresholds are exclusive: exactly 20 GiB free and 8 GiB of RAM is roomy.
        assert!(!mode(&facts(20, 8, 4), &settings(None, 20, 8), RB).0);
        assert!(mode(&facts(100, 16, 4), &settings(None, 20, 32), RB).0, "a raised RAM threshold");
        assert!(!mode(&facts(9, 16, 4), &settings(None, 5, 8), RB).0, "a lowered free threshold");
    }

    #[test]
    fn low_disk_forced_mode_overrides_any_facts() {
        for free in [0, GIB, 9 * GIB, 100 * GIB] {
            for mem in [0, GIB, 16 * GIB] {
                let any = Facts { free_kb: free, mem_kb: mem, cpus: 4 };
                assert_eq!(mode(&any, &settings(Some(true), 20, 8), RB), (true, "RB_LOW_DISK=1".to_owned()));
                assert_eq!(mode(&any, &settings(Some(false), 20, 8), RB), (false, "RB_LOW_DISK=0".to_owned()));
            }
        }
    }

    #[test]
    fn low_disk_jobs_table_and_sweep() {
        assert_eq!(jobs(3 * GIB, 4, None), 2);
        assert_eq!(jobs(GIB / 2, 4, None), 1);
        assert_eq!(jobs(64 * GIB, 4, None), 4);
        assert_eq!(jobs(4 * GIB, 8, None), 2);
        assert_eq!(jobs(GIB, 4, Some(3)), 3, "an explicit CARGO_BUILD_JOBS wins");
        assert_eq!(jobs(64 * GIB, 4, Some(7)), 7, "and is not clamped to the CPUs");
        for mem_kb in [0, 1, GIB / 2, GIB, 3 * GIB, 4 * GIB, 16 * GIB, 64 * GIB, 128 * GIB] {
            for cpus in [1_u64, 2, 4, 8, 16] {
                let got = jobs(mem_kb, cpus, None);
                assert!((1..=cpus).contains(&got), "jobs({mem_kb}, {cpus}) = {got}");
            }
        }
    }

    #[test]
    fn low_disk_number_parse() {
        assert_eq!(parse_number("N", "0").expect("0"), 0);
        assert_eq!(parse_number("N", "20").expect("20"), 20);
        assert_eq!(parse_number("N", "999999999999999").expect("15 digits"), 999_999_999_999_999);
        for bad in ["", "1e3", "-1", "2;rm", " 2", "2 ", "+2", "0x10", "1234567890123456"] {
            let err = parse_number("N", bad).expect_err("not a number");
            assert_eq!(err.kind, Kind::Usage, "{bad:?}");
        }
    }

    fn tempdir(name: &str) -> PathBuf {
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/host-cgroup-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("tempdir");
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    #[test]
    fn low_disk_cgroup_limits() {
        let root = tempdir("limits");
        // v2: `0::/agent` names `$root/agent/memory.max`.
        write(&root.join("self-v2"), "0::/agent\n");
        write(&root.join("agent/memory.max"), &format!("{}\n", GIB * 1024));
        assert_eq!(cgroup_limit_kb(&root, &root.join("self-v2")), Some(GIB));
        // v1: a `memory` controller names `$root/memory/agent/memory.limit_in_bytes`.
        write(&root.join("self-v1"), "5:cpu,cpuacct:/agent\n4:memory:/agent\n0::/\n");
        write(&root.join("memory/agent/memory.limit_in_bytes"), &format!("{}\n", GIB * 1024));
        assert_eq!(cgroup_limit_kb(&root, &root.join("self-v1")), Some(GIB));
        // `max` and the 19-digit sentinel are no limit.
        write(&root.join("agent/memory.max"), "max\n");
        write(&root.join("memory/agent/memory.limit_in_bytes"), "9223372036854771712\n");
        assert_eq!(cgroup_limit_kb(&root, &root.join("self-v2")), None);
        assert_eq!(cgroup_limit_kb(&root, &root.join("self-v1")), None);
        // The lower of several entries wins.
        write(&root.join("self-both"), "0::/agent\n4:memory:/agent\n");
        write(&root.join("agent/memory.max"), &format!("{}\n", 2 * GIB * 1024));
        write(&root.join("memory/agent/memory.limit_in_bytes"), &format!("{}\n", GIB * 1024));
        assert_eq!(cgroup_limit_kb(&root, &root.join("self-both")), Some(GIB));
        assert_eq!(cgroup_limit_kb(&root, &root.join("no-such-self")), None);
    }
}
