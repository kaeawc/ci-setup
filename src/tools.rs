//! `--tool`: the sibling tools that `tools.json` pins. Each is downloaded whole, checked against its SHA-256, unpacked
//! by the system's `tar` beside its place, and only then moved there under its name.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use ring::digest::{SHA256, digest};
use serde_json::Value;
use ureq::Agent;

use crate::download::{Miss, refused, transport, with_retries};
use crate::failure::{Failure, Kind};
use crate::plan::hex;
use crate::say;

/// Larger than any tool's archive.
const MOST: u64 = 256 * 1024 * 1024;

pub(crate) use crate::target::TARGET;

/// One tool to get, as the pins name it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tool {
    pub(crate) name: String,
    pub(crate) version: String,
    url: String,
    sha256: String,
}

/// Reads the pins and finds every tool asked for in them. Each error is bad usage: nothing has been touched.
pub(crate) fn plan(pins: &Path, names: &[String]) -> Result<Vec<Tool>, String> {
    let what = pins.display();
    let text = fs::read_to_string(pins).map_err(|e| format!("{what}: {e}"))?;
    let target = TARGET.ok_or_else(|| format!("{what}: the tools have no build for this machine"))?;
    parse(&text, names, target).map_err(|why| format!("{what}: {why}"))
}

fn parse(text: &str, names: &[String], target: &str) -> Result<Vec<Tool>, String> {
    let pins: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    let releases = pins["releases"].as_str().filter(|r| safe(r));
    let releases = releases.ok_or("no https `releases` URL")?.trim_end_matches('/');
    let mut tools = Vec::new();
    for name in names {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(format!("{name:?} is not a tool's name"));
        }
        if tools.iter().any(|tool: &Tool| &tool.name == name) {
            continue;
        }
        let pin = &pins["tools"][name.as_str()];
        if pin.is_null() {
            return Err(format!("pins no tool {name}"));
        }
        let version =
            pin["version"].as_str().filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)));
        let version = version.ok_or_else(|| format!("{name} has no version"))?;
        let sha256 = pin["sha256"][target].as_str().filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let sha256 = sha256.ok_or_else(|| format!("{name} {version} has no SHA-256 for {target}"))?;
        let url = format!("{releases}/{name}/releases/download/v{version}/{name}-{target}-v{version}.tar.gz");
        tools.push(Tool { name: name.clone(), version: version.to_owned(), url, sha256: sha256.to_owned() });
    }
    Ok(tools)
}

/// Archives come over https. Plain http only to this machine itself, where nothing is on the way: that is how the
/// tests' fake GitHub is reached, and nothing on a network can be.
fn safe(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else { return url.starts_with("https://") };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let name =
        host.strip_prefix('[').and_then(|h| h.split_once(']')).map_or_else(|| host.split(':').next().unwrap_or_default(), |(h, _)| h);
    matches!(name, "127.0.0.1" | "::1" | "localhost")
}

