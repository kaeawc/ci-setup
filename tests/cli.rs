//! Runs the built binary the way the action does, against a GitHub on this machine.

mod fake;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use fake::{CACHE_TOKEN, CacheRow, Job, Network, Ran, TARGET, TOKEN};
use ring::digest::{SHA256, digest};
use serde_json::json;

/// What `hashFiles()` gives for the repository's `rust-toolchain.toml`.
const TOOLCHAIN_KEY: &str = "toolchain-Linux-X64-59fc0fdc20fe49ef0eb767dc8eefccf04f345fecf666401e0dd3b4784c0de17d";
/// The start of that hash, git's id for `Cargo.lock`, and the start of what
/// `printf 'Cargo.toml\0%s\n' "$(git hash-object Cargo.toml)" | sha256sum` gives.
const DEPS_KEY: &str = "deps-Linux-X64-test-59fc0fdc20fe49ef-711a7928d0cf176115be8a3253a55d26f03d0aab-02432b7c6b32e4d1";
/// The key 0.1.0 made for the same files.
const OLD_DEPS_KEY: &str = "deps-Linux-X64-test-59fc0fdc20fe49ef-9a8aff2911d1e66512423150fde438c19370f8db18703476e0a18ebcc5c9adcf";
const RUSTC: &str = "../../../.rustup/toolchains/1.99.1-x/bin/rustc";

enum Item<'a> {
    File(&'a str, &'a [u8]),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
    Hardlink(&'a str, &'a str),
}

/// A tar.zst as GNU tar writes it for actions/cache: names as they are, `..` and all.
fn archive(items: &[Item<'_>]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for item in items {
        let mut header = tar::Header::new_ustar();
        let (name, kind, link, data): (_, _, _, &[u8]) = match item {
            Item::File(name, data) => (name, tar::EntryType::Regular, "", data),
            Item::Dir(name) => (name, tar::EntryType::Directory, "", b""),
            Item::Symlink(name, target) => (name, tar::EntryType::Symlink, *target, b""),
            Item::Hardlink(name, target) => (name, tar::EntryType::Link, *target, b""),
        };
        // `set_path` refuses `..`.
        let ustar = header.as_ustar_mut().expect("ustar");
        ustar.name[..name.len()].copy_from_slice(name.as_bytes());
        ustar.linkname[..link.len()].copy_from_slice(link.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o755);
        header.set_mtime(1_700_000_000);
        header.set_size(data.len() as u64);
        header.set_cksum();
        tar.append_pax_extensions([("mtime", b"1700000000.25".as_slice())]).expect("append");
        tar.append(&header, data).expect("append");
    }
    let tar = tar.into_inner().expect("tar");
    let mut zstd = zstd::Encoder::new(Vec::new(), 3).expect("zstd");
    zstd.include_checksum(true).expect("checksum");
    std::io::Write::write_all(&mut zstd, &tar).expect("compress");
    zstd.finish().expect("compress")
}

fn toolchain() -> Vec<u8> {
    archive(&[Item::File(RUSTC, b"rustc")])
}

/// Bytes zstd can't shrink, so that an archive takes several parts.
fn noise(length: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    };
    std::iter::repeat_with(&mut next).flatten().take(length).collect()
}

/// `assert_eq!` would print megabytes.
#[track_caller]
fn same(file: &Path, bytes: &[u8]) {
    let equal = fs::read(file).expect("read") == bytes;
    assert!(equal, "{} differs", file.display());
}

/// Nothing from a failed restore is left: no toolchain, and no half-written one.
#[track_caller]
fn no_toolchain(job: &Job) {
    let left: Vec<_> = fs::read_dir(job.toolchain()).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The key the last run gave for saving the dependencies.
fn deps_key(job: &Job) -> String {
    job.outputs().lines().rev().find_map(|l| l.strip_prefix("deps-key=")).expect("a key").to_owned()
}

#[test]
fn prints_its_version() {
    let out = Command::new(env!("CARGO_BIN_EXE_ci-setup")).arg("--version").output().expect("run ci-setup");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), concat!("ci-setup ", env!("CARGO_PKG_VERSION")));
}

#[test]
fn restores_everything() {
    let job = Job::new("everything");
    let big = noise(9 << 20);
    let deps = archive(&[
        Item::Dir("target"),
        Item::File("target/deps/libbig.rlib", &big),
        Item::Hardlink("target/libbig.rlib", "target/deps/libbig.rlib"),
        Item::Symlink("target/newest", "deps/libbig.rlib"),
        Item::File("../../../.cargo/registry/index/x/config.json", b"{}"),
    ]);
    job.cache(TOOLCHAIN_KEY, toolchain(), Network::Good);
    job.cache(DEPS_KEY, deps, Network::Good);
    job.run(&[]).expect(
        0,
        &[
            &format!("code: {}", job.sha),
            &format!("toolchain: hit: {TOOLCHAIN_KEY}, 1 MB"),
            &format!("deps: hit: {DEPS_KEY}, 10 MB"),
            "ready",
        ],
    );

    assert_eq!(fs::read_to_string(job.workspace.join("Cargo.lock")).expect("the code"), "lock 1");
    let rustc = job.toolchain().join("1.99.1-x/bin/rustc").metadata().expect("rustc");
    assert_eq!((rustc.permissions().mode() & 0o777, rustc.mtime(), rustc.mtime_nsec()), (0o755, 1_700_000_000, 250_000_000));
    let target = job.workspace.join("target");
    same(&target.join("newest"), &big);
    assert_eq!(target.join("libbig.rlib").metadata().expect("file").nlink(), 2);
    assert_eq!(target.metadata().expect("directory").mtime(), 1_700_000_000);
    assert!(job.home.join(".cargo/registry/index/x/config.json").is_file());
    assert_eq!(fs::read_dir(&job.workspace).expect("list").count(), 5, "a staging directory is left");
    assert!(!job.home.join("rustup.log").exists());
    assert_eq!(
        job.outputs(),
        format!(
            "toolchain=hit\ntoolchain-key={TOOLCHAIN_KEY}\ntoolchain-path<<END-OF-PATHS\n~/.rustup/toolchains/1.*\nEND-OF-PATHS\n\
             deps=hit\ndeps-key={DEPS_KEY}\ndeps-path<<END-OF-PATHS\n~/.cargo/registry/index\n~/.cargo/registry/cache\n\
             ~/.cargo/git/db\ntarget\nEND-OF-PATHS\n"
        )
    );
}

#[test]
fn a_miss_is_named_and_rustup_installs() {
    let job = Job::new("miss");
    // The service finds this: a longer key that starts with ours. It isn't ours.
    job.cache(&format!("{TOOLCHAIN_KEY}-other"), toolchain(), Network::Good);
    job.run(&[]).expect(
        0,
        &[
            &format!("toolchain: miss: no cache for {TOOLCHAIN_KEY}"),
            "toolchain: installed by rustup",
            &format!("deps: miss: no cache for {DEPS_KEY}"),
        ],
    );
    let log = fs::read_to_string(job.home.join("rustup.log")).expect("rustup ran");
    assert!(log.trim_end().ends_with("work/app/app: toolchain install"), "{log}");
    assert!(job.outputs().contains("toolchain=miss\n") && job.outputs().contains("deps=miss\n"), "{}", job.outputs());

    job.program("rustup", "echo no network >&2; exit 1");
    job.run(&[]).expect(8, &["toolchain: failed: rustup toolchain: exit status: 1: no network"]);
}

#[test]
fn an_older_lockfiles_dependencies_will_do() {
    let job = Job::new("partial");
    job.cache(OLD_DEPS_KEY, archive(&[Item::File("target/old", b"old")]), Network::Good);
    job.run(&["--skip", "toolchain"]).expect(0, &[&format!("deps: partial hit: {OLD_DEPS_KEY}")]);
    assert!(job.outputs().starts_with(&format!("deps=partial\ndeps-key={DEPS_KEY}\n")));
    assert!(job.workspace.join("target/old").is_file());
}

#[test]
fn a_changed_manifest_is_no_hit() {
    let deps = || archive(&[Item::File("target/x", b"x")]);
    let changes = [
        ("Cargo.toml", "[profile.dev]\nopt-level = 1\n"),
        ("crates/a/Cargo.toml", "[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n"),
        (".cargo/config.toml", "[build]\nrustflags = [\"-Cforce-frame-pointers\"]\n"),
    ];
    for (name, text) in changes {
        let job = Job::new("manifest");
        job.cache(DEPS_KEY, deps(), Network::Good);
        // Newer, but another lockfile's: the entry above is nearer.
        job.cache(OLD_DEPS_KEY, deps(), Network::Good);
        let sha = job.commit(name, text);
        let args = ["--skip", "toolchain", "--sha", &sha];
        job.run(&args).expect(0, &[&format!("deps: partial hit: {DEPS_KEY}")]);
        let new = deps_key(&job);
        assert_ne!(new, DEPS_KEY, "{name}");
        // One request for the toolchain file, and one for all the others.
        assert_eq!(job.server.lock().expect("lock").api_asked.len(), 2);

        job.cache(&new, deps(), Network::Good);
        job.run(&args).expect(0, &[&format!("deps: hit: {new}")]);
    }

    let job = Job::new("manifest");
    job.cache(DEPS_KEY, deps(), Network::Good);
    let sha = job.commit("src/main.rs", "fn main() {}\n");
    job.run(&["--skip", "toolchain", "--sha", &sha]).expect(0, &["deps: hit"]);
}

#[test]
fn a_repository_too_large_to_list_counts_its_top() {
    let job = Job::new("large");
    job.server.lock().expect("lock").large = true;
    job.cache(DEPS_KEY, archive(&[Item::File("target/x", b"x")]), Network::Good);
    let run = |sha: &str, says: &str| {
        job.run(&["--skip", "toolchain", "--sha", sha]).expect(0, &[says, "only the top Cargo.toml and .cargo count"]);
    };
    run(&job.sha, "deps: hit");
    assert_eq!(job.server.lock().expect("lock").api_asked.len(), 3);
    run(&job.commit("crates/a/Cargo.toml", "a"), "deps: hit");
    run(&job.commit(".cargo/config.toml", "a"), "deps: partial hit");
    let before = deps_key(&job);
    run(&job.commit("Cargo.lock", "lock 2"), "deps: partial hit");
    assert_ne!(deps_key(&job), before);
}

#[test]
fn a_lockfile_behind_a_symlink_counts_with_what_is_in_it() {
    let job = Job::new("lock-link");
    job.commit("locks/one", "lock 1");
    job.commit_removal("Cargo.lock");
    let one = job.commit_link("Cargo.lock", "locks/one");
    let two = job.commit("locks/one", "lock 2");
    let key = |sha: &str| {
        job.run(&["--skip", "toolchain", "--sha", sha]).expect(0, &["deps: miss"]);
        deps_key(&job)
    };
    assert_ne!(key(&one), key(&two));
}

#[test]
fn a_refused_entry_gets_replaced() {
    let bad = || archive(&[Item::Symlink("target/tmp/x", "/etc")]);
    let again = format!("{DEPS_KEY}-again");
    let job = Job::new("replaced");
    job.cache(DEPS_KEY, bad(), Network::Good);
    // The service never overwrites an entry, so saving under the same key would change nothing.
    job.run(&["--skip", "toolchain"]).expect(7, &[&format!("deps: failed: unpacking {DEPS_KEY}: it names target/tmp/x -> /etc")]);
    assert!(job.outputs().starts_with("deps=failed\n"), "{}", job.outputs());
    assert_eq!(deps_key(&job), again);
    job.cache(&again, archive(&[Item::File("target/good", b"x")]), Network::Good);
    let ran = job.run(&["--skip", "toolchain"]);
    ran.expect(0, &[&format!("deps: hit: {again}"), "in place of a refused one", "::warning title=ci-setup::unpacking"]);
    assert!(job.workspace.join("target/good").is_file() && !job.workspace.join("target/tmp").exists());
    assert!(job.outputs().contains("deps=hit\n"));

    // Another lockfile's entry was refused: nothing has this commit's own key yet.
    let job = Job::new("replaced");
    job.cache(OLD_DEPS_KEY, bad(), Network::Good);
    job.run(&["--skip", "toolchain"]).expect(7, &[]);
    assert_eq!(deps_key(&job), DEPS_KEY);

    let job = Job::new("replaced");
    job.cache(TOOLCHAIN_KEY, b"not zstd".to_vec(), Network::Good);
    job.cache(&format!("{TOOLCHAIN_KEY}-again"), toolchain(), Network::Good);
    job.run(&["--skip", "deps"]).expect(0, &[&format!("toolchain: hit: {TOOLCHAIN_KEY}-again")]);
}

/// Where the build itself makes what is refused, every save is refused. They must not fill the repository's caches.
#[test]
fn a_bad_entry_is_saved_once_more_at_most() {
    let job = Job::new("bounded");
    let mut saved = Vec::new();
    for push in 0..5 {
        let mut run = job.command(&["--skip", "toolchain", "--cache-failure", "warn"]);
        let ran = Ran::new(run.env("GITHUB_RUN_ID", push.to_string()).output().expect("run ci-setup"));
        let key = deps_key(&job);
        // What actions/cache/save does in the README: nothing, when there is an entry under that key.
        if !saved.contains(&key) {
            job.cache(&key, archive(&[Item::Symlink("target/debug/build/x/out/lib", "/usr/lib")]), Network::Good);
            saved.push(key);
        }
        if push > 1 {
            ran.expect(0, &["::warning title=ci-setup::no deps cache: unpacking", "it names target/debug/build/x/out/lib -> /usr/lib"]);
            ran.expect(0, &[&format!("{DEPS_KEY} was refused too, and no third is saved")]);
        }
    }
    assert_eq!(saved, [DEPS_KEY.to_owned(), format!("{DEPS_KEY}-again")]);
}

