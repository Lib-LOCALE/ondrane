//! "Submit played tracks to last.fm" (Settings › Privacy): the Audioscrobbler
//! 1.2 submission protocol, also accepted by Libre.fm and other compatible
//! services ("Last.fm submission URL").

use md5::{Digest, Md5};
use std::sync::mpsc;

use crate::engine::request;

#[derive(Debug, Clone)]
pub struct Track {
    pub artist: String,
    pub title: String,
    pub album: String,
    pub length_s: u64,
    pub started_unix: u64,
}

enum Msg {
    NowPlaying(Track),
    Submit(Track),
}

pub struct Scrobbler {
    tx: mpsc::Sender<Msg>,
}

fn md5_hex(s: &str) -> String {
    Md5::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The server's address: HTTPS unless the user wrote `http://` themselves.
fn server_url(url: &str) -> String {
    let url = url.trim();
    if crate::engine::is_http(url) {
        url.to_string()
    } else {
        format!("https://{url}")
    }
}

struct Session {
    id: String,
    now_url: String,
    submit_url: String,
}

fn handshake(server: &str, user: &str, password: &str) -> Option<Session> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let token = md5_hex(&format!("{}{}", md5_hex(password), ts));
    let url = format!(
        "{}/?hs=true&p=1.2.1&c=tst&v=1.0&u={}&t={ts}&a={token}",
        server.trim_end_matches('/'),
        urlencode(user)
    );
    let body = request(&url, None)?;
    let mut lines = body.lines();
    if lines.next()?.trim() != "OK" {
        return None;
    }
    Some(Session {
        id: lines.next()?.trim().to_string(),
        now_url: lines.next()?.trim().to_string(),
        submit_url: lines.next()?.trim().to_string(),
    })
}

impl Scrobbler {
    pub fn start(server: String, user: String, password: String) -> Self {
        let (tx, rx) = mpsc::channel::<Msg>();
        let server = server_url(&server);
        std::thread::spawn(move || {
            let mut session: Option<Session> = None;
            for msg in rx {
                if session.is_none() {
                    session = handshake(&server, &user, &password);
                }
                let Some(s) = &session else { continue };
                let ok = match msg {
                    Msg::NowPlaying(t) => {
                        let body = format!(
                            "s={}&a={}&t={}&b={}&l={}&n=&m=",
                            s.id,
                            urlencode(&t.artist),
                            urlencode(&t.title),
                            urlencode(&t.album),
                            t.length_s
                        );
                        request(&s.now_url, Some(&body))
                    }
                    Msg::Submit(t) => {
                        let body = format!(
                            "s={}&a[0]={}&t[0]={}&i[0]={}&o[0]=P&r[0]=&l[0]={}&b[0]={}&n[0]=&m[0]=",
                            s.id,
                            urlencode(&t.artist),
                            urlencode(&t.title),
                            t.started_unix,
                            t.length_s,
                            urlencode(&t.album)
                        );
                        request(&s.submit_url, Some(&body))
                    }
                };
                // BADSESSION or network failure: handshake again next time
                if ok
                    .map(|b| !b.trim_start().starts_with("OK"))
                    .unwrap_or(true)
                {
                    session = None;
                }
            }
        });
        Self { tx }
    }

    pub fn now_playing(&self, t: Track) {
        let _ = self.tx.send(Msg::NowPlaying(t));
    }

    /// Submit a track that was listened to (half of it, or 4 minutes).
    pub fn submit(&self, t: Track) {
        let _ = self.tx.send(Msg::Submit(t));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
        assert_eq!(
            server_url(" post.audioscrobbler.com "),
            "https://post.audioscrobbler.com"
        );
        assert_eq!(server_url("https://libre.fm/x"), "https://libre.fm/x");
        assert_eq!(server_url("http://[::1]:8080/x"), "http://[::1]:8080/x");
    }

    #[test]
    fn https_is_never_sent_in_clear() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::thread::spawn(move || {
            let mut first = [0u8; 1];
            let (mut c, _) = listener.accept().unwrap();
            std::io::Read::read_exact(&mut c, &mut first).unwrap();
            first[0]
        });
        assert!(request(&format!("https://127.0.0.1:{port}/?a=secret"), None).is_none());
        // 0x16: a TLS handshake, not "GET"
        assert_eq!(seen.join().unwrap(), 0x16);
    }
}
