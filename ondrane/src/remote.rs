//! "Web remote control" (Settings › Controls › Remotes): a small HTTPS server
//! serving a phone-friendly remote page.
//!
//! Security defaults:
//! - Listens on `127.0.0.1` only unless `allow_lan` (`remote.lan`) is enabled.
//! - Requires a non-empty password.
//! - Always speaks TLS (pure-Rust `rustls` + `rustls-rustcrypto` with a local
//!   self-signed ECDSA P-256 certificate); plain HTTP connections fail the TLS
//!   handshake so credentials never travel in clear text.
//! - Requires `POST` for `/cmd` and rate-limits repeated auth failures per IP.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{DerSignature, SigningKey as P256SigningKey};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyUsagePurpose, PublicKeyData,
    SignatureAlgorithm, SigningKey as RcgenSigningKey, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use sha2::{Digest, Sha256};

/// Maximum number of distinct client IPs tracked by the auth rate limiter.
const MAX_TRACKED_IPS: usize = 256;
/// Failed auth attempts allowed before temporary lockout.
const MAX_AUTH_FAILURES: u32 = 5;
/// Lockout duration after repeated failed auth attempts.
const LOCKOUT_DURATION: Duration = Duration::from_secs(15);

/// What the remote page displays, refreshed by the UI timer.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RemoteStatus {
    pub title: String,
    pub playing: bool,
    pub time_ms: i64,
    pub length_ms: i64,
    pub volume: i32,
}

/// Commands accepted from the network (anything else is rejected).
const ALLOWED: [&str; 10] = [
    "play-pause",
    "stop",
    "next",
    "prev",
    "jump:-short",
    "jump:+short",
    "volume-up",
    "volume-down",
    "mute",
    "fullscreen",
];

struct AuthLimiter {
    entries: HashMap<IpAddr, (u32, Option<Instant>)>,
}

impl AuthLimiter {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn is_blocked(&mut self, ip: IpAddr, now: Instant) -> bool {
        if let Some((_, Some(until))) = self.entries.get(&ip) {
            if now < *until {
                return true;
            }
            self.entries.remove(&ip);
        }
        false
    }

    fn record_failure(&mut self, ip: IpAddr, now: Instant) {
        if self.entries.len() >= MAX_TRACKED_IPS && !self.entries.contains_key(&ip) {
            self.entries
                .retain(|_, (_, until)| until.is_some_and(|u| now < u));
            if self.entries.len() >= MAX_TRACKED_IPS {
                if let Some(evict) = self.entries.keys().next().copied() {
                    self.entries.remove(&evict);
                }
            }
        }
        let entry = self.entries.entry(ip).or_insert((0, None));
        entry.0 = entry.0.saturating_add(1);
        if entry.0 >= MAX_AUTH_FAILURES {
            entry.1 = Some(now + LOCKOUT_DURATION);
            entry.0 = 0;
        }
    }

    fn record_success(&mut self, ip: IpAddr) {
        self.entries.remove(&ip);
    }
}

struct P256KeyPair {
    key: P256SigningKey,
    pub_sec1: Vec<u8>,
}

impl P256KeyPair {
    fn generate() -> io::Result<Self> {
        let mut raw = [0u8; 32];
        loop {
            getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
            if let Ok(key) = P256SigningKey::from_slice(&raw) {
                raw.fill(0);
                let pub_sec1 = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
                return Ok(Self { key, pub_sec1 });
            }
        }
    }

    fn from_pkcs8_der(der: &[u8]) -> io::Result<Self> {
        let key = P256SigningKey::from_pkcs8_der(der)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let pub_sec1 = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
        Ok(Self { key, pub_sec1 })
    }

    fn to_pkcs8_der(&self) -> io::Result<Vec<u8>> {
        self.key
            .to_pkcs8_der()
            .map(|doc| doc.as_bytes().to_vec())
            .map_err(|e| io::Error::other(e.to_string()))
    }
}

