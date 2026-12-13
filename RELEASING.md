# Releasing

Merging a pull request that raises `version` in `Cargo.toml` releases that version: binaries on GitHub, then
the crate on crates.io. Nobody runs `cargo publish`, and no token is stored anywhere.

This file and `.github/workflows/release.yml` are the same in every tool made from tinkworks/rust-build. Change them
there (`.claude/skills/new-tool/release/`) and copy them to all the tools, never in one tool alone.

## Who decides

Whoever maintains the tool, a person or an agent, releases without asking once both are true:

- **It is ready.** `ci` is green, and someone who didn't write the changes has reviewed everything since the last
  release and found nothing blocking.
- **It has proven its value.** It ran on a real repository, and the release pull request shows what it caught or how
  much time it saved. For a version that is only faster, that is the measured gain, with everything else unchanged.

The owner decides everything else: a crate's first publish, secrets, repository settings and licenses.

## Release a version

1. Branch `release-X.Y.Z` from `main`. Change only the version: in `Cargo.toml`, in `Cargo.lock`, and where the
   README pins it. Raise the last number, or the middle one when something a caller relies on breaks.
2. Open a pull request called `Release X.Y.Z`. Say what someone using the tool will notice since the last
   release, and first of all any answer, flag or exit code that changed.
3. Merge it once `ci` is green. That is the release.
4. Check that it arrived: the `Release` run is green, the GitHub release has three archives with a checksum
   each, and crates.io shows the version.

Before anything is published, the run repeats CI at the merged commit and builds the crate from its package.
Then, in this order: the `pin` job, which is only for a tool with a `binary.json` (an action) and is skipped without
one, makes the pinning commit; the `release` job checks that commit pins this version with the archives' checksums,
creates the `v<version>` tag on it and right after the GitHub release (`--verify-tag`), so no tag exists without its
files; then crates.io. Without a `binary.json`,
`release` creates the tag on the merged commit. The pinning commit is the merged commit's child and changes only
`binary.json`: the archives are built from the merged commit, so their checksums can't be in it. Nothing is pushed
to `main`, so code merged after the release can't get under the tag, and no ruleset needs a bypass. Whoever pins
`@v<version>`, or its commit, runs that release's binary, and Dependabot's update to the next release does the same.

Then, for a tool with an action, a normal pull request "Pin release X in the action" copies the tag's `binary.json`
to `main`. Until it merges `main` runs the previous binary, which `index.js` warns about.

## When a release fails

Rerun only the failed jobs of the same run, within 30 days: `gh run rerun <run id> --failed`. Never rerun all of
them: once the tag exists, that run skips crates.io.

- **No tag yet:** nothing is out. If a rerun doesn't help, fix the code with a pull request that also raises the
  version, or revert the version change to give up. Don't leave it: until then, any merge that touches
  `Cargo.toml` or `release.yml`, even a dependency update, releases the version.
- **Tagged, but no release:** the rerun reuses the tag, if it is the pinning commit of this run (its tree is the merged
  commit's with only `binary.json` replaced), and completes the release. The build artifacts are kept 30 days, as long as a rerun is allowed. Any other commit under the tag is an error: tags are never moved or deleted, so release
  a fixed version. The same check runs before assets go to a release that exists already.
- **A rerun fails at the `release` job's checkout, the pinning commit can't be fetched:** GitHub prunes a commit no
  ref points to after a while, and `--failed` keeps reusing the `pin` job's recorded commit. Rerun the `pin` job
  and those after it: `gh run rerun <run id> --job <pin job id>` (`gh run view <run id> --json jobs` lists the ids).
  It reuses the tag's commit if the tag exists, otherwise it makes a new pinning commit.
- **Tagged, but not on crates.io:** the rerun publishes it, and does nothing if it is already there.
- **A bad version is out:** release a fixed one. Tags and published versions never change. The owner can
  `cargo yank` the bad one, which keeps new projects from picking it up.

## Setting up a new tool

Once, by the owner:

1. Before the release files are merged: on GitHub, protect `main` and tags with the same rules as the other
   tools, and add an environment called `crates-io` that only `main` can use.
   The tag ruleset has to allow creating a tag and refuse moving or deleting one.
2. Merge them with version 0.1.0. The run makes the GitHub release, and only warns about crates.io: trusted publishing can't
   create a crate.
3. Publish that commit by hand, with a crates.io token that can only publish new crates and expires in a day.
   Revoke it afterwards.
4. In the crate's settings on crates.io, add a trusted publisher: this repository, workflow `release.yml`,
   environment `crates-io`. Then turn on "Require trusted publishing for all new versions", so that a leaked token
   can't publish.
