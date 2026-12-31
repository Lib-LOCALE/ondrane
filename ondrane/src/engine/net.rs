//! Network media: an HTTP(S) byte reader built on range requests, with a
//! block cache so demuxers can read small pieces without one request each.
//! TLS is pure Rust (rustls with the RustCrypto provider).

use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use filmcraft_media::ByteReader;

/// Bytes per cached block.
const BLOCK: u64 = 512 * 1024;
/// Blocks fetched at once when reading sequentially (4 MiB).
const RUN: u64 = 8;
/// Blocks kept in memory (64 MiB).
const KEEP: usize = 128;

/// Whether a target is an HTTP(S) URL.
pub fn is_http(target: &str) -> bool {
    let t = target.trim_start().to_ascii_lowercase();
    t.starts_with("http://") || t.starts_with("https://")
}

fn agent() -> ureq::Agent {
    agent_with(Some(Duration::from_secs(30)), None)
}

/// One small text exchange: a GET, or a POST of a form. `None` on any failure.
pub fn request(url: &str, form: Option<&str>) -> Option<String> {
    let agent = agent();
    let resp = match form {
        Some(body) => agent
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body),
        None => agent.get(url).call(),
    };
    resp.ok()?.into_body().read_to_string().ok()
}

/// An agent for endless bodies (radio streams): no limit on the whole body,
/// only on each read.
pub(super) fn stream_agent() -> ureq::Agent {
    agent_with(None, Some(Duration::from_secs(20)))
}

/// Ensure rustls has the pure-Rust RustCrypto provider installed (idempotent).
pub(crate) fn ensure_tls_provider() {
    static TLS: Once = Once::new();
    TLS.call_once(|| {
        let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
    });
}