impl PublicKeyData for P256KeyPair {
    fn der_bytes(&self) -> &[u8] {
        &self.pub_sec1
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P256_SHA256
    }
}

impl RcgenSigningKey for P256KeyPair {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: DerSignature = self.key.sign(msg);
        Ok(sig.to_bytes().to_vec())
    }
}

fn sha256_fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn local_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

fn desired_sans(allow_lan: bool) -> Vec<String> {
    let mut sans = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    if allow_lan {
        let ip = local_ip();
        if !sans.contains(&ip) {
            sans.push(ip);
        }
    }
    sans
}

fn cert_paths() -> Option<(PathBuf, PathBuf)> {
    let dir = crate::settings::OndraneSettings::config_path()
        .parent()?
        .to_path_buf();
    Some((dir.join("remote-cert.der"), dir.join("remote-cert.sans")))
}

fn build_cert(sans: &[String], key_pair: &P256KeyPair) -> io::Result<CertificateDer<'static>> {
    let mut serial = [0u8; 16];
    getrandom::fill(&mut serial).map_err(|e| io::Error::other(e.to_string()))?;
    serial[0] = (serial[0] & 0x7F) | 0x01;
    let mut params = CertificateParams::new(sans.to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    params
        .distinguished_name
        .push(DnType::CommonName, "Ondrane Remote");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let cert = params
        .self_signed(key_pair)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(cert.der().clone())
}

#[cfg(test)]
fn generate_ephemeral_tls(allow_lan: bool) -> io::Result<(CertificateDer<'static>, Vec<u8>)> {
    let sans = desired_sans(allow_lan);
    let key_pair = P256KeyPair::generate()?;
    let key_der = key_pair.to_pkcs8_der()?;
    let cert_der = build_cert(&sans, &key_pair)?;
    Ok((cert_der, key_der))
}

fn load_or_create_tls(allow_lan: bool) -> io::Result<(CertificateDer<'static>, Vec<u8>)> {
    let sans = desired_sans(allow_lan);
    let sans_text = sans.join("\n");

    let stored_key_der = {
        let b64 = crate::secrets::get(crate::secrets::REMOTE_TLS_KEY);
        (!b64.is_empty()).then(|| base64_decode(&b64)).flatten()
    };

    if let (Some(key_der), Some((cert_path, sans_path))) = (stored_key_der.as_deref(), cert_paths())
    {
        if let (Ok(cert_bytes), Ok(existing_sans)) = (
            std::fs::read(&cert_path),
            std::fs::read_to_string(&sans_path),
        ) {
            let covers_all = sans
                .iter()
                .all(|s| existing_sans.lines().any(|l| l.trim() == s));
            if covers_all && !cert_bytes.is_empty() && P256KeyPair::from_pkcs8_der(key_der).is_ok()
            {
                return Ok((CertificateDer::from(cert_bytes), key_der.to_vec()));
            }
        }
    }

    let key_pair = stored_key_der
        .as_deref()
        .and_then(|d| P256KeyPair::from_pkcs8_der(d).ok())
        .map_or_else(P256KeyPair::generate, Ok)?;
    let key_der = key_pair.to_pkcs8_der()?;
    let cert_der = build_cert(&sans, &key_pair)?;

    let _ = crate::secrets::set(crate::secrets::REMOTE_TLS_KEY, &base64(&key_der));
    if let Some((cert_path, sans_path)) = cert_paths() {
        if let Some(parent) = cert_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&cert_path, cert_der.as_ref());
        let _ = std::fs::write(&sans_path, sans_text);
    }

    Ok((cert_der, key_der))
}

fn build_tls_config(
    cert_der: CertificateDer<'static>,
    key_der: Vec<u8>,
) -> io::Result<Arc<ServerConfig>> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der));
    let config = ServerConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(Arc::new(config))
}

pub struct RemoteServer {
    pub port: u16,
    pub allow_lan: bool,
    pub fingerprint: String,
    stop: Arc<AtomicBool>,
    pub status: Arc<Mutex<RemoteStatus>>,
}

