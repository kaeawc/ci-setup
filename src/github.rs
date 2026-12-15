//! The questions asked of GitHub: what the files are at a commit, and where a cache entry is.

use serde_json::{Value, json};
use ureq::{Agent, Body, http::Response};

use crate::caches::Entry as CacheEntry;
use crate::download::{Miss, refused, transport, with_retries};
use crate::failure::{Failure, Kind};
use crate::plan::{self, Lookup};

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

/// What the dependencies' key needs to know of the repository's files.
pub(crate) struct Inputs {
    /// Says what `Cargo.lock` is: git's id for it.
    pub(crate) lockfile: String,
    /// `plan::manifests` of all files, or of the top directory's.
    pub(crate) manifests: String,
    /// GitHub didn't list the whole repository, so only the top directory counts.
    pub(crate) only_top: bool,
}

impl Repo<'_> {
    pub(crate) fn file(&self, path: &str) -> Result<Vec<u8>, Failure> {
        self.get(&format!("contents/{path}?ref={}", self.sha), path)
    }

    /// One request, however many files there are: git's ids stand for what is in them. Two when the repository
    /// is too large for GitHub to list whole (100,000 files or 7 MB of names).
    pub(crate) fn inputs(&self) -> Result<Inputs, Failure> {
        let list = |how: &str| {
            let body = self.get(&format!("git/trees/{}{how}", self.sha), "the list of files")?;
            let bad = || Failure::new(Kind::Cache, "the list of files makes no sense");
            let answer: Value = serde_json::from_slice(&body).map_err(|_| bad())?;
            answer.get("tree").is_some_and(Value::is_array).then_some(answer).ok_or_else(bad)
        };
        let mut answer = list("?recursive=1")?;
        let only_top = answer["truncated"] == true;
        if only_top {
            answer = list("")?;
        }
        let files = answer["tree"].as_array().into_iter().flatten().filter(|f| only_top || f["type"] == "blob");
        let files: Vec<_> = files.filter_map(|f| Some((f["path"].as_str()?, f["sha"].as_str()?, f["mode"].as_str()?))).collect();
        let lockfile = match files.iter().find(|(path, ..)| *path == "Cargo.lock") {
            // A symlink's id says only where it leads. The API follows it.
            Some((.., "120000")) => plan::hash_files(&[&self.file("Cargo.lock")?]),
            Some((_, id, _)) => (*id).to_owned(),
            None => return Err(Failure::new(Kind::KeyFile, format!("Cargo.lock at {}: it isn't there", self.sha))),
        };
        Ok(Inputs { lockfile, manifests: plan::manifests(files.iter().map(|(path, id, _)| (*path, *id))), only_top })
    }

    /// `what` is for the message.
    fn get(&self, path: &str, what: &str) -> Result<Vec<u8>, Failure> {
        let url = format!("{}/repos/{}/{path}", self.api, self.name);
        let mut kind = Kind::KeyFile;
        let read = with_retries(|| {
            let mut get = self.agent.get(&url).header("Accept", "application/vnd.github.raw+json");
            if let Some(token) = self.token {
                get = get.header("Authorization", format!("Bearer {token}"));
            }
            let read = get.call().map_err(|e| transport(&e)).and_then(|mut res| match res.status().as_u16() {
                200 => res.body_mut().with_config().limit(MOST).read_to_vec().map_err(|e| transport(&e)),
                404 => Err(Miss::Final("it isn't there, or the token can't read it".to_owned())),
                403 if limited(&mut res) => Err(Miss::Retry("the server answered 403: too many requests".to_owned())),
                status => Err(refused(status)),
            });
            // GitHub's trouble, not the commit's.
            kind = if matches!(read, Err(Miss::Retry(_))) { Kind::Cache } else { Kind::KeyFile };
            read
        });
        read.map_err(|why| Failure::new(kind, format!("{what} at {}: {why}", self.sha)))
    }
}

/// The git data API, for `pin`: reading refs, tags, commits, trees and a raw file, and making a tree and a
/// commit. The token goes only in the Authorization header, and is never printed.
pub(crate) struct GitData<'a> {
    pub(crate) agent: &'a Agent,
    pub(crate) api: &'a str,
    pub(crate) name: &'a str,
    pub(crate) token: Option<&'a str>,
}

impl GitData<'_> {
    /// One GET under `repos/<name>/`, its body.
    pub(crate) fn get(&self, path: &str, accept: &str) -> Result<Vec<u8>, String> {
        let url = format!("{}/repos/{}/{}", self.api.trim_end_matches('/'), self.name, path);
        with_retries(|| {
            let mut get = self.agent.get(&url).header("Accept", accept);
            if let Some(token) = self.token {
                get = get.header("Authorization", format!("Bearer {token}"));
            }
            let mut res = get.call().map_err(|e| transport(&e))?;
            match res.status().as_u16() {
                200 => res.body_mut().with_config().limit(MOST).read_to_vec().map_err(|e| transport(&e)),
                404 => Err(Miss::Final("it isn't there, or the token can't read it".to_owned())),
                403 if limited(&mut res) => Err(Miss::Retry("the server answered 403: too many requests".to_owned())),
                status => Err(refused(status)),
            }
        })
    }

    /// One POST of a JSON body under `repos/<name>/`, its body's answer: GitHub makes a tree or a commit with
    /// 201, and reads one with 200.
    pub(crate) fn post(&self, path: &str, body: &str) -> Result<Vec<u8>, String> {
        let url = format!("{}/repos/{}/{}", self.api.trim_end_matches('/'), self.name, path);
        with_retries(|| {
            let mut post = self.agent.post(&url).header("Accept", "application/vnd.github+json").header("Content-Type", "application/json");
            if let Some(token) = self.token {
                post = post.header("Authorization", format!("Bearer {token}"));
            }
            let mut res = post.send(body).map_err(|e| transport(&e))?;
            match res.status().as_u16() {
                200 | 201 => res.body_mut().with_config().limit(MOST).read_to_vec().map_err(|e| transport(&e)),
                403 if limited(&mut res) => Err(Miss::Retry("the server answered 403: too many requests".to_owned())),
                status => Err(refused(status)),
            }
        })
    }
}

