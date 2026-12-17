//! Gets a CI job ready in one step: the code, the pinned Rust toolchain and the dependency cache, at the same time.

mod apt;
mod caches;
mod cap;
mod code;
mod download;
mod failure;
mod gitdir;
mod github;
mod host;
mod pin;
mod place;
mod plan;
mod prune;
mod recover;
mod runner;
mod say;
mod services;
mod target;
mod tools;
mod unpack;
mod workspace;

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
use github::{ActionCaches, Cache, Found, Repo};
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
                  Exit codes: 0 ready (a cache that missed is named), 1 `prune --caches` over its budget (unless `--no-budget`) or a failed `host` check, 2 bad usage, 3 git failed, 4 no \
                  rust-toolchain.toml or Cargo.lock at the commit, 5 GitHub's API, the cache service or a download failed, \
                  6 a damaged archive, 7 an archive that names a path outside its own, 8 rustup failed, 9 a disk \
                  error, 10 `prune` found no usable cargo messages and deleted nothing, 11 a tool could not be downloaded, checked or \
                  unpacked. After several failures it is the code's, then the toolchain's, then the dependencies', then the tools'. With \
                  --cache-failure warn, 5, 6 and 7 are a warning and 0. `recover` exits with its command's status. \
                  `host enabled` is 1 when the mode is off, `host preflight` when free space is short, and `host prune` when rustc cannot be run. `workspace-cache` is 1 on an operational failure and 2 on bad usage. `pin` is 1 on any failure and 2 on bad usage. \
                  `tools`, `apt`, `services` and `runner` are 1 on an operational failure and 2 on bad usage."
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
    /// The low-disk, low-memory mode for small machines: tells whether it is on, prints its settings, checks the free
    /// disk, or removes `incremental/` dirs and other triples' output. The port of rust-build's `low-disk.sh`.
    Host(Host),
    /// The workspace members' build artifacts, cached per main commit: `pack` stores them and the
    /// checkout's file list in a directory, `unpack` restores them and dates the unchanged sources
    /// old, and `trim` removes them and all else but the dependencies from `target`. The port of
    /// rust-build's `workspace-cache.sh`.
    WorkspaceCache(WorkspaceCache),
    /// Makes the release's pinning commit with the git data API (or reuses the tag's, if the tag exists
    /// already and is on that commit): the release commit's child whose tree changes only `binary.json`, to
    /// this version and the SHA-256s of the archives in the dist directory. Writes `sha=<commit>` to
    /// `$GITHUB_OUTPUT`. The port of `scripts/pin-binary.sh` and `scripts/pin.js`.
    Pin(Pin),
    /// The tools `ci/tools.txt` and `ci/tools.sha256` pin: their versions, installer arguments, checked
    /// binary paths and installing them onto the PATH. The port of `pinned-binary.sh`, `tools.sh` and
    /// `actionlint.sh`.
    Tools(ToolArgs),
    /// Installs Debian packages on a throwaway CI VM, fast. The port of `apt-install.sh`.
    Apt(Apt),
    /// Starts, waits for and turns TLS on for Postgres and Valkey containers. The port of `services.sh`.
    Services(Services),
    /// Picks a job's `runs-on`: the self-hosted pool for the home repository's own code only. The port
    /// of `runner.sh`.
    Runner(RunnerArgs),
}

#[derive(Args)]
struct ToolArgs {
    #[command(subcommand)]
    command: ToolCommand,
}

#[derive(Subcommand)]
pub(crate) enum ToolCommand {
    /// Prints the pinned version of a tool from ci/tools.txt.
    Version {
        /// The tool's name in ci/tools.txt.
        #[arg(value_name = "TOOL")]
        tool: String,
    },
    /// Prints taiki-e/install-action input (`tool@version,...`) for the named tools.
    InstallAction {
        #[arg(value_name = "TOOL")]
        tools: Vec<String>,
    },
    /// As install-action, leaving shellcheck out when the shellcheck on PATH is the pinned version.
    InstallMissing {
        #[arg(value_name = "TOOL")]
        tools: Vec<String>,
    },
    /// Prints cargo binstall input (`crate@version ...`) for the named tools.
    Binstall {
        #[arg(value_name = "TOOL")]
        tools: Vec<String>,
    },
    /// Prints the path of a pinned tool's checked binary, downloading it once into `PINNED_DIR` or `target/tools`.
    Path {
        /// `owner/name`, or a bare name released by tinkworks.
        #[arg(value_name = "TOOL")]
        tool: String,
    },
    /// Downloads, checks and installs the named pinned tools into DIR (default $RUNNER_TEMP/ci-setup-tools)
    /// and adds DIR to `GITHUB_PATH` when set. Actionlint is handled as its own pinned release.
    Install {
        /// Where the binaries go; default `PINNED_DIR`, else `RUNNER_TEMP/ci-setup-tools`, else `target/tools`.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        #[arg(value_name = "TOOL", required = true)]
        tools: Vec<String>,
    },
}

