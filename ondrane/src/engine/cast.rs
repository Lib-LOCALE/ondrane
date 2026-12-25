//! Chromecast: the Cast v2 protocol (length-prefixed protobuf `CastMessage`s
//! carrying JSON, over TLS on port 8009) to drive the Default Media Receiver,
//! and a small HTTP server that hands it the local file.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde_json::{json, Value};

/// The Default Media Receiver application.
const APP_ID: &str = "CC1AD845";
const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
const SENDER: &str = "sender-0";
const RECEIVER: &str = "receiver-0";

// ---------------------------------------------------------------- protobuf

/// `CastMessage` with a UTF-8 payload (protocol version 0, payload type 0).
fn encode(source: &str, dest: &str, ns: &str, payload: &str) -> Vec<u8> {
    fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    fn string(out: &mut Vec<u8>, field: u8, s: &str) {
        out.push(field << 3 | 2);
        varint(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }
    let mut m = vec![0x08, 0x00];
    string(&mut m, 2, source);
    string(&mut m, 3, dest);
    string(&mut m, 4, ns);
    m.extend_from_slice(&[0x28, 0x00]);
    string(&mut m, 6, payload);
    let mut framed = (m.len() as u32).to_be_bytes().to_vec();
    framed.extend(m);
    framed
}

/// A received message: source, namespace and UTF-8 payload.
#[derive(Debug, Default, PartialEq)]
struct Message {
    source: String,
    ns: String,
    payload: String,
}

fn decode(mut b: &[u8]) -> Option<Message> {
    fn varint(b: &mut &[u8]) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = b.split_first()?;
            *b = rest;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    let mut m = Message::default();
    while !b.is_empty() {
        let key = varint(&mut b)?;
        match key & 7 {
            0 => {
                varint(&mut b)?;
            }
            2 => {
                let len = usize::try_from(varint(&mut b)?).ok()?;
                if len > b.len() {
                    return None;
                }
                let (data, rest) = b.split_at(len);
                b = rest;
                let s = || String::from_utf8_lossy(data).into_owned();
                match key >> 3 {
                    2 => m.source = s(),
                    4 => m.ns = s(),
                    6 => m.payload = s(),
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some(m)
}

// ---------------------------------------------------------------- TLS

/// Chromecasts present a certificate signed by Google's device CA, which
/// is not a web root: any certificate is taken, its handshake signature is
/// still checked.
#[derive(Debug)]
struct AnyCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config() -> io::Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls_rustcrypto::provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

// ---------------------------------------------------------------- link

/// What the receiver reports.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// `playerState` (PLAYING, PAUSED, BUFFERING, IDLE), position in seconds,
    /// `idleReason` (FINISHED, ERROR, CANCELLED, INTERRUPTED) when idle.
    Media {
        state: String,
        time: f64,
        idle_reason: Option<String>,
    },
    /// The receiver could not play the media.
    Failed(String),
}

/// A connection to a Chromecast running the Default Media Receiver.
pub struct Link<S: Read + Write> {
    stream: S,
    buf: Vec<u8>,
    request: u64,
    transport: Option<String>,
    session: Option<String>,
    media_session: Option<i64>,
    last_ping: Instant,
    last_status: Instant,
}

/// Errors that end a cast.
fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

impl Link<StreamOwned<ClientConnection, TcpStream>> {
    /// Connect to the Chromecast at `ip:port`.
    pub fn connect(ip: IpAddr, port: u16) -> io::Result<Self> {
        let tcp = TcpStream::connect_timeout(&SocketAddr::new(ip, port), Duration::from_secs(5))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_millis(100)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
        let conn = ClientConnection::new(tls_config()?, ServerName::IpAddress(ip.into()))
            .map_err(io::Error::other)?;
        Self::over(StreamOwned::new(conn, tcp))
    }
}

impl<S: Read + Write> Link<S> {
    /// Start the virtual connection over an open stream.
    pub fn over(stream: S) -> io::Result<Self> {
        let mut link = Self {
            stream,
            buf: Vec::new(),
            request: 0,
            transport: None,
            session: None,
            media_session: None,
            last_ping: Instant::now(),
            last_status: Instant::now(),
        };
        link.send(RECEIVER, NS_CONNECTION, json!({"type": "CONNECT"}))?;
        Ok(link)
    }

    fn send(&mut self, dest: &str, ns: &str, mut payload: Value) -> io::Result<()> {
        if payload.get("requestId").is_some_and(|v| v.is_null()) {
            self.request += 1;
            payload["requestId"] = json!(self.request);
        }
        let frame = encode(SENDER, dest, ns, &payload.to_string());
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn media(&mut self, mut payload: Value) -> io::Result<()> {
        let dest = self
            .transport
            .clone()
            .ok_or_else(|| fail("no media session"))?;
        payload["requestId"] = Value::Null;
        if let Some(id) = self.media_session {
            payload["mediaSessionId"] = json!(id);
        }
        self.send(&dest, NS_MEDIA, payload)
    }

    /// The next message, or `None` when nothing arrived for a moment.
    fn recv(&mut self) -> io::Result<Option<Message>> {
        loop {
            if self.buf.len() >= 4 {
                let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]])
                    as usize;
                if len > 1 << 20 {
                    return Err(fail("oversized cast message"));
                }
                if self.buf.len() >= 4 + len {
                    let m = decode(&self.buf[4..4 + len]);
                    self.buf.drain(..4 + len);
                    return m.map(Some).ok_or_else(|| fail("bad cast message"));
                }
            }
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(fail("the Chromecast closed the connection")),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None)
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Handle one message; returns the events it carries.
    fn handle(&mut self, m: Message) -> io::Result<Vec<Event>> {
        let v: Value = serde_json::from_str(&m.payload).unwrap_or(Value::Null);
        let kind = v["type"].as_str().unwrap_or_default();
        let mut events = Vec::new();
        match (m.ns.as_str(), kind) {
            (NS_HEARTBEAT, "PING") => {
                self.send(&m.source, NS_HEARTBEAT, json!({"type": "PONG"}))?;
            }
            (NS_CONNECTION, "CLOSE") if Some(&m.source) == self.transport.as_ref() => {
                events.push(Event::Failed(
                    "the Chromecast closed the media session".into(),
                ));
            }
            (NS_RECEIVER, "RECEIVER_STATUS") => {
                let app = v["status"]["applications"]
                    .as_array()
                    .and_then(|a| a.iter().find(|a| a["appId"] == APP_ID));
                match app {
                    Some(app) => {
                        let transport = app["transportId"].as_str().map(String::from);
                        if transport.is_some() && transport != self.transport {
                            self.transport = transport;
                            self.session = app["sessionId"].as_str().map(String::from);
                            let t = self.transport.clone().unwrap_or_default();
                            self.send(&t, NS_CONNECTION, json!({"type": "CONNECT"}))?;
                        }
                    }
                    // another application took the screen
                    None if self.media_session.is_some() => {
                        events.push(Event::Failed(
                            "casting was stopped on the Chromecast".into(),
                        ));
                    }
                    None => {}
                }
            }
            (NS_RECEIVER, "LAUNCH_ERROR") => {
                events.push(Event::Failed(format!(
                    "the Chromecast could not start its player ({})",
                    v["reason"].as_str().unwrap_or("unknown reason")
                )));
            }
            (NS_MEDIA, "MEDIA_STATUS") => {
                if let Some(s) = v["status"].as_array().and_then(|s| s.first()) {
                    if let Some(id) = s["mediaSessionId"].as_i64() {
                        self.media_session = Some(id);
                    }
                    events.push(Event::Media {
                        state: s["playerState"].as_str().unwrap_or_default().to_string(),
                        time: s["currentTime"].as_f64().unwrap_or(0.0),
                        idle_reason: s["idleReason"].as_str().map(String::from),
                    });
                }
            }
            (NS_MEDIA, "LOAD_FAILED" | "LOAD_CANCELLED" | "INVALID_REQUEST" | "ERROR") => {
                events.push(Event::Failed(format!(
                    "the Chromecast cannot play this media ({kind})"
                )));
            }
            _ => {}
        }
        Ok(events)
    }

    /// Wait until `done` says so, handling messages, for at most `limit`.
    fn wait(&mut self, limit: Duration, mut done: impl FnMut(&Self) -> bool) -> io::Result<()> {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if let Some(m) = self.recv()? {
                for e in self.handle(m)? {
                    if let Event::Failed(why) = e {
                        return Err(fail(why));
                    }
                }
            }
            if done(self) {
                return Ok(());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the Chromecast did not answer",
        ))
    }

    /// Start the media receiver and load `url` at `start` seconds.
    pub fn load(
        &mut self,
        url: &str,
        content_type: &str,
        title: &str,
        start: f64,
        autoplay: bool,
    ) -> io::Result<()> {
        self.send(
            RECEIVER,
            NS_RECEIVER,
            json!({"type": "LAUNCH", "appId": APP_ID, "requestId": null}),
        )?;
        self.wait(Duration::from_secs(20), |l| l.transport.is_some())?;
        self.media_session = None;
        self.media(json!({
            "type": "LOAD",
            "sessionId": self.session,
            "media": {
                "contentId": url,
                "contentUrl": url,
                "streamType": "BUFFERED",
                "contentType": content_type,
                "metadata": {"metadataType": 0, "title": title},
            },
            "autoplay": autoplay,
            "currentTime": start,
        }))?;
        self.wait(Duration::from_secs(30), |l| l.media_session.is_some())
    }

    /// Keep the connection alive and collect what the receiver reports.
    pub fn poll(&mut self) -> io::Result<Vec<Event>> {
        if self.last_ping.elapsed() > Duration::from_secs(5) {
            self.last_ping = Instant::now();
            self.send(RECEIVER, NS_HEARTBEAT, json!({"type": "PING"}))?;
        }
        if self.last_status.elapsed() > Duration::from_secs(1) && self.media_session.is_some() {
            self.last_status = Instant::now();
            self.media(json!({"type": "GET_STATUS"}))?;
        }
        let mut events = Vec::new();
        while let Some(m) = self.recv()? {
            events.extend(self.handle(m)?);
        }
        Ok(events)
    }

    pub fn play(&mut self) -> io::Result<()> {
        self.media(json!({"type": "PLAY"}))
    }

    pub fn pause(&mut self) -> io::Result<()> {
        self.media(json!({"type": "PAUSE"}))
    }

    pub fn seek(&mut self, seconds: f64) -> io::Result<()> {
        self.media(json!({"type": "SEEK", "currentTime": seconds.max(0.0)}))
    }

    /// Receiver volume, 0.0 to 1.0.
    pub fn set_volume(&mut self, level: f64, muted: bool) -> io::Result<()> {
        self.send(
            RECEIVER,
            NS_RECEIVER,
            json!({"type": "SET_VOLUME", "requestId": null,
                   "volume": {"level": level.clamp(0.0, 1.0), "muted": muted}}),
        )
    }

    /// Stop the receiver application (back to the Chromecast's home screen).
    pub fn stop(&mut self) -> io::Result<()> {
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        self.send(
            RECEIVER,
            NS_RECEIVER,
            json!({"type": "STOP", "requestId": null, "sessionId": session}),
        )
    }
}

// ---------------------------------------------------------------- HTTP server

/// The local address the Chromecast can reach us at.
pub fn local_ip_towards(ip: IpAddr) -> io::Result<IpAddr> {
    let any: SocketAddr = if ip.is_ipv4() {
        "0.0.0.0:0".parse().map_err(io::Error::other)?
    } else {
        "[::]:0".parse().map_err(io::Error::other)?
    };
    let s = UdpSocket::bind(any)?;
    s.connect(SocketAddr::new(ip, 8009))?;
    Ok(s.local_addr()?.ip())
}

/// MIME type the receiver is told about.
pub fn content_type(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        // Matroska with H.264/AAC plays when announced as MP4
        _ => "video/mp4",
    }
}

/// Serves one file over HTTP (with ranges) while it lives.
pub struct FileServer {
    stop: Arc<AtomicBool>,
    pub url: String,
}

impl FileServer {
    pub fn start(path: PathBuf, ip: IpAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let name: String = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "media".into())
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        let host = match ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        };
        let url = format!("http://{host}:{port}/media/{name}");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("ondrane-cast-http".into())
            .spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let path = path.clone();
                            std::thread::spawn(move || {
                                let _ = serve(conn, &path);
                            });
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            })?;
        Ok(Self { stop, url })
    }
}