/// The repository's Actions caches, through the REST API: listing them whole, and deleting one by id.
/// The token goes only in the Authorization header, and is never printed.
pub(crate) struct ActionCaches<'a> {
    pub(crate) agent: &'a Agent,
    pub(crate) api: &'a str,
    pub(crate) name: &'a str,
    pub(crate) token: Option<&'a str>,
}

impl ActionCaches<'_> {
    /// Every entry, page by page until an empty one. All pages are read before anything is
    /// deleted on the strength of the list, so a failed page fails here and deletes nothing.
    pub(crate) fn list(&self) -> Result<Vec<CacheEntry>, Failure> {
        let mut entries = Vec::new();
        let mut page = 1_u64;
        loop {
            let url = format!("{}/repos/{}/actions/caches?per_page=100&page={page}", self.api.trim_end_matches('/'), self.name);
            let body = with_retries(|| {
                let mut get = self.agent.get(&url).header("Accept", "application/vnd.github+json");
                if let Some(token) = self.token {
                    get = get.header("Authorization", format!("Bearer {token}"));
                }
                let res = get.call().map_err(|e| transport(&e))?;
                match res.status().as_u16() {
                    200 => {
                        let mut res = res;
                        res.body_mut().with_config().limit(MOST).read_to_vec().map_err(|e| transport(&e))
                    }
                    403 => {
                        let mut res = res;
                        if limited(&mut res) {
                            Err(Miss::Retry("the server answered 403: too many requests".to_owned()))
                        } else {
                            Err(refused(403))
                        }
                    }
                    status => Err(refused(status)),
                }
            })
            .map_err(|why| Failure::new(Kind::Cache, format!("listing the Actions caches (page {page}): {why}")))?;
            let page_entries = cache_page(&body)?;
            if page_entries.is_empty() {
                return Ok(entries);
            }
            entries.extend(page_entries);
            page += 1;
        }
    }

    /// Deletes one entry by id. Anything but the 204 GitHub answers is an error.
    pub(crate) fn delete(&self, id: u64) -> Result<(), Failure> {
        let url = format!("{}/repos/{}/actions/caches/{id}", self.api.trim_end_matches('/'), self.name);
        let mut delete = self.agent.delete(&url).header("Accept", "application/vnd.github+json");
        if let Some(token) = self.token {
            delete = delete.header("Authorization", format!("Bearer {token}"));
        }
        let failed = |why: String| Failure::new(Kind::Cache, format!("deleting cache {id}: {why}"));
        let res = delete.call().map_err(|e| match transport(&e) {
            Miss::Retry(why) | Miss::Final(why) => failed(why),
        })?;
        match res.status().as_u16() {
            204 => Ok(()),
            status => Err(failed(format!("the server answered {status}"))),
        }
    }
}

/// One page of the list: `actions_caches` with each entry's id, key, size, ref and last access.
/// Anything else is a malformed answer, and so a `Cache` failure.
fn cache_page(body: &[u8]) -> Result<Vec<CacheEntry>, Failure> {
    let bad = || Failure::new(Kind::Cache, "the Actions caches list makes no sense");
    let answer: Value = serde_json::from_slice(body).map_err(|_| bad())?;
    let list = answer.get("actions_caches").and_then(Value::as_array).ok_or_else(bad)?;
    let mut entries = Vec::with_capacity(list.len());
    for item in list {
        let field = |name: &str| item.get(name);
        let (Some(id), Some(key), Some(size), Some(reference), Some(accessed)) = (
            field("id").and_then(Value::as_u64),
            field("key").and_then(Value::as_str),
            field("size_in_bytes").and_then(Value::as_u64),
            field("ref").and_then(Value::as_str),
            field("last_accessed_at").and_then(Value::as_str),
        ) else {
            return Err(bad());
        };
        entries.push(CacheEntry { id, key: key.to_owned(), size, ref_: reference.to_owned(), accessed: accessed.to_owned() });
    }
    Ok(entries)
}

/// Whether a 403 is one of GitHub's limits, for an hour's requests or for too many at once, and not a refusal. The
/// second limit leaves requests for the hour, and may say so only in words.
fn limited(res: &mut Response<Body>) -> bool {
    let headers = res.headers();
    headers.get("x-ratelimit-remaining").is_some_and(|left| left == "0")
        || headers.contains_key("retry-after")
        || res.body_mut().with_config().limit(MOST).read_to_string().is_ok_and(|why| why.to_ascii_lowercase().contains("rate limit"))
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
        let ask = json!({"key": lookup.key, "restore_keys": lookup.fallbacks, "version": lookup.version}).to_string();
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
