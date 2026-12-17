# ci-setup

Gets a Rust CI job ready in one step. It does three things at the same time instead of one after another: fetches
the code at a commit, restores the Rust toolchain that `rust-toolchain.toml` pins, and restores the dependency cache.

On GitHub's runners it took 2.0 s, and the three steps it replaces took 6.1 s: the checkout and two cache restores
(median of 3 runs of the [`Try`](.github/workflows/try.yml) workflow, `ubuntu-latest`, shared machines, 2026-12-13).
That is with this repository's own small caches.

```console
ci-setup: code: 4566a52f57e22d15f1826df44918d9a5229d4f89 (0.11 s)
ci-setup: toolchain: hit: toolchain-Linux-X64-ca46dc2f…, 143 MB (0.61 s)
ci-setup: deps: hit: deps-Linux-X64-bench-ca46dc2f37b98696-d7134170…, 220 MB (1.26 s)
ci-setup: ready (1.26 s)
```

(From `scripts/bench.py --deps <a project's target directory>` on an Apple M3 Max, 2026-12-13, which serves real
archives from the same machine: no network. Keys shortened here.)

## Use

It takes the place of `actions/checkout`, the toolchain's install or cache, and the restoring half of the dependency
cache. Saving stays with `actions/cache/save`, in the job that should save:

```yaml
- uses: tinkworks/ci-setup@<commit> # the commit that the tag v1.2.3 points to
  id: setup
- run: cargo test --locked

- if: github.event_name == 'push' && steps.setup.outputs.toolchain != 'hit'
  uses: actions/cache/save@v6
  with:
    path: ${{ steps.setup.outputs.toolchain-path }}
    key: ${{ steps.setup.outputs.toolchain-key }}
# What tests left behind. One symlink there that leads out of `target` gets the whole entry refused.
- if: github.event_name == 'push' && steps.setup.outputs.deps != 'hit'
  run: rm -rf target/tmp
- if: github.event_name == 'push' && steps.setup.outputs.deps != 'hit'
  uses: actions/cache/save@v6
  with:
    path: ${{ steps.setup.outputs.deps-path }}
    key: ${{ steps.setup.outputs.deps-key }}
```

It has to run as an action: GitHub gives the cache service's address and token only to actions. The action is one
small JavaScript file without dependencies. It downloads the binary that `binary.json` pins, checks its SHA-256 and
runs it.

Pin the commit that a release's tag `v1.2.3` points to, with the tag as the comment, and Dependabot's update to the next
release runs that release. The release workflow builds the binaries, then makes a commit that changes only `binary.json`
(the version and the checksums) on top of the released commit, and puts the tag on it, so a tag is never moved and its
commit runs its own release. `main`'s `binary.json` follows in the release's bump pull request.

`v0.1.0` and `v0.2.0` are older than this: their tags are one commit too early and still run the release before.
Pin `b4eaa89` for 0.1.0 and `1c8b2a2` for 0.2.0. From a commit that no tag names, Dependabot proposes the tip of `main`,
not the next tag, so change it once by hand to `@v<version>`'s commit of the first release made this way; after that
Dependabot carries on from the tag.

To see a tag's commit:

```bash
gh api repos/tinkworks/ci-setup/commits/v1.2.3 --jq .sha
```

