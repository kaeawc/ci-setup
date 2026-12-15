//! Gets a CI job ready in one step: the code, the pinned Rust toolchain and the dependency cache, at the same time.

mod cap;
mod code;
mod download;
mod failure;
mod gitdir;
mod github;
mod place;
mod plan;
mod prune;
mod recover;
mod say;
mod target;
mod tools;
mod unpack;

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::LazyLock;
use std::thread::{self, ScopedJoinHandle};
use std::time::Instant;

use clap::{Args, Parser, Subcommand, ValueEnum};
use ureq::Agent;

use code::{Code, Limits};
use download::Download;
use failure::{Failure, Kind};
use github::{Cache, Found, Repo};
use place::Places;
use plan::Lookup;
use tools::Tool;
use unpack::Stage;

#[derive(Parser)]
#[command(
    name = "ci-setup",
    version,
    about,
    after_help = "Run it through the action: GitHub gives the cache service's address and token only to actions.\n\n\
                  Exit codes: 0 ready (a cache that missed is named), 2 bad usage, 3 git failed, 4 no \
                  rust-toolchain.toml or Cargo.lock at the commit, 5 GitHub's API, the cache service or a download failed, \
                  6 a damaged archive, 7 an archive that names a path outside its own, 8 rustup failed, 9 a disk \
                  error, 10 `prune` found no usable cargo messages and deleted nothing, 11 a tool could not be downloaded, checked or \
                  unpacked. After several failures it is the code's, then the toolchain's, then the dependencies', then the tools'. With \
                  --cache-failure warn, 5, 6 and 7 are a warning and 0. `recover` exits with its command's status."
)]
struct Cli {
    /// The full commit id to check out [default: the run's]
    #[arg(long)]
    sha: Option<String>,
    /// How many commits of history to fetch. 0 means all history and every tag.
    #[arg(long, default_value = "1")]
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
    /// What a cache that failed or was refused does: `fail` ends with its exit code; `warn` says so and goes on
    /// as after a miss.
    #[arg(long, value_name = "WHAT", default_value = "fail")]
    cache_failure: CacheFailure,
    /// The pins of the sibling tools: the `tools.json` beside the action's `binary.json`.
    #[arg(long, value_name = "FILE")]
    tools_file: Option<PathBuf>,
    /// A sibling tool that `--tools-file` pins, to put on the `PATH` of later steps. Repeatable.
    #[arg(long, value_name = "NAME", requires = "tools_file")]
    tool: Vec<String>,
    #[command(subcommand)]
    command: Option<Step>,
}

/// What else it does, in a later step of the job.
#[derive(Subcommand)]
enum Step {
    /// Deletes from a profile's directory in `target` what the build doesn't use, so that an entry saved after a
    /// `partial` hit doesn't keep the crates of older profiles, features and lockfiles. With `--cap`, keeps the whole
    /// target dir under a size instead.
    Prune(Prune),
    /// Runs a cargo step. If it fails with a known broken-cache signature, applies that signature's narrow fix once and
    /// retries once. Exits with the command's status, or the retry's.
    Recover(Recover),
}