/// Downloads a tool, checks it, and puts it in `dir` under its name. Says its version and size.
pub(crate) fn install(agent: &Agent, tool: &Tool, dir: &Path) -> Result<String, Failure> {
    let archive =
        download(agent, &tool.url).map_err(|why| Failure::new(Kind::Tool, format!("downloading {} {}: {why}", tool.name, tool.version)))?;
    let actual = hex(digest(&SHA256, &archive).as_ref());
    if actual != tool.sha256 {
        return Err(Failure::new(
            Kind::Tool,
            format!("{} {} has SHA-256 {actual}, not the pinned {}", tool.name, tool.version, tool.sha256),
        ));
    }
    // A tool that can't be put in place is a tool's failure, not the machine's: the step must not look like another's.
    let disk = |e: std::io::Error| Failure::new(Kind::Tool, format!("{}: {e}", dir.display()));
    fs::create_dir_all(dir).map_err(disk)?;
    let stage = dir.join(format!(".{}-{}", tool.name, std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir(&stage).map_err(disk)?;
    let moved = untar(&archive, &stage).and_then(|()| {
        let unpacked = stage.join(&tool.name);
        if !fs::symlink_metadata(&unpacked).is_ok_and(|m| m.is_file()) {
            return Err(Failure::new(Kind::Tool, format!("{} {}: the archive has no file {0}", tool.name, tool.version)));
        }
        fs::rename(&unpacked, dir.join(&tool.name)).map_err(disk)
    });
    let _ = fs::remove_dir_all(&stage);
    moved?;
    Ok(format!("{}, {} MB", tool.version, (archive.len() as u64).div_ceil(1_000_000)))
}

/// Where the tools go: one directory, for the `PATH` of later steps.
pub(crate) fn dir(runner_temp: &str) -> PathBuf {
    Path::new(runner_temp).join("ci-setup-tools")
}

fn download(agent: &Agent, url: &str) -> Result<Vec<u8>, String> {
    with_retries(|| {
        let res = agent.get(url).call().map_err(|e| transport(&e))?;
        if res.status().as_u16() != 200 {
            return Err(refused(res.status().as_u16()));
        }
        let mut bytes = Vec::new();
        let read = res.into_body().into_reader().take(MOST + 1).read_to_end(&mut bytes);
        match read {
            Ok(_) if bytes.len() as u64 > MOST => Err(Miss::Final(format!("larger than {} MB", MOST >> 20))),
            Ok(_) => Ok(bytes),
            Err(e) => Err(Miss::Retry(format!("the connection ended after {} bytes: {e}", bytes.len()))),
        }
    })
}

/// `tar -xzf -`, as the action unpacks ci-setup itself.
fn untar(archive: &[u8], into: &Path) -> Result<(), Failure> {
    let failed = |why: String| Failure::new(Kind::Tool, format!("tar: {why}"));
    let mut tar = Command::new("tar");
    tar.args(["-xzf", "-", "-C"]).arg(into).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = tar.spawn().map_err(|e| failed(e.to_string()))?;
    let written = child.stdin.take().map(|mut stdin| stdin.write_all(archive));
    let out = child.wait_with_output().map_err(|e| failed(e.to_string()))?;
    if !out.status.success() {
        return Err(failed(format!("{}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())));
    }
    match written {
        Some(Err(e)) => Err(failed(e.to_string())),
        _ => Ok(()),
    }
}

/// One line of `ci/tools.txt`: the tool's name, its pinned version and, when given, the crate
/// `cargo binstall` installs it as (a `-` means not through binstall).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pin {
    name: String,
    version: String,
    crate_name: Option<String>,
}

const VERSIONS: &str = "ci/tools.txt";
const SUMS: &str = "ci/tools.sha256";

fn parse_versions(text: &str) -> Result<Vec<Pin>, String> {
    let mut pins = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(name), Some(version)) = (fields.next(), fields.next()) else {
            return Err(format!("line {}: expected `<tool> <version> [crate|-]`", number + 1));
        };
        pins.push(Pin { name: name.to_owned(), version: version.to_owned(), crate_name: fields.next().map(str::to_owned) });
    }
    Ok(pins)
}

fn read_versions() -> Result<Vec<Pin>, String> {
    let path = Path::new(VERSIONS);
    let text = fs::read_to_string(path).map_err(|e| format!("{VERSIONS}: {e}"))?;
    parse_versions(&text).map_err(|why| format!("{VERSIONS}: {why}"))
}

fn find_pin<'a>(pins: &'a [Pin], tool: &str) -> Result<&'a Pin, String> {
    pins.iter().find(|pin| pin.name == tool).ok_or_else(|| format!("{tool} is not in {VERSIONS}"))
}

fn read_sums() -> Result<Vec<(String, String)>, String> {
    let path = Path::new(SUMS);
    let text = fs::read_to_string(path).map_err(|e| format!("{SUMS}: {e}"))?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let mut fields = line.split_whitespace();
            Some((fields.next()?.to_owned(), fields.next()?.to_owned()))
        })
        .collect())
}