| Input | Default | |
| --- | --- | --- |
| `sha` | the run's commit | A full commit id. Not a branch: it could move halfway. |
| `fetch-depth` | `1` | Commits of history, without tags. `0` is all history and every tag, as for `actions/checkout`. |
| `skip` | | `toolchain`, `deps` or both: leave them out. |
| `tools` | | Sibling tools to get, names separated by spaces or newlines: [the sibling tools](#the-sibling-tools). |
| `toolchain-prefix` | `toolchain-OS-ARCH-` | The key, up to the hash of `rust-toolchain.toml`, which is added. |
| `toolchain-path` | `~/.rustup/toolchains/1.*` | |
| `deps-prefix` | `deps-OS-ARCH-JOB-` | The key, up to the hashes that are added. Jobs of a matrix share the default. |
| `deps-path` | cargo's registry and git caches, and `target` | One path a line. |
| `cache-failure` | `warn` | What a failed or refused cache does: `warn` and go on, or `fail` the step. |
| `token` | the job's | Needs `contents: read`. |

Outputs: `toolchain` (`hit`, `miss`, `failed`), `deps` (`hit`, `partial`, `miss`, `failed`), and a `-key` and a
`-path` for each.

An entry is found only under the paths it was saved with, letter for letter. The toolchain's hash is the one
`hashFiles('rust-toolchain.toml')` gives, so an entry that `actions/cache` saved under
`toolchain-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('rust-toolchain.toml') }}` for `~/.rustup/toolchains/1.*`
has the key and version the defaults ask for.

## What the dependencies' key covers

`rust-toolchain.toml`, `Cargo.lock`, and every `Cargo.toml` and `.cargo/config.toml` in the repository: a changed
profile or feature makes cargo build dependencies again, also when `Cargo.lock` stays the same. After any change but one
to the toolchain, the nearest entry is restored and reported as `partial`: the same `Cargo.lock`'s if there is one,
otherwise the newest.

- A file counts with all that is in it, so a new description is a `partial` too. That costs main one more save. rust-cache
  reads the manifests instead, and leaves out the versions of your own crates.
- An entry saved after a `partial` keeps the crates built before the change, so it grows until the toolchain changes: a
  new profile took rust-build's from 171 to 292 MB ([run](https://github.com/tinkworks/ci-setup/actions/runs/49108123655),
  2026-12-13). [`ci-setup prune`](#trimming-target-before-the-save) deletes those crates.
- It takes two requests to GitHub's API, however many crates there are: one for `rust-toolchain.toml`, and one for the
  list of files, in which git's ids stand for what is in them. For 4,800 files with 660 `Cargo.toml` that list was 1.5 MB
  and took 0.9 s, against 0.5 s for `Cargo.lock` alone (rust-lang/cargo, median of 3, `curl` on an Apple M3 Max,
  2026-12-13). The code and the toolchain don't wait for it.
- A `Cargo.toml`, `.cargo` or `.cargo/config.toml` that is a symlink counts by where it leads, not by what is in the
  file there. `Cargo.lock` is followed.
- GitHub lists no more than 100,000 files or 7 MB. For a larger repository a third request gets the top directory, and
  only its `Cargo.toml` and `.cargo` count. The log says so.
- Variables such as `RUSTFLAGS` or `CARGO_PROFILE_DEV_DEBUG` don't count, as they do for rust-cache. They are set in the
  workflow: change `deps-prefix` there too.

## Trimming `target` before the save

`ci-setup prune` deletes from a profile's directory what the build no longer uses. Run it as a step of its own after the
build and before the save, with the job's cargo commands run once more as `--message-format=json`. Everything is fresh,
so nothing is built. The action doesn't do it for you: it runs before the build, and which commands the job builds
with is the job's to say. It puts the binary it ran on the `PATH` of the later steps, so they call it as `ci-setup`.
`prune` is in the first release after 0.2.0: until `binary.json` pins that one, the action's binary has no `prune`.

```yaml
- run: |
    cargo clippy --all-targets --message-format=json > clippy.json
    cargo test --no-run --message-format=json > test.json
    ci-setup prune --profile-dir target/debug clippy.json test.json
```

- Each file is one command's messages (`-` or none is stdin). What any of them uses stays, so clippy's crates survive the
  tests' pruning. A command that is left out has its crates deleted: give all of them.
- The `compiler-artifact` and `build-script-executed` messages name every file in use with the 16 hex digits cargo puts
  in its name (cargo 1.100 names a unit's directory by the hash alone). In `deps`, `build` and `.fingerprint` of each
  `--profile-dir` (default `target/debug`; repeatable, give those the job built), an entry with such a hash that no
  message names is deleted. Both layouts are understood, read from each directory and not from cargo's version: up to
  cargo 1.99 `deps/<name>-<hash>*`, `.fingerprint/<name>-<hash>` and `build/<name>-<hash>`; from 1.100
  `build/<package>/<hash>/` (a package's directory goes when none of its units is in use). A binary of your own, which has no
  hash in the name cargo reports, is found through its hard link in `deps`, or in a unit's `out` on 1.100. A unit that cargo reports by a path with
  no hash and no such link (a cdylib) keeps the `.fingerprint` entries with its package's or target's name (on 1.100,
  all the units of that package), and a `cargo doc` unit (its pages are `.html` files under a `doc` directory) its
  `doc-*` fingerprints: more stays than needed, never less. Its old files in `deps` and `build` go like any other's.
- Every `build-finished` message of every file must be `success: true`, and each file needs one: a failed or cut-short
  command doesn't name every unit.
  A symlinked profile directory is refused, and a symlinked `deps`, `build` or `.fingerprint` is skipped.
- With messages, nothing else is touched: not `incremental`, not the registry and git caches, and not a name that isn't `name-hash`
  with a lowercase 16-digit hash. If cargo changes how it names files, the entry stays larger or the next build compiles
  more, never wrong.
- A command that printed no unit or didn't finish successfully, a file that can't be read, or a directory in which no entry has a hash from the
  messages is exit code 10, and nothing is deleted. A directory without `deps`, `build` and `.fingerprint` is 2.
- For a persistent `target` dir kept between jobs, `prune` also takes rust-build's `target-cap.sh` modes, on their own
  and with no messages: `--stamp` marks the job's start (`.target-cap-stamp` in the target dir), and `--cap <SIZE>`
  (`N` KiB, or `N` with a `K`, `M` or `G` suffix, powers of 1024) keeps the dir under the cap by removing, in order
  and stopping as soon as under it, each crate's `incremental/` dir untouched since the stamp, every `incremental/`,
  each `target/<triple>/` the job didn't build, and only then everything but `CACHEDIR.TAG`.
  `--stale-triples` prints those triples, one per line. `--target-dir` (default `$CARGO_TARGET_DIR`, else `target` at
  the git root) says which dir; a missing, symlinked or untagged dir is left alone.
- `prune --caches` reports the repository's Actions caches against a budget (default 8 GiB, `--budget <BYTES>` with
  digits only), the port of rust-build's `cache-budget.sh` and `cache-prune.sh`. Each key is grouped without a
  trailing `-again` and its last segment of more than 7 lowercase hex digits, and a `deps-` key also without its
  40-hex lockfile segment, per ref: the newest copy of a group stays and the older ones are stale, warned about in
  the report (which also lands, without its `::` lines, in `$GITHUB_STEP_SUMMARY`). Over the budget is exit code 1.
  `--no-budget` leaves the budget check out: the report names the total as `Actions cache: X GB (no budget)`, with no
  `::error::` line and never exit 1 for it. `--stale` prints the stale ids, one per line, and nothing else. `--delete`
  deletes the stale ones after the report, stops at the first failure (5, saying how many went first), and is 1 only
  if still over the budget once they are gone (never with `--no-budget`). It reads `GITHUB_REPOSITORY`,
  `GITHUB_API_URL` (default `https://api.github.com`) and optionally `GH_TOKEN` or else `GITHUB_TOKEN`, and lists every
  page before deleting anything. It takes the place of the messages prune and of the cap modes: together they are
  usage errors, as are `--no-budget` with `--budget`, and `--stale` with either.
- Measured on this repository (`cargo test --no-run`, then `codegen-units = 64` under `[profile.dev]` and again, then
  `cargo test --no-run --message-format=json > m.json && ci-setup prune m.json`; x86_64 Linux VM, 4 cores, 2026-12-13):
  `target` was 220 MB, then 393 MB, then 275 MB, of which `incremental`, which `prune` leaves, is 90 MB. The next build
  compiled nothing.

## The workspace members' cache

`ci-setup workspace-cache` keeps the workspace crates' build artifacts in an entry of their own, per main
commit, so a job that restores the dependencies — saved once per `Cargo.lock` — does not rebuild every member
even when it changed one. It replaces rust-build's `scripts/ci/workspace-cache.sh`.

- `workspace-cache pack <dir>` stores, in `<dir>/ws.tar`, each member's artifacts from every profile directory
  (`target/<profile>/` and `target/<triple>/<profile>/`), in both cargo layouts: up to 1.99
  `.fingerprint/<name>-<16 hex>`, `build/<name>-<16 hex>` and `deps/(lib)?<name>-<16 hex>[.ext]`, and from 1.100
  `build/<package>/<16 hex>/`. Entries carry sub-second mtimes in pax headers; the index's file list, less the
  worktree's edited files, goes to `<dir>/files`. No artifacts is exit 1. A member is named exactly, as
  `cargo metadata --no-deps` names it.
- `workspace-cache unpack <dir>` extracts the entry into the target dir (`$CARGO_TARGET_DIR`, else `target`) and
  dates each tracked file whose content is the entry's to 2000-01-01, leaving changed and new files at the
  checkout's time, so cargo rebuilds only what they feed. A symlinked tracked file is not dated: its own times
  cannot be set, and leaving it new is the safe direction. With no entry, or when a manifest, the lockfile,
  `.cargo/` or `rust-toolchain.toml` differs from the entry's commit, it extracts and dates nothing and exits 0:
  the workspace builds in full.
- `workspace-cache trim` removes the members' artifacts and everything else that is not a profile's dependencies
  (uplifted binaries, `examples/`, `incremental/`, lock files, and what tests, docs or tools wrote), so the
  dependencies' entry is saved clean. No target dir is exit 0; a failed `cargo metadata` is 1 and removes nothing.

Exit codes are the step's own: 0 done, 1 an operational failure, 2 bad usage (including `--tool`, which it refuses).

## Small machines: the low-disk mode

`ci-setup host` is the port of rust-build's `scripts/low-disk.sh`, with the same environment names, so a repository
with its own copy can drop it. `--prefix <PREFIX>` renames every variable the mode reads and exports for a copy whose
names were changed for its repository (default `RB_`): `ci-setup host --prefix TOT_ env` prints `export TOT_LOW_DISK=1`,
reads `TOT_LOW_DISK_FREE_GB`, `TOT_MIN_FREE_GB` and the rest, and leaves `RB_*` alone. A prefix is ASCII letters,
digits or underscores, not empty. The mode is on when `RB_LOW_DISK=1`, off when it is `0`, and otherwise on when the disk
holding the target dir (`$CARGO_TARGET_DIR`, else `target` against the current directory) has under
`RB_LOW_DISK_FREE_GB` free (default 20) or the machine — the lower of its RAM (`/proc/meminfo`, or `sysctl` on macOS)
and its cgroup's memory limit — has under `RB_LOW_DISK_RAM_GB` (default 8).

- `host status` prints the mode and why, the free disk, the RAM and CPU count, and the build job cap when on.
  `host enabled` exits 0 when on, 1 when off, and prints nothing.
- `host env` prints the exports for the mode: `RB_LOW_DISK=1`, `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_DEV_DEBUG=0` and
  `CARGO_BUILD_JOBS`, or just `RB_LOW_DISK=0` when off. `host cargo-config` prints the same as a cargo config block,
  with the job cap either way. The cap is one job per 1.5 GiB of RAM, at least 1 and at most the CPU count;
  `CARGO_BUILD_JOBS` wins.
- `host preflight [GB]` exits 1, naming what is free and what is needed, when the free disk is under `GB`, else
  `$RB_MIN_FREE_GB`, else 3 GiB in the mode and 6 outside it. A number that is not 1 to 15 digits is usage (2), as
  are the other `RB_LOW_DISK_*` numbers.
- `host prune` removes every profile's `incremental/` dir and each known target triple's output but the host's,
  asking `rustc` (run from `/`) for the host and the triple list; when `rustc` cannot be run or understood it exits 1
  and removes nothing. It is unconditional, unlike [`prune --cap`](#trimming-target-before-the-save): a migration
  from `low-disk.sh prune` to `--cap` changes what is kept, so it is not a drop-in.

## Retrying a broken cache once

An odd build failure is often a broken `target`, not broken code, and `cargo clean` pays a whole cold build to fix it.
`ci-setup recover -- <command>` runs a cargo step. When it fails with one of the signatures below, it applies that
signature's narrow fix once, says what it did, and runs the step once more. Anything else, an ordinary compile error or a
failing test, ends as it would have. It replaces rust-build's `scripts/ci/recover.sh`.

```yaml
- run: ci-setup recover -- cargo clippy --all-targets --profile ci -- -D warnings
```

| Signature, in stderr | Fix | What it touches | Retry |
| --- | --- | --- | --- |
| "No space left on device" | prune every `incremental/`, and each `target/<triple>/` untouched since `target-cap.sh stamp` | `incremental/` dirs, those triples | only if that freed space |
| `error[E0463]: can't find crate for` `core`, `std` or `alloc` | none: names `rustup target add <triple>` | nothing | never |
| `error[E0460]` found possibly newer version of crate, `error[E0786]` invalid metadata | `cargo clean -p` each crate named, not the toolchain's own, in the step's profile | what `cargo clean -p` removes | once |
| an ICE or panic, with `rustc_incremental` or the dep graph; "failed to write bytecode" | delete every `incremental/` | `target/[<triple>/]<profile>/incremental` | once |
| rustdoc's "invalid template", a `trait.impl` file, an error that failed to modify `doc/` | delete every `doc/` | `target/doc`, `target/<triple>/doc` | once |
| "Blocking waiting for file lock" | none: names who holds the lock, and leaves it | nothing | never |

- The first row that matches wins: a full disk causes the others' symptoms.
- The exit status is the command's, or the retry's when it retried; a command that can't be started is 127, and one
  ended by a signal 128 plus the signal, as in a shell. Its stdout and stderr go through as they come, byte for byte;
  stderr is matched a line at a time on the way, and the log is not kept.
- The target dir is `CARGO_TARGET_DIR`, else `target` at the repository's root. A fix removes only paths inside it, and
  nothing when it is a symlink. Removing `incremental/` keeps cargo's fingerprints, so the retry compiles only what
  changed. With `incremental = false` in the profile, as in a CI profile, those rows find nothing to remove and don't
  retry.
- The action's binary has `recover` from the first release after 0.3.5.

## Pinned tools, apt packages, services and the runner

Four setup steps are ports of rust-build's `scripts/ci/` helpers, so a repository need not carry them as bash:

- **`ci-setup tools`** reads `ci/tools.txt` (`<tool> <version> [crate|-]` lines) and `ci/tools.sha256`
  (`<sha256>  <archive>` lines) in the current directory:
  - `tools version <tool>` prints the pinned version.
  - `tools install-action <tool>...` prints `tool@version,...` for `taiki-e/install-action`;
    `tools install-missing` is the same, leaving shellcheck out when the shellcheck on `PATH` is the pinned version.
  - `tools binstall <tool>...` prints `crate@version ...` for `cargo binstall`, skipping rows whose crate is `-`.
  - `tools path <owner/name|tool>` prints the path of a checked binary, downloading it once into `PINNED_DIR`
    (or `target/tools`) as `<name>-<sha256>`. The archive is `<name>-<target>-v<version>.tar.gz` from
    `$GITHUB_SERVER_URL/<owner>/<name>/releases/download/v<version>/` (github.com by default); a bare name is
    released by tinkworks.
  - `tools install [--dir DIR] <tool>...` downloads, checks and installs the named tools into `DIR` (default
    `PINNED_DIR`, else `$RUNNER_TEMP/ci-setup-tools`, else `target/tools`), printing `<tool> <version>` for each and
    appending `DIR` to `$GITHUB_PATH` when set. `actionlint` is one more pinned tool: its archive is
    `actionlint_<version>_<os>_<arch>.tar.gz` from rhysd/actionlint, and an existing `DIR/actionlint -version` at
    the pinned version is kept without downloading.

  Exit codes: 0 done, 1 a pin, download, checksum or extraction failed, 2 bad usage.
- **`ci-setup apt <package>...`** installs Debian packages on a throwaway CI VM the way `apt-install.sh` did: no
  recommends, no fsync per file, no pty, no prompts, no needrestart, and the man-db marker (`MAN_DB_AUTO_UPDATE`,
  else `/var/lib/man-db/auto-update`) removed so no index rebuild follows. It tries the runner image's package index
  first, and only on failure runs `apt-get update` (whose status is ignored) and tries the install again. It prints
  `apt-install: pkg... in N s`. Exit code: the failing install's status (1 when a command can't start), 2 without
  packages.
- **`ci-setup services start <major>... | wait | tls <cert-dir>`** is the port of `services.sh`: `start` pulls and
  starts `postgres:<major>` as `ci-postgres-<major>` on port `54<major>` and `valkey/valkey:8` as `ci-valkey` on
  6379 in the background, returning at once; `wait` blocks until all are healthy or fails at once naming a failed,
  unhealthy or stopped container, else after `SERVICES_WAIT` seconds (default 120); `tls <cert-dir>` copies
  `cert.pem` and `key.pem` into every Postgres and reloads, failing if ssl doesn't turn on. State lives under
  `$RUNNER_TEMP/ci-services` (else `$TMPDIR/ci-services`). Exit codes: 0 done, 1 a container or TLS failure, 2 bad
  usage.
- **`ci-setup runner <id> <hosted-label>`** writes `<id>=<runs-on JSON>` to `$GITHUB_OUTPUT` (or stdout), choosing the
  self-hosted pool from `POOL` (a JSON array of labels) only when `REPO` is the home repository (`HOME_REPO`, else
  `.github/home-repository`) and no fork pull request is being built (`HEAD_REPO`). It prints a notice when the pool
  is used or skipped for a fork's PR, a warning naming both repositories when `REPO` isn't home, and fails (1) on a
  malformed pool instead of guessing.

## The sibling tools

`tools.json`, beside `binary.json`, pins one version of each of the other tinkworks tools (repo-rules, lock-rules,
release-plan, one-unit, ci-verdict) with the SHA-256 of each archive, so a repository that pins ci-setup pins them too.
The binary gets those it is asked for at the same time as the code and the caches, checks each archive's SHA-256 before
unpacking it with the system's `tar`, and puts them in one directory on the `PATH` of the later steps:

```bash
ci-setup --tools-file tools.json --tool repo-rules --tool lock-rules
```

A tool that `tools.json` doesn't pin is bad usage (2), before anything is touched. One that can't be downloaded or
checked fails with 11 after the other parts have finished, also with `cache-failure: warn`: a check that can't run must
not look like one that passed.

The action's `tools` input names them, and passes `--tools-file` with the `tools.json` of the pinned commit:

```yaml
- uses: tinkworks/ci-setup@<commit> # the commit that the tag v1.2.3 points to
  with:
    tools: repo-rules lock-rules release-plan
    skip: toolchain deps # a job that only needs the tools can leave out the rest
- run: repo-rules --help
```

Empty means no tools, and nothing is downloaded. A repository has one pin for ci-setup and for every tool: a
`tools.json` committed on `main` ships in the next release's tree, so the one Dependabot pull request that moves the
ci-setup pin moves the binary and every tool together. A new version of a tool reaches a repository with the next
ci-setup release, and a repository can't name another version of one tool.

## What happens when

- **No cache for the toolchain:** a miss, named in the log. `rustup toolchain install` runs as soon as the code is there.
- **No cache for the dependencies:** a miss, named in the log. Cargo downloads and builds what is missing.
- **A cache fails:** GitHub's API, the cache service or a download failed, or an archive is damaged or wants to write where it
  may not. The output says `failed`, a warning on the run's page says why, and the job goes on as after a miss. With
  `cache-failure: fail`, the step fails with the exit code below.
- **Anything else** fails the step with its own exit code, after the other parts have finished.

An archive is unpacked beside its place and moved there once all of it has been read and its checksum holds, so a
cut or corrupt one leaves nothing. It may write only to the paths it was saved for: an entry, a hard link or a symlink
that leads elsewhere is refused. A path that reaches the workspace's `.git`, also through a symlink, is bad usage: a hook saved
there would run.

GitHub never overwrites an entry, so a refused one stays, and saving under its key does nothing. After a refusal the
`-key` output is therefore a new one, which ends in `-again`, and later runs look for that entry when they refuse the
first. They download the bad one again each time, and warn, until someone deletes it: `gh cache delete <key>`.

That happens once. If the second entry is refused too, the job itself makes what is refused, such as a build script's
link to `/usr/lib` in `target`, and a third would be no better: nothing more is saved for this key, and every run warns
and goes on without it. Remove the link before the save, as with `target/tmp` above, and delete both entries.

A git command that makes no progress for two minutes is stopped, and a fetch then gets another try, up to three in all.
After 30 minutes all of git is stopped.

The token reaches git through its environment. It is not printed, not written to `.git/config` and not in a command's
arguments, so a later step that pushes needs its own.

| Code | Meaning |
| --- | --- |
| 0 | Ready. A miss is named. |
| 1 | The action could not get the pinned binary |
| 2 | Bad usage, or a variable GitHub sets is missing |
| 3 | git could not fetch or check out the commit |
| 4 | No `rust-toolchain.toml` or `Cargo.lock` at the commit, or the token can't read it |
| 5 | GitHub's API, the cache service or a download failed, after three tries |
| 6 | An archive is cut short, corrupt, or has no `rustc` where a toolchain should be |
| 7 | An archive names a path outside its own |
| 8 | The toolchain was not in the cache, and rustup could not install it |
| 9 | A disk error |
| 10 | `prune` found no cargo messages it can use, or none that fit the directory, and deleted nothing |
| 11 | A sibling tool could not be downloaded, its SHA-256 is not the pinned one, or `tar` could not unpack it |

`ci-setup recover` exits with its command's status instead: [retrying a broken cache once](#retrying-a-broken-cache-once).
`ci-setup host enabled` is 1 when the mode is off, `host preflight` when free space is short, and `host prune` when
`rustc` cannot be run: [the low-disk mode](#small-machines-the-low-disk-mode).

After several failures it is the code's, then the toolchain's, then the dependencies', then the tools'. With
`cache-failure: warn`, 5, 6 and 7 are a warning and 0; 11 never is. The binary on its own fails unless it gets `--cache-failure warn`.

## Limits

- Made for github.com's hosted Linux (x86_64, arm64) and macOS (arm64) runners, outside containers. No Windows, no
  GitHub Enterprise Server.
- Code: one commit, detached. No submodules, no sparse checkout. LFS files stay pointers.
- `rust-toolchain.toml` and `Cargo.lock` are read at the top of the repository.
- Pin a version, such as `1.99.1`: an entry for `stable` would never be refreshed.
- It doesn't find `Swatinem/rust-cache`'s entries, and `target` is trimmed only by `ci-setup prune`, which you add as a step.
- A path can end in `*`, which stands for the rest of one name. There are no other wildcards.
- When both caches miss it saves little: rustup and cargo do the work.

## License

Licensed under the [Functional Source License, Version 1.1, ALv2 Future License](LICENSE-FSL.md)
(FSL-1.1-ALv2): the source is available, you may use it for anything except a competing service, and
each version becomes Apache-2.0 two years after its release. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this project by you is licensed the same way.