#[derive(Args)]
struct Recover {
    /// The command and its arguments, after `--`.
    #[arg(value_name = "COMMAND", required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

#[derive(Args)]
struct Prune {
    /// A profile's directory, such as `target/debug`. Repeatable: give those the job built.
    #[arg(long, value_name = "DIR", default_value = "target/debug")]
    profile_dir: Vec<PathBuf>,
    /// Keep the target dir under this size: `N` KiB, or with a `K`, `M` or `G` suffix (powers of 1024), such as
    /// `60G`. Removes, in order and stopping as soon as under it, each crate's `incremental/` dir not modified
    /// since the `--stamp`, every `incremental/`, each `target/<triple>/` this job didn't build, and empties the
    /// dir only if still over. The port of rust-build's `target-cap.sh enforce`.
    #[arg(long, value_name = "SIZE")]
    cap: Option<String>,
    /// Mark this job's start in the target dir (`.target-cap-stamp`), so `--cap` can tell what it touched and built.
    #[arg(long)]
    stamp: bool,
    /// Print the target triple dirs untouched since the `--stamp`, one per line.
    #[arg(long = "stale-triples")]
    stale_triples: bool,
    /// The target dir for `--cap`, `--stamp` and `--stale-triples` [default: `$CARGO_TARGET_DIR`, else `target` at
    /// the git root, else `./target`]. A relative dir is against the current directory.
    #[arg(long, value_name = "DIR")]
    target_dir: Option<PathBuf>,
    /// What each cargo command of the job prints when run again with `--message-format=json`; `-` or none is
    /// stdin. A file is a command, and what any of them uses stays.
    #[arg(value_name = "MESSAGES")]
    messages: Vec<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CacheFailure {
    Fail,
    Warn,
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
    /// Dependencies of another `Cargo.lock` or `Cargo.toml`.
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

/// The sibling tools to get, and where they go.
struct Tools {
    list: Vec<Tool>,
    dir: PathBuf,
}

/// One cache to restore, before its key is known.
struct Want<'a> {
    part: Part,
    prefix: String,
    path: &'a str,
    places: Places,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match &cli.command {
        Some(Step::Prune(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with prune: it only deletes, and gets no tools");
            Err(Kind::Usage)
        }
        Some(Step::Prune(prune)) => prune_target(prune),
        Some(Step::Recover(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with recover: it only runs a command");
            Err(Kind::Usage)
        }
        Some(Step::Recover(step)) => return ExitCode::from(recover::recover(&mut recover::Real::new(step.command.clone()))),
        None => run(&cli, Instant::now()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(kind) => ExitCode::from(kind as u8),
    }
}

/// Reads every command's messages first, and deletes only when all of them and all directories were understood.
fn prune_target(prune: &Prune) -> Result<(), Kind> {
    if prune.cap.is_some() || prune.stamp || prune.stale_triples || prune.target_dir.is_some() {
        return cap_mode(prune);
    }
    let steps = || {
        let mut used = prune::Used::default();
        let stdin = [PathBuf::from("-")];
        for path in if prune.messages.is_empty() { &stdin[..] } else { &prune.messages[..] } {
            let name = path.display().to_string();
            used.extend(if name == "-" {
                prune::used("stdin", io::stdin().lock())?
            } else {
                let file = File::open(path).map_err(|e| Failure::new(Kind::Prune, format!("{name}: {e}: nothing was deleted")))?;
                prune::used(&name, io::BufReader::new(file))?
            });
        }
        let stale: Vec<_> = prune.profile_dir.iter().map(|dir| prune::find(dir, &used)).collect::<Result<_, _>>()?;
        for (dir, stale) in prune.profile_dir.iter().zip(stale) {
            let kept = stale.kept();
            let (removed, bytes) = stale.delete()?;
            say::log(&format!("prune: {}: deleted {removed} entries, {} MB; kept {kept}", dir.display(), bytes.div_ceil(1_000_000)));
        }
        Ok(())
    };
    steps().map_err(|f: Failure| {
        say::log(&f.to_string());
        f.kind
    })
}

/// One of `--cap`, `--stamp` and `--stale-triples`, alone and with no messages and no `--profile-dir` of
/// the caller's: alternatives to the messages prune, never with it. A bad `--cap` is found before anything
/// is touched.
fn cap_mode(prune: &Prune) -> Result<(), Kind> {
    let refuse = |what: String| {
        say::log(&what);
        Kind::Usage
    };
    let modes = usize::from(prune.cap.is_some()) + usize::from(prune.stamp) + usize::from(prune.stale_triples);
    if modes != 1 {
        return Err(refuse("--cap, --stamp and --stale-triples are alternatives: give exactly one".to_owned()));
    }
    if !prune.messages.is_empty() {
        return Err(refuse("--cap, --stamp and --stale-triples take no cargo messages".to_owned()));
    }
    if prune.profile_dir != vec![PathBuf::from("target/debug")] {
        return Err(refuse("--profile-dir does not go with --cap, --stamp or --stale-triples".to_owned()));
    }
    let size = match &prune.cap {
        Some(text) => match cap::parse_size(text) {
            Some(size) => Some(size),
            None => {
                return Err(refuse(format!("--cap {text:?} is not a size: N KiB, or N with a K, M or G suffix (powers of 1024)")));
            }
        },
        None => None,
    };
    let target = cap::resolve_target(prune.target_dir.as_deref());
    let logged = |result: Result<(), Failure>| {
        result.map_err(|f| {
            say::log(&f.to_string());
            f.kind
        })
    };
    if prune.stamp {
        return logged(cap::stamp(&target));
    }
    if prune.stale_triples {
        cap::print_stale_triples(&target);
        return Ok(());
    }
    match size {
        Some(size) => logged(cap::enforce(&target, size)),
        None => Err(refuse("--cap, --stamp and --stale-triples are alternatives: give exactly one".to_owned())),
    }
}

/// Everything that can be wrong with the request is found before anything is touched.
fn run(cli: &Cli, start: Instant) -> Result<(), Kind> {
    let prepare = || {
        let wanted = |part: &Part| !cli.skip.contains(part);
        let runner = Runner::read(wanted(&Part::Toolchain) || wanted(&Part::Deps))?;
        let sha = cli.sha.clone().map_or_else(|| var("GITHUB_SHA"), Ok)?;
        if !plan::is_commit(&sha) {
            return Err(usage(format_args!("{sha:?} is not a full commit id")));
        }
        let wants = [Part::Toolchain, Part::Deps].into_iter().filter(wanted).map(|part| Want::new(part, cli, &runner));
        let wants = wants.collect::<Result<Vec<_>, _>>()?;
        let tools = match &cli.tools_file {
            Some(pins) if !cli.tool.is_empty() => {
                Tools { list: tools::plan(pins, &cli.tool).map_err(usage)?, dir: tools::dir(&var("RUNNER_TEMP")?) }
            }
            _ => Tools { list: Vec::new(), dir: PathBuf::new() },
        };
        Ok((runner, sha, wants, tools))
    };
    let (runner, sha, wants, tools) = prepare().map_err(|f: Failure| {
        say::log(&f.to_string());
        f.kind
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
    ready(&runner, &code, &wants, &tools, cli.cache_failure, start)?;
    say::log(&format!("ready ({:.2} s)", start.elapsed().as_secs_f64()));
    Ok(())
}

/// Runs every part at the same time and to its end. The error is that of the first part that failed.
fn ready(
    runner: &Runner,
    code: &Code<'_>,
    wants: &[Want<'_>],
    tools: &Tools,
    cache_failure: CacheFailure,
    start: Instant,
) -> Result<(), Kind> {
    // The files the keys are made of come from the API, so the caches don't wait for the code.
    let agent = download::agent();
    let repo = Repo { agent: &agent, api: &runner.api, name: &runner.repo, sha: code.sha, token: runner.token.as_deref() };
    // Both keys need this one, and whoever comes first reads it.
    let toolchain_file = LazyLock::new(|| repo.file("rust-toolchain.toml"));
    let toolchain_file = || toolchain_file.clone();

    thread::scope(|s| {
        let code_job = s.spawn(|| report("code", start, code.fetch().map(|()| ((), code.sha.to_owned()))));
        let jobs: Vec<_> = wants
            .iter()
            .map(|want| {
                let (repo, toolchain_file) = (&repo, &toolchain_file);
                s.spawn(move || {
                    let mut lookup = lookup(repo, want, toolchain_file);
                    let restored = match &mut lookup {
                        Ok(lookup) => restore(runner, want, lookup),
                        Err(f) => Err(f.clone()),
                    };
                    let why = restored.as_ref().err().map_or_default(ToString::to_string);
                    (want, lookup.ok(), report(want.part.name(), start, restored), why)
                })
            })
            .collect();
        let tool_jobs: Vec<_> = tools
            .list
            .iter()
            .map(|tool| {
                let agent = &agent;
                s.spawn(move || report(&tool.name, start, tools::install(agent, tool, &tools.dir).map(|note| ((), note))))
            })
            .collect();

        let checked_out = join(code_job);
        let mut result = checked_out;
        for job in jobs {
            let (want, lookup, restored, why) = join(job);
            let word = match restored {
                Ok(Outcome::Hit) => "hit",
                Ok(Outcome::Partial) => "partial",
                Ok(Outcome::Miss) => "miss",
                Err(_) => "failed",
            };
            let go_on = cache_failure == CacheFailure::Warn && restored.is_err_and(Kind::leaves_a_miss);
            if go_on {
                say::warn(&format!("no {} cache: {why}", want.part.name()));
            } else {
                result = result.and(restored.map(drop));
            }
            if want.part == Part::Toolchain && (go_on || word == "miss") && checked_out.is_ok() {
                result = result.and(report("toolchain", start, install(runner)));
            }
            if let Err(f) = set_outputs(want, lookup.as_ref(), word) {
                result = result.and(report("outputs", start, Err(f)));
            }
        }
        // A tool's failure is never only a warning.
        let got = tool_jobs.into_iter().map(join).fold(Ok(()), Result::and);
        if got.is_ok() && !tools.list.is_empty() {
            result = result.and(report("tools", start, add_to_path(&tools.dir)));
        }
        result.and(got)
    })
}

/// Says how a part went, and leaves only the kind of a failure.
fn report<T>(part: &str, start: Instant, result: Result<(T, String), Failure>) -> Result<T, Kind> {
    let seconds = start.elapsed().as_secs_f64();
    match result {
        Ok((value, note)) => {
            say::log(&format!("{part}: {note} ({seconds:.2} s)"));
            Ok(value)
        }
        Err(f) => {
            say::log(&format!("{part}: failed: {f} ({seconds:.2} s)"));
            Err(f.kind)
        }
    }
}

fn join<T>(job: ScopedJoinHandle<'_, T>) -> T {
    job.join().unwrap_or_else(|panic| resume_unwind(panic))
}

/// Reads the files a key is made of, and makes the key.
fn lookup(repo: &Repo<'_>, want: &Want<'_>, toolchain_file: &(impl Fn() -> Result<Vec<u8>, Failure> + Sync)) -> Result<Lookup, Failure> {
    let lines = plan::path_lines(want.path);
    match want.part {
        Part::Toolchain => Ok(plan::toolchain_lookup(&want.prefix, &lines, &toolchain_file()?)),
        Part::Deps => {
            let (toolchain, inputs) = thread::scope(|s| {
                let inputs = s.spawn(|| repo.inputs());
                (toolchain_file(), join(inputs))
            });
            let (toolchain, inputs) = (toolchain?, inputs?);
            if inputs.only_top {
                say::log("deps: GitHub can't list this many files: only the top Cargo.toml and .cargo count in the key");
            }
            Ok(plan::deps_lookup(&want.prefix, &lines, &toolchain, &inputs.lockfile, &inputs.manifests))
        }
    }
}

/// Finds and unpacks an entry. Leaves the key to save under in `lookup`.
fn restore(runner: &Runner, want: &Want<'_>, lookup: &mut Lookup) -> Result<(Outcome, String), Failure> {
    let agent = download::agent();
    let cache = Cache { agent: &agent, url: &runner.cache_url, token: &runner.cache_token };
    // The service also takes a key as the start of a longer one, so look at what it found.
    let exact = |found: &Found, lookup: &Lookup| found.key.eq_ignore_ascii_case(&lookup.key);
    let found = cache.find(lookup)?.filter(|found| exact(found, lookup) || !lookup.fallbacks.is_empty());
    let Some(found) = found else {
        return Ok((Outcome::Miss, format!("miss: no cache for {}", lookup.key)));
    };
    let is_exact = exact(&found, lookup);
    let refused = match unpack(runner, want, &agent, &found) {
        Ok(megabytes) if is_exact => return Ok((Outcome::Hit, format!("hit: {}, {megabytes} MB", found.key))),
        Ok(megabytes) => return Ok((Outcome::Partial, format!("partial hit: {}, {megabytes} MB", found.key))),
        // Another entry would do no better where the commit led a path into .git.
        Err(f) if is_exact && f.kind.blames_the_entry() && clear_of_git(runner, want).is_ok() => f,
        Err(f) => return Err(f),
    };

    // An entry is never overwritten, so a bad one stays. What replaces it has a key of its own.
    let first = found.key;
    *lookup = lookup.replacement();
    let Some(found) = cache.find(lookup).ok().flatten().filter(|found| exact(found, lookup)) else { return Err(refused) };
    let megabytes = unpack(runner, want, &agent, &found).map_err(|f| {
        if !f.kind.blames_the_entry() {
            return f;
        }
        let advice = "delete both once the job no longer saves what is refused";
        Failure::new(f.kind, format!("{f}. {first} was refused too, and no third is saved: {advice}"))
    })?;
    say::warn(&format!("{refused}. Another entry replaces it, but every run still downloads this one first: delete it"));
    Ok((Outcome::Hit, format!("hit: {}, {megabytes} MB, in place of a refused one: {refused}", found.key)))
}

/// Downloads an entry and moves it in place. Gives its size in megabytes.
fn unpack(runner: &Runner, want: &Want<'_>, agent: &Agent, found: &Found) -> Result<u64, Failure> {
    let failed = |why| Failure::new(Kind::Cache, format!("downloading {}: {why}", found.key));
    let download = Download::open(agent, &found.url).map_err(failed)?;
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
    clear_of_git(runner, want).map_err(|why| Failure::new(Kind::Outside, why))?;
    stage.commit()?;
    Ok(total.div_ceil(1_000_000))
}

/// Whether the paths to fill keep out of git's directories, with the symlinks that are there now.
fn clear_of_git(runner: &Runner, want: &Want<'_>) -> Result<(), String> {
    want.places.avoid(&gitdir::dirs(&runner.workspace), gitdir::real)
}

/// Without a cached one: installs what `rust-toolchain.toml` in the workspace names.
fn install(runner: &Runner) -> Result<((), String), Failure> {
    let args = ["toolchain", "install"];
    let mut rustup = Command::new("rustup");
    rustup.args(args).current_dir(&runner.workspace).stdin(Stdio::null());
    rustup.env_remove("ACTIONS_RUNTIME_TOKEN").env_remove("GITHUB_TOKEN");
    code::finish("rustup", rustup.output(), &args).map_err(|why| Failure::new(Kind::Rustup, why))?;
    Ok(((), "installed by rustup".to_owned()))
}

/// Lets later steps run the tools by name.
fn add_to_path(dir: &std::path::Path) -> Result<((), String), Failure> {
    let note = format!("on the PATH of later steps: {}", dir.display());
    let Ok(file) = var("GITHUB_PATH") else { return Ok(((), note)) };
    let line = format!("{}\n", dir.display());
    let written = OpenOptions::new().append(true).create(true).open(&file).and_then(|mut f| f.write_all(line.as_bytes()));
    written.map_err(|e| Failure::new(Kind::Disk, format!("{file}: {e}")))?;
    Ok(((), note))
}

/// Gives later steps what `actions/cache/save` needs to fill a miss. Without a lookup there is no key.
fn set_outputs(want: &Want<'_>, lookup: Option<&Lookup>, word: &str) -> Result<(), Failure> {
    let Ok(file) = var("GITHUB_OUTPUT") else { return Ok(()) };
    let (name, key) = (want.part.name(), lookup.map_or("", |l| &l.key));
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