#[derive(Args)]
struct Apt {
    /// Debian packages to install.
    #[arg(value_name = "PACKAGE", required = true)]
    packages: Vec<String>,
}

#[derive(Args)]
struct Services {
    #[command(subcommand)]
    command: ServicesCommand,
}

#[derive(Subcommand)]
pub(crate) enum ServicesCommand {
    /// Pull and start Postgres for each major and Valkey in the background; returns at once.
    Start {
        /// Postgres majors, two digits each (17 starts postgres:17 on port 5417).
        #[arg(value_name = "MAJOR", required = true)]
        majors: Vec<String>,
    },
    /// Block until all started containers are healthy.
    Wait,
    /// Turn TLS on in every Postgres, with `cert.pem` and `key.pem` from `CERT_DIR`.
    Tls {
        /// Directory holding `cert.pem` and `key.pem`.
        #[arg(value_name = "CERT_DIR")]
        cert_dir: String,
    },
    /// Runs one docker run in the background and writes its exit code (used by start).
    #[command(hide = true)]
    Launch {
        #[arg(long, value_name = "LOG")]
        log: PathBuf,
        #[arg(long, value_name = "RC")]
        rc: PathBuf,
        #[arg(long, value_name = "NAME")]
        name: String,
        #[arg(value_name = "DOCKER", trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        docker: Vec<String>,
    },
}

#[derive(Args)]
struct RunnerArgs {
    /// The output name, written as `ID=<runs-on JSON>`.
    #[arg(value_name = "ID")]
    id: String,
    /// The hosted runner label used when the pool isn't used.
    #[arg(value_name = "HOSTED")]
    hosted: String,
}

#[derive(Args)]
struct Pin {
    /// The version being released, without the `v`.
    #[arg(value_name = "VERSION")]
    version: String,
    /// The release commit the pinning commit's parent is.
    #[arg(value_name = "RELEASE")]
    release: String,
    /// The directory holding the built archives' `.sha256` files.
    #[arg(value_name = "DIST")]
    dist: PathBuf,
}

#[derive(Args)]
struct WorkspaceCache {
    #[command(subcommand)]
    command: WorkspaceCacheCommand,
}

#[derive(Subcommand)]
enum WorkspaceCacheCommand {
    /// Packs the members' unit directories from every profile of the target dir into DIR, with the
    /// index's file list (less the worktree's edited files) beside them.
    Pack {
        /// The directory to pack into: `ws.tar` and `files` are written in it.
        #[arg(value_name = "DIR")]
        dir: PathBuf,
    },
    /// Restores a packed entry into the target dir and dates the unchanged tracked files old, or
    /// nothing when there is no entry or a manifest, the lockfile, `.cargo/` or the toolchain changed.
    Unpack {
        /// The directory a `pack` wrote.
        #[arg(value_name = "DIR")]
        dir: PathBuf,
    },
    /// Removes the members' artifacts, and everything else in the target dir that is not a
    /// profile's dependencies, so the dependencies' entry is saved clean.
    Trim,
}

#[derive(Args)]
struct Host {
    #[command(subcommand)]
    command: HostCommand,
    /// The prefix of the mode's environment variables, such as `TOT_` for `TOT_LOW_DISK`: a
    /// repository whose own copy was renamed for it keeps its names. [default: RB_]
    #[arg(long, global = true, value_name = "PREFIX", default_value = "RB_")]
    prefix: String,
}

#[derive(Subcommand)]
enum HostCommand {
    /// Prints the mode and why, the free disk, the RAM and CPU count, and the build job cap when on.
    Status,
    /// Exits 0 when the low-disk mode is on, 1 when it is off.
    Enabled,
    /// Prints the export lines for the mode (four when on, starting `RB_LOW_DISK=1`; just `RB_LOW_DISK=0` when off).
    Env,
    /// Prints the settings as a cargo config block, with the build job cap.
    CargoConfig,
    /// Exits 1 when the free disk at the target dir is under GB (whole GiB).
    Preflight {
        /// Free GiB needed [default: `$RB_MIN_FREE_GB`, else 3 in the mode, 6 outside it]
        #[arg(value_name = "GB")]
        gb: Option<String>,
    },
    /// Deletes every profile's `incremental/` dir and each known target triple's output but the host's, under
    /// `$CARGO_TARGET_DIR` (else `target`). Needs `rustc` on the `PATH`, run from `/` as the script did; when it
    /// cannot be run or understood, exits 1 and removes nothing.
    Prune,
}

