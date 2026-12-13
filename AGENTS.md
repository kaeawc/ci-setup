# ci-setup

Gets a CI job ready in one step: the code, the pinned Rust toolchain and the dependency cache, at the same time.

## Map

- `src/plan.rs`: cache keys, versions and byte ranges. No I/O. The key and version formulas are GitHub's and
  `actions/cache`'s: change one and every saved entry becomes a miss.
- `src/place.rs`: where an archive may write. No I/O. Nothing outside the job's paths: this must not break.
- `src/download.rs`: one file as a stream, in parallel ranges, with retries.
- `src/unpack.rs`: tar.zst into a staging directory beside its place, then a rename. Nothing is visible under its
  real name before the last byte is checked.
- `src/github.rs`: a file at a commit, and a cache entry's signed URL. That URL is a credential: never print it.
- `src/code.rs`: git. The token is only in git's environment.
- `src/gitdir.rs`: where `.git` really is, through symlinks and for a worktree. No archive may write there.
- `src/failure.rs`: the exit codes.
- `src/main.rs`: options, the runner's environment, the parts side by side, rustup after a miss, outputs.
- `action.yml`, `index.js`, `binary.json`: the action, its launcher, and the release it pins.
- `tests/cli.rs`, `tests/fake/`: the built binary and the action against a fake GitHub on this machine. Needs git
  and node.
- `scripts/bench.py`: times it against the same work one after another, from a server on this machine.
- `.github/workflows/try.yml`: by hand, the same against GitHub's own cache service.

The exit codes are the interface. A miss is an answer and 0; everything else that isn't done is an error with its
own code. Add a case to `tests/cli.rs` for each.

## Rules

- Work on a branch and open a pull request. Never push to `main`.
- Never report success for work that didn't happen: no match, no input or an unreadable file is an
  error with its own exit code.
- A new dependency needs a reason: `default-features = false`, only the features used, one version
  of every crate (`deny.toml`). TLS stays on ring.
- No `unsafe`.
- Unit tests live in the module. `tests/cli.rs` runs the built binary. Tests write only under
  `CARGO_TARGET_TMPDIR`, and never use the network.
- A number in the README names the machine, the date and the command that reproduces it.

## Validate

```bash
cargo fmt --check && cargo lint && cargo t
```

CI also runs `cargo deny`, `cargo shear`, actionlint, zizmor, shellcheck and typos. `ci` is the one check to
require.

## Releasing

Merging a version change publishes it, so it needs the owner's yes first, unless the version is only faster. Read
[RELEASING.md](RELEASING.md), which is the same in every tool.

Here a release takes a second pull request, because the action can only pin a release that exists: put the version and
the three SHA-256s from the release's `.sha256` files in `binary.json`. Users pin that commit.

## Main is red

The run summary lists the merges it covers. Run the failed test alone at a commit in that range
until you find the one that broke it, then fix forward:

```bash
gh workflow run ci.yml -f job=rust -f ref=<full sha> -f test='test(=name)'
```

## Next

1. Run `Try`. Once it passes, open the pull request that adds `.github/workflows/release.yml`. Its own run builds
   every binary and publishes nothing; merging it releases 0.1.0. If the musl builds fail, the `[env]` in
   `.cargo/config.toml` is not enough: install musl-tools in the release.
2. Fill `binary.json` after the first release. Until then the action stops with exit code 1.
3. Number of connections and size of a part (`WORKERS`, `PART`), measured on a runner.
4. Jobs in containers: another home, another workspace, and git's `safe.directory`.