fn agent_with(body: Option<Duration>, per_read: Option<Duration>) -> ureq::Agent {
    ensure_tls_provider();
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_recv_body(body)
        .timeout_per_read(per_read)
        .user_agent(concat!("Ondrane/", env!("CARGO_PKG_VERSION")))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// The whole body of `url` (a playlist, a stream segment), with its content
/// type. Retried a few times.
pub(super) fn get(url: &str, limit: u64) -> io::Result<(String, Vec<u8>)> {
    get_part(url, None, limit)
}

/// Like [`get`], or only `part` (offset, length) of the body.
pub(super) fn get_part(
    url: &str,
    part: Option<(u64, u64)>,
    limit: u64,
) -> io::Result<(String, Vec<u8>)> {
    let agent = agent();
    let mut tries = 0;
    loop {
        tries += 1;
        let r = (|| {
            let mut req = agent.get(url);
            if let Some((at, len)) = part {
                let last = at.saturating_add(len).saturating_sub(1);
                req = req.header("Range", &format!("bytes={at}-{last}"));
            }
            let resp = req.call().map_err(io::Error::other)?;
            let status = resp.status().as_u16();
            if status != 200 && !(status == 206 && part.is_some()) {
                return Err(io::Error::other(format!("HTTP {status}")));
            }
            let ctype = content_type(resp.headers());
            let mut body = resp.into_body().into_reader();
            let mut limit = limit;
            if let Some((at, len)) = part {
                limit = limit.min(len);
                if status == 200 {
                    // the server ignored the range: skip to it
                    io::copy(&mut body.by_ref().take(at), &mut io::sink())?;
                }
            }
            let mut out = Vec::new();
            body.take(limit).read_to_end(&mut out)?;
            Ok((ctype, out))
        })();
        match r {
            Err(_) if tries < 3 => std::thread::sleep(Duration::from_millis(300 * tries)),
            r => return r,
        }
    }
}

/// The lowercased media type of a response, without parameters.
pub(super) fn content_type(h: &ureq::http::HeaderMap) -> String {
    h.get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

#[derive(Default)]
struct Cache {
    blocks: HashMap<u64, Arc<Vec<u8>>>,
    /// Use order, oldest first.
    order: Vec<u64>,
    /// Block after the last fetched run (sequential reading detection).
    next: u64,
}

/// A remote file read with HTTP range requests.
pub struct HttpReader {
    url: String,
    agent: ureq::Agent,
    len: u64,
    cache: Mutex<Cache>,
}

impl HttpReader {
    /// Open `url`: one request, which finds the size and fills the first block.
    pub fn open(url: &str) -> io::Result<Self> {
        let agent = agent();
        let mut r = Self {
            url: url.trim().to_string(),
            agent,
            len: 0,
            cache: Mutex::new(Cache::default()),
        };
        let (total, data) = r.fetch(0, BLOCK - 1)?;
        r.len = total.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "the server does not allow seeking (no range support)",
            )
        })?;
        r.store(0, data);
        Ok(r)
    }

    /// GET `first..=last`; returns the total size (from `Content-Range`) and the body.
    fn fetch(&self, first: u64, last: u64) -> io::Result<(Option<u64>, Vec<u8>)> {
        let mut tries = 0;
        loop {
            tries += 1;
            match self.fetch_once(first, last) {
                Ok(r) => return Ok(r),
                Err(e) if tries < 3 && e.kind() != io::ErrorKind::Unsupported => {
                    std::thread::sleep(Duration::from_millis(300 * tries));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn fetch_once(&self, first: u64, last: u64) -> io::Result<(Option<u64>, Vec<u8>)> {
        let resp = self
            .agent
            .get(&self.url)
            .header("Range", &format!("bytes={first}-{last}"))
            .call()
            .map_err(io::Error::other)?;
        let status = resp.status().as_u16();
        if status == 416 {
            return Ok((Some(first), Vec::new()));
        }
        if status != 206 {
            return Err(io::Error::new(
                if status == 200 {
                    io::ErrorKind::Unsupported
                } else {
                    io::ErrorKind::Other
                },
                format!("HTTP {status}"),
            ));
        }
        let total = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let mut body = Vec::with_capacity((last - first + 1) as usize);
        resp.into_body()
            .into_reader()
            .take(last - first + 1)
            .read_to_end(&mut body)?;
        Ok((total, body))
    }

    /// Split a fetched run starting at block-aligned `start` into blocks.
    fn store(&self, start: u64, data: Vec<u8>) {
        let Ok(mut c) = self.cache.lock() else {
            return;
        };
        let first = start / BLOCK;
        let mut n = 0;
        for (i, chunk) in data.chunks(BLOCK as usize).enumerate() {
            let b = first + i as u64;
            c.blocks.insert(b, Arc::new(chunk.to_vec()));
            c.order.retain(|&x| x != b);
            c.order.push(b);
            n += 1;
        }
        c.next = first + n;
        while c.order.len() > KEEP {
            let old = c.order.remove(0);
            c.blocks.remove(&old);
        }
    }

    fn block(&self, b: u64) -> io::Result<Arc<Vec<u8>>> {
        let sequential = {
            let mut c = self
                .cache
                .lock()
                .map_err(|_| io::Error::other("cache poisoned"))?;
            if let Some(d) = c.blocks.get(&b).cloned() {
                c.order.retain(|&x| x != b);
                c.order.push(b);
                return Ok(d);
            }
            c.next == b
        };
        let last_block = (self.len.saturating_sub(1)) / BLOCK;
        let mut end = b;
        let want = if sequential { RUN } else { 2 };
        if let Ok(c) = self.cache.lock() {
            while end < last_block && end - b + 1 < want && !c.blocks.contains_key(&(end + 1)) {
                end += 1;
            }
        }
        let first = b * BLOCK;
        let last = ((end + 1) * BLOCK).min(self.len) - 1;
        let (_, data) = self.fetch(first, last)?;
        if (data.len() as u64) < (last - first + 1) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed early",
            ));
        }
        let head = Arc::new(data[..(BLOCK as usize).min(data.len())].to_vec());
        self.store(first, data);
        Ok(head)
    }
}

impl ByteReader for HttpReader {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset + buf.len() as u64 > self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past end of remote file",
            ));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let block = self.block(pos / BLOCK)?;
            let at = (pos % BLOCK) as usize;
            let n = (block.len() - at).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&block[at..at + n]);
            done += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes() {
        assert!(is_http("https://a/b.mkv"));
        assert!(is_http("HTTP://a/b.mkv"));
        assert!(!is_http("/a/b.mkv"));
        assert!(!is_http("file:///a/b.mkv"));
    }
}