impl RemoteServer {
    /// Start the HTTPS remote control server. Listens on `127.0.0.1` unless
    /// `allow_lan` is true, and refuses an empty password.
    pub fn start(
        allow_lan: bool,
        port: u16,
        password: String,
        on_command: impl Fn(String) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        if password.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "password required",
            ));
        }
        let (cert_der, key_der) = load_or_create_tls(allow_lan)?;
        Self::start_with_tls(allow_lan, port, password, cert_der, key_der, on_command)
    }

    fn start_with_tls(
        allow_lan: bool,
        port: u16,
        password: String,
        cert_der: CertificateDer<'static>,
        key_der: Vec<u8>,
        on_command: impl Fn(String) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        if password.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "password required",
            ));
        }
        let fingerprint = sha256_fingerprint(cert_der.as_ref());
        let tls_config = build_tls_config(cert_der, key_der)?;
        let bind_addr = if allow_lan { "0.0.0.0" } else { "127.0.0.1" };
        let listener = TcpListener::bind((bind_addr, port))?;
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(RemoteStatus::default()));
        let limiter = Arc::new(Mutex::new(AuthLimiter::new()));
        let on_command: Arc<dyn Fn(String) + Send + Sync> = Arc::new(on_command);
        let (stop2, status2, limiter2) = (stop.clone(), status.clone(), limiter.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (st, cb, pw, tls, lim) = (
                    status2.clone(),
                    on_command.clone(),
                    password.clone(),
                    tls_config.clone(),
                    limiter2.clone(),
                );
                std::thread::spawn(move || {
                    let _ = handle_tls(conn, tls, &pw, &st, &lim, &*cb);
                });
            }
        });
        Ok(Self {
            port,
            allow_lan,
            fingerprint,
            stop,
            status,
        })
    }
}

impl Drop for RemoteServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // unblock accept()
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// A password easy to type on a phone: 10 letters and digits, none ambiguous.
pub fn random_password() -> String {
    const T: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789_";
    let mut raw = [0u8; 10];
    getrandom::fill(&mut raw).expect("the system has no random source");
    raw.iter().map(|b| T[(b & 31) as usize] as char).collect()
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' {
            None
        } else {
            Some(val(chunk[2])?)
        };
        let d = if chunk[3] == b'=' {
            None
        } else {
            Some(val(chunk[3])?)
        };
        let n = ((a as u32) << 18)
            | ((b as u32) << 12)
            | ((c.unwrap_or(0) as u32) << 6)
            | d.unwrap_or(0) as u32;
        out.push(((n >> 16) & 0xFF) as u8);
        if c.is_some() {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if d.is_some() {
            out.push((n & 0xFF) as u8);
        }
    }
    Some(out)
}