#[derive(Args)]
struct Recover {
    /// The command and its arguments, after `--`.
    #[arg(value_name = "COMMAND", required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

#[derive(Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is a flag clap is given; prune_target, cap_mode and caches_mode refuse the combinations"
)]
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
    /// Report the repository's Actions caches against their budget, grouping each key without its
    /// hashes (per ref) so the superseded copies show. The port of rust-build's `cache-budget.sh`
    /// and `cache-prune.sh`.
    #[arg(long)]
    caches: bool,
    /// The budget, in bytes: digits only. Only with `--caches` [default: 8 GiB].
    #[arg(long, value_name = "BYTES")]
    budget: Option<String>,
    /// With `--caches`: leave the budget check out. The report names the total with no budget and
    /// never exits 1 for it; `--delete` then exits 0 once the stale entries are gone. Not with `--budget`.
    #[arg(long)]
    no_budget: bool,
    /// With `--caches`: delete each superseded entry after reporting; exit 1 only if still over
    /// the budget once they are gone.
    #[arg(long)]
    delete: bool,
    /// With `--caches`: print the superseded entries' ids, one per line, and nothing else.
    #[arg(long)]
    stale: bool,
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
        Some(Step::Host(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with host: it only reads the machine");
            Err(Kind::Usage)
        }
        Some(Step::WorkspaceCache(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with workspace-cache: it only packs, unpacks and trims");
            Err(Kind::Usage)
        }
        Some(Step::Pin(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with pin: it only makes the pinning commit");
            Err(Kind::Usage)
        }
        Some(Step::Tools(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with tools: it already gets its tools from ci/tools.txt");
            Err(Kind::Usage)
        }
        Some(Step::Apt(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with apt: it only installs system packages");
            Err(Kind::Usage)
        }
        Some(Step::Services(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with services: it only starts containers");
            Err(Kind::Usage)
        }
        Some(Step::Runner(_)) if !cli.tool.is_empty() => {
            say::log("--tool does not go with runner: it only picks a runner");
            Err(Kind::Usage)
        }
        Some(Step::Pin(step)) => return pin::run(&step.version, &step.release, &step.dist),
        Some(Step::Tools(step)) => return tools::run_command(&step.command),
        Some(Step::Apt(step)) => return apt::run(&step.packages),
        Some(Step::Services(step)) => return services::run(&step.command),
        Some(Step::Runner(step)) => return runner::run(&step.id, &step.hosted),
        Some(Step::WorkspaceCache(step)) => {
            return workspace::run(match &step.command {
                WorkspaceCacheCommand::Pack { dir } => workspace::Action::Pack(dir.clone()),
                WorkspaceCacheCommand::Unpack { dir } => workspace::Action::Unpack(dir.clone()),
                WorkspaceCacheCommand::Trim => workspace::Action::Trim,
            });
        }
        Some(Step::Host(step)) => {
            return host::run(
                match &step.command {
                    HostCommand::Status => host::Action::Status,
                    HostCommand::Enabled => host::Action::Enabled,
                    HostCommand::Env => host::Action::Env,
                    HostCommand::CargoConfig => host::Action::CargoConfig,
                    HostCommand::Preflight { gb } => host::Action::Preflight(gb.clone()),
                    HostCommand::Prune => host::Action::Prune,
                },
                &step.prefix,
            );
        }
        None => run(&cli, Instant::now()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(kind) => ExitCode::from(kind as u8),
    }
}

/// Reads every command's messages first, and deletes only when all of them and all directories were understood.
fn prune_target(prune: &Prune) -> Result<(), Kind> {
    if prune.caches || prune.delete || prune.stale || prune.budget.is_some() || prune.no_budget {
        return caches_mode(prune);
    }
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

/// `--caches`: the repository's Actions caches against a budget, alone and with no messages, no
/// `--profile-dir` of the caller's and none of the cap modes. `--delete` and `--stale` go only
/// with it, and `--stale` with neither `--budget` nor `--delete`. The whole list is read before
/// anything is deleted, so a failed page deletes nothing.
fn caches_mode(prune: &Prune) -> Result<(), Kind> {
    let refuse = |what: String| {
        say::log(&what);
        Kind::Usage
    };
    if !prune.caches {
        return Err(refuse("--delete, --stale, --budget and --no-budget go with --caches".to_owned()));
    }
    if prune.stale && (prune.delete || prune.budget.is_some() || prune.no_budget) {
        return Err(refuse("--stale takes none of --budget, --no-budget or --delete".to_owned()));
    }
    if prune.no_budget && prune.budget.is_some() {
        return Err(refuse("--no-budget leaves the budget out: give at most one of --budget and --no-budget".to_owned()));
    }
    if prune.cap.is_some() || prune.stamp || prune.stale_triples || prune.target_dir.is_some() {
        return Err(refuse("--caches takes none of --cap, --stamp, --stale-triples or --target-dir".to_owned()));
    }
    if !prune.messages.is_empty() {
        return Err(refuse("--caches takes no cargo messages".to_owned()));
    }
    if prune.profile_dir != vec![PathBuf::from("target/debug")] {
        return Err(refuse("--profile-dir does not go with --caches".to_owned()));
    }
    let budget = if prune.no_budget {
        None
    } else {
        match &prune.budget {
            None => Some(caches::DEFAULT_BUDGET),
            Some(text) => {
                let parsed = (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse::<u64>().ok()).flatten();
                match parsed {
                    Some(budget) => Some(budget),
                    None => return Err(refuse(format!("--budget {text:?} is not a number of bytes: digits only"))),
                }
            }
        }
    };
    let repo = match var("GITHUB_REPOSITORY") {
        Ok(repo) => repo,
        Err(f) => {
            say::log(&f.to_string());
            return Err(f.kind);
        }
    };
    let api = env::var("GITHUB_API_URL").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "https://api.github.com".to_owned());
    let token = ["GH_TOKEN", "GITHUB_TOKEN"].iter().find_map(|name| env::var(name).ok().filter(|v| !v.is_empty()));
    let agent = download::agent();
    let client = ActionCaches { agent: &agent, api: &api, name: &repo, token: token.as_deref() };
    let entries = match client.list() {
        Ok(entries) => entries,
        Err(f) => {
            say::log(&f.to_string());
            return Err(f.kind);
        }
    };
    if prune.stale {
        print_stale_ids(&caches::stale(&entries));
        return Ok(());
    }
    let (text, over) = caches::report(&entries, budget);
    print_report(&text);
    if let Err(f) = append_summary(&text) {
        say::log(&f.to_string());
        return Err(f.kind);
    }
    if !prune.delete {
        return if over { Err(Kind::Budget) } else { Ok(()) };
    }
    let stale = caches::stale(&entries);
    let freed = entries.iter().filter(|entry| stale.contains(&entry.id)).fold(0_u64, |sum, entry| sum.saturating_add(entry.size));
    let mut deleted = 0_usize;
    for id in &stale {
        match client.delete(*id) {
            Ok(()) => {
                deleted += 1;
                say::log(&format!("deleted superseded cache {id}"));
            }
            Err(f) => {
                say::log(&format!("{f}: {deleted} superseded entries deleted first"));
                return Err(f.kind);
            }
        }
    }
    say::log(&format!("cache-prune: {deleted} superseded entries deleted"));
    let total = entries.iter().fold(0_u64, |sum, entry| sum.saturating_add(entry.size));
    if budget.is_some_and(|budget| total.saturating_sub(freed) > budget) { Err(Kind::Budget) } else { Ok(()) }
}

#[expect(clippy::print_stdout, reason = "--caches prints the report, as cache-budget.sh did")]
fn print_report(text: &str) {
    println!("{text}");
}

#[expect(clippy::print_stdout, reason = "--stale prints the ids it found, one per line")]
fn print_stale_ids(ids: &[u64]) {
    for id in ids {
        println!("{id}");
    }
}

/// Appends the report, without its `::` command lines, to `$GITHUB_STEP_SUMMARY` when set.
fn append_summary(text: &str) -> Result<(), Failure> {
    let Some(file) = env::var("GITHUB_STEP_SUMMARY").ok().filter(|v| !v.is_empty()) else { return Ok(()) };
    let mut kept = String::new();
    for line in text.lines().filter(|line| !line.starts_with("::")) {
        kept.push_str(line);
        kept.push('\n');
    }
    let written = OpenOptions::new().append(true).create(true).open(&file).and_then(|mut f| f.write_all(kept.as_bytes()));
    written.map_err(|e| Failure::new(Kind::Disk, format!("{file}: {e}")))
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
