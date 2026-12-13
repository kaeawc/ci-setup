//! Gets a CI job ready in one step: the code, the pinned Rust toolchain and the dependency cache, at the same time.

mod code;
mod download;
mod failure;
mod gitdir;
mod github;
mod place;
mod plan;
mod unpack;

use std::env;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::thread::{self, ScopedJoinHandle};
use std::time::Instant;

use clap::{Parser, ValueEnum};

use code::{Code, Limits};
use download::Download;
use failure::{Failure, Kind};
use github::{Cache, Repo};
use place::Places;
use plan::Lookup;
use unpack::Stage;

#[derive(Parser)]
#[command(
    name = "ci-setup",
    version,
    about,
    after_help = "Run it through the action: GitHub gives the cache service's address and token only to actions.\n\n\
                  Exit codes: 0 ready (a cache that missed is named), 2 bad usage, 3 git failed, 4 no \
                  rust-toolchain.toml or Cargo.lock at the commit, 5 the cache service or a download failed, \
                  6 a damaged archive, 7 an archive that names a path outside its own, 8 rustup failed, 9 a disk \
                  error. After several failures it is the code's, then the toolchain's, then the dependencies'."
)]
struct Cli {
    /// The full commit id to check out [default: the run's]
    #[arg(long)]
    sha: Option<String>,
    /// How many commits of history to fetch.
    #[arg(long, default_value = "1", value_parser = clap::value_parser!(u32).range(1..))]
    fetch_depth: u32,
    /// Leave a part out. Repeatable.
    #[arg(long, value_name = "PART")]
    skip: Vec<Part>,
    /// The toolchain's key without the hash at its end [default: toolchain-OS-ARCH-]
    #[arg(long, value_name = "KEY")]
    toolchain_prefix: Option<String>,
    /// What the toolchain was saved from, written as it was for actions/cache.
    #[arg(long, value_name = "PATHS", default_value = "~/.rustup/toolchains/1.*")]
    toolchain_path: String,
    /// The dependencies' key without the hashes at its end [default: deps-OS-ARCH-JOB-]
    #[arg(long, value_name = "KEY")]
    deps_prefix: Option<String>,
    /// What the dependencies were saved from, one path a line, written as for actions/cache.
    #[arg(long, value_name = "PATHS", default_value = "~/.cargo/registry/index\n~/.cargo/registry/cache\n~/.cargo/git/db\ntarget")]
    deps_path: String,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Part {
    Toolchain,
    Deps,
}

impl Part {
    fn name(self) -> &'static str {
        match self {
            Self::Toolchain => "toolchain",
            Self::Deps => "deps",
        }
    }
}

/// How a lookup that worked ended.
#[derive(Clone, Copy)]
enum Outcome {
    Hit,
    /// Dependencies of an older `Cargo.lock`.
    Partial,
    Miss,
}

/// What the runner's environment says.
struct Runner {
    home: PathBuf,
    workspace: PathBuf,
    server: String,
    api: String,
    repo: String,
    token: Option<String>,
    cache_url: String,
    cache_token: String,
}

/// One cache to restore, before its key is known.
struct Want<'a> {
    part: Part,
    prefix: String,
    path: &'a str,
    places: Places,
}

fn main() -> ExitCode {
    match run(&Cli::parse(), Instant::now()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(code) => ExitCode::from(code),
    }
}

/// Everything that can be wrong with the request is found before anything is touched.
fn run(cli: &Cli, start: Instant) -> Result<(), u8> {
    let prepare = || {
        let wanted = |part: &Part| !cli.skip.contains(part);
        let runner = Runner::read(wanted(&Part::Toolchain) || wanted(&Part::Deps))?;
        let sha = cli.sha.clone().map_or_else(|| var("GITHUB_SHA"), Ok)?;
        if !plan::is_commit(&sha) {
            return Err(usage(format_args!("{sha:?} is not a full commit id")));
        }
        let wants = [Part::Toolchain, Part::Deps].into_iter().filter(wanted).map(|part| Want::new(part, cli, &runner));
        let wants = wants.collect::<Result<Vec<_>, _>>()?;
        Ok((runner, sha, wants))
    };
    let (runner, sha, wants) = prepare().map_err(|f: Failure| {
        eprintln!("ci-setup: {f}");
        f.code()
    })?;
    let code = Code {
        server: &runner.server,
        repo: &runner.repo,
        sha: &sha,
        depth: cli.fetch_depth,
        token: runner.token.as_deref(),
        workspace: &runner.workspace,
        limits: Limits::from(start),
    };
    ready(&runner, &code, &wants, start)?;
    eprintln!("ci-setup: ready ({:.2} s)", start.elapsed().as_secs_f64());
    Ok(())
}

