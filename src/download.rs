//! One file as a stream, fetched in parallel ranges. Never prints the URL: a signed one is a credential.

use std::io::{self, BufRead, Read};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use ureq::http::header;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Body, http::Response};

use crate::plan;

/// Requests in flight for one file.
const WORKERS: u64 = 16;
const TRIES: u32 = 3;

/// An HTTP client whose TLS is ring's, and which hands back every status to look at.
pub(crate) fn agent() -> Agent {
    #[expect(deprecated, reason = "ring has no post-quantum key exchange; the provider that does is a large C build")]
    let ring = Arc::new(rustls::crypto::ring::default_provider());
    let connections = usize::try_from(WORKERS).unwrap_or(16);
    Agent::config_builder()
        .tls_config(TlsConfig::builder().root_certs(RootCerts::WebPki).unversioned_rustls_crypto_provider(ring).build())
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .max_idle_connections(connections)
        .max_idle_connections_per_host(connections)
        .user_agent(concat!("ci-setup/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

/// Why one try failed, and whether another may do better.
pub(crate) enum Miss {
    Retry(String),
    Final(String),
}

/// Runs `f` until it works, says not to bother, or has failed `TRIES` times.
pub(crate) fn with_retries<T>(mut f: impl FnMut() -> Result<T, Miss>) -> Result<T, String> {
    let mut tried = 0;
    loop {
        tried += 1;
        match f() {
            Ok(v) => return Ok(v),
            Err(Miss::Final(why)) => return Err(why),
            Err(Miss::Retry(why)) if tried == TRIES => return Err(format!("{why}, {TRIES} times")),
            Err(Miss::Retry(_)) => {
                #[expect(clippy::disallowed_methods, reason = "a server that just failed needs a moment")]
                thread::sleep(Duration::from_millis(100 * u64::from(tried * tried)));
            }
        }
    }
}

/// The bytes of one file in order, while `WORKERS` threads fetch what comes next. Worker `i` fetches
/// every `WORKERS`th part and holds at most two, so memory stays bounded however slow the reader is.
pub(crate) struct Download {
    parts: Vec<Receiver<Result<Vec<u8>, String>>>,
    next: u64,
    current: Vec<u8>,
    at: usize,
    total: u64,
    failed: Arc<OnceLock<String>>,
}

impl Download {
    pub(crate) fn open(agent: &Agent, url: &str) -> Result<Self, String> {
        // The first part's headers say how big the file is: start the rest before reading its body.
        let (total, res) = with_retries(|| {
            let res = request(agent, url, 0, plan::PART - 1)?;
            match range_of(&res) {
                Some((0, _, total)) if total > 0 => Ok((total, res)),
                _ => Err(Miss::Final("the server doesn't send ranges".to_owned())),
            }
        })?;
        let parts = (0..WORKERS)
            .map(|worker| {
                let (tx, rx) = sync_channel(1);
                let (agent, url) = (agent.clone(), url.to_owned());
                thread::spawn(move || fetch_parts(&agent, &url, worker, total, &tx));
                rx
            })
            .collect();
        let first = body(res, total.min(plan::PART)).or_else(|_| with_retries(|| fetch(agent, url, 0, total)))?;
        Ok(Self { parts, next: 1, current: first, at: 0, total, failed: Arc::default() })
    }

    /// The size of the whole file.
    pub(crate) fn total(&self) -> u64 {
        self.total
    }

    /// Set once the download failed: what reads the stream sees only some I/O error.
    pub(crate) fn failed(&self) -> Arc<OnceLock<String>> {
        Arc::clone(&self.failed)
    }

    fn fail(&self, why: String) -> io::Error {
        let _ = self.failed.set(why);
        io::Error::other("the download failed")
    }
}

impl BufRead for Download {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.at == self.current.len() && plan::part(self.next, self.total).is_some() {
            let from = usize::try_from(self.next % WORKERS).map_err(io::Error::other)?;
            let part = self.parts[from].recv().unwrap_or_else(|_| Err("a download thread stopped".to_owned()));
            self.current = part.map_err(|why| self.fail(why))?;
            self.at = 0;
            self.next += 1;
        }
        Ok(&self.current[self.at..])
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
    }
}

impl Read for Download {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(buf)?;
        self.consume(n);
        Ok(n)
    }
}

/// Fetches parts `worker`, `worker + WORKERS`, … but 0, which `open` has. Stops when the reader is gone.
fn fetch_parts(agent: &Agent, url: &str, worker: u64, total: u64, tx: &SyncSender<Result<Vec<u8>, String>>) {
    let mut index = if worker == 0 { WORKERS } else { worker };
    while plan::part(index, total).is_some() {
        let part = with_retries(|| fetch(agent, url, index, total));
        let stop = part.is_err();
        if tx.send(part).is_err() || stop {
            return;
        }
        index += WORKERS;
    }
}

fn fetch(agent: &Agent, url: &str, index: u64, total: u64) -> Result<Vec<u8>, Miss> {
    let (first, last) = plan::part(index, total).ok_or_else(|| Miss::Final("no such part".to_owned()))?;
    let res = request(agent, url, first, last)?;
    if range_of(&res) != Some((first, last, total)) {
        return Err(Miss::Retry("the server sent another range than asked".to_owned()));
    }
    body(res, last - first + 1)
}

fn request(agent: &Agent, url: &str, first: u64, last: u64) -> Result<Response<Body>, Miss> {
    let res = agent.get(url).header(header::RANGE, format!("bytes={first}-{last}")).call().map_err(|e| transport(&e))?;
    match res.status().as_u16() {
        206 => Ok(res),
        200 => Err(Miss::Final("the server doesn't send ranges".to_owned())),
        status => Err(refused(status)),
    }
}

fn range_of(res: &Response<Body>) -> Option<(u64, u64, u64)> {
    plan::content_range(res.headers().get(header::CONTENT_RANGE)?.to_str().ok()?)
}

/// The whole body, which must be `want` bytes long.
fn body(res: Response<Body>, want: u64) -> Result<Vec<u8>, Miss> {
    let mut bytes = Vec::with_capacity(usize::try_from(want).unwrap_or_default());
    let read = res.into_body().into_reader().take(want + 1).read_to_end(&mut bytes);
    let got = bytes.len() as u64;
    match read {
        Ok(_) if got == want => Ok(bytes),
        _ => Err(Miss::Retry(format!("the connection ended after {got} of {want} bytes"))),
    }
}

/// A status that isn't the answer: the server's own trouble is worth another try.
pub(crate) fn refused(status: u16) -> Miss {
    let why = format!("the server answered {status}");
    if status >= 500 || status == 429 { Miss::Retry(why) } else { Miss::Final(why) }
}

/// ureq names the URL in one of its errors, so that one is not passed on.
pub(crate) fn transport(e: &ureq::Error) -> Miss {
    match e {
        ureq::Error::BadUri(_) => Miss::Final("not a URL".to_owned()),
        e => Miss::Retry(e.to_string()),
    }
}
