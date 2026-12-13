//! The two questions asked of GitHub: what a file is at a commit, and where a cache entry is.

use serde_json::{Value, json};
use ureq::Agent;

use crate::download::{Miss, refused, transport, with_retries};
use crate::failure::{Failure, Kind};
use crate::plan::Lookup;

/// Larger than any lockfile or answer.
const MOST: u64 = 64 * 1024 * 1024;

/// The repository's files, through the REST API: the cache keys are needed before git has the code.
pub(crate) struct Repo<'a> {
    pub(crate) agent: &'a Agent,
    pub(crate) api: &'a str,
    pub(crate) name: &'a str,
    pub(crate) sha: &'a str,
    pub(crate) token: Option<&'a str>,
}

impl Repo<'_> {
    pub(crate) fn file(&self, path: &str) -> Result<Vec<u8>, Failure> {
        let url = format!("{}/repos/{}/contents/{path}?ref={}", self.api, self.name, self.sha);
        let read = with_retries(|| {
            let mut get = self.agent.get(&url).header("Accept", "application/vnd.github.raw+json");
            if let Some(token) = self.token {
                get = get.header("Authorization", format!("Bearer {token}"));
            }
            let mut res = get.call().map_err(|e| transport(&e))?;
            match res.status().as_u16() {
                200 => res.body_mut().with_config().limit(MOST).read_to_vec().map_err(|e| transport(&e)),
                404 => Err(Miss::Final("it isn't there, or the token can't read it".to_owned())),
                status => Err(refused(status)),
            }
        });
        read.map_err(|why| Failure::new(Kind::KeyFile, format!("{path} at {}: {why}", self.sha)))
    }
}

/// GitHub's cache service, version 2, as `actions/cache` speaks to it.
pub(crate) struct Cache<'a> {
    pub(crate) agent: &'a Agent,
    pub(crate) url: &'a str,
    pub(crate) token: &'a str,
}

pub(crate) struct Found {
    pub(crate) key: String,
    /// Signed: whoever has it can read the entry. Never print it.
    pub(crate) url: String,
}

impl Cache<'_> {
    /// `None` is a miss: the service answered, and has no such entry.
    pub(crate) fn find(&self, lookup: &Lookup) -> Result<Option<Found>, Failure> {
        let url = format!("{}/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL", self.url.trim_end_matches('/'));
        let restore_keys: Vec<&str> = lookup.fallback.iter().map(String::as_str).collect();
        let ask = json!({"key": lookup.key, "restore_keys": restore_keys, "version": lookup.version}).to_string();
        let answer = with_retries(|| {
            let post = self.agent.post(&url).header("Content-Type", "application/json");
            let mut res = post.header("Authorization", format!("Bearer {}", self.token)).send(&ask).map_err(|e| transport(&e))?;
            match res.status().as_u16() {
                200 => {
                    let body = res.body_mut().with_config().limit(MOST).read_to_vec().map_err(|e| transport(&e))?;
                    found(&body).map_err(Miss::Retry)
                }
                status => Err(refused(status)),
            }
        });
        answer.map_err(|why| Failure::new(Kind::Cache, format!("looking up {}: {why}", lookup.key)))
    }
}

/// Reads the service's answer. It spells names with underscores today; protobuf's JSON allows both.
fn found(body: &[u8]) -> Result<Option<Found>, String> {
    let bad = || "the cache service's answer makes no sense".to_owned();
    let answer: Value = serde_json::from_slice(body).map_err(|_| bad())?;
    let text = |a: &str, b: &str| answer.get(a).or_else(|| answer.get(b)).and_then(Value::as_str);
    // protobuf leaves out a false `ok`.
    if !answer.is_object() || !answer.get("ok").is_none_or(Value::is_boolean) {
        return Err(bad());
    }
    if answer.get("ok") != Some(&Value::Bool(true)) {
        return Ok(None);
    }
    let key = text("matched_key", "matchedKey").ok_or_else(bad)?;
    let url = text("signed_download_url", "signedDownloadUrl").ok_or_else(bad)?;
    Ok(Some(Found { key: key.to_owned(), url: url.to_owned() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: &str) -> Result<Option<(String, String)>, String> {
        Ok(found(body.as_bytes())?.map(|f| (f.key, f.url)))
    }

    #[test]
    fn tells_a_hit_a_miss_and_nonsense_apart() {
        let hit = Ok(Some(("k".to_owned(), "https://x".to_owned())));
        assert_eq!(read(r#"{"ok":true,"signed_download_url":"https://x","matched_key":"k"}"#), hit);
        assert_eq!(read(r#"{"ok":true,"signedDownloadUrl":"https://x","matchedKey":"k"}"#), hit);
        for miss in [r#"{"ok":false,"signed_download_url":"","matched_key":""}"#, "{}"] {
            assert_eq!(read(miss), Ok(None), "{miss}");
        }
        for bad in ["", "<html>", "[]", r#"{"ok":"yes"}"#, r#"{"ok":true}"#, r#"{"ok":true,"matched_key":"k"}"#] {
            assert!(read(bad).is_err(), "{bad}");
        }
    }
}