/// Runs every part at the same time and to its end. The error is the exit code of the first that failed.
fn ready(runner: &Runner, code: &Code<'_>, wants: &[Want<'_>], start: Instant) -> Result<(), u8> {
    thread::scope(|s| {
        let code_job = s.spawn(|| report("code", start, code.fetch().map(|()| ((), code.sha.to_owned()))));
        // Needs no code on disk: the files the keys are made of come from the API.
        let lookups = match lookups(runner, code.sha, wants) {
            Ok(lookups) => lookups,
            Err(f) => {
                let keys = report("cache keys", start, Err(f));
                return join(code_job).and(keys);
            }
        };
        let jobs: Vec<_> = wants
            .iter()
            .zip(lookups)
            .map(|(want, lookup)| {
                s.spawn(move || {
                    let restored = report(want.part.name(), start, restore(runner, want, &lookup));
                    (want, lookup, restored)
                })
            })
            .collect();

        let checked_out = join(code_job);
        let mut result = checked_out;
        for job in jobs {
            let (want, lookup, restored) = join(job);
            let word = match restored {
                Ok(Outcome::Hit) => "hit",
                Ok(Outcome::Partial) => "partial",
                Ok(Outcome::Miss) => "miss",
                Err(_) => "failed",
            };
            result = result.and(restored.map(drop));
            if want.part == Part::Toolchain && word == "miss" && checked_out.is_ok() {
                result = result.and(report("toolchain", start, install(runner)));
            }
            if let Err(f) = set_outputs(want, &lookup, word) {
                result = result.and(report("outputs", start, Err(f)));
            }
        }
        result
    })
}

/// Says how a part went, and turns a failure into its exit code.
fn report<T>(part: &str, start: Instant, result: Result<(T, String), Failure>) -> Result<T, u8> {
    let seconds = start.elapsed().as_secs_f64();
    match result {
        Ok((value, note)) => {
            eprintln!("ci-setup: {part}: {note} ({seconds:.2} s)");
            Ok(value)
        }
        Err(f) => {
            eprintln!("ci-setup: {part}: failed: {f} ({seconds:.2} s)");
            Err(f.code())
        }
    }
}

fn join<T>(job: ScopedJoinHandle<'_, T>) -> T {
    job.join().unwrap_or_else(|panic| resume_unwind(panic))
}

/// Reads the files the keys are made of, both at once, and makes the keys.
fn lookups(runner: &Runner, sha: &str, wants: &[Want<'_>]) -> Result<Vec<Lookup>, Failure> {
    if wants.is_empty() {
        return Ok(Vec::new());
    }
    let agent = download::agent();
    let repo = Repo { agent: &agent, api: &runner.api, name: &runner.repo, sha, token: runner.token.as_deref() };
    let deps = wants.iter().any(|w| w.part == Part::Deps);
    let (toolchain, lockfile) = thread::scope(|s| {
        let lockfile = s.spawn(|| if deps { repo.file("Cargo.lock") } else { Ok(Vec::new()) });
        (repo.file("rust-toolchain.toml"), join(lockfile))
    });
    let (toolchain, lockfile) = (toolchain?, lockfile?);
    let lookup = |want: &Want<'_>| {
        let lines = plan::path_lines(want.path);
        match want.part {
            Part::Toolchain => plan::toolchain_lookup(&want.prefix, &lines, &toolchain),
            Part::Deps => plan::deps_lookup(&want.prefix, &lines, &toolchain, &lockfile),
        }
    };
    Ok(wants.iter().map(lookup).collect())
}

fn restore(runner: &Runner, want: &Want<'_>, lookup: &Lookup) -> Result<(Outcome, String), Failure> {
    let agent = download::agent();
    let cache = Cache { agent: &agent, url: &runner.cache_url, token: &runner.cache_token };
    let found = cache.find(lookup)?;
    // The service also takes a key as the start of a longer one, so look at what it found.
    let exact = found.as_ref().is_some_and(|f| f.key.eq_ignore_ascii_case(&lookup.key));
    let Some(found) = found.filter(|_| exact || lookup.fallback.is_some()) else {
        return Ok((Outcome::Miss, format!("miss: no cache for {}", lookup.key)));
    };

    let failed = |why| Failure::new(Kind::Cache, format!("downloading {}: {why}", found.key));
    let download = Download::open(&agent, &found.url).map_err(failed)?;
    let (total, broke) = (download.total(), download.failed());
    let stage = Stage::unpack(download, &want.places, want.part.name()).map_err(|f| match broke.get() {
        Some(why) => failed(why.clone()),
        None => Failure::new(f.kind, format!("unpacking {}: {f}", found.key)),
    })?;
    if want.part == Part::Toolchain {
        // An entry can be saved from a job whose rustup had failed.
        let toolchains = stage.toolchains()?;
        let damaged = |what| Err(Failure::new(Kind::Damaged, format!("unpacking {}: {what}", found.key)));
        if toolchains.is_empty() {
            return damaged("no toolchain is in it".to_owned());
        }
        if let Some(bad) = toolchains.iter().find(|dir| !dir.join("bin/rustc").is_file()) {
            return damaged(format!("{} has no bin/rustc", bad.file_name().unwrap_or_default().display()));
        }
    }
    // Again: the commit that was checked out meanwhile can have brought a symlink to .git.
    want.places.avoid(&gitdir::dirs(&runner.workspace), gitdir::real).map_err(|why| Failure::new(Kind::Outside, why))?;
    stage.commit()?;

    let megabytes = total.div_ceil(1_000_000);
    Ok(if exact {
        (Outcome::Hit, format!("hit: {}, {megabytes} MB", found.key))
    } else {
        (Outcome::Partial, format!("partial hit: {}, {megabytes} MB", found.key))
    })
}