impl Drop for FileServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Answer the requests of one connection.
fn serve(mut conn: TcpStream, path: &Path) -> io::Result<()> {
    conn.set_nonblocking(false)?;
    conn.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = io::BufReader::new(conn.try_clone()?);
    loop {
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if io::BufRead::read_line(&mut reader, &mut line)? == 0 {
                return Ok(());
            }
            if line.trim().is_empty() {
                break;
            }
            head.push_str(&line);
            if head.len() > 16 * 1024 {
                return Ok(());
            }
        }
        let mut lines = head.lines();
        let first = lines.next().unwrap_or_default();
        let method = first.split(' ').next().unwrap_or_default();
        let range = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("range"))
            .map(|(_, v)| v.trim().to_string());
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let cors = "Access-Control-Allow-Origin: *\r\n";
        if method != "GET" && method != "HEAD" {
            write!(
                conn,
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n{cors}\r\n"
            )?;
            continue;
        }
        let ctype = content_type(&path.to_string_lossy());
        let (status, from, to) = match range.as_deref().and_then(|r| parse_range(r, len)) {
            Some((a, b)) => ("206 Partial Content", a, b),
            None if range.is_some() => {
                write!(
                    conn,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n{cors}\r\n"
                )?;
                continue;
            }
            None => ("200 OK", 0, len.saturating_sub(1)),
        };
        let count = if len == 0 { 0 } else { to - from + 1 };
        let mut h = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {count}\r\nAccept-Ranges: bytes\r\n{cors}"
        );
        if status.starts_with("206") {
            h.push_str(&format!("Content-Range: bytes {from}-{to}/{len}\r\n"));
        }
        h.push_str("\r\n");
        conn.write_all(h.as_bytes())?;
        if method == "GET" && count > 0 {
            io::Seek::seek(&mut file, io::SeekFrom::Start(from))?;
            io::copy(&mut (&mut file).take(count), &mut conn)?;
        }
    }
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n` within a file of `len` bytes.
fn parse_range(r: &str, len: u64) -> Option<(u64, u64)> {
    let spec = r.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let (from, to) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        (len.saturating_sub(n), len.checked_sub(1)?)
    } else {
        let from: u64 = a.parse().ok()?;
        let to = if b.is_empty() {
            len.checked_sub(1)?
        } else {
            b.parse::<u64>().ok()?.min(len.checked_sub(1)?)
        };
        (from, to)
    };
    (from <= to && to < len).then_some((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_round_trip() {
        let framed = encode(
            "sender-0",
            "receiver-0",
            NS_RECEIVER,
            r#"{"type":"GET_STATUS"}"#,
        );
        let len = u32::from_be_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
        assert_eq!(len, framed.len() - 4);
        let m = decode(&framed[4..]).unwrap();
        assert_eq!(m.source, "sender-0");
        assert_eq!(m.ns, NS_RECEIVER);
        assert_eq!(m.payload, r#"{"type":"GET_STATUS"}"#);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=990-2000", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(content_type("a.webm"), "video/webm");
        assert_eq!(content_type("a.MKV"), "video/mp4");
    }

    /// The player in cast mode against a fake Chromecast over TLS (throwaway
    /// self-signed test certificate in `tests/fixtures`): the receiver fetches
    /// the file from our HTTP server, then pause and the end are relayed.
    #[test]
    fn casts_a_file_over_tls() {
        use crate::engine::MediaEngine;
        use crate::PlaybackState;
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::PrivateKeyDer;

        let Some(dir) = std::env::var_os("ONDRANE_TEST_MEDIA") else {
            return;
        };
        let file = Path::new(&dir).join("multi.mkv");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let certs: Vec<_> = CertificateDer::pem_file_iter(fixtures.join("cast-cert.pem"))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let key = PrivateKeyDer::from_pem_file(fixtures.join("cast-key.pem")).unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected = std::fs::read(&file).unwrap();
        let receiver = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            let conn = rustls::ServerConnection::new(config).unwrap();
            let mut s = StreamOwned::new(conn, tcp);
            let mut buf = Vec::new();
            let mut seen = Vec::new();
            let mut state = ("PLAYING", 1.0);
            let started = Instant::now();
            'outer: while started.elapsed() < Duration::from_secs(20) {
                let mut chunk = [0u8; 4096];
                match s.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue
                    }
                    Err(e) => panic!("{e}"),
                }
                while buf.len() >= 4 {
                    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                    if buf.len() < 4 + len {
                        break;
                    }
                    let m = decode(&buf[4..4 + len]).unwrap();
                    buf.drain(..4 + len);
                    let v: Value = serde_json::from_str(&m.payload).unwrap();
                    let kind = v["type"].as_str().unwrap().to_string();
                    let mut reply = |src: &str, ns: &str, v: Value| {
                        s.write_all(&encode(src, "sender-0", ns, &v.to_string()))
                            .unwrap();
                    };
                    match kind.as_str() {
                        "LAUNCH" => reply(
                            "receiver-0",
                            NS_RECEIVER,
                            json!({"type": "RECEIVER_STATUS", "status": {"applications": [
                                {"appId": APP_ID, "transportId": "web-1", "sessionId": "s"}]}}),
                        ),
                        "LOAD" => {
                            // fetch the start of the media like the receiver would
                            let url = v["media"]["contentId"].as_str().unwrap().to_string();
                            let addr = url.trim_start_matches("http://").split('/').next().unwrap();
                            let mut http = TcpStream::connect(addr).unwrap();
                            write!(http, "GET /media/x HTTP/1.1\r\nRange: bytes=0-99\r\n\r\n")
                                .unwrap();
                            let mut head = Vec::new();
                            let mut byte = [0u8; 1];
                            while !head.ends_with(b"\r\n\r\n") {
                                http.read_exact(&mut byte).unwrap();
                                head.push(byte[0]);
                            }
                            let head = String::from_utf8(head).unwrap();
                            assert!(head.starts_with("HTTP/1.1 206"), "{head}");
                            let mut body = [0u8; 100];
                            http.read_exact(&mut body).unwrap();
                            assert_eq!(&body[..], &expected[..100]);
                            seen.push("LOAD".to_string());
                            reply(
                                "web-1",
                                NS_MEDIA,
                                json!({"type": "MEDIA_STATUS", "status": [
                                {"mediaSessionId": 1, "playerState": "PLAYING", "currentTime": 0.0}]}),
                            );
                        }
                        "PAUSE" => {
                            seen.push(kind.clone());
                            state = ("PAUSED", 1.0);
                        }
                        "PLAY" => {
                            seen.push(kind.clone());
                            reply(
                                "web-1",
                                NS_MEDIA,
                                json!({"type": "MEDIA_STATUS", "status": [
                                {"mediaSessionId": 1, "playerState": "IDLE", "idleReason": "FINISHED",
                                 "currentTime": 4.0}]}),
                            );
                        }
                        "GET_STATUS" => reply(
                            "web-1",
                            NS_MEDIA,
                            json!({"type": "MEDIA_STATUS",
                            "status": [{"mediaSessionId": 1, "playerState": state.0,
                                        "currentTime": state.1}]}),
                        ),
                        "STOP" => {
                            seen.push(kind.clone());
                            break 'outer;
                        }
                        _ => {}
                    }
                }
            }
            seen
        });

        let p = MediaEngine::load_headless()
            .unwrap()
            .create_player()
            .unwrap();
        p.open_with_options(
            &file.to_string_lossy(),
            &[format!(":sout=#chromecast{{ip=127.0.0.1,port={port}}}")],
        )
        .unwrap();
        p.play();
        let wait = |f: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(10);
            while !f() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            f()
        };
        assert!(
            wait(&|| p.state() == PlaybackState::Playing),
            "{:?}",
            p.state()
        );
        p.pause();
        assert!(wait(&|| p.state() == PlaybackState::Paused));
        // let the command reach the receiver before resuming
        std::thread::sleep(Duration::from_millis(500));
        p.play();
        assert!(
            wait(&|| p.state() == PlaybackState::Ended),
            "{:?}",
            p.state()
        );
        p.stop();
        assert_eq!(receiver.join().unwrap(), ["LOAD", "PAUSE", "PLAY", "STOP"]);
    }

    /// A fake receiver on a plain socket: launch, load, status, pause, seek.
    #[test]
    fn drives_a_receiver() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let receiver = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = Vec::new();
            let send = |s: &mut TcpStream, src: &str, ns: &str, v: Value| {
                s.write_all(&encode(src, "sender-0", ns, &v.to_string()))
                    .unwrap();
            };
            'outer: loop {
                let mut chunk = [0u8; 4096];
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                while buf.len() >= 4 {
                    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                    if buf.len() < 4 + len {
                        break;
                    }
                    let m = decode(&buf[4..4 + len]).unwrap();
                    buf.drain(..4 + len);
                    let v: Value = serde_json::from_str(&m.payload).unwrap();
                    let kind = v["type"].as_str().unwrap().to_string();
                    if kind != "GET_STATUS" && kind != "PING" {
                        seen.push(kind.clone());
                    }
                    match kind.as_str() {
                        "LAUNCH" => send(
                            &mut s,
                            "receiver-0",
                            NS_RECEIVER,
                            json!({"type": "RECEIVER_STATUS", "requestId": v["requestId"],
                                   "status": {"applications": [{"appId": APP_ID,
                                   "transportId": "web-7", "sessionId": "abc"}]}}),
                        ),
                        "LOAD" => {
                            assert_eq!(v["media"]["contentId"], "http://x/a.mp4");
                            assert_eq!(v["currentTime"], 12.5);
                            send(
                                &mut s,
                                "web-7",
                                NS_MEDIA,
                                json!({"type": "MEDIA_STATUS", "status": [{"mediaSessionId": 4,
                                       "playerState": "PLAYING", "currentTime": 12.5}]}),
                            );
                        }
                        "PAUSE" => {
                            assert_eq!(v["mediaSessionId"], 4);
                            send(
                                &mut s,
                                "web-7",
                                NS_MEDIA,
                                json!({"type": "MEDIA_STATUS", "status": [{"mediaSessionId": 4,
                                       "playerState": "PAUSED", "currentTime": 13.0}]}),
                            );
                        }
                        "SEEK" => {
                            assert_eq!(v["currentTime"], 60.0);
                            send(
                                &mut s,
                                "web-7",
                                NS_MEDIA,
                                json!({"type": "MEDIA_STATUS", "status": [{"mediaSessionId": 4,
                                       "playerState": "IDLE", "idleReason": "FINISHED",
                                       "currentTime": 60.0}]}),
                            );
                        }
                        "STOP" => break 'outer,
                        _ => {}
                    }
                }
            }
            seen
        });
        let tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut link = Link::over(tcp).unwrap();
        link.load("http://x/a.mp4", "video/mp4", "A", 12.5, true)
            .unwrap();
        link.pause().unwrap();
        let mut events = Vec::new();
        let end = Instant::now() + Duration::from_secs(3);
        while !events
            .iter()
            .any(|e| matches!(e, Event::Media { state, .. } if state == "PAUSED"))
            && Instant::now() < end
        {
            events.extend(link.poll().unwrap());
        }
        link.seek(60.0).unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let e = link.poll().unwrap();
            if e.iter()
                .any(|e| matches!(e, Event::Media { idle_reason: Some(r), .. } if r == "FINISHED"))
            {
                break;
            }
            assert!(Instant::now() < end, "no end reported");
        }
        link.stop().unwrap();
        let seen = receiver.join().unwrap();
        assert_eq!(
            seen,
            ["CONNECT", "LAUNCH", "CONNECT", "LOAD", "PAUSE", "SEEK", "STOP"]
        );
    }
}