fn respond(
    s: &mut impl Write,
    code: &str,
    ctype: &str,
    body: &[u8],
    extra: &str,
) -> io::Result<()> {
    write!(
        s,
        "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    )?;
    s.write_all(body)?;
    s.flush()
}

/// Validate a command coming from the page.
pub fn validate(cmd: &str) -> Option<String> {
    if ALLOWED.contains(&cmd) {
        return Some(cmd.to_string());
    }
    if let Some(v) = cmd.strip_prefix("seek:") {
        let f: f32 = v.parse().ok()?;
        return (0.0..=1.0).contains(&f).then(|| format!("seek:{f}"));
    }
    if let Some(v) = cmd.strip_prefix("volume:") {
        let n: i32 = v.parse().ok()?;
        return (0..=200).contains(&n).then(|| format!("volume:{n}"));
    }
    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |byte: u8| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            };
            if let (Some(high), Some(low)) = (hex(b[i + 1]), hex(b[i + 2])) {
                bytes.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        bytes.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn handle_tls(
    tcp: TcpStream,
    tls_config: Arc<ServerConfig>,
    password: &str,
    status: &Mutex<RemoteStatus>,
    limiter: &Mutex<AuthLimiter>,
    on_command: &(dyn Fn(String) + Send + Sync),
) -> io::Result<()> {
    let peer_ip = tcp
        .peer_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let timeout = Some(Duration::from_secs(5));
    tcp.set_read_timeout(timeout)?;
    tcp.set_write_timeout(timeout)?;
    let conn = ServerConnection::new(tls_config).map_err(|e| io::Error::other(e.to_string()))?;
    let mut stream = StreamOwned::new(conn, tcp);
    // Complete TLS handshake explicitly before reading any HTTP bytes.
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    handle(&mut stream, peer_ip, password, status, limiter, on_command)
}

fn handle(
    stream: &mut (impl Read + Write),
    peer_ip: IpAddr,
    password: &str,
    status: &Mutex<RemoteStatus>,
    limiter: &Mutex<AuthLimiter>,
    on_command: &(dyn Fn(String) + Send + Sync),
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    // Bounded line read to prevent memory exhaustion DoS
    reader.by_ref().take(8192).read_line(&mut request)?;
    if request.is_empty() {
        return Ok(());
    }

    let mut auth = String::new();
    let mut length = 0usize;
    let mut header_count = 0;
    loop {
        if header_count >= 64 {
            break;
        }
        let mut line = String::new();
        if reader.by_ref().take(2048).read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("authorization:") {
            auth = line[line.len() - v.len()..].trim().to_string();
        }
        if let Some(v) = lower.strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0).min(4096);
        }
    }
    if length > 0 {
        let mut body = vec![0; length];
        let _ = reader.read_exact(&mut body);
    }

    let stream = reader.into_inner();
    let now = Instant::now();
    if limiter
        .lock()
        .map(|mut l| l.is_blocked(peer_ip, now))
        .unwrap_or(false)
    {
        return respond(
            stream,
            "429 Too Many Requests",
            "text/plain",
            b"Too many failed attempts; try again later",
            "Retry-After: 15\r\n",
        );
    }

    let creds = if let Some(stripped) = auth.strip_prefix("Basic ") {
        stripped.trim()
    } else if let Some(stripped) = auth.strip_prefix("basic ") {
        stripped.trim()
    } else {
        ""
    };

    let expected = base64(format!("vlc:{password}").as_bytes());
    let user_empty = base64(format!(":{password}").as_bytes());
    let user_admin = base64(format!("admin:{password}").as_bytes());

    let ok = !creds.is_empty()
        && (constant_time_eq(creds.as_bytes(), expected.as_bytes())
            || constant_time_eq(creds.as_bytes(), user_empty.as_bytes())
            || constant_time_eq(creds.as_bytes(), user_admin.as_bytes()));

    if !ok {
        if !creds.is_empty() {
            if let Ok(mut l) = limiter.lock() {
                l.record_failure(peer_ip, now);
            }
        }
        return respond(
            stream,
            "401 Unauthorized",
            "text/plain",
            b"Password required (user: vlc)",
            "WWW-Authenticate: Basic realm=\"Ondrane\"\r\n",
        );
    }
    if let Ok(mut l) = limiter.lock() {
        l.record_success(peer_ip);
    }

    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    if path.starts_with("/cmd?") || path == "/cmd" {
        if method != "POST" {
            return respond(
                stream,
                "405 Method Not Allowed",
                "text/plain",
                b"use POST",
                "Allow: POST\r\n",
            );
        }
        if let Some(query) = path.split_once('?').map(|x| x.1) {
            for param in query.split('&') {
                if let Some(val) = param.strip_prefix("c=") {
                    let cmd = percent_decode(val);
                    return match validate(&cmd) {
                        Some(c) => {
                            on_command(c);
                            respond(stream, "200 OK", "text/plain", b"ok", "")
                        }
                        None => respond(
                            stream,
                            "400 Bad Request",
                            "text/plain",
                            b"unknown command",
                            "",
                        ),
                    };
                }
            }
        }
        return respond(
            stream,
            "400 Bad Request",
            "text/plain",
            b"missing command",
            "",
        );
    }
    if path == "/status" {
        let json = serde_json::to_vec(&*status.lock().unwrap()).unwrap_or_default();
        return respond(stream, "200 OK", "application/json", &json, "");
    }
    if path == "/" || path.starts_with("/?") {
        return respond(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            PAGE.as_bytes(),
            "",
        );
    }
    respond(stream, "404 Not Found", "text/plain", b"not found", "")
}