/// After a miss: installs what `rust-toolchain.toml` in the workspace names.
fn install(runner: &Runner) -> Result<((), String), Failure> {
    let args = ["toolchain", "install"];
    let mut rustup = Command::new("rustup");
    rustup.args(args).current_dir(&runner.workspace).stdin(Stdio::null());
    rustup.env_remove("ACTIONS_RUNTIME_TOKEN").env_remove("GITHUB_TOKEN");
    code::finish("rustup", rustup.output(), &args).map_err(|why| Failure::new(Kind::Rustup, why))?;
    Ok(((), "installed by rustup".to_owned()))
}

/// Gives later steps what `actions/cache/save` needs to fill a miss.
fn set_outputs(want: &Want<'_>, lookup: &Lookup, word: &str) -> Result<(), Failure> {
    let Ok(file) = var("GITHUB_OUTPUT") else { return Ok(()) };
    let (name, key) = (want.part.name(), &lookup.key);
    let paths = plan::path_lines(want.path).join("\n");
    let text = format!("{name}={word}\n{name}-key={key}\n{name}-path<<END-OF-PATHS\n{paths}\nEND-OF-PATHS\n");
    let written = OpenOptions::new().append(true).create(true).open(&file).and_then(|mut f| f.write_all(text.as_bytes()));
    written.map_err(|e| Failure::new(Kind::Disk, format!("{file}: {e}")))
}

impl Runner {
    fn read(caches: bool) -> Result<Self, Failure> {
        let or = |name, default: &str| var(name).unwrap_or_else(|_| default.to_owned());
        let cache = |name| if caches { var(name) } else { Ok(String::new()) };
        Ok(Self {
            home: var("HOME")?.into(),
            workspace: var("GITHUB_WORKSPACE")?.into(),
            server: or("GITHUB_SERVER_URL", "https://github.com"),
            api: or("GITHUB_API_URL", "https://api.github.com"),
            repo: var("GITHUB_REPOSITORY")?,
            token: var("GITHUB_TOKEN").ok(),
            cache_url: cache("ACTIONS_RESULTS_URL")?,
            cache_token: cache("ACTIONS_RUNTIME_TOKEN")?,
        })
    }
}

impl<'a> Want<'a> {
    fn new(part: Part, cli: &'a Cli, runner: &Runner) -> Result<Self, Failure> {
        let (prefix, path) = match part {
            Part::Toolchain => (&cli.toolchain_prefix, &cli.toolchain_path),
            Part::Deps => (&cli.deps_prefix, &cli.deps_path),
        };
        let lines = plan::path_lines(path);
        if lines.is_empty() {
            return Err(usage(format_args!("no path for {0}; to leave it out, skip {0}", part.name())));
        }
        let prefix = match (prefix, part) {
            (Some(prefix), _) => prefix.clone(),
            (None, Part::Toolchain) => format!("toolchain-{}-{}-", var("RUNNER_OS")?, var("RUNNER_ARCH")?),
            (None, Part::Deps) => {
                format!("deps-{}-{}-{}-", var("RUNNER_OS")?, var("RUNNER_ARCH")?, var("GITHUB_JOB")?)
            }
        };
        let places = Places::parse(&lines, &runner.home, &runner.workspace).map_err(usage)?;
        places.avoid(&gitdir::dirs(&runner.workspace), gitdir::real).map_err(usage)?;
        Ok(Self { part, prefix, path, places })
    }
}

/// An empty variable counts as none: that is what an unset input gives.
fn var(name: &str) -> Result<String, Failure> {
    env::var(name).ok().filter(|v| !v.is_empty()).ok_or_else(|| usage(format_args!("${name} is not set")))
}

fn usage(what: impl fmt::Display) -> Failure {
    Failure::new(Kind::Usage, what)
}