fn pinned_sum<'a>(sums: &'a [(String, String)], archive: &str) -> Option<&'a str> {
    sums.iter().find(|(_, name)| name == archive).map(|(sha, _)| sha.as_str())
}

/// The release server releases live on: `$GITHUB_SERVER_URL` (github.com in Actions), overridden
/// in the tests by this machine's fake GitHub.
fn github_server() -> String {
    env::var("GITHUB_SERVER_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://github.com".to_owned())
        .trim_end_matches('/')
        .to_owned()
}

struct Archive {
    name: String,
    file: String,
    url: String,
    want: String,
}

/// A tinkworks tool's pinned archive: `<name>-<target>-v<version>.tar.gz` from its release, with
/// its SHA-256 from `ci/tools.sha256`.
fn asset_for_tool(owner: &str, name: &str, version: &str, sums: &[(String, String)]) -> Result<Archive, String> {
    let target = TARGET.ok_or_else(|| "no prebuilt binary for this machine".to_owned())?;
    let archive = format!("{name}-{target}-v{version}.tar.gz");
    let want = pinned_sum(sums, &archive).ok_or_else(|| format!("{name}: no SHA-256 for {archive} in {SUMS}"))?.to_owned();
    let url = format!("{}/{owner}/{name}/releases/download/v{version}/{archive}", github_server());
    Ok(Archive { name: name.to_owned(), file: archive, url, want })
}

/// Actionlint is one more pinned tool, released from rhysd/actionlint with its own archive names:
/// `actionlint_<version>_<os>_<arch>.tar.gz`.
fn asset_for_actionlint(version: &str, sums: &[(String, String)]) -> Result<Archive, String> {
    let (os, arch) = match TARGET {
        Some("x86_64-unknown-linux-musl") => ("linux", "amd64"),
        Some("aarch64-unknown-linux-musl") => ("linux", "arm64"),
        Some("aarch64-apple-darwin") => ("darwin", "arm64"),
        _ => return Err("actionlint: no pinned build for this machine".to_owned()),
    };
    let archive = format!("actionlint_{version}_{os}_{arch}.tar.gz");
    let want = pinned_sum(sums, &archive).ok_or_else(|| format!("actionlint: no SHA-256 for {archive} in {SUMS}"))?.to_owned();
    let url = format!("{}/rhysd/actionlint/releases/download/v{version}/{archive}", github_server());
    Ok(Archive { name: "actionlint".to_owned(), file: archive, url, want })
}