const PAGE: &str = r##"<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Ondrane remote</title>
<style>
body{margin:0;background:#0E0E0E;color:#EAEAEA;font-family:Inter,system-ui,sans-serif;display:flex;flex-direction:column;align-items:center;padding:24px 16px;gap:18px}
h1{font-size:18px;font-weight:500;margin:0;text-align:center;max-width:420px;overflow-wrap:anywhere}
.t{color:#969696;font-size:14px}
.row{display:flex;gap:12px;flex-wrap:wrap;justify-content:center}
button{background:#191919;color:#EAEAEA;border:0;border-radius:8px;min-width:64px;height:56px;font-size:20px;cursor:pointer}
button.main{background:#78E3CB;color:#000;min-width:96px}
input[type=range]{width:min(420px,90vw);accent-color:#78E3CB}
</style></head><body>
<h1 id="title">Ondrane</h1><div class="t" id="time">--:-- / --:--</div>
<input id="seek" type="range" min="0" max="1000" value="0">
<div class="row"><button onclick="c('prev')">&#9198;</button><button onclick="c('jump:-short')">&#8634;</button>
<button class="main" id="pp" onclick="c('play-pause')">&#9654;</button>
<button onclick="c('jump:+short')">&#8635;</button><button onclick="c('next')">&#9197;</button></div>
<div class="row"><button onclick="c('stop')">&#9632;</button><button onclick="c('mute')">&#128263;</button>
<button onclick="c('fullscreen')">&#9974;</button></div>
<input id="vol" type="range" min="0" max="200" value="80">
<script>
function c(x){fetch('/cmd?c='+encodeURIComponent(x),{method:'POST'})}
function f(ms){ms=Math.max(0,ms/1000|0);let h=ms/3600|0,m=(ms/60|0)%60,s=ms%60;return (h?h+':':'')+String(m).padStart(2,'0')+':'+String(s).padStart(2,'0')}
let busy=false;const seek=document.getElementById('seek'),vol=document.getElementById('vol');
seek.oninput=()=>busy=true;seek.onchange=()=>{c('seek:'+(seek.value/1000));busy=false};
vol.onchange=()=>c('volume:'+vol.value);
async function r(){try{const s=await (await fetch('/status')).json();
document.getElementById('title').textContent=s.title||'Ondrane';
document.getElementById('time').textContent=f(s.time_ms)+' / '+f(s.length_ms);
document.getElementById('pp').innerHTML=s.playing?'&#10074;&#10074;':'&#9654;';
if(!busy&&s.length_ms>0)seek.value=s.time_ms/s.length_ms*1000;if(document.activeElement!==vol)vol.value=s.volume}catch(e){}}
setInterval(r,1000);r();
</script></body></html>"##;

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};

    #[derive(Debug)]
    struct PinCertVerifier(CertificateDer<'static>);

    impl ServerCertVerifier for PinCertVerifier {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            if end_entity.as_ref() == self.0.as_ref() {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer,
                ))
            }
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
                &rustls_rustcrypto::provider().signature_verification_algorithms,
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
                &rustls_rustcrypto::provider().signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls_rustcrypto::provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    fn https_send(port: u16, cert: &CertificateDer<'static>, req: &str) -> String {
        let client_cfg = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinCertVerifier(cert.clone())))
                .with_no_client_auth(),
        );
        let server_name = ServerName::try_from("localhost").unwrap();
        let conn = ClientConnection::new(client_cfg, server_name).unwrap();
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut s = StreamOwned::new(conn, tcp);
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    #[test]
    fn malformed_unicode_percent_encoding_does_not_panic() {
        assert_eq!(percent_decode("%aé%🚀%"), "%aé%🚀%");
        assert_eq!(percent_decode("seek%3A0.5"), "seek:0.5");
        assert_eq!(percent_decode("%C3%A9"), "é");
    }

    #[test]
    fn base64_roundtrip() {
        let data = b"ondrane-tls-pkcs8-sample-bytes!";
        let enc = base64(data);
        assert_eq!(base64_decode(&enc).as_deref(), Some(data.as_slice()));
        assert!(base64_decode("bad").is_none());
    }

    #[test]
    fn random_passwords() {
        let (a, b) = (random_password(), random_password());
        assert_eq!(a.len(), 10);
        assert_ne!(a, b);
    }

    #[test]
    fn commands_and_auth() {
        assert_eq!(validate("play-pause").as_deref(), Some("play-pause"));
        assert_eq!(validate("seek:0.5").as_deref(), Some("seek:0.5"));
        assert!(validate("seek:2").is_none());
        assert!(validate("quit").is_none());
        assert_eq!(base64(b"vlc:pw"), "dmxjOnB3");
    }

    #[test]
    fn rejects_empty_password() {
        assert!(RemoteServer::start(false, 0, "   ".into(), |_| {}).is_err());
    }

    #[test]
    fn serves_https_rejects_plain_http_enforces_post_and_rate_limits() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (cert, key) = generate_ephemeral_tls(false).unwrap();
        let server = RemoteServer::start_with_tls(false, port, "pw".into(), cert.clone(), key, {
            let g = got.clone();
            move |c| g.lock().unwrap().push(c)
        })
        .unwrap();
        assert!(!server.allow_lan);
        assert!(!server.fingerprint.is_empty());

        // Plain HTTP must be rejected by the TLS handshake.
        let mut plain = TcpStream::connect(("127.0.0.1", port)).unwrap();
        plain
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = plain.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        let mut plain_out = Vec::new();
        let _ = plain.read_to_end(&mut plain_out);
        assert!(!String::from_utf8_lossy(&plain_out).starts_with("HTTP/1.1 200"));
        assert!(!String::from_utf8_lossy(&plain_out).starts_with("HTTP/1.1 401"));

        // Missing auth -> 401.
        assert!(https_send(port, &cert, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 401"));

        let auth = base64(b"vlc:pw");
        // GET /cmd must be refused with 405.
        let r_get = https_send(
            port,
            &cert,
            &format!("GET /cmd?c=next HTTP/1.1\r\nAuthorization: Basic {auth}\r\n\r\n"),
        );
        assert!(r_get.starts_with("HTTP/1.1 405"));
        assert!(got.lock().unwrap().is_empty());

        // POST /cmd succeeds.
        let r = https_send(
            port,
            &cert,
            &format!("POST /cmd?c=next HTTP/1.1\r\nAuthorization: Basic {auth}\r\n\r\n"),
        );
        assert!(r.starts_with("HTTP/1.1 200"));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(got.lock().unwrap().as_slice(), ["next"]);

        // Lowercase auth header and multi-param query.
        let r2 = https_send(
            port,
            &cert,
            &format!(
                "POST /cmd?other=1&c=play-pause HTTP/1.1\r\nauthorization: basic {auth}\r\n\r\n"
            ),
        );
        assert!(r2.starts_with("HTTP/1.1 200"));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(got.lock().unwrap().as_slice(), ["next", "play-pause"]);

        // 5 bad credentials trigger 429 lockout.
        let bad = base64(b"vlc:wrong");
        for _ in 0..MAX_AUTH_FAILURES {
            let resp = https_send(
                port,
                &cert,
                &format!("GET / HTTP/1.1\r\nAuthorization: Basic {bad}\r\n\r\n"),
            );
            assert!(resp.starts_with("HTTP/1.1 401"));
        }
        let locked = https_send(
            port,
            &cert,
            &format!("GET / HTTP/1.1\r\nAuthorization: Basic {auth}\r\n\r\n"),
        );
        assert!(locked.starts_with("HTTP/1.1 429"));
    }
}