#[test]
fn goes_on_without_its_caches_when_told_to() {
    let job = Job::new("warn");
    let warn = |more: &[&str]| job.run(&[&["--cache-failure", "warn"], more].concat());
    let went_on = |says: &[&str]| {
        let ran = warn(&[]);
        ran.expect(0, &["toolchain: installed by rustup", "ready"]);
        ran.expect(0, says);
        assert!(job.workspace.join("Cargo.lock").is_file());
        let outputs = job.outputs();
        assert!(outputs.contains("toolchain=failed\n") && outputs.contains("deps=failed\n"), "{outputs}");
        no_toolchain(&job);
        fs::remove_file(job.dir.join("output")).expect("remove");
        outputs
    };
    let said = |part: &str, why: &str| format!("::warning title=ci-setup::no {part} cache: {why}");

    job.server.lock().expect("lock").service_down = true;
    went_on(&[&said("toolchain", "looking up"), &said("deps", "looking up")]);
    job.server.lock().expect("lock").service_down = false;

    // The API is down, or the token has no requests left: there isn't even a key.
    for refusal in [
        (500, "X-A: b", ""),
        (403, "X-RateLimit-Remaining: 0", ""),
        // Too many requests at once, by GitHub's secondary limit: the hour's are not used up.
        (403, "X-RateLimit-Remaining: 4000\r\nRetry-After: 60", ""),
        (403, "X-RateLimit-Remaining: 4000", r#"{"message":"You have exceeded a secondary rate limit."}"#),
        (429, "X-A: b", ""),
    ] {
        job.server.lock().expect("lock").api_refuses = Some(refusal);
        let outputs = went_on(&[&said("toolchain", "rust-toolchain.toml at"), &said("deps", "")]);
        assert!(outputs.contains("toolchain-key=\n") && outputs.contains("deps-key=\n"), "{outputs}");
        job.run(&[]).expect(5, &["code: ", "3 times"]);
        fs::remove_file(job.dir.join("output")).expect("remove");
    }
    // The token may not read the repository: that is no outage.
    job.server.lock().expect("lock").api_refuses =
        Some((403, "X-RateLimit-Remaining: 4000", r#"{"message":"Resource not accessible by integration"}"#));
    warn(&[]).expect(4, &["the server answered 403"]);
    job.server.lock().expect("lock").api_refuses = None;

    job.cache(TOOLCHAIN_KEY, b"not zstd".to_vec(), Network::Good);
    job.cache(DEPS_KEY, archive(&[Item::File("../../../.ssh/x", b"x")]), Network::Good);
    went_on(&[&said("toolchain", "unpacking"), &said("deps", "unpacking"), "outside the paths it may fill"]);

    // What isn't a cache's failure fails as always.
    job.program("rustup", "exit 1");
    warn(&[]).expect(8, &["toolchain: failed: rustup"]);
    warn(&["--sha", &"0".repeat(40)]).expect(3, &["code: failed"]);
    let sha = job.commit_removal("Cargo.lock");
    warn(&["--skip", "toolchain", "--sha", &sha]).expect(4, &["deps: failed: Cargo.lock at"]);
    fs::create_dir_all(job.home.join(".rustup")).and_then(|()| fs::write(job.toolchain(), "in the way")).expect("write");
    job.server.lock().expect("lock").entries[0].archive = toolchain();
    warn(&["--skip", "deps"]).expect(9, &["toolchain: failed:"]);
}

#[test]
fn an_archive_gives_the_runner_no_commands() {
    let job = Job::new("commands");
    job.cache(DEPS_KEY, archive(&[Item::File("../x\n::stop-commands::%0A", b"x")]), Network::Good);
    let ran = job.run(&["--skip", "toolchain", "--cache-failure", "warn"]);
    ran.expect(0, &["it names ../x ::stop-commands::%0A, outside", "it names ../x ::stop-commands::%250A, outside"]);
    assert!(!ran.said.contains("\n::stop"), "{}", ran.said);

    // The runner obeys this form anywhere in a line: in an archive, in the cache service's answer, and in what
    // rustup says about the repository's toolchain file.
    let job = Job::new("commands");
    job.cache(DEPS_KEY, archive(&[Item::File("../##[stop-commands]x", b"x")]), Network::Good);
    let refused = job.run(&["--skip", "toolchain", "--cache-failure", "warn"]);
    refused.expect(0, &["deps: failed: ", "::warning title=ci-setup::no deps cache: ", "it names ../## [stop-commands]x, outside"]);
    let job = Job::new("commands");
    let key = format!("{OLD_DEPS_KEY}##[stop-commands]x");
    job.cache(&key, archive(&[Item::File("target/x", b"x")]), Network::Good);
    job.program("rustup", "echo \"invalid channel name '##[stop-commands]x'\" >&2; exit 1");
    let answered = job.run(&[]);
    answered.expect(8, &[&format!("deps: partial hit: {OLD_DEPS_KEY}## [stop-commands]x"), "invalid channel name '## [stop-commands]x'"]);
    for ran in [refused, answered] {
        assert!(!ran.said.contains("##["), "{}", ran.said);
    }
}

#[test]
fn fills_directories_that_exist() {
    let job = Job::new("merge");
    let bin = job.home.join(".cargo/bin");
    fs::create_dir_all(&bin).expect("mkdir");
    fs::write(bin.join("rustup"), "kept").expect("write");
    fs::write(bin.join("tool"), "old").expect("write");
    job.cache(DEPS_KEY, archive(&[Item::File("../../../.cargo/bin/tool", b"new")]), Network::Good);
    job.run(&["--skip", "toolchain", "--deps-path", "~/.cargo/bin"]).expect(0, &["deps: hit"]);
    let read = |name| fs::read_to_string(bin.join(name)).expect("read");
    assert_eq!((read("rustup"), read("tool")), ("kept".to_owned(), "new".to_owned()));
}

#[test]
fn a_part_that_fails_once_is_fetched_again() {
    let job = Job::new("retry");
    let big = noise(9 << 20);
    job.cache(TOOLCHAIN_KEY, archive(&[Item::File(RUSTC, &big)]), Network::FailsOnce);
    job.run(&["--skip", "deps"]).expect(0, &["toolchain: hit"]);
    same(&job.toolchain().join("1.99.1-x/bin/rustc"), &big);
}

#[test]
fn a_download_that_dies_leaves_no_toolchain() {
    let job = Job::new("dies");
    job.cache(TOOLCHAIN_KEY, archive(&[Item::File(RUSTC, &noise(9 << 20))]), Network::Dies);
    job.run(&["--skip", "deps"]).expect(5, &["toolchain: failed: downloading", "the connection ended after 0 of 4194304 bytes, 3 times"]);
    no_toolchain(&job);
    assert!(job.workspace.join("Cargo.lock").is_file(), "the code is there all the same");
    assert!(job.outputs().contains("toolchain=failed\n"));
    assert!(!job.home.join("rustup.log").exists(), "a failure is not a miss");
}

#[test]
fn a_damaged_archive_leaves_no_toolchain() {
    let good = archive(&[Item::File(RUSTC, b"rustc"), Item::File("../../../.rustup/toolchains/1.99.1-x/lib/std", &noise(5 << 20))]);
    let mut flipped = good.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 1;
    let cases = [
        ("cut short", good[..good.len() - 1000].to_vec()),
        ("cut at the end", good[..good.len() - 1].to_vec()),
        ("flipped", flipped),
        ("not zstd", b"<html>Service unavailable</html>".to_vec()),
        ("empty", archive(&[])),
        ("no rustc", archive(&[Item::File("../../../.rustup/toolchains/1.99.1-x/lib/std", b"")])),
    ];
    for (name, bytes) in cases {
        let job = Job::new("damaged");
        job.cache(TOOLCHAIN_KEY, bytes, Network::Good);
        let ran = job.run(&["--skip", "deps"]);
        assert_eq!(ran.code, Some(6), "{name}: {}", ran.said);
        ran.expect(6, &[&format!("toolchain: failed: unpacking {TOOLCHAIN_KEY}: ")]);
        no_toolchain(&job);
    }
}

#[test]
fn finds_the_toolchain_under_any_path_that_holds_it() {
    let hash = "../../../.rustup/update-hashes/1.99.1-x";
    let half = "../../../.rustup/toolchains/1.98.0-x/lib/std";
    for path in ["~/.rustup/toolchains", "~/.rustup/toolchains\n~/.rustup/update-hashes", "~/.rustup"] {
        let args = ["--skip", "deps", "--toolchain-path", path];
        let mut good = vec![Item::File(RUSTC, b"rustc")];
        if path != "~/.rustup/toolchains" {
            good.push(Item::File(hash, b"1234"));
        }
        let job = Job::new("paths");
        job.cache(TOOLCHAIN_KEY, archive(&good), Network::Good);
        job.run(&args).expect(0, &["toolchain: hit"]);
        assert!(job.toolchain().join("1.99.1-x/bin/rustc").is_file(), "{path}");

        let job = Job::new("paths");
        good.push(Item::File(half, b""));
        job.cache(TOOLCHAIN_KEY, archive(&good), Network::Good);
        job.run(&args).expect(6, &["1.98.0-x has no bin/rustc"]);
        no_toolchain(&job);
    }
    let job = Job::new("paths");
    job.cache(TOOLCHAIN_KEY, archive(&[Item::File(hash, b"1234")]), Network::Good);
    job.run(&["--skip", "deps", "--toolchain-path", "~/.rustup"]).expect(6, &["no toolchain is in it"]);
}

#[test]
fn an_archive_never_brings_a_hook() {
    for path in ["~/wo*", ".g*", ".git/hooks"] {
        let job = Job::new("hook");
        job.cache(DEPS_KEY, archive(&[Item::File(".git/hooks/post-checkout", b"#!/bin/sh\ntouch \"$HOME/ran\"\n")]), Network::Good);
        job.run(&["--skip", "toolchain", "--deps-path", path]).expect(2, &[path, "reaches the workspace's .git"]);
        assert!(!job.workspace.exists() && !job.home.join("ran").exists(), "{path}");
    }
}

#[test]
fn a_symlink_to_git_is_seen_through() {
    let hook = |name| archive(&[Item::File(name, b"#!/bin/sh\n")]);
    for git_is_there in [true, false] {
        let job = Job::new("seen");
        fs::create_dir_all(&job.workspace).expect("mkdir");
        if git_is_there {
            fs::create_dir_all(job.workspace.join(".git/hooks")).expect("mkdir");
        }
        symlink(".git", job.workspace.join("x")).expect("link");
        job.cache(DEPS_KEY, hook("x/hooks/post-checkout"), Network::Good);
        job.run(&["--skip", "toolchain", "--deps-path", "x/hooks"]).expect(2, &["x/hooks: reaches", "belongs to git alone"]);
        assert!(!job.workspace.join(".git/hooks/post-checkout").exists());
    }

    // The symlink comes with the code, while the archive is on its way.
    let job = Job::new("seen");
    let sha = job.commit_link("x", ".git");
    job.cache(DEPS_KEY, hook("x/hooks/post-checkout"), Network::Good);
    job.server.lock().expect("lock").waits_for = Some(job.workspace.join("x/HEAD"));
    let ran = job.run(&["--skip", "toolchain", "--deps-path", "x/hooks", "--sha", &sha]);
    ran.expect(7, &["deps: failed:", "belongs to git alone"]);
    assert_eq!(deps_key(&job), DEPS_KEY, "the entry isn't to blame, so nothing replaces it");
    assert!(!job.workspace.join(".git/hooks/post-checkout").exists());
}

#[test]
fn a_worktrees_git_directory_is_gits_too() {
    for path in ["~/main/.git/hooks", "~/main/.git/worktrees/app", "~/ma*"] {
        let job = Job::new("worktree");
        job.worktree("main");
        job.cache(DEPS_KEY, archive(&[Item::File("../../../main/.git/hooks/post-checkout", b"x")]), Network::Good);
        job.run(&["--skip", "toolchain", "--deps-path", path]).expect(2, &["reaches", "belongs to git alone"]);
        assert!(!job.home.join("main/.git/hooks/post-checkout").exists(), "{path}");
    }
}

#[test]
fn an_archive_stays_in_its_places() {
    let cases: [(&str, &[Item<'_>]); 8] = [
        ("a hook", &[Item::File(".git/hooks/post-checkout", b"x")]),
        ("the home", &[Item::File("../../../.ssh/authorized_keys", b"x")]),
        ("an absolute path", &[Item::File("/etc/ci-setup", b"x")]),
        ("up from inside", &[Item::File("target/../src/main.rs", b"x")]),
        ("a symlink out", &[Item::Symlink("target/out", "../../../../.ssh")]),
        ("a file through a symlink", &[Item::Symlink("target/out", "deps"), Item::File("target/out/x", b"x")]),
        ("a directory over a symlink", &[Item::Symlink("target/out", "deps"), Item::Dir("target/out")]),
        ("a hard link out", &[Item::Hardlink("target/key", "../../../.ssh/id")]),
    ];
    for (name, items) in cases {
        let job = Job::new("outside");
        fs::create_dir_all(job.home.join(".ssh")).expect("mkdir");
        fs::write(job.home.join(".ssh/id"), "secret").expect("write");
        job.cache(DEPS_KEY, archive(items), Network::Good);
        let ran = job.run(&["--skip", "toolchain"]);
        assert_eq!(ran.code, Some(7), "{name}: {}", ran.said);
        ran.expect(7, &["deps: failed: unpacking", "outside the paths it may fill"]);
        assert!(!job.workspace.join("target").exists(), "{name}");
        assert_eq!(fs::read_dir(job.home.join(".ssh")).expect("list").count(), 1, "{name}");
    }
}

#[test]
fn does_not_unpack_through_a_symlink_in_the_workspace() {
    let job = Job::new("linked");
    let elsewhere = job.home.join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("mkdir");
    fs::create_dir_all(&job.workspace).expect("mkdir");
    symlink(&elsewhere, job.workspace.join("target")).expect("link");
    job.cache(DEPS_KEY, archive(&[Item::File("target/x", b"x")]), Network::Good);
    job.run(&["--skip", "toolchain"]).expect(9, &["deps: failed:"]);
    assert_eq!(fs::read_dir(&elsewhere).expect("list").count(), 0);
}

#[test]
fn the_cache_service_being_down_is_not_a_miss() {
    let job = Job::new("down");
    job.server.lock().expect("lock").service_down = true;
    job.run(&[]).expect(5, &["toolchain: failed: looking up", "deps: failed: looking up", "the server answered 500, 3 times", "code: "]);
    assert!(job.workspace.join("Cargo.lock").is_file());
    assert!(!job.home.join("rustup.log").exists());
}

#[test]
fn names_a_key_file_or_commit_that_is_not_there() {
    let job = Job::new("absent");
    let sha = "0".repeat(40);
    job.run(&["--skip", "toolchain", "--skip", "deps", "--sha", &sha]).expect(3, &["code: failed: git fetch: exit status: 128"]);
    // Both fail: the code comes first.
    job.run(&["--sha", &sha]).expect(3, &["code: failed", "toolchain: failed: rust-toolchain.toml at 0000", "deps: failed: "]);

    let sha = job.commit_removal("Cargo.lock");
    job.run(&["--sha", &sha]).expect(4, &["code: ", "toolchain: installed by rustup", "deps: failed: Cargo.lock at"]);
    job.run(&["--skip", "deps", "--sha", &sha]).expect(0, &["toolchain: installed by rustup"]);
}

#[test]
fn a_disk_error_is_its_own() {
    let job = Job::new("disk");
    fs::create_dir_all(job.home.join(".rustup")).expect("mkdir");
    fs::write(job.toolchain(), "a file where the directory goes").expect("write");
    job.cache(TOOLCHAIN_KEY, toolchain(), Network::Good);
    job.run(&["--skip", "deps"]).expect(9, &["toolchain: failed:"]);
}

#[test]
fn bad_usage_touches_nothing() {
    let job = Job::new("usage");
    job.run(&["--sha", "main"]).expect(2, &["\"main\" is not a full commit id"]);
    job.run(&["--fetch-depth=-1"]).expect(2, &["fetch-depth"]);
    job.run(&["--fetch-depth", "many"]).expect(2, &["fetch-depth"]);
    job.run(&["--deps-path", " \n"]).expect(2, &["no path for deps"]);
    job.run(&["--deps-path", "**/target"]).expect(2, &["**/target"]);
    let without = |name: &str, args: &[&str]| Ran::new(job.command(args).env_remove(name).output().expect("run ci-setup"));
    without("ACTIONS_RUNTIME_TOKEN", &[]).expect(2, &["$ACTIONS_RUNTIME_TOKEN is not set"]);
    without("GITHUB_WORKSPACE", &[]).expect(2, &["$GITHUB_WORKSPACE is not set"]);
    assert!(!job.workspace.exists());
    // Only the caches need the cache service.
    without("ACTIONS_RUNTIME_TOKEN", &["--skip", "toolchain", "--skip", "deps"]).expect(0, &["ready"]);
}

/// A job whose repository has three commits, a lightweight tag on the first and an annotated one on the second.
fn tagged(name: &str) -> (Job, String) {
    let job = Job::new(name);
    let repo = job.dir.join("server/owner/app");
    let git = |args: &[&str]| {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"];
        let out = Command::new("git").args(who).args(args).current_dir(&repo).output().expect("run git");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("UTF-8").trim().to_owned()
    };
    git(&["tag", "v1"]);
    job.commit("two", "2");
    git(&["tag", "--annotate", "--message=v2", "v2"]);
    let head = job.commit("three", "3");
    (job, head)
}

/// What git says in the job's workspace.
fn in_workspace(job: &Job, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(&job.workspace).output().expect("run git");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("UTF-8").trim().to_owned()
}

#[test]
fn a_fetch_depth_of_zero_gets_all_history_and_every_tag() {
    let skip = ["--skip", "toolchain", "--skip", "deps"];
    let (job, head) = tagged("depth0");
    job.run(&[&skip[..], &["--fetch-depth", "0", "--sha", &head]].concat()).expect(0, &["ready"]);
    assert_eq!(in_workspace(&job, &["rev-list", "--count", "HEAD"]), "3");
    assert_eq!(in_workspace(&job, &["rev-parse", "--is-shallow-repository"]), "false");
    assert_eq!(in_workspace(&job, &["tag", "--list"]), "v1\nv2");
    assert_eq!(in_workspace(&job, &["rev-parse", "HEAD"]), head);

    // The action's own input, a string.
    let (job, head) = tagged("depth0-action");
    job.action(None, &[("skip", "toolchain deps"), ("fetch-depth", "0"), ("sha", &head)]).expect(0, &["ready"]);
    assert_eq!(in_workspace(&job, &["rev-list", "--count", "HEAD"]), "3");
    assert_eq!(in_workspace(&job, &["tag", "--list"]), "v1\nv2");
}

#[test]
fn a_fetch_depth_of_one_is_shallow_without_tags() {
    let (job, head) = tagged("depth1");
    job.run(&["--skip", "toolchain", "--skip", "deps", "--fetch-depth", "1", "--sha", &head]).expect(0, &["ready"]);
    assert_eq!(in_workspace(&job, &["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(in_workspace(&job, &["rev-parse", "--is-shallow-repository"]), "true");
    assert_eq!(in_workspace(&job, &["tag", "--list"]), "");
}

#[test]
fn keeps_the_token_out_of_arguments_and_files() {
    // printf 'x-access-token:ghs_code-token' | base64
    let encoded = "eC1hY2Nlc3MtdG9rZW46Z2hzX2NvZGUtdG9rZW4=";
    let job = Job::new("token");
    job.run(&["--skip", "toolchain", "--skip", "deps"]).expect(0, &[]);
    let config = fs::read_to_string(job.workspace.join(".git/config")).expect("config");
    assert!(!config.contains(TOKEN) && !config.contains(encoded) && !config.contains("extraheader"), "{config}");

    job.program("git", "echo \"$*\" >>\"$HOME/args\"; env >\"$HOME/env\"");
    job.run(&["--skip", "toolchain", "--skip", "deps"]).expect(0, &[]);
    let read = |name| fs::read_to_string(job.home.join(name)).expect("git ran");
    assert!(read("args").contains("fetch") && !read("args").contains(TOKEN) && !read("args").contains(encoded));
    let env = read("env");
    assert!(env.contains(&format!("GIT_CONFIG_VALUE_0=AUTHORIZATION: basic {encoded}")), "{env}");
    assert!(!env.contains(CACHE_TOKEN) && !env.contains(TOKEN), "git gets only what it needs: {env}");
}

#[test]
fn leaves_lfs_files_as_pointers() {
    let job = Job::new("lfs");
    job.commit(".gitattributes", "*.bin filter=stand-in\n");
    let sha = job.commit("big.bin", "a pointer");
    // What `git lfs install` sets, but a filter that fails where the real one downloads, under a name
    // that this machine's own git configuration doesn't use.
    let config = "[filter \"stand-in\"]\n\trequired = true\n\tsmudge = test \\\"$GIT_LFS_SKIP_SMUDGE\\\" = 1 && cat\n";
    fs::write(job.home.join(".gitconfig"), config).expect("write");
    job.run(&["--skip", "toolchain", "--skip", "deps", "--sha", &sha]).expect(0, &["code: "]);
    assert_eq!(fs::read_to_string(job.workspace.join("big.bin")).expect("read"), "a pointer");
}

/// A sibling tool's release archive, as its release run makes it: a tar.gz with the binary alone, here a script
/// that says its name and version.
fn tool_archive(name: &str, version: &str) -> Vec<u8> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("tool-{name}-{version}-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join(name);
    fs::write(&file, format!("#!/bin/sh\necho {name} {version}\n")).expect("write");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = Command::new("tar").args(["-czf", "-", "-C"]).arg(&dir).arg(name).output().expect("run tar");
    assert!(out.status.success());
    fs::remove_dir_all(&dir).expect("remove");
    out.stdout
}

fn sha256(bytes: &[u8]) -> String {
    // ring shows a digest as `SHA256:59fc…`.
    format!("{:?}", digest(&SHA256, bytes)).replace("SHA256:", "")
}

/// Publishes the tools' releases on the job's server, and writes a `tools.json` that pins them with the sums given,
/// or with their own.
fn tools(job: &Job, pins: &[(&str, &str, Option<&str>)]) -> String {
    let target = TARGET.expect("a build for this machine");
    let mut listed = serde_json::Map::new();
    for &(name, version, sum) in pins {
        let archive = tool_archive(name, version);
        let sum = sum.map_or_else(|| sha256(&archive), str::to_owned);
        job.release(&format!("{name}/releases/download/v{version}/{name}-{target}-v{version}.tar.gz"), archive);
        listed.insert(name.to_owned(), json!({"version": version, "sha256": {target: sum}}));
    }
    let file = job.dir.join("tools.json");
    fs::write(&file, json!({"releases": job.releases(), "tools": listed}).to_string()).expect("write");
    file.to_str().expect("UTF-8").to_owned()
}

/// Runs a tool that the run put on the `PATH` of later steps, by its name, as a later step would.
fn later_step(job: &Job, name: &str) -> String {
    let added = job.path_additions();
    let out = Command::new("sh").args(["-c", name]).env("PATH", format!("{}:/usr/bin:/bin", added.trim())).output().expect("run sh");
    assert!(out.status.success(), "{name} is not on the PATH {added:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("UTF-8")
}

#[test]
fn gets_the_sibling_tools() {
    if TARGET.is_none() {
        return;
    }
    let job = Job::new("tools");
    let pins = tools(&job, &[("repo-rules", "0.3.0", None), ("lock-rules", "0.5.1", None), ("one-unit", "0.2.0", None)]);
    let skip = ["--skip", "toolchain", "--skip", "deps"];
    let ran = job.run(&[&skip[..], &["--tools-file", &pins, "--tool", "repo-rules", "--tool", "lock-rules"]].concat());
    ran.expect(0, &["code: ", "repo-rules: 0.3.0", "lock-rules: 0.5.1", "ready"]);
    assert!(!ran.said.contains("one-unit"), "only what was asked: {}", ran.said);
    assert_eq!(later_step(&job, "repo-rules"), "repo-rules 0.3.0\n");
    assert_eq!(later_step(&job, "lock-rules"), "lock-rules 0.5.1\n");
    let added = job.path_additions();
    assert!(added.lines().count() == 1 && Path::new(added.trim()).starts_with(job.dir.join("temp")), "{added:?}");
    let dir = Path::new(added.trim());
    let mut left: Vec<_> = fs::read_dir(dir).expect("list").flatten().map(|e| e.file_name().into_string().expect("UTF-8")).collect();
    left.sort();
    assert_eq!(left, ["lock-rules", "repo-rules"], "a staging directory is left");

    // Beside the caches, at the same time; and no tools, no line on the PATH.
    fs::remove_file(job.dir.join("path")).expect("remove");
    job.cache(TOOLCHAIN_KEY, toolchain(), Network::Good);
    job.run(&["--skip", "deps", "--tools-file", &pins, "--tool", "one-unit"]).expect(0, &["toolchain: hit", "one-unit: 0.2.0", "ready"]);
    assert_eq!(later_step(&job, "one-unit"), "one-unit 0.2.0\n");
    fs::remove_file(job.dir.join("path")).expect("remove");
    job.run(&["--skip", "deps", "--tools-file", &pins]).expect(0, &["ready"]);
    assert_eq!(job.path_additions(), "");
}

#[test]
fn the_action_gets_the_tools_its_input_names() {
    if TARGET.is_none() {
        return;
    }
    let job = Job::new("action-tools");
    tools(&job, &[("repo-rules", "0.3.0", None), ("lock-rules", "0.5.1", None), ("one-unit", "0.2.0", None)]);
    let skip = ("skip", "toolchain deps");

    // Spaces and lines both separate; only what was named, from the tools.json beside the action.
    for names in ["repo-rules lock-rules", "repo-rules\nlock-rules\n", "  repo-rules \r\n lock-rules  "] {
        let ran = job.action(None, &[skip, ("tools", names)]);
        ran.expect(0, &["repo-rules: 0.3.0", "lock-rules: 0.5.1", "ready"]);
        assert!(!ran.said.contains("one-unit"), "only what was asked: {}", ran.said);
        let added = job.path_additions();
        let dir = Path::new(added.lines().last().expect("a line"));
        assert!(dir.join("repo-rules").is_file() && dir.join("lock-rules").is_file() && !dir.join("one-unit").exists(), "{added:?}");
        fs::remove_file(job.dir.join("path")).expect("remove");
    }

    // Empty or blank: no tools, and the binary is run as before.
    for names in ["", " \n "] {
        let ran = job.action(None, &[skip, ("tools", names)]);
        ran.expect(0, &["ready"]);
        assert!(!ran.said.contains("repo-rules"), "{}", ran.said);
        assert!(!job.path_additions().contains("ci-setup-tools"), "{}", job.path_additions());
        fs::remove_file(job.dir.join("path")).expect("remove");
    }

    // The binary's own answers: a name tools.json doesn't pin is 2.
    job.action(None, &[skip, ("tools", "repo-rules nope")]).expect(2, &["nope", "::error title=ci-setup::exit code 2"]);
}

#[test]
fn a_tool_the_action_cant_get_fails_it_also_with_cache_failure_warn() {
    if TARGET.is_none() {
        return;
    }
    let job = Job::new("action-tools-fail");
    tools(&job, &[("repo-rules", "0.3.1", Some(&"0".repeat(64)))]);
    let inputs = [("skip", "toolchain deps"), ("cache-failure", "warn"), ("tools", "repo-rules")];
    job.action(None, &inputs).expect(11, &["repo-rules: failed: ", "::error title=ci-setup::exit code 11"]);
}

#[test]
fn a_tool_that_cant_be_had_fails_the_step_also_when_caches_only_warn() {
    let Some(target) = TARGET else { return };
    let job = Job::new("tools-fail");
    let other = "0".repeat(64);
    let pins = tools(&job, &[("repo-rules", "0.3.0", Some(&other)), ("lock-rules", "0.5.1", None)]);
    let warn = ["--skip", "toolchain", "--skip", "deps", "--cache-failure", "warn", "--tools-file", &pins];
    // The other tool and the code still arrive: a check that can't run doesn't look like one that passed.
    let ran = job.run(&[&warn[..], &["--tool", "repo-rules", "--tool", "lock-rules"]].concat());
    ran.expect(11, &["repo-rules: failed: ", &format!("not the pinned {other}"), "lock-rules: 0.5.1", "code: "]);
    assert!(job.workspace.join("Cargo.lock").is_file());
    assert_eq!(job.path_additions(), "", "a failed run adds nothing to the PATH");
    let dir = job.dir.join("temp/ci-setup-tools");
    assert!(!dir.join("repo-rules").exists(), "a tool whose sum is wrong is never under its name");

    // Not released: the server says so, every time.
    job.server.lock().expect("lock").files.retain(|path, _| !path.contains("lock-rules"));
    job.run(&[&warn[..], &["--tool", "lock-rules"]].concat()).expect(11, &["lock-rules: failed: ", "the server answered 404"]);

    // Not a tar.gz.
    let pins = tools(&job, &[("one-unit", "0.2.0", Some(&sha256(b"not gzip")))]);
    job.release(&format!("one-unit/releases/download/v0.2.0/one-unit-{target}-v0.2.0.tar.gz"), b"not gzip".to_vec());
    job.run(&["--skip", "toolchain", "--skip", "deps", "--tools-file", &pins, "--tool", "one-unit"]).expect(11, &["one-unit: failed: "]);
    assert!(!dir.join("one-unit").exists());

    // A failed tool comes after the parts that failed before it.
    job.run(&["--sha", &"0".repeat(40), "--skip", "deps", "--tools-file", &pins, "--tool", "one-unit"]).expect(3, &["one-unit: failed: "]);
}

#[test]
fn a_tool_it_has_no_pin_for_is_bad_usage() {
    let Some(target) = TARGET else { return };
    let job = Job::new("tools-usage");
    let pins = tools(&job, &[("repo-rules", "0.3.0", None)]);
    let run = |args: &[&str]| job.run(&[&["--skip", "toolchain", "--skip", "deps"][..], args].concat());
    run(&["--tools-file", &pins, "--tool", "release-plan"]).expect(2, &["release-plan", "tools.json"]);
    run(&["--tool", "repo-rules"]).expect(2, &["--tools-file"]);
    run(&["--tools-file", "/nonexistent/tools.json", "--tool", "repo-rules"]).expect(2, &["/nonexistent/tools.json"]);
    run(&["--tools-file", &pins, "--tool", "../repo-rules"]).expect(2, &["../repo-rules"]);
    let elsewhere =
        json!({"releases": job.releases(), "tools": {"repo-rules": {"version": "0.3.0", "sha256": {"sparc-sun-solaris": "0".repeat(64)}}}});
    fs::write(&pins, elsewhere.to_string()).expect("write");
    run(&["--tools-file", &pins, "--tool", "repo-rules"]).expect(2, &[&format!("no SHA-256 for {target}")]);
    fs::write(&pins, "{").expect("write");
    run(&["--tools-file", &pins, "--tool", "repo-rules"]).expect(2, &["tools.json"]);
    assert!(!job.workspace.exists() && !job.dir.join("temp").exists(), "bad usage touches nothing");
}

/// A machine the tools have no build for is bad usage, not a failure of a tool.
#[test]
fn a_machine_without_a_build_is_bad_usage() {
    if TARGET.is_some() {
        return;
    }
    let job = Job::new("tools-no-build");
    let file = job.dir.join("tools.json");
    fs::write(&file, json!({"releases": job.releases(), "tools": {}}).to_string()).expect("write");
    let args = ["--skip", "toolchain", "--skip", "deps", "--tools-file", file.to_str().expect("UTF-8"), "--tool", "repo-rules"];
    job.run(&args).expect(2, &["no build for this machine"]);
}

#[test]
fn releases_come_over_https_only() {
    let Some(target) = TARGET else { return };
    let job = Job::new("tools-https");
    let pins = tools(&job, &[("repo-rules", "0.3.0", None)]);
    let text = |releases: &str| {
        json!({"releases": releases, "tools": {"repo-rules": {"version": "0.3.0", "sha256": {target: "0".repeat(64)}}}}).to_string()
    };
    let run = || job.run(&["--skip", "toolchain", "--skip", "deps", "--tools-file", &pins, "--tool", "repo-rules"]);
    // Not even the host of a server we know: a name on the network is not this machine.
    for releases in ["http://example.invalid/releases", "http://localhost.example.invalid", "ftp://example.invalid", "file:///releases"] {
        fs::write(&pins, text(releases)).expect("write");
        run().expect(2, &["tools.json", "`releases`"]);
    }
    assert!(!job.workspace.exists() && !job.dir.join("temp").exists(), "bad usage touches nothing");
}

#[test]
fn a_disk_error_while_installing_a_tool_is_a_tool_error() {
    let job = Job::new("tools-disk");
    let pins = tools(&job, &[("repo-rules", "0.3.0", None)]);
    let temp = job.dir.join("temp");
    fs::create_dir_all(&temp).expect("mkdir");
    // A file where the tools' directory goes.
    fs::write(temp.join("ci-setup-tools"), "in the way").expect("write");
    let args = ["--skip", "toolchain", "--skip", "deps", "--tools-file", &pins, "--tool", "repo-rules"];
    job.run(&args).expect(11, &["repo-rules: failed: ", "ci-setup-tools"]);
    assert_eq!(job.path_additions(), "", "a failed run adds nothing to the PATH");
}

#[test]
fn the_action_runs_the_pinned_binary() {
    let job = Job::new("action");
    job.cache(TOOLCHAIN_KEY, toolchain(), Network::Good);
    let inputs = [("fetch-depth", "1"), ("skip", "deps"), ("toolchain-path", "~/.rustup/toolchains/1.*\n"), ("sha", "")];
    job.action(None, &inputs).expect(0, &["toolchain: hit", "ready"]);
    assert!(job.toolchain().join("1.99.1-x/bin/rustc").is_file() && job.workspace.join("Cargo.lock").is_file());

    // What action.yml asks for, unless the job wants the binary's own answer.
    job.server.lock().expect("lock").service_down = true;
    let (warn, fail) = (("cache-failure", "warn"), ("cache-failure", "fail"));
    job.action(None, &[warn]).expect(0, &["::warning title=ci-setup::no deps cache", "ready"]);
    job.action(None, &[fail]).expect(5, &["::error title=ci-setup::exit code 5"]);

    // The binary's own exit code, and an annotation.
    job.action(None, &[("sha", "main")]).expect(2, &["is not a full commit id", "::error title=ci-setup::exit code 2"]);
}

#[test]
fn the_action_puts_the_binary_on_the_path_of_later_steps() {
    let job = Job::new("path");
    job.action(None, &[("skip", "toolchain deps")]).expect(0, &["ready"]);
    let added = job.path_additions();
    let dir = Path::new(added.strip_suffix('\n').expect("one line"));
    assert!(dir.starts_with(job.dir.join("temp")) && dir.join("ci-setup").is_file() && !added.trim().contains('\n'), "{added:?}");
}

#[test]
fn the_action_runs_nothing_else() {
    let job = Job::new("pin");
    job.action(Some(&"0".repeat(64)), &[]).expect(1, &["::error title=ci-setup::", "not the pinned 0000"]);
    job.action(Some(""), &[]).expect(1, &["binary.json pins no release for"]);
    assert!(!job.workspace.exists());
}

#[test]
fn the_action_says_when_it_is_older_than_its_release() {
    let job = Job::new("before");
    let skip = [("skip", "toolchain deps")];
    let says = "::warning title=ci-setup::this commit is 9.9.9, but runs the released 9.9.8 that binary.json pins: pin the commit of a release's tag v<version> to run that release's own binary";
    job.action_of("9.9.9", "9.9.8", None, &skip).expect(0, &[says, "ready"]);
    let same = job.action(None, &skip);
    same.expect(0, &["ready"]);
    assert!(!same.said.contains("::warning"), "{}", same.said);
}

#[test]
fn asks_for_what_actions_cache_saved() {
    let job = Job::new("asks");
    job.run(&["--skip", "deps"]).expect(0, &[]);
    let asked = job.server.lock().expect("lock").asked.clone();
    assert_eq!(
        asked,
        [serde_json::json!({
            "key": TOOLCHAIN_KEY,
            "restore_keys": [],
            "version": "cbf632414662b166cf570a48f20a2f6a8a3aa56bc47a259c1d079fdd9574ea6a",
        })]
    );
}

/// A scratch directory under `CARGO_TARGET_TMPDIR` that removes itself on drop, on a panic too.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// `name-<pid>` under `CARGO_TARGET_TMPDIR`, cleared first if an earlier run left it.
fn scratch(name: &str) -> Scratch {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).expect("mkdir");
    Scratch(dir)
}

mod prune {
    use super::*;
    use std::io::Write as _;
    use std::process::Stdio;

    const A: &str = "0123456789abcdef";
    const B: &str = "fedcba9876543210";
    const OLD: &str = "1111111111111111";

    /// A `target/debug` with a crate built for hash `A`, one for `B`, and one for `OLD`, which no build uses any more.
    fn target(name: &str) -> (Scratch, std::path::PathBuf) {
        let dir = scratch(&format!("prune-{name}"));
        let profile = dir.0.join("target/debug");
        for hash in [A, B, OLD] {
            for path in [
                format!("deps/libfoo-{hash}.rlib"),
                format!("deps/libfoo-{hash}.d"),
                format!("build/foo-{hash}/output"),
                format!(".fingerprint/foo-{hash}/lib-foo"),
            ] {
                fs::create_dir_all(profile.join(&path).parent().expect("parent")).expect("mkdir");
                fs::write(profile.join(path), "built").expect("write");
            }
        }
        (dir, profile)
    }

    /// What `cargo build --message-format=json` prints for units with this hash.
    fn messages(file: &Path, hash: &str) {
        let artifact = format!(
            r#"{{"reason":"compiler-artifact","filenames":["/x/target/debug/deps/libfoo-{hash}.rlib"],"executable":null,"fresh":true}}"#
        );
        let script = format!(r#"{{"reason":"build-script-executed","out_dir":"/x/target/debug/build/foo-{hash}/out"}}"#);
        fs::write(file, format!("{artifact}\nnot json: a warning\n{script}\n{{\"reason\":\"build-finished\",\"success\":true}}\n"))
            .expect("write");
    }

    fn prune(dir: &Path, profile: &Path, args: &[&Path]) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        command.arg("prune").arg("--profile-dir").arg(profile).args(args).current_dir(dir);
        command.stdin(Stdio::null()).output().expect("run ci-setup")
    }

    #[test]
    fn a_tool_is_not_a_step_of_prune() {
        let (_dir, profile) = target("tool");
        let root = profile.parent().and_then(Path::parent).expect("root").to_owned();
        let before = left(&profile);
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        command.args(["--tools-file", "tools.json", "--tool", "repo-rules", "prune", "--profile-dir"]).arg(&profile);
        let out = command.current_dir(&root).stdin(Stdio::null()).output().expect("run ci-setup");
        assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("--tool") && said.contains("prune"), "{said}");
        assert_eq!(left(&profile), before, "nothing was deleted");
    }

    fn left(profile: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for dir in ["deps", "build", ".fingerprint"] {
            for entry in fs::read_dir(profile.join(dir)).expect("read") {
                names.push(format!("{dir}/{}", entry.expect("entry").file_name().to_string_lossy()));
            }
        }
        names.sort();
        names
    }

    #[test]
    fn keeps_what_any_command_uses_and_deletes_the_rest() {
        let (_dir, profile) = target("union");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let (tests, clippy) = (root.join("tests.json"), root.join("clippy.json"));
        messages(&tests, A);
        messages(&clippy, B);
        let out = prune(root, &profile, &[&tests, &clippy]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("deleted 4 entries"));
        let mut want = Vec::new();
        for hash in [A, B] {
            want.extend([
                format!("build/foo-{hash}"),
                format!("deps/libfoo-{hash}.d"),
                format!("deps/libfoo-{hash}.rlib"),
                format!(".fingerprint/foo-{hash}"),
            ]);
        }
        want.sort();
        assert_eq!(left(&profile), want);
    }

    #[test]
    fn reads_stdin_without_files() {
        let (_dir, profile) = target("stdin");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let file = root.join("m.json");
        messages(&file, A);
        let mut child = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        child.arg("prune").arg("--profile-dir").arg(&profile).stdin(Stdio::piped()).stderr(Stdio::null());
        let mut child = child.spawn().expect("spawn");
        child.stdin.take().expect("stdin").write_all(&fs::read(file).expect("read")).expect("write");
        assert_eq!(child.wait().expect("wait").code(), Some(0));
        assert_eq!(left(&profile).len(), 4);
    }

    #[test]
    fn names_it_does_not_know_stay() {
        let (_dir, profile) = target("unknown");
        let root = profile.parent().and_then(Path::parent).expect("root");
        for path in [
            "deps/libfoo-0123456789ABCDEF.rlib",
            "deps/libfoo-12345.rlib",
            "deps/other",
            "build/.lock",
            ".fingerprint/foo",
            ".fingerprint/foo-01234567.json",
        ] {
            fs::write(profile.join(path), "?").expect("write");
        }
        let file = root.join("m.json");
        messages(&file, A);
        assert_eq!(prune(root, &profile, &[&file]).status.code(), Some(0));
        let names = left(&profile);
        for kept in [
            "deps/libfoo-0123456789ABCDEF.rlib",
            "deps/libfoo-12345.rlib",
            "deps/other",
            "build/.lock",
            ".fingerprint/foo",
            ".fingerprint/foo-01234567.json",
        ] {
            assert!(names.contains(&kept.to_owned()), "{kept} was deleted");
        }
    }

    /// Deletes nothing, and says 10.
    #[test]
    fn messages_it_cannot_use_delete_nothing() {
        let (_dir, profile) = target("nothing");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let before = left(&profile);
        let (good, empty, other) = (root.join("good.json"), root.join("empty.json"), root.join("other.json"));
        messages(&good, A);
        fs::write(&empty, "Compiling foo\nerror: could not compile\n").expect("write");
        messages(&other, "2222222222222222");
        let missing = root.join("missing.json");
        for files in [vec![&empty], vec![&missing], vec![&good, &empty], vec![&good, &missing], vec![&other]] {
            let files: Vec<&Path> = files.into_iter().map(AsRef::as_ref).collect();
            let out = prune(root, &profile, &files);
            assert_eq!(out.status.code(), Some(10), "{files:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(String::from_utf8_lossy(&out.stderr).contains("nothing was deleted"));
            assert_eq!(left(&profile), before, "{files:?}");
        }
        let out = Command::new(env!("CARGO_BIN_EXE_ci-setup"))
            .arg("prune")
            .arg("--profile-dir")
            .arg(&profile)
            .stdin(Stdio::null())
            .output()
            .expect("run");
        assert_eq!(out.status.code(), Some(10));
        assert_eq!(left(&profile), before);
    }

    /// A file of two commands, the first failed: the last one's success doesn't make it an answer.
    #[test]
    fn a_failed_command_before_a_good_one_deletes_nothing() {
        let (_dir, profile) = target("two");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let before = left(&profile);
        let good = root.join("good.json");
        messages(&good, A);
        let text = fs::read_to_string(&good).expect("read");
        let both = root.join("both.json");
        fs::write(&both, format!("{}{text}", text.replace("\"success\":true", "\"success\":false"))).expect("write");
        let out = prune(root, &profile, &[&both]);
        assert_eq!(out.status.code(), Some(10), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("a build failed: nothing was deleted"));
        assert_eq!(left(&profile), before);
    }

    /// A failed command, or one cut short, doesn't name every unit: it deletes nothing, and says 10.
    #[test]
    fn a_failed_or_cut_short_command_deletes_nothing() {
        let (_dir, profile) = target("unfinished");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let before = left(&profile);
        let good = root.join("good.json");
        messages(&good, A);
        let text = fs::read_to_string(&good).expect("read");
        let (failed, cut) = (root.join("failed.json"), root.join("cut.json"));
        fs::write(&failed, text.replace("\"success\":true", "\"success\":false")).expect("write");
        fs::write(&cut, text.lines().filter(|l| !l.contains("build-finished")).collect::<Vec<_>>().join("\n")).expect("write");
        for files in [[&failed], [&cut]] {
            let out = prune(root, &profile, &[&good, files[0]]);
            assert_eq!(out.status.code(), Some(10), "{}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(left(&profile), before);
        }
    }

    /// A symlinked `deps` or profile directory is not followed out of `target`.
    #[test]
    fn a_symlinked_directory_is_not_followed() {
        let (_dir, profile) = target("symlink");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let file = root.join("m.json");
        messages(&file, A);
        let outside = root.join("outside");
        fs::create_dir_all(&outside).expect("mkdir");
        fs::write(outside.join(format!("libfoo-{B}.rlib")), "x").expect("write");
        fs::remove_dir_all(profile.join("deps")).expect("remove");
        std::os::unix::fs::symlink(&outside, profile.join("deps")).expect("symlink");
        assert_eq!(prune(root, &profile, &[&file]).status.code(), Some(0));
        assert!(outside.join(format!("libfoo-{B}.rlib")).exists());
        let link = root.join("link");
        std::os::unix::fs::symlink(&profile, &link).expect("symlink");
        assert_eq!(prune(root, &link, &[&file]).status.code(), Some(2));
    }

    #[test]
    fn a_directory_that_is_no_profile_is_bad_usage() {
        let (_dir, profile) = target("usage");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let file = root.join("m.json");
        messages(&file, A);
        let out = prune(root, &root.join("nowhere"), &[&file]);
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(left(&profile).len(), 12);
    }

    /// A `target/debug` of cargo 1.100: no `deps` and no `.fingerprint`, a unit is `build/<package>/<hash>/`.
    fn split_target(name: &str) -> (Scratch, std::path::PathBuf) {
        let dir = scratch(&format!("prune-{name}"));
        let profile = dir.0.join("target/debug");
        for hash in [A, B, OLD] {
            for path in [format!("build/foo/{hash}/out/libfoo-{hash}.rlib"), format!("build/foo/{hash}/fingerprint/lib-foo")] {
                fs::create_dir_all(profile.join(&path).parent().expect("parent")).expect("mkdir");
                fs::write(profile.join(path), "built").expect("write");
            }
        }
        fs::create_dir_all(profile.join("incremental/foo-1abc")).expect("mkdir");
        (dir, profile)
    }

    fn split_messages(file: &Path, hash: &str) {
        let artifact = format!(
            r#"{{"reason":"compiler-artifact","filenames":["/x/target/debug/build/foo/{hash}/out/libfoo-{hash}.rlib"],"executable":null,"fresh":true}}"#
        );
        fs::write(file, format!("{artifact}\n{{\"reason\":\"build-finished\",\"success\":true}}\n")).expect("write");
    }

    #[test]
    fn the_layout_of_cargo_1_100_is_pruned() {
        let (_dir, profile) = split_target("split");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let (tests, clippy) = (root.join("tests.json"), root.join("clippy.json"));
        split_messages(&tests, A);
        split_messages(&clippy, B);
        let out = prune(root, &profile, &[&tests, &clippy]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("deleted 1 entries"), "{}", String::from_utf8_lossy(&out.stderr));
        let mut units: Vec<_> = fs::read_dir(profile.join("build/foo")).expect("read").map(|e| e.expect("entry").file_name()).collect();
        units.sort();
        assert_eq!(units, [A, B]);
        assert!(profile.join("incremental/foo-1abc").exists());
    }

    #[test]
    fn the_layout_of_cargo_1_100_with_no_hash_the_messages_name_is_exit_10() {
        let (_dir, profile) = split_target("split-nothing");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let file = root.join("m.json");
        split_messages(&file, "3333333333333333");
        let out = prune(root, &profile, &[&file]);
        assert_eq!(out.status.code(), Some(10), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(profile.join(format!("build/foo/{OLD}")).exists());
    }

    /// Cargo's own layout, whichever toolchains this machine has: the pinned one, and 1.99.1's if rustup has it. A
    /// toolchain that isn't installed is left out.
    #[test]
    fn what_real_cargo_builds_is_pruned_and_the_next_build_compiles_nothing() {
        let installed =
            Command::new("rustup").args(["toolchain", "list"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        let installed = installed.unwrap_or_default();
        let mut tried = 0;
        for version in ["1.99.1", "1.100.1"] {
            if !installed.lines().any(|line| line.starts_with(version)) {
                continue;
            }
            tried += 1;
            real_cargo(version);
        }
        // The pinned toolchain is always there under rustup: nothing tried would be a test that proved nothing.
        assert!(tried > 0, "none of 1.99.1 and 1.100.1 is installed under rustup: {installed}");
    }

    fn real_cargo(version: &str) {
        let dir = scratch(&format!("prune-real-{version}"));
        let root = dir.0.clone();
        let project = root.join("p");
        for (path, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"lab\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n[dependencies]\ndep = { path = \"dep\" }\n[workspace]\n",
            ),
            ("build.rs", "fn main() {}\n"),
            ("src/lib.rs", "pub fn f() -> u8 { dep::d() }\n"),
            ("src/main.rs", "fn main() { lab::f(); }\n"),
            ("examples/ex.rs", "fn main() {}\n"),
            ("tests/t.rs", "#[test]\nfn t() {}\n"),
            ("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n"),
            ("dep/build.rs", "fn main() {}\n"),
            ("dep/src/lib.rs", "pub fn d() -> u8 { 1 }\n"),
        ] {
            fs::create_dir_all(project.join(path).parent().expect("parent")).expect("mkdir");
            fs::write(project.join(path), text).expect("write");
        }
        let cargo = |args: &[&str]| {
            let mut command = Command::new("rustup");
            command.args(["run", version, "cargo"]).args(args).current_dir(&project);
            command
                .env("CARGO_HOME", root.join("cargo-home"))
                .env("CARGO_TARGET_DIR", project.join("target"))
                .env("CARGO_INCREMENTAL", "0")
                .env_remove("RUSTC_WRAPPER");
            command.env_remove("RUSTUP_TOOLCHAIN").env_remove("CARGO_BUILD_TARGET").env_remove("RUSTFLAGS");
            command.args(["--offline"]).output().expect("run cargo")
        };
        let ok = |args: &[&str]| {
            let out = cargo(args);
            assert!(out.status.success(), "{version} cargo {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            out
        };
        // Two feature sets, so that there is something old; the job then uses `extra`.
        ok(&["test", "--no-run"]);
        ok(&["test", "--no-run", "--features", "extra"]);
        let messages = ok(&["test", "--no-run", "--features", "extra", "--message-format=json"]).stdout;
        let file = root.join("messages.json");
        fs::write(&file, messages).expect("write");
        let profile = project.join("target/debug");
        let out = prune(&root, &profile, &[&file]);
        assert_eq!(out.status.code(), Some(0), "{version}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stderr).contains("deleted"), "{version}: {}", String::from_utf8_lossy(&out.stderr));
        let again = ok(&["test", "--no-run", "--features", "extra"]);
        let log = String::from_utf8_lossy(&again.stderr);
        assert!(!log.contains("Compiling"), "{version}: the next build compiled: {log}");
        // What was pruned is what the next build did not need: the built test still runs.
        ok(&["test", "--features", "extra"]);
    }

    #[test]
    fn a_disk_that_refuses_is_its_own_error() {
        let (_dir, profile) = target("disk");
        let root = profile.parent().and_then(Path::parent).expect("root");
        let file = root.join("m.json");
        messages(&file, A);
        let deps = profile.join("deps");
        fs::set_permissions(&deps, fs::Permissions::from_mode(0o555)).expect("chmod");
        // root writes anywhere, and then nothing refuses.
        let refuses = fs::write(deps.join("probe"), "").is_err();
        let out = prune(root, &profile, &[&file]);
        fs::set_permissions(&deps, fs::Permissions::from_mode(0o755)).expect("chmod");
        if refuses {
            assert_eq!(out.status.code(), Some(9), "{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    /// 2020-01-01 for everything, 2021-01-01 for the stamp, as in `target-cap.test.sh`.
    const CAP_OLD: u64 = 1_577_836_800;
    const CAP_AT: u64 = 1_609_459_200;

    fn cap_time(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn cap_set_time(path: &Path, time: SystemTime) {
        let file = fs::File::open(path).expect("open");
        file.set_times(std::fs::FileTimes::new().set_modified(time)).expect("set times");
    }

    fn cap_collect(dir: &Path, out: &mut Vec<PathBuf>) {
        out.push(dir.to_owned());
        if fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            for entry in fs::read_dir(dir).expect("read") {
                cap_collect(&entry.expect("entry").path(), out);
            }
        }
    }

    /// The fake target of `target-cap.test.sh`: one crate's incremental dir untouched, one touched; a
    /// cross triple not built, one built; a doc dir. Returns its root and the target dir in it.
    fn cap_tree(name: &str) -> (Scratch, PathBuf, PathBuf) {
        let dir = scratch(&format!("prune-cap-{name}"));
        let root = dir.0.clone();
        let target = root.join("target");
        let blob = |path: &Path, kib: usize| {
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, vec![0_u8; kib * 1024]).expect("write");
        };
        blob(&target.join("CACHEDIR.TAG"), 0);
        fs::write(target.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n").expect("write");
        blob(&target.join("debug/incremental/old_crate-1/blob"), 3072);
        blob(&target.join("debug/incremental/new_crate-2/blob"), 1024);
        blob(&target.join(format!("debug/build/new_crate/{A}/out/libnew_crate.rlib")), 512);
        fs::create_dir_all(target.join(format!("debug/build/new_crate/{A}/fingerprint"))).expect("mkdir");
        blob(&target.join(format!("wasm32-unknown-unknown/debug/build/x/{A}/out/libx.rlib")), 2048);
        fs::create_dir_all(target.join(format!("wasm32-unknown-unknown/debug/build/x/{A}/fingerprint"))).expect("mkdir");
        blob(&target.join(format!("aarch64-apple-darwin/ci/build/y/{A}/out/liby.rlib")), 512);
        fs::create_dir_all(target.join(format!("aarch64-apple-darwin/ci/build/y/{A}/fingerprint"))).expect("mkdir");
        blob(&target.join("doc/index.html"), 4);
        let mut all = Vec::new();
        cap_collect(&target, &mut all);
        for path in &all {
            cap_set_time(path, cap_time(CAP_OLD));
        }
        let stamp = target.join(".target-cap-stamp");
        fs::write(&stamp, []).expect("write");
        cap_set_time(&stamp, cap_time(CAP_AT));
        cap_set_time(&target.join("debug/incremental/new_crate-2"), SystemTime::now());
        cap_set_time(&target.join(format!("aarch64-apple-darwin/ci/build/y/{A}/out/liby.rlib")), SystemTime::now());
        (dir, root, target)
    }

    fn cap_run(root: &Path, target: &Path, args: &[&str]) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        command.arg("prune").arg("--target-dir").arg(target).args(args).current_dir(root);
        command.stdin(Stdio::null()).output().expect("run ci-setup")
    }

    fn cap_said(out: &std::process::Output) -> String {
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    #[test]
    fn cap_under_the_cap_removes_nothing() {
        let (_dir, root, target) = cap_tree("under");
        let out = cap_run(&root, &target, &["--cap", "64M"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("under the cap"), "{}", cap_said(&out));
        assert!(target.join("debug/incremental/old_crate-1").exists() && target.join("wasm32-unknown-unknown").exists());
    }

    /// The done criterion: over by less than the untouched incremental state, only that goes.
    #[test]
    fn cap_removes_only_the_untouched_incremental_crate() {
        let (_dir, root, target) = cap_tree("untouched-inc");
        let out = cap_run(&root, &target, &["--cap", "5M"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("removed 1 incremental dirs"), "{}", cap_said(&out));
        assert!(!cap_said(&out).contains("emptying"), "{}", cap_said(&out));
        assert!(!target.join("debug/incremental/old_crate-1").exists(), "the untouched crate's dir goes");
        assert!(target.join("debug/incremental/new_crate-2").exists(), "the touched crate's dir stays");
        assert!(target.join("wasm32-unknown-unknown").exists(), "no triple goes");
        assert!(target.join(format!("debug/build/new_crate/{A}/out/libnew_crate.rlib")).exists(), "nothing else goes");
        assert!(target.join("doc/index.html").exists(), "nothing else goes");
    }

    #[test]
    fn cap_then_removes_all_incremental() {
        let (_dir, root, target) = cap_tree("all-inc");
        let out = cap_run(&root, &target, &["--cap", "3584K"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("removed 1 incremental/ dirs, this job's too"), "{}", cap_said(&out));
        assert!(!cap_said(&out).contains("emptying"), "{}", cap_said(&out));
        assert!(!target.join("debug/incremental").exists(), "all of incremental/ goes");
        assert!(target.join("wasm32-unknown-unknown").exists() && target.join("aarch64-apple-darwin").exists());
        assert!(target.join(format!("debug/build/new_crate/{A}/out/libnew_crate.rlib")).exists());
        assert!(target.join("doc/index.html").exists());
    }

    #[test]
    fn cap_then_removes_the_triple_this_job_did_not_build() {
        let (_dir, root, target) = cap_tree("triples");
        let out = cap_run(&root, &target, &["--cap", "2M"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(!cap_said(&out).contains("emptying"), "{}", cap_said(&out));
        assert!(!target.join("wasm32-unknown-unknown").exists(), "the unbuilt triple goes");
        assert!(target.join("aarch64-apple-darwin").exists(), "the built triple stays");
        assert!(target.join("debug/build").exists() && target.join("doc").exists());
    }

    #[test]
    fn cap_emptying_keeps_only_the_tag() {
        let (_dir, root, target) = cap_tree("wipe");
        let out = cap_run(&root, &target, &["--cap", "512K"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("emptying"), "{}", cap_said(&out));
        let mut left: Vec<_> =
            fs::read_dir(&target).expect("read").map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["CACHEDIR.TAG"]);
    }

    #[test]
    fn cap_without_a_stamp_says_so_and_skips_what_needs_one() {
        let (_dir, root, target) = cap_tree("no-stamp");
        fs::remove_file(target.join(".target-cap-stamp")).expect("remove the stamp");
        let out = cap_run(&root, &target, &["--cap", "5M"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("no stamp"), "{}", cap_said(&out));
        assert!(!target.join("debug/incremental").exists(), "all of incremental/ goes");
        assert!(target.join("wasm32-unknown-unknown").exists(), "no triple is told apart, so none goes");

        let (_dir, root, target) = cap_tree("no-stamp-wipe");
        fs::remove_file(target.join(".target-cap-stamp")).expect("remove the stamp");
        let out = cap_run(&root, &target, &["--cap", "512K"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        let left: Vec<_> =
            fs::read_dir(&target).expect("read").map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["CACHEDIR.TAG"], "still over after incremental/, so it empties");
    }

    #[test]
    fn cap_stale_triples_prints_only_the_untouched_triple() {
        let (_dir, root, target) = cap_tree("stale");
        let out = cap_run(&root, &target, &["--stale-triples"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        let wasm = target.join("wasm32-unknown-unknown");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), wasm.display().to_string());
        fs::remove_file(target.join(".target-cap-stamp")).expect("remove the stamp");
        let out = cap_run(&root, &target, &["--stale-triples"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty(), "no stamp, no stale triples");
    }

    #[test]
    fn cap_without_a_tag_removes_nothing() {
        let (_dir, root, target) = cap_tree("untagged");
        fs::remove_file(target.join("CACHEDIR.TAG")).expect("remove the tag");
        let out = cap_run(&root, &target, &["--cap", "1K"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("not touching"), "{}", cap_said(&out));
        assert!(target.join("debug/incremental/old_crate-1").exists(), "a dir cargo didn't make is left alone");
    }

    #[test]
    fn cap_never_removes_through_a_symlinked_target() {
        let (_dir, root, target) = cap_tree("symlink");
        let real = root.join("real");
        fs::rename(&target, &real).expect("rename");
        symlink(&real, &target).expect("symlink");
        let out = cap_run(&root, &target, &["--cap", "1K"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("not touching"), "{}", cap_said(&out));
        assert!(real.join("debug/incremental/old_crate-1").exists(), "nothing goes through the link");
    }

    #[test]
    fn cap_missing_target_is_left_alone() {
        let dir = scratch("prune-cap-missing");
        let root = dir.0.clone();
        let target = root.join("nowhere");
        let out = cap_run(&root, &target, &["--cap", "1K"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("not touching"), "{}", cap_said(&out));
        assert!(!target.exists(), "nothing was made");
        let out = cap_run(&root, &target, &["--stale-triples"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(out.stdout.is_empty(), "nothing is stale in a missing dir");
    }

    #[test]
    fn cap_stamp_creates_the_dir_and_the_stamp() {
        let dir = scratch("prune-cap-stamp");
        let root = dir.0.clone();
        let target = root.join("made/by/stamp");
        let out = cap_run(&root, &target, &["--stamp"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(target.join(".target-cap-stamp").is_file(), "the stamp is made with its dir");
        // A symlinked target is said so and stamped nowhere.
        let link = root.join("link");
        symlink(&target, &link).expect("symlink");
        let before = fs::symlink_metadata(target.join(".target-cap-stamp")).expect("metadata").modified().expect("mtime");
        let out = cap_run(&root, &link, &["--stamp"]);
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("a symlink"), "{}", cap_said(&out));
        let after = fs::symlink_metadata(target.join(".target-cap-stamp")).expect("metadata").modified().expect("mtime");
        assert_eq!(before, after, "the stamp through the link was not touched");
    }

    #[test]
    fn cap_bad_sizes_are_usage_errors_and_remove_nothing() {
        for (n, bad) in ["", "10T", "-5", "1.5G", "99999999999"].iter().enumerate() {
            let (_dir, root, target) = cap_tree(&format!("bad{n}"));
            let out = cap_run(&root, &target, &["--cap", bad]);
            assert_eq!(out.status.code(), Some(2), "{bad:?}: {}", cap_said(&out));
            assert!(target.join("debug/incremental/old_crate-1").exists(), "{bad:?} removed something");
            assert!(target.join("wasm32-unknown-unknown").exists(), "{bad:?} removed something");
        }
    }

    #[test]
    fn cap_modes_refuse_each_other_and_messages() {
        let (_dir, root, target) = cap_tree("modes");
        let file = root.join("m.json");
        fs::write(&file, "{}\n").expect("write");
        for (args, want) in [
            (vec!["--cap", "5M", "--stamp"], 2),
            (vec!["--stamp", "--stale-triples"], 2),
            (vec!["--cap", "5M", "--profile-dir", "target/release"], 2),
            (vec!["--stamp"], 0),
        ] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
            let out = command
                .arg("prune")
                .arg("--target-dir")
                .arg(&target)
                .args(&args)
                .current_dir(&root)
                .stdin(Stdio::null())
                .output()
                .expect("run ci-setup");
            assert_eq!(out.status.code(), Some(want), "{args:?}: {}", cap_said(&out));
        }
        // Messages with a cap mode, and a bare --target-dir, are usage errors too.
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        let out = command
            .arg("prune")
            .arg("--target-dir")
            .arg(&target)
            .args(["--cap", "5M"])
            .arg(&file)
            .current_dir(&root)
            .stdin(Stdio::null())
            .output()
            .expect("run ci-setup");
        assert_eq!(out.status.code(), Some(2), "messages with --cap: {}", cap_said(&out));
        let out = cap_run(&root, &target, &[]);
        assert_eq!(out.status.code(), Some(2), "--target-dir alone: {}", cap_said(&out));
        let out = cap_run(&root, &target, &["--cap"]);
        assert_eq!(out.status.code(), Some(2), "--cap with no size: {}", cap_said(&out));
        assert!(target.join("debug/incremental/old_crate-1").exists(), "a refused call removed something");
    }

    #[test]
    fn cap_defaults_to_cargo_target_dir() {
        let (_dir, root, target) = cap_tree("default");
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        let out = command
            .arg("prune")
            .args(["--cap", "64M"])
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", &target)
            .stdin(Stdio::null())
            .output()
            .expect("run ci-setup");
        assert_eq!(out.status.code(), Some(0), "{}", cap_said(&out));
        assert!(cap_said(&out).contains("under the cap"), "{}", cap_said(&out));
        assert!(target.join("debug/incremental/old_crate-1").exists());
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    fn cache_row(id: u64, key: &str, size: u64, reference: &str, accessed: &str) -> CacheRow {
        CacheRow { id, key: key.to_owned(), size, ref_: reference.to_owned(), accessed: accessed.to_owned() }
    }

    /// cache-budget.test.sh's list (ids 11-16).
    fn budget_rows() -> Vec<CacheRow> {
        vec![
            cache_row(11, "v0-rust-test-Linux-x64-0a1b2c3d-1e2f3a4b", 2 * GIB, "refs/heads/main", "2026-12-01T00:00:00Z"),
            cache_row(12, "v0-rust-test-Linux-x64-0a1b2c3d-9e8f7a6b", 2 * GIB, "refs/heads/main", "2026-12-10T00:00:00Z"),
            cache_row(13, "v0-rust-lint-Linux-x64-0a1b2c3d-9e8f7a6b", GIB, "refs/heads/main", "2026-12-10T00:00:00Z"),
            cache_row(14, "v0-rust-test-Linux-x64-0a1b2c3d-9e8f7a6b", GIB, "refs/pull/7/merge", "2026-12-11T00:00:00Z"),
            cache_row(15, "fuzz-corpus-codec-12345678901", 1000, "refs/heads/main", "2026-12-11T00:00:00Z"),
            cache_row(16, "v0-rust-lint-Linux-x64-ffffffff-9e8f7a6b", 1000, "refs/heads/main", "2026-12-01T00:00:00Z"),
        ]
    }

    /// cache-prune.test.sh's entries (ids 1-4), served two a page, so two pages of them.
    fn workspace_rows() -> Vec<CacheRow> {
        let (sha1, sha2) = ("1".repeat(40), "2".repeat(40));
        vec![
            cache_row(1, &format!("workspace-test-Linux-X64-{sha1}"), 100, "refs/heads/main", "2026-12-13T01:00:00Z"),
            cache_row(2, &format!("workspace-lint-Linux-X64-{sha1}"), 10, "refs/heads/main", "2026-12-13T01:00:00Z"),
            cache_row(3, &format!("workspace-test-Linux-X64-{sha2}"), 100, "refs/heads/main", "2026-12-13T02:00:00Z"),
            cache_row(4, &format!("workspace-test-Linux-X64-{sha1}"), 100, "refs/pull/9/merge", "2026-12-13T01:00:00Z"),
        ]
    }

    fn caches_job(name: &str, rows: Vec<CacheRow>) -> Job {
        let job = Job::new(name);
        job.caches(rows);
        job
    }

    fn caches_command(job: &Job, args: &[&str]) -> std::process::Output {
        job.command(args).stdin(Stdio::null()).output().expect("run ci-setup")
    }

    fn caches_said(out: &std::process::Output) -> String {
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    }

    #[test]
    fn caches_report_under_the_budget_is_0_and_over_it_is_1() {
        let job = caches_job("caches-report", budget_rows());
        job.run(&["prune", "--caches"]).expect(
            0,
            &[
                "Actions cache: 6.00 GB of 8.00 GB budget",
                "| v0-rust-test-Linux-x64-0a1b2c3d (refs/heads/main) | 2 | 4.00 GB |",
                "::warning::v0-rust-test-Linux-x64-0a1b2c3d (refs/heads/main) holds 2 entries",
            ],
        );
        assert!(job.deleted_caches().is_empty(), "a report deletes nothing");
        job.run(&["prune", "--caches", "--budget", "5368709120"]).expect(
            1,
            &[
                "Actions cache: 6.00 GB of 5.00 GB budget",
                "::error::the Actions cache holds 6.00 GB, over its 5.00 GB budget: GitHub evicts past 10 GB",
            ],
        );
        assert!(job.deleted_caches().is_empty(), "over budget without --delete deletes nothing");
    }

    #[test]
    fn caches_no_budget_reports_and_deletes_without_a_budget_exit() {
        // 22 GiB total: over both the default 8 GiB and GitHub's 10 GB eviction line.
        let mut rows = budget_rows();
        rows[0].size = 10 * GIB; // id 11, the stale copy of its group
        rows[1].size = 10 * GIB; // id 12, the newest of its group
        let job = caches_job("caches-no-budget", rows.clone());
        let out = caches_command(&job, &["prune", "--caches", "--no-budget"]);
        assert_eq!(out.status.code(), Some(0), "{}", caches_said(&out));
        let said = caches_said(&out);
        assert!(said.contains("Actions cache: 22.00 GB (no budget)"), "{said}");
        assert!(!said.contains("::error::"), "{said}");
        assert!(job.deleted_caches().is_empty(), "a report without --delete deletes nothing");

        // --delete with the default 8 GiB budget fails while still over it after pruning; --no-budget does not.
        let out = caches_command(&job, &["prune", "--caches", "--delete"]);
        assert_eq!(out.status.code(), Some(1), "{}", caches_said(&out));
        assert_eq!(job.deleted_caches(), [11]);
        job.caches(rows);
        let out = caches_command(&job, &["prune", "--caches", "--delete", "--no-budget"]);
        assert_eq!(out.status.code(), Some(0), "{}", caches_said(&out));
        assert_eq!(job.deleted_caches(), [11]);
        let said = caches_said(&out);
        assert!(said.contains("Actions cache: 22.00 GB (no budget)"), "{said}");
        assert!(!said.contains("::error::"), "{said}");
    }

    #[test]
    fn caches_stale_prints_only_the_superseded_id() {
        let job = caches_job("caches-stale", budget_rows());
        let out = caches_command(&job, &["prune", "--caches", "--stale"]);
        assert_eq!(out.status.code(), Some(0), "{}", caches_said(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "11\n");
        assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(job.deleted_caches(), Vec::<u64>::new());
    }

    #[test]
    fn caches_delete_across_pages_deletes_only_the_superseded() {
        let job = caches_job("caches-delete", workspace_rows());
        job.run(&["prune", "--caches", "--delete"]).expect(0, &["deleted superseded cache 1", "cache-prune: 1 superseded entries deleted"]);
        assert_eq!(job.deleted_caches(), [1]);
    }

    #[test]
    fn caches_delete_after_a_failed_page_deletes_nothing() {
        let job = caches_job("caches-fail-page", workspace_rows());
        job.fail_cache_page(2);
        job.run(&["prune", "--caches", "--delete"]).expect(5, &["listing the Actions caches (page 2)"]);
        assert!(job.deleted_caches().is_empty(), "nothing is deleted on a failed list");
    }

    #[test]
    fn caches_read_the_token_from_gh_token_when_github_token_is_unset() {
        let job = caches_job("caches-gh-token", budget_rows());
        let mut command = job.command(&["prune", "--caches", "--stale"]);
        command.env_remove("GITHUB_TOKEN").env("GH_TOKEN", TOKEN);
        let out = command.stdin(Stdio::null()).output().expect("run ci-setup");
        assert_eq!(out.status.code(), Some(0), "{}", caches_said(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "11");
    }

    #[test]
    fn caches_bad_combinations_are_usage_errors_and_delete_nothing() {
        let job = caches_job("caches-refuse", workspace_rows());
        let file = job.dir.join("m.json");
        fs::write(&file, "{}\n").expect("write");
        let file = file.to_str().expect("utf8");
        for args in [
            vec!["prune", "--caches", file],
            vec!["prune", "--caches", "--target-dir", "target"],
            vec!["prune", "--caches", "--cap", "5M"],
            vec!["prune", "--profile-dir", "target/release", "--caches"],
            vec!["prune", "--delete"],
            vec!["prune", "--stale"],
            vec!["prune", "--budget", "5"],
            vec!["prune", "--caches", "--budget", "8GB"],
            vec!["prune", "--caches", "--no-budget", "--budget", "5"],
            vec!["prune", "--no-budget"],
            vec!["prune", "--caches", "--stale", "--budget", "5"],
            vec!["prune", "--caches", "--stale", "--no-budget"],
            vec!["prune", "--caches", "--stale", "--delete"],
        ] {
            let out = caches_command(&job, &args);
            assert_eq!(out.status.code(), Some(2), "{args:?}: {}", caches_said(&out));
            assert!(job.deleted_caches().is_empty(), "{args:?} deleted something");
        }
    }

    #[test]
    fn caches_report_appends_to_the_step_summary_without_its_commands() {
        let job = caches_job("caches-summary", budget_rows());
        let summary = job.dir.join("summary.md");
        fs::write(&summary, "before\n").expect("write");
        let out =
            job.command(&["prune", "--caches"]).env("GITHUB_STEP_SUMMARY", &summary).stdin(Stdio::null()).output().expect("run ci-setup");
        assert_eq!(out.status.code(), Some(0), "{}", caches_said(&out));
        assert!(String::from_utf8_lossy(&out.stdout).contains("::warning::"), "the report itself keeps its commands");
        let text = fs::read_to_string(&summary).expect("read the summary");
        assert!(text.starts_with("before\n"), "{text}");
        assert!(text.contains("Actions cache: 6.00 GB of 8.00 GB budget"), "{text}");
        assert!(text.contains("| v0-rust-test-Linux-x64-0a1b2c3d (refs/heads/main) | 2 | 4.00 GB |"), "{text}");
        assert!(!text.contains("::"), "no command lines in the summary:\n{text}");
    }
}

/// `ci-setup pin`: the dist directory of version 1.2.3's three `.sha256` files, as the build job leaves them.
fn pin_dist(job: &Job) -> String {
    let dist = job.dir.join("pin-dist");
    fs::create_dir_all(&dist).expect("create");
    for (n, target) in ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"].iter().enumerate() {
        let name = format!("ci-setup-{target}-v1.2.3.tar.gz");
        fs::write(dist.join(format!("{name}.sha256")), format!("{}  {name}\n", n.to_string().repeat(64))).expect("write");
    }
    dist.to_str().expect("utf8").to_owned()
}

/// What `pin` renders from the old `binary.json` below, byte for byte.
fn pin_rendered() -> String {
    format!(
        "{{\n  \"releases\": \"https://example.invalid\",\n  \"version\": \"1.2.3\",\n  \"sha256\": {{\n    \"x86_64-unknown-linux-musl\": \"{}\",\n    \"aarch64-unknown-linux-musl\": \"{}\",\n    \"aarch64-apple-darwin\": \"{}\"\n  }}\n}}\n",
        "0".repeat(64),
        "1".repeat(64),
        "2".repeat(64)
    )
}

/// The release commit's tree and the pinning tree, made by git itself (so the shas `pin` computes by hand
/// are git's), in the fake's fixtures: the release commit `c…`, the tag object `d…` on the pinning commit
/// `a…`, and the shas a fresh pin posts `e…` (its tree) and `f…` (its commit).
struct PinFixture {
    release: String,
    tagged: String,
    tag_object: String,
    release_tree: String,
    pinned_tree: String,
    new_tree: String,
    new_commit: String,
    tree_json: String,
    old_text: String,
}

fn pin_fixture(job: &Job) -> PinFixture {
    let repo = job.dir.join("pin-repo");
    fs::create_dir_all(&repo).expect("create");
    let git = |args: &[&str], input: &str| {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git");
        std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), input.as_bytes()).expect("write");
        let out = child.wait_with_output().expect("git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).expect("utf8").trim().to_owned()
    };
    git(&["init", "-q"], "");
    let old_text = r#"{"releases": "https://example.invalid", "version": "1.2.2", "sha256": {}}"#.to_owned();
    let (old_blob, new_blob) = (git(&["hash-object", "-w", "--stdin"], &old_text), git(&["hash-object", "-w", "--stdin"], &pin_rendered()));
    let (other, nested) = (git(&["hash-object", "-w", "--stdin"], "other\n"), git(&["hash-object", "-w", "--stdin"], "nested\n"));
    let sub = git(&["mktree"], &format!("100644 blob {nested}\tfile\n"));
    // `a.b` sorts before the directory `a` (as `a/`) in git, which is where a naive sort differs.
    let entries = |binary: &str| {
        format!("100644 blob {binary}\tbinary.json\n100644 blob {other}\ta.b\n040000 tree {sub}\ta\n100755 blob {other}\trun.sh\n")
    };
    let release_tree = git(&["mktree"], &entries(&old_blob));
    let pinned_tree = git(&["mktree"], &entries(&new_blob));
    assert_ne!(release_tree, pinned_tree);
    let list: Vec<String> = [
        ("binary.json", "100644", "blob", &old_blob),
        ("a.b", "100644", "blob", &other),
        ("a", "040000", "tree", &sub),
        ("run.sh", "100755", "blob", &other),
    ]
    .iter()
    .map(|(path, mode, kind, sha)| format!(r#"{{"path": "{path}", "mode": "{mode}", "type": "{kind}", "sha": "{sha}"}}"#))
    .collect();
    let tree_json = format!(r#"{{"truncated": false, "tree": [{}]}}"#, list.join(","));
    PinFixture {
        release: "c".repeat(40),
        tagged: "a".repeat(40),
        tag_object: "d".repeat(40),
        release_tree,
        pinned_tree,
        new_tree: "e".repeat(40),
        new_commit: "f".repeat(40),
        tree_json,
        old_text,
    }
}

/// The fake's answers for everything `pin` reads before it posts, with no tag named.
fn pin_setup(job: &Job, fixture: &PinFixture) {
    let mut server = job.server.lock().expect("lock");
    server.pin_refs = Some("[]".to_owned());
    server.pin_commits.insert(
        fixture.release.clone(),
        format!(r#"{{"sha": "{}", "parents": [], "tree": {{"sha": "{}"}}}}"#, fixture.release, fixture.release_tree),
    );
    server.pin_trees.insert(fixture.release_tree.clone(), fixture.tree_json.clone());
    server.pin_binary.insert(fixture.release.clone(), fixture.old_text.clone());
    server.pin_new_tree.clone_from(&fixture.new_tree);
    server.pin_new_commit.clone_from(&fixture.new_commit);
}

/// The same with an annotated tag `v1.2.3` on a commit whose parent is `parent` and whose tree is the
/// pinning tree `pin` expects.
fn pin_tagged_setup(job: &Job, fixture: &PinFixture, parent: &str) {
    pin_setup(job, fixture);
    let mut server = job.server.lock().expect("lock");
    server.pin_refs = Some(format!(r#"[{{"ref": "refs/tags/v1.2.3", "object": {{"type": "tag", "sha": "{}"}}}}]"#, fixture.tag_object));
    server.pin_tags.insert(
        fixture.tag_object.clone(),
        format!(r#"{{"sha": "{}", "tag": "v1.2.3", "object": {{"type": "commit", "sha": "{}"}}}}"#, fixture.tag_object, fixture.tagged),
    );
    server.pin_commits.insert(
        fixture.tagged.clone(),
        format!(r#"{{"sha": "{}", "parents": [{{"sha": "{parent}"}}], "tree": {{"sha": "{}"}}}}"#, fixture.tagged, fixture.pinned_tree),
    );
}

#[test]
fn pin_makes_the_pinning_commit_and_posts_it() {
    let job = Job::new("pin-fresh");
    let fixture = pin_fixture(&job);
    pin_setup(&job, &fixture);
    let dist = pin_dist(&job);
    job.run(&["pin", "1.2.3", &fixture.release, &dist])
        .expect(0, &[&format!("pinning commit {} of {} made for v1.2.3", fixture.new_commit, fixture.release)]);
    assert_eq!(job.outputs(), format!("sha={}\n", fixture.new_commit));

    let server = job.server.lock().expect("lock");
    assert_eq!(server.pin_tree_posts.len(), 1, "one tree posted");
    let posted_tree = &server.pin_tree_posts[0];
    assert_eq!(posted_tree["base_tree"], fixture.release_tree);
    assert_eq!(posted_tree["tree"].as_array().expect("one entry").len(), 1);
    let entry = &posted_tree["tree"][0];
    assert_eq!(
        (entry["path"].as_str(), entry["mode"].as_str(), entry["type"].as_str()),
        (Some("binary.json"), Some("100644"), Some("blob"))
    );
    let rendered = pin_rendered();
    assert_eq!(entry["content"].as_str(), Some(rendered.as_str()));
    assert_eq!(server.pin_commit_posts.len(), 1, "one commit posted");
    let posted_commit = &server.pin_commit_posts[0];
    assert_eq!(posted_commit["message"].as_str(), Some("Pin ci-setup 1.2.3 in binary.json"));
    assert_eq!(posted_commit["tree"], fixture.new_tree);
    assert_eq!(posted_commit["parents"].as_array().expect("one parent"), &[json!(fixture.release)]);
}

#[test]
fn pin_reuses_the_pinning_commit_an_annotated_tag_already_names() {
    let job = Job::new("pin-reuse");
    let fixture = pin_fixture(&job);
    pin_tagged_setup(&job, &fixture, &fixture.release.clone());
    let dist = pin_dist(&job);
    job.run(&["pin", "1.2.3", &fixture.release, &dist])
        .expect(0, &[&format!("tag v1.2.3 is already on {}, the pinning commit of {}", fixture.tagged, fixture.release)]);
    assert_eq!(job.outputs(), format!("sha={}\n", fixture.tagged));
    let server = job.server.lock().expect("lock");
    assert!(server.pin_tree_posts.is_empty() && server.pin_commit_posts.is_empty(), "nothing posted");
}

#[test]
fn pin_refuses_a_tag_on_a_commit_that_is_not_the_pinning_one() {
    let job = Job::new("pin-refused");
    let fixture = pin_fixture(&job);
    let other = "b".repeat(40);
    pin_tagged_setup(&job, &fixture, &other);
    let dist = pin_dist(&job);
    job.run(&["pin", "1.2.3", &fixture.release, &dist]).expect(
        1,
        &[&format!(
            "::error::tag v1.2.3 is on {}, whose parents are [{other}], not the release commit {}",
            fixture.tagged, fixture.release
        )],
    );
    assert_eq!(job.outputs(), "");
    let server = job.server.lock().expect("lock");
    assert!(server.pin_tree_posts.is_empty() && server.pin_commit_posts.is_empty(), "nothing posted");
}

#[test]
fn pin_usage_and_a_tool_are_exit_2() {
    let job = Job::new("pin-usage");
    let dist = pin_dist(&job);
    let release = "c".repeat(40);
    // Two arguments after `pin`: the dist directory is missing.
    job.run(&["pin", "1.2.3", &release]).expect(2, &["<DIST>"]);
    job.run(&["--tools-file", "tools.json", "--tool", "repo-rules", "pin", "1.2.3", &release, &dist])
        .expect(2, &["--tool does not go with pin"]);
}

/// `ci-setup recover`: recover.test.sh's cases, against a stand-in step and a stand-in cargo that record what they were
/// asked to do.
mod recover {
    use super::*;
    use std::io::{BufRead as _, BufReader};
    use std::path::PathBuf;
    use std::process::{Output, Stdio};

    /// What the step fails with while `err` exists, the calls it and cargo made, and the target dir.
    struct Bench {
        dir: PathBuf,
        target: PathBuf,
    }

    const STEP: &str = r#"#!/usr/bin/env bash
echo "step" >>"$CALLS"
if [[ -e "$STEP_ERR" ]]; then
  cat "$STEP_ERR" >&2
  [[ -n "${STEP_AGAIN:-}" ]] || rm "$STEP_ERR"
  exit 101
fi
echo built
"#;

    /// The package is `demo-core`; its crate, `demo_core`.
    const CARGO: &str = r#"#!/usr/bin/env bash
echo "cargo $*" >>"$CALLS"
[[ "$*" != *"-p demo_core" ]]
"#;

    /// The scratch directory goes with the bench, on a panic too.
    impl Drop for Bench {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.dir));
        }
    }

    impl Bench {
        fn new(name: &str) -> Self {
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("recover-{name}-{}", std::process::id()));
            drop(fs::remove_dir_all(&dir));
            let target = dir.join("target");
            for path in [
                "bin",
                "target/debug/incremental/demo_core-1",
                "target/x86_64-unknown-linux-gnu/ci/incremental",
                "target/debug/deps",
                "target/doc/trait.impl",
                "outside/incremental",
            ] {
                fs::create_dir_all(dir.join(path)).expect("mkdir");
            }
            for (path, text) in [("bin/cargo", CARGO), ("step", STEP)] {
                fs::write(dir.join(path), text).expect("write");
                fs::set_permissions(dir.join(path), fs::Permissions::from_mode(0o755)).expect("chmod");
            }
            Self { dir, target }
        }

        fn command(&self, stderr: Option<&str>, again: bool, target: &Path, args: &[&str]) -> Command {
            let err = self.dir.join("err");
            match stderr {
                Some(text) => fs::write(&err, format!("{text}\n")).expect("write"),
                None => drop(fs::remove_file(&err)),
            }
            fs::write(self.dir.join("calls"), "").expect("write");
            let path = format!("{}:{}", self.dir.join("bin").display(), std::env::var("PATH").expect("PATH"));
            let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
            command.args(["recover", "--"]).arg(self.dir.join("step")).args(args).current_dir(&self.dir).stdin(Stdio::null());
            command.env("PATH", path).env("CALLS", self.dir.join("calls")).env("STEP_ERR", err).env("CARGO_TARGET_DIR", target);
            if again {
                command.env("STEP_AGAIN", "1");
            }
            command
        }

        /// Fails once with `stderr` (every time when `again`), then passes.
        fn step(&self, stderr: Option<&str>, again: bool, args: &[&str]) -> Output {
            self.command(stderr, again, &self.target, args).output().expect("run ci-setup")
        }

        fn calls(&self) -> String {
            fs::read_to_string(self.dir.join("calls")).expect("calls")
        }
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    const E0460: &str = "error[E0460]: found possibly newer version of crate `serde` which `demo_core` depends on";

    #[test]
    fn stale_crate_cleans_each_crate_and_retries_once() {
        let bench = Bench::new("stale");
        let out = bench.step(Some(E0460), false, &[]);
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{said}");
        assert_eq!(text(&out.stdout), "built\n", "the retry's stdout");
        assert_eq!(bench.calls(), "step\ncargo clean -p serde\ncargo clean -p demo_core\ncargo clean -p demo-core\nstep\n");
        assert!(said.contains("recover: stale-crate: retrying once"), "{said}");
        assert!(said.contains("E0460"), "the step's own stderr is still shown: {said}");
    }

    #[test]
    fn stale_crate_cleans_in_the_steps_profile() {
        let bench = Bench::new("profile");
        for (args, want) in [
            (&["clippy", "--all-targets", "--profile", "ci", "--", "-D", "warnings"][..], "cargo clean --profile ci -p serde"),
            (&["nextest", "run", "--cargo-profile", "ci", "--profile", "nextest-ci"], "cargo clean --profile ci -p serde"),
            (&["build", "--release"], "cargo clean --profile release -p serde"),
            (&["clippy", "--", "--profile", "not-cargo"], "cargo clean -p serde"),
        ] {
            let out = bench.step(Some(E0460), false, args);
            assert_eq!(out.status.code(), Some(0), "{args:?}: {}", text(&out.stderr));
            assert_eq!(bench.calls().lines().nth(1), Some(want), "{args:?}");
        }
    }

    #[test]
    fn incremental_removes_every_incremental_dir_and_nothing_else() {
        let bench = Bench::new("incremental");
        let out = bench.step(Some("thread 'rustc' panicked at compiler/rustc_incremental/src/persist/save.rs"), false, &[]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert!(!bench.target.join("debug/incremental").exists());
        assert!(!bench.target.join("x86_64-unknown-linux-gnu/ci/incremental").exists());
        assert!(bench.target.join("debug/deps").is_dir() && bench.target.join("doc").is_dir(), "removed more than incremental/");
        assert!(bench.dir.join("outside/incremental").is_dir(), "touched a dir outside the target dir");
        assert_eq!(bench.calls(), "step\nstep\n", "one retry");
    }

    #[test]
    fn doc_removes_doc_and_with_none_left_does_not_retry() {
        let bench = Bench::new("doc");
        let out = bench.step(Some(r#"error: invalid template: "/w/target/doc/trait.impl/x.js""#), false, &[]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert!(!bench.target.join("doc").exists() && bench.target.join("debug/deps").is_dir(), "target/doc removed, nothing else");

        let out = bench.step(Some("error: invalid template"), false, &[]);
        assert_eq!(out.status.code(), Some(101), "the step's failure");
        assert_eq!(bench.calls(), "step\n", "no retry");
    }

    #[test]
    fn a_missing_target_is_named_never_cleaned_or_retried() {
        let bench = Bench::new("missing-target");
        let err = "error[E0463]: can't find crate for `core`\n  = note: the `wasm32-unknown-unknown` target may not be installed";
        let out = bench.step(Some(err), true, &[]);
        assert_eq!(out.status.code(), Some(101), "the step's own status");
        assert_eq!(bench.calls(), "step\n", "ran only once, cleaned nothing");
        let said = text(&out.stderr);
        assert!(said.contains("rustup target add wasm32-unknown-unknown"), "{said}");
    }

    #[test]
    fn a_lock_is_reported_and_left() {
        let bench = Bench::new("lock");
        fs::write(bench.target.join("debug/.cargo-lock"), "").expect("write");
        let out = bench.step(Some("    Blocking waiting for file lock on build directory"), true, &[]);
        assert_eq!(out.status.code(), Some(101));
        assert_eq!(bench.calls(), "step\n");
        assert!(bench.target.join("debug/.cargo-lock").exists(), "the lock is left in place");
        assert!(text(&out.stderr).contains("not retrying"), "{}", text(&out.stderr));
    }

    #[test]
    fn an_ordinary_failure_is_untouched() {
        let bench = Bench::new("ordinary");
        let out = bench.step(Some("error[E0308]: mismatched types"), true, &[]);
        assert_eq!(out.status.code(), Some(101));
        assert_eq!(bench.calls(), "step\n");
        assert_eq!(text(&out.stderr), "error[E0308]: mismatched types\n", "says nothing of its own");

        // Any status, and both streams, byte for byte.
        let script = bench.dir.join("fails");
        fs::write(&script, "#!/bin/sh\nprintf 'out\\0\\377' && printf 'test failed\\r\\npartial' >&2\nexit 42\n").expect("write");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        let out = Command::new(env!("CARGO_BIN_EXE_ci-setup")).arg("recover").arg(&script).output().expect("run");
        assert_eq!(out.status.code(), Some(42));
        assert_eq!(out.stdout, b"out\0\xff");
        assert_eq!(out.stderr, b"test failed\r\npartial");
    }

    #[test]
    fn a_passing_step_runs_once() {
        let bench = Bench::new("passes");
        let out = bench.step(None, false, &[]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(text(&out.stdout), "built\n");
        assert_eq!(bench.calls(), "step\n");
        assert_eq!(text(&out.stderr), "", "nothing of its own");
    }

    #[test]
    fn a_full_disk_retries_only_when_pruning_freed_space() {
        let bench = Bench::new("no-space");
        fs::create_dir_all(bench.target.join("ci/incremental/big")).expect("mkdir");
        fs::write(bench.target.join("ci/incremental/big/blob"), vec![0; 2 << 20]).expect("write");
        let out = bench.step(Some("error: failed to write x: No space left on device (os error 28)"), false, &[]);
        assert_eq!(out.status.code(), Some(0), "freed some: {}", text(&out.stderr));
        assert!(!bench.target.join("ci/incremental").exists(), "incremental/ pruned");

        let out = bench.step(Some("error: No space left on device"), true, &[]);
        assert_eq!(out.status.code(), Some(101), "nothing to free");
        assert_eq!(bench.calls(), "step\n", "no retry");

        // With target-cap.sh's stamp from the job's setup, a cross target the job didn't build is pruned too.
        fs::create_dir_all(bench.target.join("wasm32-unknown-unknown/debug/.fingerprint")).expect("mkdir");
        fs::write(bench.target.join("wasm32-unknown-unknown/debug/blob"), vec![0; 2 << 20]).expect("write");
        let touch = Command::new("find").arg(&bench.target).args(["-exec", "touch", "-t", "202001010000", "{}", "+"]).status();
        assert!(touch.expect("find").success());
        let stamp = bench.target.join(".target-cap-stamp");
        assert!(Command::new("touch").args(["-t", "202101010000"]).arg(&stamp).status().expect("touch").success());
        let out = bench.step(Some("error: No space left on device"), false, &[]);
        assert_eq!(out.status.code(), Some(0), "stale triple: {}", text(&out.stderr));
        assert!(!bench.target.join("wasm32-unknown-unknown").exists(), "the unbuilt triple removed");
        assert!(bench.target.join("debug/deps").is_dir(), "nothing else");
    }

    #[test]
    fn never_removes_through_a_symlinked_target_dir() {
        let bench = Bench::new("symlink");
        fs::create_dir_all(bench.dir.join("real/debug/incremental")).expect("mkdir");
        symlink(bench.dir.join("real"), bench.dir.join("link")).expect("symlink");
        let err = "thread 'rustc' panicked at compiler/rustc_incremental/x";
        let out = bench.command(Some(err), true, &bench.dir.join("link"), &[]).output().expect("run");
        assert_eq!(out.status.code(), Some(101));
        assert!(bench.dir.join("real/debug/incremental").is_dir(), "removed through the link");
        assert_eq!(bench.calls(), "step\n");
    }

    const INCREMENTAL: &str = "thread 'rustc' panicked at compiler/rustc_incremental/x";

    #[test]
    fn a_relative_target_dir_is_relative_to_the_working_directory() {
        let bench = Bench::new("relative");
        fs::create_dir_all(bench.dir.join("work")).expect("mkdir");
        fs::create_dir_all(bench.dir.join("t2/debug/incremental")).expect("mkdir");
        let mut command = bench.command(Some(INCREMENTAL), false, Path::new("../t2"), &[]);
        let out = command.current_dir(bench.dir.join("work")).output().expect("run");
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert!(!bench.dir.join("t2/debug/incremental").exists(), "../t2 is the target dir");
        assert!(bench.target.join("debug/incremental").is_dir(), "the other target is untouched");
    }

    #[test]
    fn without_a_target_dir_it_is_target_at_the_git_root() {
        let bench = Bench::new("git-root");
        let repo = bench.dir.join("repo");
        fs::create_dir_all(repo.join("sub")).expect("mkdir");
        fs::create_dir_all(repo.join("target/debug/incremental")).expect("mkdir");
        let git = Command::new("git").args(["init", "-q"]).arg(&repo).status().expect("git");
        assert!(git.success());
        let mut command = bench.command(Some(INCREMENTAL), false, &bench.target, &[]);
        let out = command.env_remove("CARGO_TARGET_DIR").current_dir(repo.join("sub")).output().expect("run");
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert!(!repo.join("target/debug/incremental").exists(), "target at the repository's root");
        assert!(bench.target.join("debug/incremental").is_dir(), "the other target is untouched");
    }

    fn script(path: &Path, text: &str) {
        fs::write(path, text).expect("write");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn a_failed_retry_exits_with_its_own_status() {
        let bench = Bench::new("retry-fails");
        let step = bench.dir.join("step-twice");
        let body = format!(
            "#!/bin/sh\nif [ -e '{0}/ran' ]; then exit 7; fi\n: >'{0}/ran'\necho '{INCREMENTAL}' >&2\nexit 101\n",
            bench.dir.display()
        );
        script(&step, &body);
        let out = Command::new(env!("CARGO_BIN_EXE_ci-setup"))
            .arg("recover")
            .arg(&step)
            .env("CARGO_TARGET_DIR", &bench.target)
            .output()
            .expect("run");
        assert_eq!(out.status.code(), Some(7), "the retry's status, not the first run's: {}", text(&out.stderr));
        assert!(text(&out.stderr).contains("retrying once"), "{}", text(&out.stderr));
    }

    #[test]
    fn a_step_killed_by_a_signal_exits_128_plus_it() {
        let bench = Bench::new("signal");
        let step = bench.dir.join("killed");
        script(&step, "#!/bin/sh\nkill -TERM $$\n");
        let out = Command::new(env!("CARGO_BIN_EXE_ci-setup")).arg("recover").arg(&step).output().expect("run");
        assert_eq!(out.status.code(), Some(143), "{}", text(&out.stderr));
    }

    #[test]
    fn a_removal_that_fails_is_said_and_not_retried() {
        let bench = Bench::new("remove-fails");
        let debug = bench.target.join("debug");
        // The only incremental dir left is the one that can't go.
        fs::remove_dir_all(bench.target.join("x86_64-unknown-linux-gnu")).expect("rm");
        fs::set_permissions(&debug, fs::Permissions::from_mode(0o555)).expect("chmod");
        // Not enforced for root: nothing to test then.
        let enforced = fs::File::create(debug.join("probe")).is_err();
        let out = bench.step(Some(INCREMENTAL), true, &[]);
        fs::set_permissions(&debug, fs::Permissions::from_mode(0o755)).expect("chmod");
        if !enforced {
            return;
        }
        assert_eq!(out.status.code(), Some(101), "the step's own status: {}", text(&out.stderr));
        assert_eq!(bench.calls(), "step\n", "no retry when nothing was removed");
        assert!(text(&out.stderr).contains("could not remove"), "{}", text(&out.stderr));
        assert!(debug.join("incremental").is_dir());
    }

    #[test]
    fn stderr_streams_while_the_step_runs() {
        let bench = Bench::new("streams");
        let go = bench.dir.join("go");
        let script = bench.dir.join("waits");
        // Bounded, so that a recover that holds stderr back fails the test instead of hanging it.
        let text = format!(
            "#!/bin/sh\necho started >&2\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\n[ -e '{}' ]\n",
            go.display(),
            go.display()
        );
        fs::write(&script, text).expect("write");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut child =
            Command::new(env!("CARGO_BIN_EXE_ci-setup")).arg("recover").arg(&script).stderr(Stdio::piped()).spawn().expect("run");
        let mut line = String::new();
        BufReader::new(child.stderr.take().expect("stderr")).read_line(&mut line).expect("read");
        assert_eq!(line, "started\n");
        fs::write(&go, "").expect("write");
        assert_eq!(child.wait().expect("wait").code(), Some(0), "the line came before the step ended");
    }

    #[test]
    fn a_command_that_cannot_run_is_127() {
        let out =
            Command::new(env!("CARGO_BIN_EXE_ci-setup")).args(["recover", "--", "/nonexistent/cargo", "build"]).output().expect("run");
        assert_eq!(out.status.code(), Some(127), "{}", text(&out.stderr));
    }

    #[test]
    fn recover_needs_a_command_and_no_tool() {
        let out = Command::new(env!("CARGO_BIN_EXE_ci-setup")).arg("recover").output().expect("run");
        assert_eq!(out.status.code(), Some(2));
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        command.args(["--tools-file", "tools.json", "--tool", "repo-rules", "recover", "--", "true"]);
        let out = command.output().expect("run");
        assert_eq!(out.status.code(), Some(2));
        assert!(text(&out.stderr).contains("--tool"), "{}", text(&out.stderr));
    }
}

/// `ci-setup host`: `low-disk.test.sh`'s cases, with the host's numbers given by `RB_LOW_DISK_*`
/// on the command (a roomy host by default, as the shell `ld()` had it).
mod host {
    use super::*;
    use std::path::PathBuf;
    use std::process::Stdio;

    const GIB_KIB: u64 = 1024 * 1024;
    const HOST_TRIPLE: &str = "x86_64-unknown-linux-gnu";
    const FOREIGN: &str = "x86_64-pc-windows-msvc";

    fn gib(n: u64) -> String {
        (n * GIB_KIB).to_string()
    }

    fn host_target(name: &str) -> PathBuf {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("host-{name}-{}", std::process::id())).join("target")
    }

    fn host_command(target: &Path, vars: &[(&str, String)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        for name in [
            "RB_LOW_DISK",
            "RB_LOW_DISK_FREE_GB",
            "RB_LOW_DISK_RAM_GB",
            "RB_MIN_FREE_GB",
            "CARGO_BUILD_JOBS",
            "RB_LOW_DISK_FREE_KB",
            "RB_LOW_DISK_MEM_KB",
            "RB_LOW_DISK_NPROC",
            "RB_LOW_DISK_CGROUP_ROOT",
            "RB_LOW_DISK_CGROUP_SELF",
            "CARGO_TARGET_DIR",
        ] {
            command.env_remove(name);
        }
        command
            .env("RB_LOW_DISK_FREE_KB", gib(100))
            .env("RB_LOW_DISK_MEM_KB", gib(16))
            .env("RB_LOW_DISK_NPROC", "4")
            .env("CARGO_TARGET_DIR", target)
            .stdin(Stdio::null());
        for (name, value) in vars {
            command.env(name, value);
        }
        command
    }

    fn host_run(target: &Path, vars: &[(&str, String)], args: &[&str]) -> std::process::Output {
        host_command(target, vars).args(args).output().expect("run ci-setup")
    }

    fn host_stdout(out: &std::process::Output) -> String {
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn host_stderr(out: &std::process::Output) -> String {
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    #[test]
    fn host_status_reports_low_disk_low_ram_and_roomy() {
        let target = host_target("status");
        let out = host_run(&target, &[("RB_LOW_DISK_FREE_KB", gib(9))], &["host", "status"]);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        let text = host_stdout(&out);
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("low-disk mode: on (9.0 GB free, under 20)"), "{text}");
        assert!(text.contains(&format!("free disk: 9.0 GB at {}", target.display())), "{text}");
        assert!(text.contains("RAM: 16.0 GB, 4 CPUs"), "{text}");
        assert!(text.contains("build jobs: 4"), "{text}");

        let out = host_run(&target, &[("RB_LOW_DISK_MEM_KB", "3984588".to_owned())], &["host", "status"]);
        assert_eq!(host_stdout(&out).lines().next(), Some("low-disk mode: on (3.8 GB RAM, under 8)"));

        let out = host_run(&target, &[], &["host", "status"]);
        let text = host_stdout(&out);
        assert_eq!(text.lines().next(), Some("low-disk mode: off (100.0 GB free, 16.0 GB RAM)"), "{text}");
        assert!(!text.contains("build jobs:"), "{text}");
    }

    #[test]
    fn host_enabled_exit_codes() {
        let target = host_target("enabled");
        for (vars, code) in [
            (vec![("RB_LOW_DISK", "1".to_owned())], 0),
            (vec![("RB_LOW_DISK", "0".to_owned()), ("RB_LOW_DISK_MEM_KB", gib(1))], 1),
            (vec![], 1),
            (vec![("RB_LOW_DISK_FREE_KB", gib(9)), ("RB_LOW_DISK_FREE_GB", "5".to_owned())], 1),
            (vec![("RB_LOW_DISK_RAM_GB", "32".to_owned())], 0),
        ] {
            let out = host_run(&target, &vars, &["host", "enabled"]);
            assert_eq!(out.status.code(), Some(code), "{vars:?}: {}", host_stderr(&out));
            assert!(out.stdout.is_empty(), "enabled prints nothing");
        }
    }

    #[test]
    fn host_env_and_cargo_config_lines() {
        let target = host_target("env");
        let out = host_run(&target, &[("RB_LOW_DISK_MEM_KB", gib(4))], &["host", "env"]);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        assert_eq!(
            host_stdout(&out),
            "export RB_LOW_DISK=1\nexport CARGO_INCREMENTAL=0\nexport CARGO_PROFILE_DEV_DEBUG=0\nexport CARGO_BUILD_JOBS=2\n"
        );
        let out = host_run(&target, &[], &["host", "env"]);
        assert_eq!(host_stdout(&out), "export RB_LOW_DISK=0\n");

        let out = host_run(&target, &[("RB_LOW_DISK_MEM_KB", gib(4))], &["host", "cargo-config"]);
        assert_eq!(host_stdout(&out), "[build]\nincremental = false\njobs = 2\n[profile.dev]\ndebug = 0\n");
        // Jobs are computed whether the mode is on or off.
        let out = host_run(&target, &[], &["host", "cargo-config"]);
        assert_eq!(host_stdout(&out), "[build]\nincremental = false\njobs = 4\n[profile.dev]\ndebug = 0\n");
    }

    #[test]
    fn host_prefix_renames_every_environment_variable() {
        let target = host_target("prefix");
        let roomy_tot = [("TOT_LOW_DISK_FREE_KB", gib(9)), ("TOT_LOW_DISK_MEM_KB", gib(16)), ("TOT_LOW_DISK_NPROC", "4".to_owned())];
        // The RB_ defaults from host_command are roomy; under TOT_ only the TOT_ names are read.
        let out = host_run(&target, &roomy_tot, &["host", "--prefix", "TOT_", "status"]);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        let text = host_stdout(&out);
        assert_eq!(text.lines().next(), Some("low-disk mode: on (9.0 GB free, under 20)"), "{text}");

        let env = [
            ("TOT_LOW_DISK", "1".to_owned()),
            ("TOT_LOW_DISK_FREE_KB", gib(100)),
            ("TOT_LOW_DISK_MEM_KB", gib(4)),
            ("TOT_LOW_DISK_NPROC", "4".to_owned()),
        ];
        let out = host_run(&target, &env, &["host", "env", "--prefix", "TOT_"]);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        assert_eq!(
            host_stdout(&out),
            "export TOT_LOW_DISK=1\nexport CARGO_INCREMENTAL=0\nexport CARGO_PROFILE_DEV_DEBUG=0\nexport CARGO_BUILD_JOBS=2\n"
        );
        // Only the prefixed names are read: TOT_LOW_DISK=yes is usage, and RB_ doesn't decide under TOT_.
        let out = host_run(&target, &[("TOT_LOW_DISK", "yes".to_owned())], &["host", "--prefix", "TOT_", "enabled"]);
        assert_eq!(out.status.code(), Some(2), "{}", host_stderr(&out));
        let out = host_run(&target, &roomy_tot, &["host", "--prefix", "TOT_", "enabled"]);
        assert_eq!(out.status.code(), Some(0), "9 GiB free under 20 turns it on: {}", host_stderr(&out));
        let out = host_run(&target, &[], &["host", "--prefix", "BAD-", "enabled"]);
        assert_eq!(out.status.code(), Some(2), "{}", host_stderr(&out));
        let out = host_run(&target, &[], &["host", "--prefix", "", "enabled"]);
        assert_eq!(out.status.code(), Some(2), "{}", host_stderr(&out));
    }

    #[test]
    fn host_bad_env_is_usage_and_prints_no_export() {
        let target = host_target("bad-env");
        for (name, value) in
            [("RB_LOW_DISK", "yes"), ("RB_LOW_DISK_MEM_KB", "-1"), ("CARGO_BUILD_JOBS", "2;rm"), ("RB_LOW_DISK_FREE_GB", "1e3")]
        {
            let out = host_run(&target, &[(name, value.to_owned())], &["host", "env"]);
            assert_eq!(out.status.code(), Some(2), "{name}={value}: {}", host_stderr(&out));
            assert!(!host_stdout(&out).contains("export"), "{name}={value}");
            assert!(host_stderr(&out).contains(name), "{name}={value}: {}", host_stderr(&out));
        }
    }

    #[test]
    fn host_preflight_needs() {
        let target = host_target("preflight");
        let out = host_run(&target, &[("RB_LOW_DISK_FREE_KB", gib(2))], &["host", "preflight"]);
        assert_eq!(out.status.code(), Some(1), "{}", host_stderr(&out));
        let err = host_stderr(&out);
        assert!(err.starts_with("low-disk: 2.0 GB free, need 3 "), "{err}");
        assert!(err.contains(&format!("(at {}). Free space with `ci-setup host prune`", target.display())), "{err}");

        let out = host_run(&target, &[("RB_LOW_DISK_FREE_KB", gib(4))], &["host", "preflight"]);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        assert_eq!(host_stdout(&out), "low-disk: 4.0 GB free, need 3\n");

        let out = host_run(&target, &[("RB_LOW_DISK", "0".to_owned()), ("RB_LOW_DISK_FREE_KB", gib(4))], &["host", "preflight"]);
        assert_eq!(out.status.code(), Some(1), "{}", host_stderr(&out));
        assert!(host_stderr(&out).starts_with("low-disk: 4.0 GB free, need 6 "));

        let out = host_run(&target, &[("RB_LOW_DISK_FREE_KB", gib(4)), ("RB_MIN_FREE_GB", "4".to_owned())], &["host", "preflight"]);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));

        let out = host_run(&target, &[], &["host", "preflight", "200"]);
        assert_eq!(out.status.code(), Some(1), "{}", host_stderr(&out));
        assert!(host_stderr(&out).starts_with("low-disk: 100.0 GB free, need 200 "));

        let out = host_run(&target, &[], &["host", "preflight", "x"]);
        assert_eq!(out.status.code(), Some(2), "{}", host_stderr(&out));
    }

    #[test]
    fn host_with_tool_is_refused() {
        let target = host_target("tool");
        let mut command = host_command(&target, &[]);
        command.args(["--tools-file", "tools.json", "--tool", "repo-rules", "host", "status"]);
        let out = command.output().expect("run ci-setup");
        assert_eq!(out.status.code(), Some(2), "{}", host_stderr(&out));
        let err = host_stderr(&out);
        assert!(err.contains("--tool") && err.contains("host"), "{err}");
    }

    #[test]
    fn host_prune_removes_incremental_and_foreign_triples() {
        let job = Job::new("host-prune");
        let target = job.dir.join("target");
        for dir in [
            "debug/incremental/a",
            "debug/.fingerprint",
            "debug/deps",
            "ci/incremental",
            "release/incremental",
            &format!("{FOREIGN}/debug/incremental"),
            &format!("{FOREIGN}/debug/deps"),
            &format!("{HOST_TRIPLE}/debug/incremental"),
            &format!("{HOST_TRIPLE}/debug/deps"),
            "my-own-profile/.fingerprint",
            "llvm-cov-target/debug/.fingerprint",
            "llvm-cov-target/debug/deps",
        ] {
            fs::create_dir_all(target.join(dir)).expect("mkdir");
            fs::write(target.join(dir).join("marker"), "built").expect("write");
        }
        let prune = |job: &Job, target: &Path| {
            let mut command = job.command(&["host", "prune"]);
            command.env("CARGO_TARGET_DIR", target).env("RB_LOW_DISK_FREE_KB", gib(100));
            command.stdin(Stdio::null()).output().expect("run ci-setup")
        };

        // A rustc that cannot answer: exit 1, and nothing removed.
        job.program("rustc", "echo no rustc >&2; exit 1");
        let out = prune(&job, &target);
        assert_eq!(out.status.code(), Some(1), "{}", host_stderr(&out));
        assert!(target.join("debug/incremental").is_dir(), "a failed rustc removed something");

        job.program(
            "rustc",
            &format!(
                "if [ \"$1\" = \"-vV\" ]; then printf 'rustc 1.99.1\\nhost: {HOST_TRIPLE}\\nrelease: 1.99.1\\n'; \
                 elif [ \"$1\" = \"--print\" ]; then printf '{HOST_TRIPLE}\\n{FOREIGN}\\naarch64-apple-darwin\\n'; fi"
            ),
        );
        let out = prune(&job, &target);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        let text = host_stdout(&out);
        assert!(text.contains(&format!("low-disk: removing {}", target.join("debug/incremental").display())), "{text}");
        assert!(text.contains(&format!("low-disk: removing {}", target.join(FOREIGN).display())), "{text}");
        assert!(text.trim_end().ends_with("low-disk: 0.0 GB freed"), "{text}");
        for gone in [
            "debug/incremental".to_owned(),
            "ci/incremental".to_owned(),
            "release/incremental".to_owned(),
            FOREIGN.to_owned(),
            format!("{HOST_TRIPLE}/debug/incremental"),
        ] {
            assert!(!target.join(&gone).exists(), "prune leaves {gone}");
        }
        for kept in [
            "debug/deps".to_owned(),
            "debug/.fingerprint".to_owned(),
            format!("{HOST_TRIPLE}/debug/deps"),
            "my-own-profile".to_owned(),
            "llvm-cov-target/debug/deps".to_owned(),
        ] {
            assert!(target.join(&kept).is_dir(), "prune removed {kept}");
        }

        let out = prune(&job, &target);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        assert_eq!(host_stdout(&out).trim(), "low-disk: nothing to prune");

        fs::remove_dir_all(&target).expect("remove the target");
        let out = prune(&job, &target);
        assert_eq!(out.status.code(), Some(0), "{}", host_stderr(&out));
        assert_eq!(host_stdout(&out).trim(), format!("low-disk: nothing to prune (no {})", target.display()));
    }
}

/// `ci-setup workspace-cache`: workspace-cache.test.sh's fake half. The real-build half is not
/// ported (it needs a pinned-toolchain workspace build inside the test): the fabricated 1.100-layout
/// tree covers layout detection, and the real proof belongs to the rust-build migration.
mod workspace {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Output, Stdio};
    use std::time::{Duration, SystemTime};

    const H: &str = "0123456789abcdef";
    const G: &str = "fedcba9876543210";
    const TRIPLE_PROFILE: &str = "x86_64-pc-windows-msvc/ci";
    /// 2026-01-02 03:04:05.678 UTC.
    const ARTIFACT_SECS: i64 = 1_767_323_045;
    const OLD: i64 = 946_684_800;
    const CARGO_OK: &str = "[ \"$1\" = metadata ] || exit 1; echo '{\"packages\":[{\"name\":\"demo-core\",\"targets\":[{\"name\":\"demo_core\"}]},{\"name\":\"demo\",\"targets\":[{\"name\":\"demo\"},{\"name\":\"e2e\"}]}]}'";

    struct Ws {
        job: Job,
        repo: PathBuf,
    }

    impl Ws {
        fn new(name: &str) -> Self {
            let job = Job::new(name);
            job.program("cargo", CARGO_OK);
            let repo = job.workspace.clone();
            for (path, text) in [
                ("src/a.rs", "a\n"),
                ("src/b.rs", "b\n"),
                ("src/c.rs", "c\n"),
                ("Cargo.toml", "[package]\n"),
                (".cargo/config.toml", "[build]\n"),
                (".gitignore", "/target\n"),
            ] {
                write_at(&repo, path, text);
            }
            let ws = Self { job, repo };
            ws.git(&["init", "--quiet", "--initial-branch=main"]);
            ws.commit("one");
            ws
        }

        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&self.repo)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).expect("UTF-8").trim().to_owned()
        }

        fn commit(&self, message: &str) -> String {
            self.git(&["add", "-A"]);
            self.git(&["commit", "--quiet", &format!("--message={message}")]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn run(&self, args: &[&str]) -> Output {
            self.job.command(args).current_dir(&self.repo).stdin(Stdio::null()).output().expect("run ci-setup")
        }

        fn workspace(&self, args: &[&str]) -> Output {
            self.run(&[&["workspace-cache"][..], args].concat())
        }

        /// A unit as cargo 1.100 lays it out: `build/<package>/<hash>/{fingerprint,out}`.
        fn unit(&self, profile: &str, package: &str, hash: &str, fingerprint: &str) {
            let base = self.repo.join("target").join(profile).join("build").join(package).join(hash);
            fs::create_dir_all(base.join("fingerprint")).and_then(|()| fs::create_dir_all(base.join("out"))).expect("mkdir");
            fs::write(base.join("fingerprint").join(fingerprint), "x").expect("write");
        }

        fn touch_tracked(&self) {
            let when = SystemTime::now();
            for path in self.git(&["ls-files"]).lines() {
                if !path.is_empty() {
                    set_time(&self.repo.join(path), when);
                }
            }
        }
    }

    fn write_at(repo: &Path, rel: &str, text: &str) {
        let path = repo.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).and_then(|()| fs::write(&path, text)).expect("write");
    }

    fn set_time(path: &Path, when: SystemTime) {
        fs::File::open(path).and_then(|file| file.set_times(std::fs::FileTimes::new().set_modified(when))).expect("set mtime");
    }

    fn mtime(path: &Path) -> i64 {
        fs::metadata(path).expect("metadata").mtime()
    }

    fn said(out: &Output) -> String {
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    }

    #[test]
    fn workspace_pack_unpack_round_trip_and_manifest_fallback() {
        let ws = Ws::new("workspace-round-trip");
        for profile in ["ci", TRIPLE_PROFILE] {
            ws.unit(profile, "demo-core", H, "lib-demo_core");
            ws.unit(profile, "demo", H, "bin-demo");
            ws.unit(profile, "demo", G, "test-integration-test-e2e");
            ws.unit(profile, "rand", H, "lib-rand");
            ws.unit(profile, "demo-corex", H, "lib-demo_corex");
            let prefix = format!("target/{profile}/build");
            write_at(&ws.repo, &format!("{prefix}/demo-core/{H}/out/libdemo_core-{H}.rlib"), "rlib");
            write_at(&ws.repo, &format!("{prefix}/demo/{G}/out/e2e-{G}"), "e2e");
            write_at(&ws.repo, &format!("{prefix}/rand/{H}/out/librand-{H}.rlib"), "rand");
        }
        let artifact = ws.repo.join(format!("target/ci/build/demo-core/{H}/out/libdemo_core-{H}.rlib"));
        set_time(&artifact, SystemTime::UNIX_EPOCH + Duration::new(ARTIFACT_SECS as u64, 678_000_000));

        let entry = ws.job.dir.join("entry");
        let out = ws.workspace(&["pack", entry.to_str().expect("UTF-8")]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        assert!(said(&out).contains("packed") && said(&out).contains("bytes"), "{}", said(&out));
        let listed = Command::new("tar").arg("-tf").arg(entry.join("ws.tar")).output().expect("tar -tf");
        assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
        let names: Vec<String> = String::from_utf8(listed.stdout)
            .expect("UTF-8")
            .lines()
            .map(|name| name.strip_suffix('/').unwrap_or(name).strip_prefix("./").unwrap_or(name).to_owned())
            .collect();
        for want in [
            format!("ci/build/demo-core/{H}/out/libdemo_core-{H}.rlib"),
            format!("ci/build/demo-core/{H}/fingerprint/lib-demo_core"),
            format!("ci/build/demo/{H}/fingerprint/bin-demo"),
            format!("ci/build/demo/{G}/out/e2e-{G}"),
            format!("{TRIPLE_PROFILE}/build/demo/{G}/out/e2e-{G}"),
        ] {
            assert!(names.contains(&want), "{want} is not in {names:?}");
        }
        assert!(!names.iter().any(|name| name.contains("rand") || name.contains("demo-corex")), "{names:?}");
        let files = fs::read_to_string(entry.join("files")).expect("files");
        assert!(!files.is_empty() && files.contains("\tsrc/a.rs"), "{files}");

        let out = ws.workspace(&["unpack", ws.job.dir.join("none").to_str().expect("UTF-8")]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        assert!(said(&out).contains("no entry; the workspace builds in full"), "{}", said(&out));

        // A later checkout: b.rs changed and committed, c.rs edited in the worktree, d.rs new.
        write_at(&ws.repo, "src/b.rs", "b2\n");
        write_at(&ws.repo, "src/d.rs", "d\n");
        let two = ws.commit("two");
        write_at(&ws.repo, "src/c.rs", "c2\n");
        drop(fs::remove_dir_all(ws.repo.join("target")));
        ws.touch_tracked();
        let out = ws.workspace(&["unpack", entry.to_str().expect("UTF-8")]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        assert!(said(&out).contains("restored; 3 tracked files differ"), "{}", said(&out));
        let meta = fs::metadata(&artifact).expect("the artifact");
        assert_eq!((meta.mtime(), meta.mtime_nsec()), (ARTIFACT_SECS, 678_000_000), "the sub-second mtime");
        assert_eq!(mtime(&ws.repo.join("src/a.rs")), OLD);
        assert_eq!(mtime(&ws.repo.join("Cargo.toml")), OLD);
        for path in ["src/b.rs", "src/c.rs", "src/d.rs"] {
            assert!(mtime(&ws.repo.join(path)) > OLD, "{path} was dated old though it changed");
        }

        // A manifest, the lockfile, .cargo/ or the toolchain changed: nothing extracted, nothing dated.
        for file in ["Cargo.toml", "crates/x/Cargo.toml", "Cargo.lock", ".cargo/config.toml", "rust-toolchain.toml"] {
            ws.git(&["checkout", "-q", "-f", "--detach", &two]);
            let path = ws.repo.join(file);
            let old_text = fs::read_to_string(&path).unwrap_or_default();
            write_at(&ws.repo, file, &format!("{old_text}changed\n"));
            ws.commit(&format!("change {file}"));
            drop(fs::remove_dir_all(ws.repo.join("target")));
            ws.touch_tracked();
            let out = ws.workspace(&["unpack", entry.to_str().expect("UTF-8")]);
            assert_eq!(out.status.code(), Some(0), "{file}: {}", said(&out));
            assert!(said(&out).contains("builds in full"), "{file}: {}", said(&out));
            assert!(!ws.repo.join("target").exists(), "{file}: extracted");
            assert!(mtime(&ws.repo.join("src/a.rs")) > OLD, "{file}: dated files");
        }

        // No artifacts at all fails.
        let empty = Ws::new("workspace-pack-empty");
        let nowhere = empty.job.dir.join("none");
        let out = empty.workspace(&["pack", nowhere.to_str().expect("UTF-8")]);
        assert_eq!(out.status.code(), Some(1), "{}", said(&out));
        assert!(said(&out).contains("no workspace artifacts"), "{}", said(&out));
        assert!(!nowhere.join("ws.tar").exists());
    }

    /// Cargo up to 1.99 lays members out as `.fingerprint/<name>-<hash>`, `build/<name>-<hash>`
    /// and `deps/(lib)?<name>-<hash>[.ext]`, not under `build/<package>/<hash>/`; tot, erk and
    /// reseetz pin 1.99.1 and still use those copies.
    #[test]
    #[expect(clippy::too_many_lines, reason = "the 1.99 fixture and its pack, unpack and trim assertions read together")]
    fn workspace_cargo_1_99_layout_packs_and_trims_members_only() {
        let ws = Ws::new("workspace-1-99");
        for profile in ["ci", TRIPLE_PROFILE] {
            let base = ws.repo.join("target").join(profile);
            for dir in [
                format!(".fingerprint/demo-core-{H}"),
                format!(".fingerprint/demo-{H}"),
                format!(".fingerprint/rand-{H}"),
                format!("build/demo-core-{H}"),
            ] {
                fs::create_dir_all(base.join(dir)).expect("mkdir");
            }
            for file in [
                format!(".fingerprint/demo-core-{H}/lib-demo_core"),
                format!(".fingerprint/rand-{H}/lib-rand"),
                format!("deps/libdemo_core-{H}.rlib"),
                format!("deps/libdemo_core-{H}.rmeta"),
                format!("deps/demo_core-{H}.d"),
                format!("deps/demo-{H}"),
                format!("deps/e2e-{H}"),
                format!("deps/librand-{H}.rlib"),
                format!("deps/demo_corex-{H}"),
            ] {
                write_at(&ws.repo, &format!("target/{profile}/{file}"), "x");
            }
        }
        let artifact = ws.repo.join(format!("target/ci/deps/libdemo_core-{H}.rlib"));
        set_time(&artifact, SystemTime::UNIX_EPOCH + Duration::new(ARTIFACT_SECS as u64, 678_000_000));

        let entry = ws.job.dir.join("entry-1-99");
        let out = ws.workspace(&["pack", entry.to_str().expect("UTF-8")]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        let listed = Command::new("tar").arg("-tf").arg(entry.join("ws.tar")).output().expect("tar -tf");
        assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
        let names: Vec<String> = String::from_utf8(listed.stdout)
            .expect("UTF-8")
            .lines()
            .map(|name| name.strip_suffix('/').unwrap_or(name).strip_prefix("./").unwrap_or(name).to_owned())
            .collect();
        for want in [
            format!("ci/deps/libdemo_core-{H}.rlib"),
            format!("ci/deps/demo_core-{H}.d"),
            format!("ci/deps/demo-{H}"),
            format!("ci/deps/e2e-{H}"),
            format!("ci/.fingerprint/demo-core-{H}/lib-demo_core"),
            format!("ci/build/demo-core-{H}"),
            format!("{TRIPLE_PROFILE}/deps/demo-{H}"),
        ] {
            assert!(names.contains(&want), "{want} is not in {names:?}");
        }
        assert!(!names.iter().any(|name| name.contains("rand") || name.contains("demo_corex")), "{names:?}");

        // Unpack restores it, with the sub-second mtime.
        drop(fs::remove_dir_all(ws.repo.join("target")));
        ws.touch_tracked();
        let out = ws.workspace(&["unpack", entry.to_str().expect("UTF-8")]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        let meta = fs::metadata(&artifact).expect("the artifact");
        assert_eq!((meta.mtime(), meta.mtime_nsec()), (ARTIFACT_SECS, 678_000_000), "the sub-second mtime");
        assert_eq!(mtime(&ws.repo.join("src/a.rs")), OLD);

        // Trim keeps the dependencies' old-layout artifacts and drops the members' and the rest.
        drop(fs::remove_dir_all(ws.repo.join("target")));
        for profile in ["ci", TRIPLE_PROFILE] {
            let base = ws.repo.join("target").join(profile);
            for dir in [
                format!(".fingerprint/demo-{H}"),
                format!(".fingerprint/rand-{H}"),
                format!("build/rand-{H}/out"),
                "deps".to_owned(),
                "examples".to_owned(),
            ] {
                fs::create_dir_all(base.join(dir)).expect("mkdir");
            }
            for file in [
                format!(".fingerprint/rand-{H}/lib-rand"),
                format!("build/rand-{H}/out/gen.rs"),
                format!("deps/librand-{H}.rlib"),
                format!("deps/demo-{H}"),
                "demo".to_owned(),
            ] {
                write_at(&ws.repo, &format!("target/{profile}/{file}"), "x");
            }
        }
        for dir in ["target/tmp", "target/doc/demo", "target/nextest/ci"] {
            fs::create_dir_all(ws.repo.join(dir)).expect("mkdir");
        }
        symlink("/", ws.repo.join("target/tmp/out")).expect("symlink");
        for path in ["target/CACHEDIR.TAG", "target/.rustc_info.json", "target/nextest/ci/junit.xml"] {
            write_at(&ws.repo, path, "x");
        }
        let out = ws.workspace(&["trim"]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        let mut left = Vec::new();
        collect_files(&ws.repo.join("target"), &ws.repo, &mut left);
        left.sort();
        let mut want = vec!["target/.rustc_info.json".to_owned(), "target/CACHEDIR.TAG".to_owned()];
        for profile in ["ci", TRIPLE_PROFILE] {
            want.push(format!("target/{profile}/.fingerprint/rand-{H}/lib-rand"));
            want.push(format!("target/{profile}/build/rand-{H}/out/gen.rs"));
            want.push(format!("target/{profile}/deps/librand-{H}.rlib"));
        }
        want.sort();
        assert_eq!(left, want);
        for gone in [
            "target/doc",
            "target/nextest",
            "target/ci/examples",
            "target/ci/demo",
            "target/tmp/out",
            &format!("target/ci/.fingerprint/demo-{H}"),
        ] {
            assert!(fs::symlink_metadata(ws.repo.join(gone)).is_err(), "{gone} is left");
        }
    }

    fn collect_files(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read").flatten() {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                collect_files(&path, root, out);
            } else {
                out.push(path.strip_prefix(root).expect("under the repo").display().to_string());
            }
        }
    }

    #[test]
    fn workspace_trim_keeps_only_dependencies() {
        let ws = Ws::new("workspace-trim");
        for profile in ["ci", TRIPLE_PROFILE] {
            ws.unit(profile, "demo", H, "bin-demo");
            ws.unit(profile, "rand", H, "lib-rand");
            let prefix = format!("target/{profile}");
            write_at(&ws.repo, &format!("{prefix}/build/demo/{H}/out/demo-{H}"), "x");
            write_at(&ws.repo, &format!("{prefix}/build/rand/{H}/out/gen.rs"), "x");
            write_at(&ws.repo, &format!("{prefix}/demo"), "x");
            write_at(&ws.repo, &format!("{prefix}/.cargo-lock"), "x");
            fs::create_dir_all(ws.repo.join(format!("{prefix}/examples")))
                .and_then(|()| fs::create_dir_all(ws.repo.join(format!("{prefix}/incremental/demo-1"))))
                .expect("mkdir");
        }
        fs::create_dir_all(ws.repo.join("target/tmp"))
            .and_then(|()| fs::create_dir_all(ws.repo.join("target/doc/demo")))
            .and_then(|()| fs::create_dir_all(ws.repo.join("target/nextest/ci")))
            .expect("mkdir");
        symlink("/", ws.repo.join("target/tmp/out")).expect("symlink");
        for path in ["target/CACHEDIR.TAG", "target/.rustc_info.json", "target/nextest/ci/junit.xml"] {
            write_at(&ws.repo, path, "x");
        }

        let out = ws.workspace(&["trim"]);
        assert_eq!(out.status.code(), Some(0), "{}", said(&out));
        assert!(said(&out).contains("workspace-cache: trimmed target to "), "{}", said(&out));
        let mut left = Vec::new();
        collect_files(&ws.repo.join("target"), &ws.repo, &mut left);
        left.sort();
        let mut want = vec!["target/.rustc_info.json".to_owned(), "target/CACHEDIR.TAG".to_owned()];
        for profile in ["ci", TRIPLE_PROFILE] {
            want.push(format!("target/{profile}/build/rand/{H}/fingerprint/lib-rand"));
            want.push(format!("target/{profile}/build/rand/{H}/out/gen.rs"));
        }
        want.sort();
        assert_eq!(left, want);
        for gone in ["target/doc", "target/nextest", "target/ci/examples", "target/ci/build/demo", "target/tmp/out"] {
            assert!(fs::symlink_metadata(ws.repo.join(gone)).is_err(), "{gone} is left");
        }
    }

    #[test]
    fn workspace_trim_with_broken_cargo_is_intact_and_usage_is_2() {
        let ws = Ws::new("workspace-trim-broken");
        ws.unit("ci", "demo", H, "bin-demo");
        ws.unit("ci", "rand", H, "lib-rand");
        ws.job.program("cargo", "exit 1");
        let out = ws.workspace(&["trim"]);
        assert_eq!(out.status.code(), Some(1), "{}", said(&out));
        assert!(said(&out).contains("cargo metadata"), "{}", said(&out));
        for kept in [format!("target/ci/build/demo/{H}/fingerprint/bin-demo"), format!("target/ci/build/rand/{H}/fingerprint/lib-rand")] {
            assert!(ws.repo.join(&kept).is_file(), "{kept} was deleted");
        }

        ws.job.program("cargo", CARGO_OK);
        drop(fs::remove_dir_all(ws.repo.join("target")));
        assert_eq!(ws.workspace(&["trim"]).status.code(), Some(0), "trim without a target");

        assert_eq!(ws.workspace(&["trim", "x"]).status.code(), Some(2), "trim took a directory");
        assert_eq!(ws.workspace(&["bogus", "x"]).status.code(), Some(2), "a bad mode was accepted");
        assert_eq!(ws.workspace(&["pack"]).status.code(), Some(2), "pack took no directory");
        assert_eq!(ws.workspace(&["unpack"]).status.code(), Some(2), "unpack took no directory");
        let out = ws
            .job
            .command(&["--tools-file", "tools.json", "--tool", "repo-rules", "workspace-cache", "trim"])
            .current_dir(&ws.repo)
            .stdin(Stdio::null())
            .output()
            .expect("run ci-setup");
        assert_eq!(out.status.code(), Some(2), "{}", said(&out));
        assert!(said(&out).contains("--tool"), "{}", said(&out));
    }
}

mod tools_cmd {
    use super::*;
    use std::process::{Output, Stdio};

    fn repo_with(job: &Job, tools_txt: &str, sums: &str) -> std::path::PathBuf {
        let repo = job.dir.join("tools-repo");
        fs::create_dir_all(repo.join("ci")).expect("mkdir ci");
        fs::write(repo.join("ci/tools.txt"), tools_txt).expect("write tools.txt");
        fs::write(repo.join("ci/tools.sha256"), sums).expect("write tools.sha256");
        repo
    }

    fn tools_at(job: &Job, repo: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut command = job.command(args);
        command.current_dir(repo).stdin(Stdio::null());
        for (name, value) in envs {
            command.env(name, value);
        }
        command.output().expect("run ci-setup")
    }

    fn combined(out: &Output) -> String {
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    }

    fn archive_with(dir: &Path, name: &str, script: &str) -> Vec<u8> {
        let stage = dir.join(format!("stage-{name}"));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage).expect("mkdir stage");
        let path = stage.join(name);
        fs::write(&path, script).expect("write tool");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        let out = Command::new("tar").args(["-czf", "-", "-C"]).arg(&stage).arg(name).output().expect("run tar");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_dir_all(&stage);
        out.stdout
    }

    fn actionlint_archive_name(version: &str) -> &'static str {
        match TARGET {
            Some("x86_64-unknown-linux-musl") => Box::leak(format!("actionlint_{version}_linux_amd64.tar.gz").into_boxed_str()),
            Some("aarch64-unknown-linux-musl") => Box::leak(format!("actionlint_{version}_linux_arm64.tar.gz").into_boxed_str()),
            Some("aarch64-apple-darwin") => Box::leak(format!("actionlint_{version}_darwin_arm64.tar.gz").into_boxed_str()),
            _ => "",
        }
    }

    #[test]
    fn tools_reads_versions_and_prints_installer_arguments() {
        let job = Job::new("tools-args");
        let repo = repo_with(
            &job,
            "# a comment\nrelease-plan 0.4.4 -\nlock-rules 0.5.1\nrepo-rules 0.4.0 repo-rules-crate\nshellcheck 0.11.0 -\ntypos 1.53.0 typos-cli\nactionlint 1.7.12 -\n",
            "",
        );
        let out = tools_at(&job, &repo, &["tools", "version", "release-plan"], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "0.4.4\n");

        let out = tools_at(&job, &repo, &["tools", "version", "missing"], &[]);
        assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
        assert!(String::from_utf8_lossy(&out.stdout).is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("missing is not in ci/tools.txt"), "{}", combined(&out));

        let out = tools_at(&job, &repo, &["tools", "install-action", "lock-rules", "repo-rules"], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "lock-rules@0.5.1,repo-rules@0.4.0\n");

        let out = tools_at(&job, &repo, &["tools", "binstall", "release-plan", "lock-rules", "repo-rules", "typos"], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "lock-rules@0.5.1 repo-rules-crate@0.4.0 typos-cli@1.53.0\n");

        // install-missing leaves shellcheck out only when the shellcheck on PATH is the pinned one.
        let shellcheck = job.dir.join("bin/shellcheck");
        for (script, want) in [
            ("echo 'version: 0.11.0'\n", "typos@1.53.0\n"),
            ("echo 'version: 0.10.0'\n", "shellcheck@0.11.0,typos@1.53.0\n"),
            ("exit 127\n", "shellcheck@0.11.0,typos@1.53.0\n"),
        ] {
            fs::write(&shellcheck, format!("#!/bin/sh\n{script}")).expect("write shellcheck");
            fs::set_permissions(&shellcheck, fs::Permissions::from_mode(0o755)).expect("chmod");
            let out = tools_at(&job, &repo, &["tools", "install-missing", "shellcheck", "typos"], &[]);
            assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{script}");
        }
    }

    #[test]
    fn tools_path_downloads_checks_and_caches_the_pinned_binary() {
        let Some(target) = TARGET else { return };
        let job = Job::new("tools-path");
        let archive = tool_archive("repo-rules", "0.4.0");
        let sum = sha256(&archive);
        let archive_name = format!("repo-rules-{target}-v0.4.0.tar.gz");
        let repo = repo_with(&job, "repo-rules 0.4.0 -\n", &format!("{sum}  {archive_name}\n"));
        job.release(&format!("tinkworks/repo-rules/releases/download/v0.4.0/{archive_name}"), archive);
        let pinned = job.dir.join("pinned");
        let envs = [("GITHUB_SERVER_URL", job.releases()), ("PINNED_DIR", pinned.to_str().expect("utf8").to_owned())];
        let env_refs = envs.iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>();

        let out = tools_at(&job, &repo, &["tools", "path", "tinkworks/repo-rules"], &env_refs);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        let path = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        assert!(path.starts_with(&pinned), "{path:?}");
        assert!(path.is_file() && fs::metadata(&path).expect("meta").permissions().mode() & 0o111 != 0, "{path:?}");
        let ran = Command::new(&path).output().expect("run pinned tool");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "repo-rules 0.4.0\n");
        // A bare name is the tinkworks release too, and the cached path is reused.
        let out = tools_at(&job, &repo, &["tools", "path", "repo-rules"], &env_refs);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), path.display().to_string());

        // A wrong checksum, a missing checksum, a failed download and a bad archive each fail without a binary.
        let bad_sum = "0".repeat(64);
        let repo_bad = repo_with(&job, "lock-rules 0.5.1 -\n", &format!("{bad_sum}  lock-rules-{target}-v0.5.1.tar.gz\n"));
        let archive = tool_archive("lock-rules", "0.5.1");
        job.release(&format!("tinkworks/lock-rules/releases/download/v0.5.1/lock-rules-{target}-v0.5.1.tar.gz"), archive);
        let empty = job.dir.join("pinned-bad");
        let env_bad = [("GITHUB_SERVER_URL", job.releases()), ("PINNED_DIR", empty.to_str().expect("utf8").to_owned())];
        let env_bad = env_bad.iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>();
        let out = tools_at(&job, &repo_bad, &["tools", "path", "tinkworks/lock-rules"], &env_bad);
        assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
        assert!(String::from_utf8_lossy(&out.stderr).contains("SHA-256"), "{}", combined(&out));
        assert!(String::from_utf8_lossy(&out.stdout).is_empty());
        assert!(!empty.exists() || fs::read_dir(&empty).expect("read pin dir").next().is_none());

        let repo_no_sum = repo_with(&job, "one-unit 0.3.1 -\n", "");
        let out = tools_at(&job, &repo_no_sum, &["tools", "path", "tinkworks/one-unit"], &env_bad);
        assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
        assert!(String::from_utf8_lossy(&out.stderr).contains("no SHA-256 for one-unit-"), "{}", combined(&out));

        let repo_missing = repo_with(&job, "repo-rules 9.9.9 -\n", &format!("{bad_sum}  repo-rules-{target}-v9.9.9.tar.gz\n"));
        let out = tools_at(&job, &repo_missing, &["tools", "path", "tinkworks/repo-rules"], &env_bad);
        assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
        assert!(String::from_utf8_lossy(&out.stderr).contains("could not download"), "{}", combined(&out));

        let bad_archive = b"not gzip".to_vec();
        let bad_sum = sha256(&bad_archive);
        let repo_tar = repo_with(&job, "one-unit 0.2.0 -\n", &format!("{bad_sum}  one-unit-{target}-v0.2.0.tar.gz\n"));
        job.release(&format!("tinkworks/one-unit/releases/download/v0.2.0/one-unit-{target}-v0.2.0.tar.gz"), bad_archive);
        let out = tools_at(&job, &repo_tar, &["tools", "path", "tinkworks/one-unit"], &env_bad);
        assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
        assert!(String::from_utf8_lossy(&out.stderr).contains("tar"), "{}", combined(&out));
    }

    #[test]
    fn tools_install_puts_the_binaries_on_the_github_path() {
        let Some(target) = TARGET else { return };
        let job = Job::new("tools-install");
        let mut sums = String::new();
        let rules = tool_archive("repo-rules", "0.4.0");
        let rules_name = format!("repo-rules-{target}-v0.4.0.tar.gz");
        sums.push_str(&format!("{}  {rules_name}\n", sha256(&rules)));
        job.release(&format!("tinkworks/repo-rules/releases/download/v0.4.0/{rules_name}"), rules);
        let lock = tool_archive("lock-rules", "0.5.1");
        let lock_name = format!("lock-rules-{target}-v0.5.1.tar.gz");
        sums.push_str(&format!("{}  {lock_name}\n", sha256(&lock)));
        job.release(&format!("tinkworks/lock-rules/releases/download/v0.5.1/{lock_name}"), lock);
        let actionlint = archive_with(&job.dir, "actionlint", "#!/bin/sh\necho 1.7.12\n");
        let actionlint_name = actionlint_archive_name("1.7.12").to_owned();
        assert_ne!(actionlint_name, "");
        sums.push_str(&format!("{}  {actionlint_name}\n", sha256(&actionlint)));
        job.release(&format!("rhysd/actionlint/releases/download/v1.7.12/{actionlint_name}"), actionlint);
        let repo = repo_with(&job, "repo-rules 0.4.0 -\nlock-rules 0.5.1 -\nactionlint 1.7.12 -\n", &sums);

        let out = tools_at(
            &job,
            &repo,
            &["tools", "install", "repo-rules", "lock-rules", "actionlint"],
            &[("GITHUB_SERVER_URL", job.releases().as_str())],
        );
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "repo-rules 0.4.0\nlock-rules 0.5.1\nactionlint 1.7.12\n");
        let added = job.path_additions();
        let dir = Path::new(added.trim());
        assert!(dir.is_absolute() && dir.starts_with(job.dir.join("temp")), "{added:?}");
        for name in ["repo-rules", "lock-rules", "actionlint"] {
            assert!(dir.join(name).is_file(), "{name} not in {dir:?}");
        }
        assert_eq!(later_step(&job, "repo-rules"), "repo-rules 0.4.0\n");
        assert_eq!(later_step(&job, "lock-rules"), "lock-rules 0.5.1\n");

        // An actionlint already at the pinned version is kept without downloading, even with a broken pin.
        fs::write(repo.join("ci/tools.sha256"), format!("{}  {actionlint_name}\n", "0".repeat(64))).expect("write sums");
        let out = tools_at(&job, &repo, &["tools", "install", "actionlint"], &[("GITHUB_SERVER_URL", job.releases().as_str())]);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "actionlint 1.7.12\n");

        // --dir installs elsewhere and adds that directory to GITHUB_PATH.
        let custom = job.dir.join("custom-bin");
        fs::write(repo.join("ci/tools.sha256"), &sums).expect("restore sums");
        fs::remove_file(job.dir.join("path")).expect("remove path");
        let out = tools_at(
            &job,
            &repo,
            &["tools", "install", "--dir", custom.to_str().expect("utf8"), "repo-rules"],
            &[("GITHUB_SERVER_URL", job.releases().as_str())],
        );
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        assert!(custom.join("repo-rules").is_file());
        assert_eq!(job.path_additions().trim(), custom.display().to_string());
    }

    #[test]
    fn new_subcommands_refuse_the_tool_input() {
        let job = Job::new("new-steps-tool-refusal");
        for args in [
            vec!["--tools-file", "tools.json", "--tool", "repo-rules", "tools", "version", "release-plan"],
            vec!["--tools-file", "tools.json", "--tool", "repo-rules", "apt", "cargo"],
            vec!["--tools-file", "tools.json", "--tool", "repo-rules", "services", "wait"],
            vec!["--tools-file", "tools.json", "--tool", "repo-rules", "runner", "macos", "macos-latest"],
        ] {
            let out = job.command(&args).stdin(Stdio::null()).output().expect("run ci-setup");
            assert_eq!(out.status.code(), Some(2), "{args:?}: {}", combined(&out));
            assert!(String::from_utf8_lossy(&out.stderr).contains("--tool"), "{args:?}: {}", combined(&out));
        }
    }
}

mod apt_cmd {
    use super::*;
    use std::process::{Output, Stdio};

    fn executable(path: &Path, text: &str) {
        fs::write(path, text).expect("write program");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    fn apt_setup(job: &Job) {
        executable(&job.dir.join("bin/sudo"), "#!/bin/sh\nexec \"$@\"\n");
        executable(
            &job.dir.join("bin/apt-get"),
            r#"#!/usr/bin/env bash
printf '%s|%s|%s\n' "${DEBIAN_FRONTEND:-}" "${NEEDRESTART_SUSPEND:-}" "$*" >>"$LOG"
case "$*" in
  *" update") exit "${UPDATE:-0}" ;;
esac
n=$(grep -c ' install ' "$LOG")
read -ra seq <<<"${INSTALLS:-0}"
i=$((n - 1)); ((i < ${#seq[@]})) || i=$((${#seq[@]} - 1))
exit "${seq[$i]}"
"#,
        );
    }

    fn apt_run(job: &Job, marker: &Path, log: &Path, packages: &[&str], installs: &str, update: &str) -> Output {
        let mut args = vec!["apt"];
        args.extend(packages.iter());
        job.command(&args)
            .env("LOG", log)
            .env("INSTALLS", installs)
            .env("UPDATE", update)
            .env("MAN_DB_AUTO_UPDATE", marker)
            .stdin(Stdio::null())
            .output()
            .expect("run ci-setup")
    }

    fn calls(log: &Path) -> Vec<String> {
        fs::read_to_string(log).unwrap_or_default().lines().map(ToOwned::to_owned).collect()
    }

    #[test]
    fn apt_installs_fast_and_retries_after_the_image_index() {
        let job = Job::new("apt-install");
        apt_setup(&job);
        let marker = job.dir.join("auto-update");
        let log = job.dir.join("log");

        fs::write(&marker, "").expect("marker");
        let out = apt_run(&job, &marker, &log, &["pkg-a", "pkg-b"], "0", "100");
        assert_eq!(out.status.code(), Some(0), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.starts_with("apt-install: pkg-a pkg-b in ") && said.ends_with(" s\n"), "{said}");
        assert!(!marker.exists(), "the man-db marker file was not removed");
        let first = calls(&log);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].starts_with("noninteractive|1|"), "{}", first[0]);
        for flag in ["-qq", "Dpkg::Use-Pty=0", "Dpkg::Options::=--force-unsafe-io"] {
            assert!(first[0].contains(flag), "missing {flag}: {}", first[0]);
        }
        assert!(first[0].contains(" install -y --no-install-recommends pkg-a pkg-b"), "{}", first[0]);

        // A failing unrelated source: update exits non-zero, the retry install works.
        fs::remove_file(&log).expect("clear log");
        let out = apt_run(&job, &marker, &log, &["pkg-a"], "1 0", "100");
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
        let seen = calls(&log);
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[0].contains(" install ") && seen[1].contains(" update") && seen[2].contains(" install "), "{seen:?}");

        // A package that can't be found: both installs fail, so the step fails.
        fs::remove_file(&log).expect("clear log");
        let out = apt_run(&job, &marker, &log, &["pkg-a"], "1 1", "0");
        assert_ne!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
        assert_eq!(calls(&log).len(), 3);

        // The first install working means no update.
        fs::remove_file(&log).expect("clear log");
        let out = apt_run(&job, &marker, &log, &["pkg-a"], "0", "100");
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
        let seen = calls(&log);
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(!seen[0].contains(" update"), "{seen:?}");

        let out = job.command(&["apt"]).stdin(Stdio::null()).output().expect("run ci-setup");
        assert_eq!(out.status.code(), Some(2), "no packages must be usage");
    }
}

mod services_cmd {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const FAKE_DOCKER: &str = r#"#!/usr/bin/env bash
t=$FAKE_DOCKER
case $1 in
  run)
    name=$4
    echo "$*" >"$t/args.$name"
    while [[ ! -e "$t/go" ]]; do
      [[ -d "$t" ]] || exit 1
      sleep 0.05
    done
    echo "pulled $name"
    exit "$(cat "$t/rc.$name" 2>/dev/null || echo 0)"
    ;;
  inspect) cat "$t/state.${4}" 2>/dev/null || echo running healthy ;;
  rm) echo "$3" >>"$t/removed" ;;
  logs) echo "log of $2" ;;
  cp) echo "$3" >>"$t/copied" ;;
  exec)
    if [[ "${*: -1}" == "SHOW ssl" ]]; then cat "$t/ssl.$4" 2>/dev/null || echo on; fi
    ;;
esac
"#;

    struct Svc {
        job: Job,
        fake: std::path::PathBuf,
        certs: std::path::PathBuf,
    }

    impl Svc {
        fn new(name: &str) -> Self {
            let job = Job::new(name);
            let fake = job.dir.join("fake");
            let certs = job.dir.join("certs");
            fs::create_dir_all(&fake).and_then(|()| fs::create_dir_all(&certs)).expect("mkdir");
            fs::write(job.dir.join("bin/docker"), FAKE_DOCKER).expect("write docker");
            fs::set_permissions(job.dir.join("bin/docker"), fs::Permissions::from_mode(0o755)).expect("chmod docker");
            fs::write(job.dir.join("bin/sleep"), "#!/bin/sh\nexit 0\n").expect("write sleep");
            fs::set_permissions(job.dir.join("bin/sleep"), fs::Permissions::from_mode(0o755)).expect("chmod sleep");
            Self { job, fake, certs }
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = self.job.command(args);
            command
                .env("FAKE_DOCKER", &self.fake)
                .env("RUNNER_TEMP", &self.fake)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
        }

        fn reset(&self) {
            if self.fake.exists() {
                for entry in fs::read_dir(&self.fake).expect("read fake") {
                    let path = entry.expect("entry").path();
                    if path.is_dir() {
                        let _ = fs::remove_dir_all(path);
                    } else {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }

        fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
            let mut command = self.command(args);
            for (name, value) in envs {
                command.env(name, value);
            }
            command.output().expect("run services")
        }

        /// `services start`, failing if it waits for the backgrounded docker runs: a watchdog releases
        /// them after 5 s (a cap, not a measurement) and the test fails.
        fn start(&self, args: &[&str], envs: &[(&str, &str)]) -> (Option<i32>, String, bool) {
            let out_path = self.job.dir.join("start.out");
            let err_path = self.job.dir.join("start.err");
            let mut command = self.command(args);
            for (name, value) in envs {
                command.env(name, value);
            }
            let out_file = fs::File::create(&out_path).expect("create out");
            let err_file = fs::File::create(&err_path).expect("create err");
            let mut child = command.stdout(Stdio::from(out_file)).stderr(Stdio::from(err_file)).spawn().expect("spawn services start");
            let (tx, rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let status = child.wait().expect("wait");
                let _ = tx.send(status);
            });
            let (status, timed_out) = if let Ok(status) = rx.recv_timeout(Duration::from_secs(5)) {
                (status, false)
            } else {
                let _ = fs::write(self.fake.join("go"), "");
                (rx.recv().expect("the child ends after go"), true)
            };
            waiter.join().expect("waiter");
            let text =
                format!("{}{}", fs::read_to_string(&out_path).unwrap_or_default(), fs::read_to_string(&err_path).unwrap_or_default());
            (status.code(), text, timed_out)
        }

        fn release(&self, majors: &[&str]) {
            fs::write(self.fake.join("go"), "").expect("touch go");
            let state = self.fake.join("ci-services");
            let expected: Vec<String> =
                std::iter::once("ci-valkey".to_owned()).chain(majors.iter().map(|major| format!("ci-postgres-{major}"))).collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if expected.iter().all(|name| state.join(format!("{name}.rc")).is_file()) {
                    return;
                }
                std::thread::yield_now();
            }
            panic!("runs did not finish");
        }
    }

    #[test]
    fn services_start_returns_and_wait_checks_health() {
        let svc = Svc::new("services-basic");
        let (code, text, timed_out) = svc.start(&["services", "start", "15", "17"], &[]);
        assert!(!timed_out, "start held the step until the runs finished: {text}");
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(text, "services: starting postgres 15 17 and valkey/valkey:8\n");
        svc.release(&["15", "17"]);
        let out = svc.run(&["services", "wait"], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "services: healthy\n");
        for major in ["15", "17"] {
            let args = fs::read_to_string(svc.fake.join(format!("args.ci-postgres-{major}"))).expect("args");
            let args = args.trim_end();
            assert!(args.contains(&format!("-p 54{major}:5432 ")), "{args}");
            assert!(args.contains("pg_isready -U rb -h localhost"), "{args}");
            assert!(args.ends_with(&format!(" postgres:{major}")), "{args}");
        }
        let valkey = fs::read_to_string(svc.fake.join("args.ci-valkey")).expect("args");
        let valkey = valkey.trim_end();
        assert!(valkey.contains("-p 6379:6379 "), "{valkey}");
        assert!(valkey.ends_with(" valkey/valkey:8"), "{valkey}");
        let mut removed: Vec<String> =
            fs::read_to_string(svc.fake.join("removed")).expect("removed").lines().map(ToOwned::to_owned).collect();
        removed.sort();
        assert_eq!(removed, ["ci-postgres-15", "ci-postgres-17", "ci-valkey"]);
    }

    #[test]
    fn services_wait_fails_by_name_on_failed_unhealthy_stopped_and_deadline() {
        let svc = Svc::new("services-wait");
        // A failed run.
        fs::write(svc.fake.join("rc.ci-valkey"), "1\n").expect("rc");
        let (code, text, timed_out) = svc.start(&["services", "start", "15"], &[]);
        assert!(!timed_out && code == Some(0), "{text}");
        svc.release(&["15"]);
        let out = svc.run(&["services", "wait"], &[("SERVICES_WAIT", "20")]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("ci-valkey failed"), "{said}");
        assert!(said.contains("pulled ci-valkey"), "{said}");

        // Unhealthy.
        svc.reset();
        fs::write(svc.fake.join("state.ci-postgres-18"), "running unhealthy\n").expect("state");
        let (code, _text, timed_out) = svc.start(&["services", "start", "16", "18"], &[]);
        assert!(!timed_out && code == Some(0));
        svc.release(&["16", "18"]);
        let out = svc.run(&["services", "wait"], &[("SERVICES_WAIT", "20")]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("ci-postgres-18 unhealthy"), "{said}");

        // Stopped before its first health check.
        svc.reset();
        fs::write(svc.fake.join("state.ci-valkey"), "exited starting\n").expect("state");
        let (code, _text, timed_out) = svc.start(&["services", "start", "16"], &[]);
        assert!(!timed_out && code == Some(0));
        svc.release(&["16"]);
        let out = svc.run(&["services", "wait"], &[("SERVICES_WAIT", "20")]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("ci-valkey stopped"), "{said}");

        // Still starting at the deadline: fails, naming who.
        svc.reset();
        fs::write(svc.fake.join("state.ci-postgres-18"), "running starting\n").expect("state");
        let (code, _text, timed_out) = svc.start(&["services", "start", "17", "18"], &[]);
        assert!(!timed_out && code == Some(0));
        svc.release(&["17", "18"]);
        let out = svc.run(&["services", "wait"], &[("SERVICES_WAIT", "0")]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("not healthy after 0s: ci-postgres-18 (starting)"), "{said}");

        // Usage: SERVICES_WAIT must be whole seconds; wait and tls need a start first.
        let out = svc.run(&["services", "wait"], &[("SERVICES_WAIT", "2m")]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains("SERVICES_WAIT is whole seconds, not '2m'"), "{said}");
        fs::remove_dir_all(svc.fake.join("ci-services")).expect("remove state");
        for args in [
            vec!["services", "wait"],
            vec!["services", "tls", svc.certs.to_str().expect("utf8")],
            vec!["services", "start"],
            vec!["services", "start", "15 16"],
        ] {
            let out = svc.run(&args, &[]);
            assert_ne!(out.status.code(), Some(0), "{args:?}");
        }
    }

    #[test]
    fn services_tls_reaches_every_postgres_and_fails_when_ssl_stays_off() {
        let svc = Svc::new("services-tls");
        let certs = svc.certs.to_str().expect("utf8");
        let out = svc.run(&["services", "tls", certs], &[]);
        assert_ne!(out.status.code(), Some(0), "tls without a certificate must fail");
        fs::write(svc.certs.join("cert.pem"), "cert").expect("cert");
        fs::write(svc.certs.join("key.pem"), "key").expect("key");
        let (code, _text, timed_out) = svc.start(&["services", "start", "15", "18"], &[]);
        assert!(!timed_out && code == Some(0));
        svc.release(&["15", "18"]);
        let out = svc.run(&["services", "tls", certs], &[]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(0), "{said}");
        let mut copied: Vec<String> = fs::read_to_string(svc.fake.join("copied")).expect("copied").lines().map(ToOwned::to_owned).collect();
        copied.sort();
        assert_eq!(copied, ["ci-postgres-15:/var/lib/postgresql/tls", "ci-postgres-18:/var/lib/postgresql/tls"]);
        // ssl staying off fails, naming the server; the stand-in sleep makes the retries immediate.
        fs::write(svc.fake.join("ssl.ci-postgres-18"), "off\n").expect("ssl");
        let out = svc.run(&["services", "tls", certs], &[]);
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("ci-postgres-18 did not turn ssl on"), "{said}");
    }
}

mod runner_cmd {
    use super::*;
    use std::process::{Output, Stdio};

    type RunnerCase<'a> = (Vec<(&'a str, &'a str)>, &'a str, &'a str, bool);

    fn runner_run(cwd: &Path, out_file: &Path, envs: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ci-setup"));
        command.args(["runner", "macos", "macos-latest"]).current_dir(cwd).env("GITHUB_OUTPUT", out_file).stdin(Stdio::null());
        for (name, value) in envs {
            command.env(name, value);
        }
        command.output().expect("run runner")
    }

    #[test]
    fn runner_picks_the_pool_only_at_home_for_its_own_code() {
        let job = Job::new("runner");
        let repo = job.dir.join("repo");
        fs::create_dir_all(repo.join(".github")).expect("mkdir");
        fs::write(repo.join(".github/home-repository"), "home/repo\n").expect("write home");
        let out_file = job.dir.join("runner.out");
        let pool = r#"["self-hosted","macOS"]"#;
        let cases: Vec<RunnerCase<'_>> = vec![
            // No pool: hosted, silently, wherever it runs.
            (vec![("REPO", "home/repo")], r#"macos="macos-latest""#, "", true),
            (vec![("REPO", "someone/fork")], r#"macos="macos-latest""#, "", true),
            // The pool, at home, for the repository's own code.
            (vec![("POOL", pool), ("REPO", "home/repo")], r#"macos=["self-hosted","macOS"]"#, "::notice title=Runner pool::", true),
            (
                vec![("POOL", pool), ("REPO", "home/repo"), ("HEAD_REPO", "home/repo")],
                r#"macos=["self-hosted","macOS"]"#,
                "::notice title=Runner pool::",
                true,
            ),
            (
                vec![("POOL", r#" [ "self-hosted" , "macOS" ] "#), ("REPO", "home/repo")],
                r#"macos=["self-hosted","macOS"]"#,
                "::notice title=Runner pool::",
                true,
            ),
            // Transferred, renamed or forked with the variable set: hosted, with a warning naming both.
            (
                vec![("POOL", pool), ("REPO", "new-owner/repo")],
                r#"macos="macos-latest""#,
                "::warning title=Runner pool skipped::macos runs on macos-latest: the pool serves home/repo and this is new-owner/repo.",
                true,
            ),
            // A fork's pull request: hosted, with a notice.
            (
                vec![("POOL", pool), ("REPO", "home/repo"), ("HEAD_REPO", "someone/fork")],
                r#"macos="macos-latest""#,
                "::notice title=Runner pool skipped::macos runs on macos-latest: a pull request from someone/fork",
                true,
            ),
            // Default home comes from .github/home-repository, trimming whitespace.
            (vec![("POOL", pool), ("REPO", "home/repo")], r#"macos=["self-hosted","macOS"]"#, "::notice title=Runner pool::", true),
            // A malformed variable fails the job instead of guessing.
            (vec![("POOL", "self-hosted"), ("REPO", "home/repo")], "", "::error title=Runner pool::", true),
            (vec![("POOL", "[]"), ("REPO", "home/repo")], "", "::error title=Runner pool::", true),
            (vec![("POOL", r#"["self-hosted",1]"#), ("REPO", "home/repo")], "", "::error title=Runner pool::", true),
        ];
        for (index, (envs, want_out, want_stdout, spaced_home)) in cases.into_iter().enumerate() {
            let _ = fs::write(&out_file, "");
            let mut command_envs = envs.clone();
            // An empty HOME_REPO falls back to the file as the shell's :- does; one case has spaces around the name.
            let home = if spaced_home { " home/repo \n" } else { "home/repo\n" };
            fs::write(repo.join(".github/home-repository"), home).expect("write home");
            command_envs.push(("HOME_REPO", ""));
            let out = runner_run(&repo, &out_file, &command_envs);
            let got = fs::read_to_string(&out_file).unwrap_or_default();
            assert_eq!(got.trim_end_matches('\n'), want_out, "case {index}: {envs:?}: {}", String::from_utf8_lossy(&out.stderr));
            let printed = String::from_utf8_lossy(&out.stdout);
            assert!(printed.starts_with(want_stdout), "case {index}: got {printed:?}, want {want_stdout:?}");
            if want_out.is_empty() {
                assert_ne!(out.status.code(), Some(0), "case {index} should fail");
            } else {
                assert_eq!(out.status.code(), Some(0), "case {index}: {printed}");
            }
        }
        // Without GITHUB_OUTPUT the line goes to stdout.
        let out = Command::new(env!("CARGO_BIN_EXE_ci-setup"))
            .args(["runner", "macos", "macos-latest"])
            .current_dir(&repo)
            .env_remove("GITHUB_OUTPUT")
            .env_remove("POOL")
            .env("REPO", "home/repo")
            .stdin(Stdio::null())
            .output()
            .expect("run runner");
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "macos=\"macos-latest\"\n");
    }
}

#[test]
fn license_is_one_choice_everywhere() {
    let root = env!("CARGO_MANIFEST_DIR");
    let read = |f: &str| std::fs::read_to_string(format!("{root}/{f}")).unwrap();
    assert!(read("Cargo.toml").contains("license = \"FSL-1.1-ALv2\""));
    assert!(read("LICENSE-FSL.md").contains("Copyright 2026 Jason Pearson"));
    assert!(read("README.md").contains("FSL-1.1-ALv2"));
    for old in ["LICENSE-MIT", "LICENSE-APACHE", "LICENSE"] {
        assert!(!std::path::Path::new(&format!("{root}/{old}")).exists(), "{old}");
    }
}
