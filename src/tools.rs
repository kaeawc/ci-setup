//! `--tool`: the sibling tools that `tools.json` pins. Each is downloaded whole, checked against its SHA-256, unpacked
//! by the system's `tar` beside its place, and only then moved there under its name.

use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ring::digest::{SHA256, digest};
use serde_json::Value;
use ureq::Agent;

use crate::download::{Miss, refused, transport, with_retries};
use crate::failure::{Failure, Kind};
use crate::plan::hex;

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

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "1267e02e357532a09d7ca46c65b28d972ad8b78d56a5c42fd00df6cd7ec0744c";

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|&n| n.to_owned()).collect()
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