fn fetch_verified(agent: &Agent, asset: &Archive) -> Result<Vec<u8>, String> {
    if !safe(&asset.url) {
        return Err(format!("{}: {:?} is not an https release URL", asset.name, asset.url));
    }
    let bytes = download(agent, &asset.url).map_err(|why| format!("{}: could not download {}: {why}", asset.name, asset.file))?;
    let actual = hex(digest(&SHA256, &bytes).as_ref());
    if actual != asset.want {
        return Err(format!("{}: SHA-256 {actual}, expected {}", asset.file, asset.want));
    }
    Ok(bytes)
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Downloads, checks and unpacks `asset`, and moves its one binary to `dest`.
fn install_to(agent: &Agent, asset: &Archive, dest: &Path) -> Result<(), String> {
    let parent = dest.parent().ok_or_else(|| format!("{}: no parent directory", dest.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let stage = parent.join(format!(".{}-{}", asset.name, std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    let result = (|| -> Result<(), String> {
        let bytes = fetch_verified(agent, asset)?;
        untar(&bytes, &stage).map_err(|f| f.to_string())?;
        let unpacked = stage.join(&asset.name);
        if !fs::symlink_metadata(&unpacked).is_ok_and(|meta| meta.is_file()) {
            return Err(format!("{}: the archive has no file {}", asset.name, asset.name));
        }
        fs::rename(&unpacked, dest).map_err(|e| format!("{}: {e}", dest.display()))
    })();
    let _ = fs::remove_dir_all(&stage);
    result
}

/// `OWNER/NAME` gives both; a bare name uses tinkworks as the release owner.
fn tool_spec(tool: &str) -> Result<(String, String), String> {
    let (owner, name) = tool.split_once('/').map_or(("tinkworks", tool), |(owner, name)| (owner, name));
    let valid_owner = !owner.is_empty() && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let valid_name = !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid_owner || !valid_name {
        return Err(format!("{tool:?} is not an `owner/name` or tool name"));
    }
    Ok((owner.to_owned(), name.to_owned()))
}

fn absolute(dir: PathBuf) -> Result<PathBuf, String> {
    if dir.is_absolute() { Ok(dir) } else { env::current_dir().map(|cwd| cwd.join(&dir)).map_err(|e| format!("{}: {e}", dir.display())) }
}

fn pinned_dir() -> Result<PathBuf, String> {
    let dir = env::var_os("PINNED_DIR").filter(|value| !value.is_empty()).map_or_else(|| PathBuf::from("target/tools"), PathBuf::from);
    absolute(dir)
}

fn install_dir(arg: Option<&Path>) -> Result<PathBuf, String> {
    let dir = if let Some(dir) = arg {
        dir.to_owned()
    } else if let Some(pinned) = env::var_os("PINNED_DIR").filter(|value| !value.is_empty()) {
        PathBuf::from(pinned)
    } else if let Some(temp) = env::var_os("RUNNER_TEMP").filter(|value| !value.is_empty()) {
        PathBuf::from(temp).join("ci-setup-tools")
    } else {
        PathBuf::from("target/tools")
    };
    absolute(dir)
}

fn installed_shellcheck_version() -> Option<String> {
    let out = Command::new("shellcheck").arg("-V").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    text.lines().find_map(|line| line.trim().strip_prefix("version:").map(|version| version.trim().to_owned()))
}

fn actionlint_matches(dir: &Path, version: &str) -> bool {
    let binary = dir.join("actionlint");
    Command::new(&binary)
        .arg("-version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .is_some_and(|text| text.lines().next().is_some_and(|line| line.trim() == version))
}

/// `ci-setup tools`: reads `ci/tools.txt` and `ci/tools.sha256` from the current directory. The
/// installer-argument commands print their answer for the caller; `path` prints one checked binary's
/// path, and `install` downloads checked binaries into a directory and adds that directory to
/// `$GITHUB_PATH` when set. Exit codes: 0 done, 1 a tool or pin failed, 2 bad usage (clap).
pub(crate) fn run_command(command: &crate::ToolCommand) -> ExitCode {
    match command {
        crate::ToolCommand::Version { tool } => match read_versions().and_then(|pins| Ok(find_pin(&pins, tool)?.version.clone())) {
            Ok(version) => {
                print_line(&version);
                ExitCode::SUCCESS
            }
            Err(why) => fail(&why),
        },
        crate::ToolCommand::InstallAction { tools } => match install_list(tools, false) {
            Ok(list) => {
                print_line(&list);
                ExitCode::SUCCESS
            }
            Err(why) => fail(&why),
        },
        crate::ToolCommand::InstallMissing { tools } => match install_list(tools, true) {
            Ok(list) => {
                print_line(&list);
                ExitCode::SUCCESS
            }
            Err(why) => fail(&why),
        },
        crate::ToolCommand::Binstall { tools } => match binstall_list(tools) {
            Ok(list) => {
                print_line(&list);
                ExitCode::SUCCESS
            }
            Err(why) => fail(&why),
        },
        crate::ToolCommand::Path { tool } => match tool_path(tool) {
            Ok(path) => {
                print_line(&path.display().to_string());
                ExitCode::SUCCESS
            }
            Err(why) => fail(&why),
        },
        crate::ToolCommand::Install { dir, tools } => match install_command(dir.as_deref(), tools) {
            Ok(()) => ExitCode::SUCCESS,
            Err(why) => fail(&why),
        },
    }
}

fn install_list(tools: &[String], missing: bool) -> Result<String, String> {
    let pins = read_versions()?;
    let mut out = Vec::new();
    let shellcheck = if missing { installed_shellcheck_version() } else { None };
    for tool in tools {
        let pin = find_pin(&pins, tool)?;
        if missing && pin.name == "shellcheck" && shellcheck.as_deref() == Some(pin.version.as_str()) {
            continue;
        }
        out.push(format!("{}@{}", pin.name, pin.version));
    }
    Ok(out.join(","))
}

fn binstall_list(tools: &[String]) -> Result<String, String> {
    let pins = read_versions()?;
    let mut out = Vec::new();
    for tool in tools {
        let pin = find_pin(&pins, tool)?;
        match pin.crate_name.as_deref() {
            Some("-") => {}
            Some(crate_name) => out.push(format!("{crate_name}@{}", pin.version)),
            None => out.push(format!("{}@{}", pin.name, pin.version)),
        }
    }
    Ok(out.join(" "))
}

fn tool_path(tool: &str) -> Result<PathBuf, String> {
    let (owner, name) = tool_spec(tool)?;
    let pins = read_versions()?;
    let pin = find_pin(&pins, &name)?;
    let sums = read_sums()?;
    let asset = asset_for_tool(&owner, &name, &pin.version, &sums)?;
    let dir = pinned_dir()?;
    let bin = dir.join(format!("{name}-{}", asset.want));
    if !executable(&bin) {
        let agent = crate::download::agent();
        install_to(&agent, &asset, &bin)?;
    }
    Ok(bin)
}

fn install_command(dir: Option<&Path>, tools: &[String]) -> Result<(), String> {
    let pins = read_versions()?;
    let sums = read_sums()?;
    let dir = install_dir(dir)?;
    let agent = crate::download::agent();
    let mut outputs = Vec::new();
    for tool in tools {
        let (owner, name) = tool_spec(tool)?;
        let pin = find_pin(&pins, &name)?;
        if name == "actionlint" && actionlint_matches(&dir, &pin.version) {
            outputs.push(format!("actionlint {}", pin.version));
            continue;
        }
        let asset = if name == "actionlint" {
            asset_for_actionlint(&pin.version, &sums)?
        } else {
            asset_for_tool(&owner, &name, &pin.version, &sums)?
        };
        install_to(&agent, &asset, &dir.join(&name))?;
        outputs.push(format!("{name} {}", pin.version));
    }
    for line in outputs {
        print_line(&line);
    }
    if let Some(path) = env::var_os("GITHUB_PATH").filter(|value| !value.is_empty()) {
        let line = format!("{}\n", dir.display());
        let written = OpenOptions::new().append(true).create(true).open(&path).and_then(|mut f| f.write_all(line.as_bytes()));
        written.map_err(|e| format!("{}: {e}", Path::new(&path).display()))?;
    }
    Ok(())
}

fn fail(why: &str) -> ExitCode {
    say::log(&format!("tools: {why}"));
    ExitCode::from(1)
}

#[expect(clippy::print_stdout, reason = "the tools commands print their answer for the caller, as tools.sh and pinned-binary.sh did")]
fn print_line(text: &str) {
    println!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "1267e02e357532a09d7ca46c65b28d972ad8b78d56a5c42fd00df6cd7ec0744c";

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|&n| n.to_owned()).collect()
    }

    #[test]
    fn ci_tools_versions_parse_and_names_are_checked() {
        let pins =
            parse_versions("# comment\n\nrelease-plan 0.4.4 -\nlock-rules 0.5.1\nrepo-rules 0.4.0 repo-rules-crate\n").expect("pins");
        assert_eq!(
            pins,
            [
                Pin { name: "release-plan".into(), version: "0.4.4".into(), crate_name: Some("-".into()) },
                Pin { name: "lock-rules".into(), version: "0.5.1".into(), crate_name: None },
                Pin { name: "repo-rules".into(), version: "0.4.0".into(), crate_name: Some("repo-rules-crate".into()) },
            ]
        );
        assert!(parse_versions("only-one-field\n").is_err());
        assert_eq!(tool_spec("tinkworks/repo-rules").expect("owner/name"), ("tinkworks".to_owned(), "repo-rules".to_owned()));
        assert_eq!(tool_spec("repo-rules").expect("bare name"), ("tinkworks".to_owned(), "repo-rules".to_owned()));
        for bad in ["", "tinkworks/", "/repo-rules", "tinkworks/../x", "tink works/repo", "tinkworks/Repo"] {
            assert!(tool_spec(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_each_tools_archive_as_its_release_does() {
        let pins = format!(
            r#"{{"releases": "https://github.com/tinkworks/", "tools": {{"repo-rules": {{"version": "0.3.0", "sha256": {{"aarch64-apple-darwin": "{SUM}"}}}}}}}}"#
        );
        let tools = parse(&pins, &names(&["repo-rules", "repo-rules"]), "aarch64-apple-darwin").expect("pins");
        let url = "https://github.com/tinkworks/repo-rules/releases/download/v0.3.0/repo-rules-aarch64-apple-darwin-v0.3.0.tar.gz";
        assert_eq!(tools, [Tool { name: "repo-rules".into(), version: "0.3.0".into(), url: url.into(), sha256: SUM.into() }]);
        assert_eq!(parse(&pins, &[], "aarch64-apple-darwin"), Ok(vec![]));
    }

    #[test]
    fn refuses_what_it_cant_trust() {
        let pin = |version: &str, sum: &str| {
            format!(r#"{{"releases": "https://x", "tools": {{"t": {{"version": "{version}", "sha256": {{"x": "{sum}"}}}}}}}}"#)
        };
        let t = names(&["t"]);
        assert!(parse(&pin("1.0.0", SUM), &t, "x").is_ok());
        assert!(parse(&pin("1.0.0", &SUM.to_uppercase()), &t, "x").is_err());
        assert!(parse(&pin("1.0.0", &SUM[1..]), &t, "x").is_err());
        assert!(parse(&pin("../1", SUM), &t, "x").is_err());
        assert!(parse(&pin("", SUM), &t, "x").is_err());
        assert!(parse(&pin("1.0.0", SUM), &t, "y").is_err());
        assert!(parse(&pin("1.0.0", SUM), &names(&["T"]), "x").is_err());
        assert!(parse(&pin("1.0.0", SUM).replace("https://x", "file:///x"), &t, "x").is_err());
        for url in ["http://x", "http://127.0.0.1.x/", "http://localhost@x/", "http://x/@localhost", "ftp://127.0.0.1", "https:/x"] {
            assert!(parse(&pin("1.0.0", SUM).replace("https://x", url), &t, "x").is_err(), "{url}");
        }
        for url in ["https://x", "http://127.0.0.1:8080/releases", "http://localhost/r", "http://[::1]:1/r", "http://u@localhost:2"] {
            assert!(parse(&pin("1.0.0", SUM).replace("https://x", url), &t, "x").is_ok(), "{url}");
        }
    }

    /// The pins this commit ships: every tool for every machine the action runs on.
    #[test]
    fn tools_json_pins_every_tool_for_every_target() {
        let text = include_str!("../tools.json");
        let pins: Value = serde_json::from_str(text).expect("JSON");
        let listed: Vec<String> = pins["tools"].as_object().expect("tools").keys().cloned().collect();
        assert_eq!(listed, names(&["ci-verdict", "lock-rules", "one-unit", "release-plan", "repo-rules"]));
        for target in ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin"] {
            assert_eq!(parse(text, &listed, target).expect("pins").len(), listed.len());
        }
        assert_eq!(pins["releases"], "https://github.com/tinkworks");
    }
}
