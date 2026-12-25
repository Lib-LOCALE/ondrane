//! Live and segmented network streams: HLS playlists (MPEG-TS or fragmented MP4
//! segments, sound in the same or in a separate playlist) and endless radio
//! streams (MP3, AAC). A pump thread downloads the stream and
//! splits it into timed packets; the playback threads decode from that buffer.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use filmcraft_codecs::audio::{adts_split, PacketDecoder};
use filmcraft_codecs::video::{H264Decoder, HevcDecoder};
use filmcraft_codecs::VideoDecoder;
use filmcraft_frame::{AudioBuffer, VideoFrame};
use filmcraft_media::{
    AudioStreamInfo, FrameRequest, MediaError, MediaInfo, MediaKind, MediaSource, Result,
    VideoStreamInfo,
};
use filmcraft_mpegts::{Codec, Kind};
use filmcraft_time::{FrameRate, Tick};

const NS: i64 = 1_000_000_000;
/// The pump stays at most this far ahead of playback.
const AHEAD_NS: i64 = 30 * NS;
/// Packets older than this behind playback are dropped.
const BEHIND_NS: i64 = 30 * NS;
/// A wait for data longer than this is a stalled stream.
const STALL: Duration = Duration::from_secs(20);
/// Playlists and segments bigger than this are refused.
const MAX_BODY: u64 = 64 << 20;

fn io_err(e: impl std::fmt::Display) -> MediaError {
    MediaError::Io(e.to_string())
}

// ----------------------------------------------------------------------------
// Playlists
// ----------------------------------------------------------------------------

/// A resource, or a byte range (offset, length) of it.
#[derive(Clone, Debug, PartialEq)]
struct Part {
    url: String,
    range: Option<(u64, u64)>,
}

impl Part {
    fn get(&self) -> std::result::Result<Vec<u8>, String> {
        super::net::get_part(&self.url, self.range, MAX_BODY)
            .map(|r| r.1)
            .map_err(|e| e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Segment {
    part: Part,
    /// Initialization section (fragmented MP4).
    map: Option<Part>,
    seq: u64,
    dur: f64,
    /// The timestamps restart here (`#EXT-X-DISCONTINUITY`).
    disc: bool,
    /// How many restarts precede this segment in the whole stream.
    run: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct MediaPlaylist {
    segs: Vec<Segment>,
    target: f64,
    ended: bool,
}

impl MediaPlaylist {
    /// Media time where each segment starts.
    fn starts(&self) -> Vec<i64> {
        let mut t = 0.0;
        self.segs
            .iter()
            .map(|s| {
                let at = (t * NS as f64) as i64;
                t += s.dur;
                at
            })
            .collect()
    }

    fn duration_ns(&self) -> i64 {
        (self.segs.iter().map(|s| s.dur).sum::<f64>() * NS as f64) as i64
    }
}

/// One quality of a stream.
#[derive(Clone, Debug, Default, PartialEq)]
struct Variant {
    bandwidth: u64,
    url: String,
    /// Playlist of the sound, when it is not in the variant itself.
    audio: Option<String>,
    /// Every codec it names is one we decode.
    playable: bool,
}

#[derive(Debug, PartialEq)]
enum Playlist {
    Master(Vec<Variant>),
    Media(MediaPlaylist),
}

/// Whether a `CODECS` list only names H.264, HEVC, AAC and MP3.
fn decodable(codecs: &str) -> bool {
    codecs.split(',').map(str::trim).all(|c| {
        ["avc1", "avc3", "hvc1", "hev1", "mp4a"]
            .iter()
            .any(|k| c.starts_with(k))
    })
}

/// "length[@offset]"; without an offset the range follows the previous one.
fn byte_range(s: &str, next: u64) -> Option<(u64, u64)> {
    let (len, at) = match s.trim().split_once('@') {
        Some((len, at)) => (len, at.trim().parse().ok()?),
        None => (s.trim(), next),
    };
    Some((at, len.trim().parse().ok()?))
}

fn join(base: &str, uri: &str) -> String {
    url::Url::parse(base)
        .and_then(|b| b.join(uri.trim()))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| uri.trim().to_string())
}

fn attr<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = line.split_once(':')?.1;
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let (value, next) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], q[end + 1..].trim_start_matches(','))
        } else {
            match after.split_once(',') {
                Some((v, n)) => (v, n),
                None => (after, ""),
            }
        };
        if key.trim().eq_ignore_ascii_case(name) {
            return Some(value);
        }
        rest = next;
    }
    None
}

/// An HLS playlist (RFC 8216). Encrypted streams are refused.
fn parse_hls(base: &str, text: &str) -> std::result::Result<Playlist, String> {
    let mut variants = Vec::new();
    let mut pl = MediaPlaylist::default();
    let mut seq = 0u64;
    let mut dur = None;
    let mut disc = false;
    let mut run = 0u64;
    let mut map = None;
    let mut range: Option<&str> = None;
    let mut range_end = 0u64;
    let mut variant = None;
    // (group, address, default) of the separate audio playlists
    let mut sounds: Vec<(String, Option<String>, bool)> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(tag) = line.strip_prefix('#') {
            let name = tag.split(':').next().unwrap_or_default();
            let value = tag.split_once(':').map_or("", |v| v.1);
            match name {
                "EXT-X-STREAM-INF" => {
                    // `audio` holds the group name until every line is read
                    variant = Some(Variant {
                        bandwidth: attr(line, "BANDWIDTH")
                            .and_then(|b| b.parse().ok())
                            .unwrap_or(0),
                        url: String::new(),
                        audio: attr(line, "AUDIO").map(str::to_string),
                        playable: attr(line, "CODECS").is_none_or(decodable),
                    })
                }
                "EXT-X-MEDIA" if attr(line, "TYPE") == Some("AUDIO") => sounds.push((
                    attr(line, "GROUP-ID").unwrap_or_default().to_string(),
                    attr(line, "URI").map(|u| join(base, u)),
                    attr(line, "DEFAULT") == Some("YES"),
                )),
                "EXT-X-MEDIA-SEQUENCE" => seq = value.trim().parse().unwrap_or(0),
                "EXT-X-TARGETDURATION" => pl.target = value.trim().parse().unwrap_or(0.0),
                "EXTINF" => {
                    dur = Some(
                        value
                            .split(',')
                            .next()
                            .and_then(|d| d.trim().parse::<f64>().ok())
                            .unwrap_or(0.0),
                    )
                }
                "EXT-X-DISCONTINUITY" => {
                    disc = true;
                    run += 1;
                }
                "EXT-X-DISCONTINUITY-SEQUENCE" => run = value.trim().parse().unwrap_or(0),
                "EXT-X-BYTERANGE" => range = Some(value),
                "EXT-X-ENDLIST" => pl.ended = true,
                "EXT-X-KEY" if attr(line, "METHOD").is_some_and(|m| m != "NONE") => {
                    return Err("encrypted streams are not supported".into())
                }
                "EXT-X-MAP" => {
                    let uri = attr(line, "URI").ok_or("initialization section without address")?;
                    map = Some(Part {
                        url: join(base, uri),
                        range: attr(line, "BYTERANGE").and_then(|r| byte_range(r, 0)),
                    });
                }
                _ => {}
            }
        } else if let Some(v) = variant.take() {
            variants.push(Variant {
                url: join(base, line),
                ..v
            });
        } else if let Some(d) = dur.take() {
            let range = range.take().and_then(|r| byte_range(r, range_end));
            range_end = range.map_or(0, |(at, len)| at.saturating_add(len));
            pl.segs.push(Segment {
                part: Part {
                    url: join(base, line),
                    range,
                },
                map: map.clone(),
                seq,
                dur: d,
                disc: std::mem::take(&mut disc),
                run,
            });
            seq += 1;
        }
    }
    if !variants.is_empty() {
        for v in &mut variants {
            let group = v.audio.take();
            let mut of_group = sounds.iter().filter(|s| Some(&s.0) == group.as_ref());
            v.audio = of_group
                .clone()
                .find(|s| s.2)
                .or_else(|| of_group.next())
                .and_then(|s| s.1.clone());
        }
        return Ok(Playlist::Master(variants));
    }
    if pl.segs.is_empty() && pl.ended {
        return Err("empty playlist".into());
    }
    Ok(Playlist::Media(pl))
}

/// The first stream address of an M3U or PLS playlist.
fn first_entry(base: &str, text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter_map(|l| {
            if l.is_empty() || l.starts_with('#') || l.starts_with('[') {
                return None;
            }
            match l.split_once('=') {
                Some((k, v)) if k.to_ascii_lowercase().starts_with("file") => Some(v.trim()),
                Some(_) if !l.contains("://") => None,
                _ => Some(l),
            }
        })
        .map(|u| join(base, u))
        .find(|u| super::net::is_http(u))
}

fn is_hls(text: &str) -> bool {
    text.trim_start().starts_with("#EXTM3U")
        && (text.contains("#EXTINF") || text.contains("#EXT-X-STREAM-INF"))
}

/// Whether the address names a playlist by its extension.
pub fn is_playlist_url(url: &str) -> bool {
    let path = url::Url::parse(url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    [".m3u8", ".m3u", ".pls"].iter().any(|e| path.ends_with(e))
}

/// Whether the start of a body is a playlist rather than media.
pub fn looks_like_playlist(head: &[u8]) -> bool {
    let h = String::from_utf8_lossy(&head[..head.len().min(64)]);
    let h = h.trim_start_matches('\u{feff}').trim_start();
    h.starts_with("#EXTM3U") || h.to_ascii_lowercase().starts_with("[playlist]")
}

// ----------------------------------------------------------------------------
// Packet buffer
// ----------------------------------------------------------------------------

#[derive(Clone)]
struct Pkt {
    video: bool,
    /// Media time, ns.
    t: i64,
    key: bool,
    data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Buf {
    pkts: VecDeque<Pkt>,
    /// Absolute index of `pkts[0]`.
    first: u64,
    /// Bumped when the pump restarts elsewhere (seeks in on-demand streams).
    epoch: u64,
    /// Media time the current run of packets starts from.
    run_start: i64,
    end: bool,
    error: Option<String>,
    restart: Option<i64>,
    /// Codecs of the streams, as the container names them.
    vcodec: Option<Codec>,
    acodec: Option<Codec>,
    /// Segments (or radio reads) delivered in this epoch.
    deliveries: u64,
}

impl Buf {
    fn end_t(&self) -> i64 {
        self.pkts.back().map_or(self.run_start, |p| p.t)
    }
}

enum Next {
    Pkt(Pkt),
    Moved,
    End,
    Stalled,
}

/// What the pump and the decoders share.
struct Feed {
    buf: Mutex<Buf>,
    cv: Condvar,
    stop: AtomicBool,
    /// Where the video and the audio are being played (ns, `i64::MIN` unused).
    play: [AtomicI64; 2],
    seekable: bool,
}

impl Feed {
    fn new(seekable: bool) -> Self {
        Self {
            buf: Mutex::new(Buf::default()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            play: [AtomicI64::new(i64::MIN), AtomicI64::new(i64::MIN)],
            seekable,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Buf> {
        self.buf.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn play_t(&self) -> Option<i64> {
        self.play
            .iter()
            .map(|p| p.load(Ordering::SeqCst))
            .filter(|&p| p != i64::MIN)
            .max()
    }

    fn play_min(&self) -> Option<i64> {
        self.play
            .iter()
            .map(|p| p.load(Ordering::SeqCst))
            .filter(|&p| p != i64::MIN)
            .min()
    }

    fn set_codecs(&self, v: Option<Codec>, a: Option<Codec>) {
        let mut b = self.lock();
        if b.vcodec.is_none() {
            b.vcodec = v;
        }
        if b.acodec.is_none() {
            b.acodec = a;
        }
    }

    fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// Add packets of epoch `epoch`; false when that epoch is over.
    fn push(&self, epoch: u64, pkts: Vec<Pkt>) -> bool {
        let mut b = self.lock();
        if b.epoch != epoch || b.restart.is_some() {
            return false;
        }
        b.pkts.extend(pkts);
        b.deliveries += 1;
        if let (Some(lo), Some(hi)) = (self.play_min(), self.play_t()) {
            let keep = (lo - BEHIND_NS).max(hi - 10 * BEHIND_NS);
            while b.pkts.front().is_some_and(|f| f.t < keep) && b.pkts.len() > 1 {
                b.pkts.pop_front();
                b.first += 1;
            }
        }
        self.cv.notify_all();
        true
    }

    fn finish(&self, epoch: u64, error: Option<String>) {
        let mut b = self.lock();
        if b.epoch == epoch {
            b.end = true;
            if b.error.is_none() {
                b.error = error;
            }
            self.cv.notify_all();
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Wait until playback needs more data. False when stopped or restarting.
    fn wait_room(&self) -> bool {
        let mut b = self.lock();
        loop {
            if self.stopped() || b.restart.is_some() {
                return false;
            }
            let ahead = self.play_t().map_or(0, |p| b.end_t() - p);
            if ahead < AHEAD_NS {
                return true;
            }
            b = self
                .cv
                .wait_timeout(b, Duration::from_millis(200))
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// The pump picks up a restart request: the run starts over at `t`.
    fn take_restart(&self) -> Option<(i64, u64)> {
        let mut b = self.lock();
        let t = b.restart.take()?;
        b.run_start = t;
        Some((t, b.epoch))
    }

    /// Ask the pump to start over at media time `t` (on-demand streams).
    fn restart(&self, t: i64) {
        let mut b = self.lock();
        b.first += b.pkts.len() as u64;
        b.pkts.clear();
        b.epoch += 1;
        b.end = false;
        b.error = None;
        b.deliveries = 0;
        b.run_start = t;
        b.restart = Some(t);
        self.cv.notify_all();
    }

    /// Index of the packet to start decoding from for time `t`, waiting for
    /// data (and restarting on-demand streams) as needed.
    fn locate(&self, t: i64, video: bool) -> Result<(u64, u64)> {
        let deadline = Instant::now() + STALL;
        let mut b = self.lock();
        loop {
            if self.stopped() {
                return Err(MediaError::Cancelled);
            }
            let end = b.end_t();
            let far = t < b.run_start - NS / 2 || t > end + 10 * NS;
            if self.seekable && far && b.restart.is_none() {
                drop(b);
                self.restart(t);
                b = self.lock();
                continue;
            }
            // live streams start from what they have; on-demand ones wait for t
            if t <= end || b.end || !self.seekable {
                let mine = |p: &&Pkt| p.video == video && (!video || p.key);
                // the last starting point at or before t, else the first one
                let at = b
                    .pkts
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| mine(p))
                    .take_while(|(_, p)| p.t <= t)
                    .last()
                    .or_else(|| b.pkts.iter().enumerate().find(|(_, p)| mine(p)))
                    .map(|(i, _)| i);
                if let Some(i) = at {
                    return Ok((b.first + i as u64, b.epoch));
                }
            }
            if b.end && b.restart.is_none() {
                if let Some(e) = &b.error {
                    return Err(MediaError::Io(e.clone()));
                }
                return Err(MediaError::Decode("end of stream".into()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(MediaError::Io("the stream stalled".into()));
            }
            b = self
                .cv
                .wait_timeout(b, left.min(Duration::from_millis(200)))
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// The next packet of the kind at or after `*cursor`.
    fn next(&self, cursor: &mut u64, epoch: u64, video: bool, wait: Duration) -> Next {
        let deadline = Instant::now() + wait;
        let mut b = self.lock();
        loop {
            if b.epoch != epoch || self.stopped() {
                return Next::Moved;
            }
            if *cursor < b.first {
                *cursor = b.first;
            }
            let from = (*cursor - b.first) as usize;
            if let Some(k) = b.pkts.iter().skip(from).position(|p| p.video == video) {
                let p = b.pkts[from + k].clone();
                *cursor += k as u64 + 1;
                return Next::Pkt(p);
            }
            *cursor = b.first + b.pkts.len() as u64;
            if b.end {
                return Next::End;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Next::Stalled;
            }
            b = self
                .cv
                .wait_timeout(b, left.min(Duration::from_millis(200)))
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }
}

// ----------------------------------------------------------------------------
// Pumps
// ----------------------------------------------------------------------------

/// Timestamps of a segmented stream mapped to media time.
#[derive(Default)]
struct Clock {
    /// 90 kHz origin and the media time it maps to.
    map: Option<(i64, i64)>,
    wrap: i64,
    last: Option<i64>,
    /// Media time the next segment should start at.
    expected: i64,
}

impl Clock {
    const WRAP: i64 = 1 << 33;

    fn unwrap(&mut self, raw: i64) -> i64 {
        let v = raw + self.wrap;
        if let Some(l) = self.last {
            if v < l - Self::WRAP / 2 {
                self.wrap += Self::WRAP;
                return raw + self.wrap;
            }
        }
        v
    }

    fn ns(&self, pts: i64) -> i64 {
        let (p0, t0) = self.map.unwrap_or((pts, 0));
        t0 + (pts - p0) * NS / 90_000
    }
}

/// A packet as its container gives it.
pub(super) struct Raw {
    pub video: bool,
    /// Presentation time on the 90 kHz clock.
    pub pts: Option<i64>,
    pub key: bool,
    pub data: Vec<u8>,
    /// Samples and sample rate of an audio frame, when known.
    pub samples: Option<(i64, i64)>,
}

/// The packets of a segment and the codecs of its streams.
#[derive(Default)]
pub(super) struct Tracks {
    pub video: Option<Codec>,
    pub audio: Option<Codec>,
    pub raw: Vec<Raw>,
}

fn split_ts(bytes: &[u8]) -> std::result::Result<Tracks, String> {
    let file = filmcraft_mpegts::open(bytes).map_err(|e| e.to_string())?;
    let vi = file.find(Kind::Video, |c| matches!(c, Codec::H264 | Codec::Hevc));
    let ai = file.find(Kind::Audio, |c| {
        matches!(c, Codec::AacAdts | Codec::MpegAudio)
    });
    let mut raw = Vec::new();
    for (si, video) in [(vi, true), (ai, false)] {
        let Some(si) = si else { continue };
        let st = &file.streams[si];
        for (ui, u) in st.units.iter().enumerate() {
            let Ok(data) = file.read_unit(bytes, si, ui) else {
                continue;
            };
            let samples = (!video)
                .then(|| filmcraft_mpegts::frame_info(&st.codec, &data))
                .flatten()
                .map(|f| (f.samples as i64, f.sample_rate.max(1) as i64));
            raw.push(Raw {
                video,
                pts: u.pts,
                key: u.key,
                data,
                samples,
            });
        }
    }
    Ok(Tracks {
        video: vi.map(|i| file.streams[i].codec.clone()),
        audio: ai.map(|i| file.streams[i].codec.clone()),
        raw,
    })
}

/// Timestamp origins (90 kHz, media time) by run of the stream, shared by the
/// video and the audio playlists so that both stay in step.
type Origins = Arc<Mutex<HashMap<u64, (i64, i64)>>>;

/// Turns segments into timed packets.
#[derive(Default)]
struct Splitter {
    clock: Clock,
    origins: Option<Origins>,
    last_audio: Option<(i64, i64)>,
    /// Video and audio codecs of the last segment.
    codecs: (Option<Codec>, Option<Codec>),
}

impl Splitter {
    fn new(origins: Option<Origins>) -> Self {
        Self {
            origins,
            ..Self::default()
        }
    }

    /// The origin of a new run whose first timestamp is `min`: the one the
    /// other playlist found for the same run, if it makes sense here.
    fn origin(&self, min: i64, run: u64) -> (i64, i64) {
        let own = (min, self.clock.expected);
        let Some(o) = &self.origins else { return own };
        let mut o = o.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(p0, t0)) = o.get(&run) {
            let t = t0 + (min - p0) * NS / 90_000;
            if (t - self.clock.expected).abs() < 10 * NS {
                return (p0, t0);
            }
        }
        o.insert(run, own);
        own
    }

    fn segment(&mut self, tracks: Tracks, seg: &Segment) -> Vec<Pkt> {
        let raw = tracks.raw;
        self.codecs = (tracks.video, tracks.audio);
        let Some(min) = raw.iter().filter_map(|r| r.pts).min() else {
            return Vec::new();
        };
        let min = self.clock.unwrap(min);
        let fresh = match self.clock.map {
            None => true,
            Some(_) => seg.disc || (self.clock.ns(min) - self.clock.expected).abs() > 5 * NS,
        };
        if fresh {
            self.clock.map = Some(self.origin(min, seg.run));
            self.last_audio = None;
        }
        let start = self.clock.ns(min);
        self.clock.expected = start + (seg.dur * NS as f64) as i64;
        let mut last_video = start;
        let mut out = Vec::with_capacity(raw.len());
        let mut max_pts = min;
        for r in raw {
            let video = r.video;
            let pts = r.pts.map(|p| self.clock.unwrap(p));
            if let Some(p) = pts {
                max_pts = max_pts.max(p);
            }
            let t = if video {
                let t = pts.map_or(last_video, |p| self.clock.ns(p));
                last_video = t;
                t
            } else {
                let t = match (pts, self.last_audio) {
                    (Some(p), _) => self.clock.ns(p),
                    (None, Some((t, d))) => t + d,
                    (None, None) => start,
                };
                let d = r.samples.map_or(0, |(n, r)| n * NS / r);
                self.last_audio = Some((t, d));
                t
            };
            out.push(Pkt {
                video,
                t,
                key: r.key || !video,
                data: Arc::new(r.data),
            });
        }
        self.clock.last = Some(max_pts);
        out
    }
}

/// Download a segment (and its initialization section, kept in `init`).
fn fetch(seg: &Segment, init: &mut Option<(Part, Vec<u8>)>) -> std::result::Result<Tracks, String> {
    let bytes = seg.part.get()?;
    let Some(map) = seg.map.as_ref().filter(|_| super::fmp4::is_mp4(&bytes)) else {
        return split_ts(&bytes);
    };
    if init.as_ref().is_none_or(|(p, _)| p != map) {
        *init = Some((map.clone(), map.get()?));
    }
    super::fmp4::split(init.as_ref().map_or(&[], |i| i.1.as_slice()), &bytes)
}

fn hls_pump(feed: Arc<Feed>, url: String, mut pl: MediaPlaylist, origins: Option<Origins>) {
    let starts = pl.starts();
    let live = !pl.ended;
    let mut next = match pl.segs.first() {
        Some(f) if live => pl.segs.len().saturating_sub(3) as u64 + f.seq,
        Some(f) => f.seq,
        None => 0,
    };
    let mut split = Splitter::new(origins.clone());
    let mut init = None;
    let mut epoch = feed.epoch();
    let mut reloaded = Instant::now();
    let mut failures = 0;
    let mut jumped = false;
    while !feed.stopped() {
        if let Some((t, e)) = feed.take_restart() {
            epoch = e;
            let k = starts.partition_point(|&s| s <= t).saturating_sub(1);
            next = pl.segs.get(k).map_or(next, |s| s.seq);
            split = Splitter::new(origins.clone());
            split.clock.expected = starts.get(k).copied().unwrap_or(0);
            feed.lock().run_start = split.clock.expected;
        }
        if !feed.wait_room() {
            if feed.stopped() {
                return;
            }
            continue;
        }
        let Some(seg) = pl.segs.iter().find(|s| s.seq == next).cloned() else {
            if !live {
                feed.finish(epoch, None);
                let b = feed.lock();
                let _ = feed.cv.wait_timeout(b, Duration::from_millis(200));
                continue;
            }
            if pl.segs.first().is_some_and(|f| next < f.seq) {
                // fell behind the window (long pause): join it again
                next = pl.segs[0].seq;
                jumped = true;
                continue;
            }
            let wait = Duration::from_secs_f64((pl.target / 2.0).clamp(1.0, 5.0));
            let since = reloaded.elapsed();
            if since < wait {
                std::thread::sleep((wait - since).min(Duration::from_millis(250)));
                continue;
            }
            reloaded = Instant::now();
            match super::net::get(&url, MAX_BODY)
                .map_err(|e| e.to_string())
                .and_then(|(_, b)| parse_hls(&url, &String::from_utf8_lossy(&b)))
            {
                Ok(Playlist::Media(p)) => {
                    failures = 0;
                    pl = p;
                }
                Ok(Playlist::Master(_)) => {}
                Err(e) => {
                    failures += 1;
                    if failures >= 5 {
                        feed.finish(epoch, Some(e));
                        return;
                    }
                }
            }
            continue;
        };
        let pkts = fetch(&seg, &mut init).map(|tracks| {
            let seg = Segment {
                disc: seg.disc || std::mem::take(&mut jumped),
                ..seg.clone()
            };
            split.segment(tracks, &seg)
        });
        next = seg.seq + 1;
        match pkts {
            Ok(p) => {
                failures = 0;
                feed.set_codecs(split.codecs.0.clone(), split.codecs.1.clone());
                feed.push(epoch, p);
            }
            Err(e) => {
                eprintln!("stream segment {}: {e}", seg.part.url);
                jumped = true;
                failures += 1;
                if failures >= 5 {
                    feed.finish(epoch, Some(e));
                    if live {
                        return;
                    }
                }
            }
        }
    }
}

/// The audio codec of an endless stream.
fn radio_codec(ctype: &str, head: &[u8]) -> Option<Codec> {
    match ctype {
        "audio/mpeg" | "audio/mp3" | "audio/x-mpeg" => return Some(Codec::MpegAudio),
        "audio/aac" | "audio/aacp" | "audio/x-aac" => return Some(Codec::AacAdts),
        _ => {}
    }
    let mut pos = 0;
    while pos + 4 < head.len() {
        for c in [Codec::AacAdts, Codec::MpegAudio] {
            if let Some(n) = filmcraft_mpegts::frame_bytes(&c, &head[pos..]) {
                if filmcraft_mpegts::frame_bytes(&c, head.get(pos + n..).unwrap_or_default())
                    .is_some()
                {
                    return Some(c);
                }
            }
        }
        pos += 1;
    }
    None
}

/// Cuts audio frames out of a byte stream.
struct FrameCutter {
    codec: Codec,
    acc: Vec<u8>,
    t: i64,
}

impl FrameCutter {
    fn feed(&mut self, data: &[u8], done: bool) -> Vec<Pkt> {
        self.acc.extend_from_slice(data);
        let mut out = Vec::new();
        let mut pos = 0;
        // a header needs up to 10 bytes to be judged
        while pos + 10 <= self.acc.len() || (done && pos + 4 <= self.acc.len()) {
            let b = &self.acc[pos..];
            if b.starts_with(b"ID3") && b.len() >= 10 {
                let size = b[6..10]
                    .iter()
                    .fold(0usize, |a, &x| (a << 7) | (x & 0x7f) as usize);
                if b.len() < size + 10 {
                    break;
                }
                pos += size + 10;
                continue;
            }
            let Some(n) = filmcraft_mpegts::frame_bytes(&self.codec, b) else {
                pos += 1;
                continue;
            };
            if b.len() < n + 10 && !done {
                break;
            }
            // a header must follow, or this was a false sync
            if b.len() >= n + 10 && filmcraft_mpegts::frame_bytes(&self.codec, &b[n..]).is_none() {
                pos += 1;
                continue;
            }
            let frame = b[..n.min(b.len())].to_vec();
            if let Some(info) = filmcraft_mpegts::frame_info(&self.codec, &frame) {
                out.push(Pkt {
                    video: false,
                    t: self.t,
                    key: true,
                    data: Arc::new(frame),
                });
                self.t += info.samples as i64 * NS / info.sample_rate.max(1) as i64;
            }
            pos += n;
        }
        self.acc.drain(..pos.min(self.acc.len()));
        if self.acc.len() > 1 << 20 {
            self.acc.clear();
        }
        out
    }
}

fn radio_pump(
    feed: Arc<Feed>,
    url: String,
    mut body: Box<dyn Read + Send>,
    mut cutter: FrameCutter,
) {
    let epoch = feed.epoch();
    let mut chunk = vec![0u8; 16 * 1024];
    let mut retries = 0;
    while !feed.stopped() {
        if !feed.wait_room() {
            continue;
        }
        match body.read(&mut chunk) {
            Ok(n) if n > 0 => {
                retries = 0;
                let p = cutter.feed(&chunk[..n], false);
                if !p.is_empty() {
                    feed.push(epoch, p);
                }
            }
            r => {
                if feed.stopped() {
                    return;
                }
                retries += 1;
                let why = match r {
                    Err(e) => e.to_string(),
                    _ => "the server closed the stream".to_string(),
                };
                if retries > 5 {
                    feed.finish(epoch, Some(why));
                    return;
                }
                std::thread::sleep(Duration::from_millis(500 * retries));
                match connect(&url) {
                    Ok((_, _, b)) => {
                        body = b;
                        cutter.acc.clear();
                    }
                    Err(e) => eprintln!("reconnecting {url}: {e}"),
                }
            }
        }
    }
}

type Response = (String, Option<String>, Box<dyn Read + Send>);

/// GET an endless stream: content type, station name, body.
fn connect(url: &str) -> std::result::Result<Response, String> {
    let resp = super::net::stream_agent()
        .get(url)
        .call()
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let ctype = super::net::content_type(resp.headers());
    let name = resp
        .headers()
        .get("icy-name")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok((ctype, name, Box::new(resp.into_body().into_reader())))
}

// ----------------------------------------------------------------------------
// The source
// ----------------------------------------------------------------------------

#[derive(Default)]
struct VideoState {
    cursor: u64,
    epoch: u64,
    ready: bool,
    dec: Option<Box<dyn VideoDecoder>>,
    queue: VecDeque<(i64, Arc<VideoFrame>)>,
    last: Option<(i64, Arc<VideoFrame>)>,
    from: i64,
    eof: bool,
}

#[derive(Default)]
struct AudioState {
    cursor: u64,
    epoch: u64,
    ready: bool,
    dec: Option<PacketDecoder>,
    buf: Vec<Vec<f32>>,
    start: i64,
    eof: bool,
}

impl AudioState {
    fn end(&self) -> i64 {
        self.start + self.buf.first().map_or(0, Vec::len) as i64
    }
}

/// An HLS stream or an endless radio stream.
pub struct LiveSource {
    info: MediaInfo,
    feed: Arc<Feed>,
    /// Where the sound comes from: `feed`, or its own playlist.
    audio_feed: Arc<Feed>,
    vcodec: Option<Codec>,
    acodec: Option<Codec>,
    frame_ns: i64,
    video: Mutex<VideoState>,
    audio: Mutex<AudioState>,
    /// Station name (radio).
    pub title: Option<String>,
}

impl Drop for LiveSource {
    fn drop(&mut self) {
        for f in [&self.feed, &self.audio_feed] {
            f.stop.store(true, Ordering::SeqCst);
            f.cv.notify_all();
        }
    }
}

fn video_decoder(c: &Codec) -> Box<dyn VideoDecoder> {
    if *c == Codec::Hevc {
        Box::new(HevcDecoder::annexb())
    } else {
        Box::new(H264Decoder::annexb())
    }
}

fn audio_decoder(c: &Codec, rate: u32) -> PacketDecoder {
    if *c == Codec::AacAdts {
        PacketDecoder::lazy_aac()
    } else {
        PacketDecoder::lazy_mpeg_audio(rate)
    }
}

fn decode_audio(c: &Codec, dec: &mut PacketDecoder, data: &[u8]) -> Vec<Vec<f32>> {
    if *c == Codec::AacAdts {
        let Some((asc, payload)) = adts_split(data) else {
            return Vec::new();
        };
        if dec.ensure_aac(&asc).is_err() {
            return Vec::new();
        }
        return dec.decode(payload, 0).unwrap_or_default();
    }
    dec.decode(data, 0).unwrap_or_default()
}

/// Open an HLS playlist, an M3U/PLS playlist or an endless stream.
pub fn open(url: &str) -> std::result::Result<LiveSource, String> {
    let mut url = url.trim().to_string();
    for _ in 0..4 {
        let (ctype, title, mut body) = connect(&url)?;
        let mut head = vec![0u8; 4096];
        let n = read_some(&mut body, &mut head);
        head.truncate(n);
        let textual = looks_like_playlist(&head)
            || ctype.contains("mpegurl")
            || ctype.contains("scpls")
            || ctype == "text/plain";
        if !textual {
            return open_radio(url, ctype, title, body, head);
        }
        let mut rest = Vec::new();
        body.take(MAX_BODY)
            .read_to_end(&mut rest)
            .map_err(|e| e.to_string())?;
        head.extend(rest);
        let text = String::from_utf8_lossy(&head).into_owned();
        if is_hls(&text) {
            return open_hls(url, &text);
        }
        url = first_entry(&url, &text).ok_or("the playlist has no stream address")?;
    }
    Err("too many nested playlists".into())
}

fn read_some(r: &mut dyn Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

/// Download `pl` in the background.
fn start_pump(
    url: String,
    pl: MediaPlaylist,
    origins: Option<Origins>,
) -> std::result::Result<Arc<Feed>, String> {
    let feed = Arc::new(Feed::new(pl.ended));
    let f = feed.clone();
    std::thread::Builder::new()
        .name("ondrane-hls".into())
        .spawn(move || hls_pump(f, url, pl, origins))
        .map_err(|e| e.to_string())?;
    Ok(feed)
}

/// The separate sound of a stream. The pictures play without it if it fails.
fn start_audio(url: String, origins: Origins) -> Option<Arc<Feed>> {
    let started = super::net::get(&url, MAX_BODY)
        .map_err(|e| e.to_string())
        .and_then(|(_, b)| parse_hls(&url, &String::from_utf8_lossy(&b)))
        .and_then(|pl| match pl {
            Playlist::Media(pl) => start_pump(url.clone(), pl, Some(origins)),
            Playlist::Master(_) => Err("not a media playlist".into()),
        });
    started
        .map_err(|e| eprintln!("stream audio {url}: {e}"))
        .ok()
}

fn open_hls(mut url: String, text: &str) -> std::result::Result<LiveSource, String> {
    let mut pl = parse_hls(&url, text)?;
    let mut audio = None;
    for _ in 0..3 {
        let Playlist::Master(mut variants) = pl else {
            break;
        };
        // the best quality: segments are fetched ahead, slow links catch up
        variants.sort_by_key(|v| (v.playable, v.bandwidth));
        let v = variants.pop().ok_or("no stream in the playlist")?;
        let (_, body) = super::net::get(&v.url, MAX_BODY).map_err(|e| e.to_string())?;
        audio = v.audio.filter(|a| *a != v.url);
        url = v.url;
        pl = parse_hls(&url, &String::from_utf8_lossy(&body))?;
    }
    let Playlist::Media(pl) = pl else {
        return Err("nested variant playlists".into());
    };
    let duration = if pl.ended { pl.duration_ns() } else { 0 };
    let origins = audio.is_some().then(Origins::default);
    let feed = start_pump(url, pl, origins.clone())?;
    let audio = audio
        .zip(origins)
        .and_then(|(url, origins)| start_audio(url, origins));
    LiveSource::start(feed, audio, duration, "HLS", None, |b| {
        b.deliveries >= 1 && !b.pkts.is_empty()
    })
}

fn open_radio(
    url: String,
    ctype: String,
    title: Option<String>,
    body: Box<dyn Read + Send>,
    head: Vec<u8>,
) -> std::result::Result<LiveSource, String> {
    let codec = radio_codec(&ctype, &head).ok_or_else(|| {
        format!(
            "unsupported stream ({})",
            if ctype.is_empty() {
                "unknown type"
            } else {
                &ctype
            }
        )
    })?;
    let mut cutter = FrameCutter {
        codec: codec.clone(),
        acc: Vec::new(),
        t: 0,
    };
    let first = cutter.feed(&head, false);
    let feed = Arc::new(Feed::new(false));
    feed.set_codecs(None, Some(codec.clone()));
    feed.push(0, first);
    let f = feed.clone();
    std::thread::Builder::new()
        .name("ondrane-radio".into())
        .spawn(move || radio_pump(f, url, body, cutter))
        .map_err(|e| e.to_string())?;
    LiveSource::start(feed, None, 0, "Stream", title, |b| b.pkts.len() >= 8)
}

impl LiveSource {
    /// Wait for the first packets, then describe the streams from them.
    fn start(
        feed: Arc<Feed>,
        separate_audio: Option<Arc<Feed>>,
        duration_ns: i64,
        container: &str,
        title: Option<String>,
        ready: impl Fn(&Buf) -> bool,
    ) -> std::result::Result<Self, String> {
        let stop = |e: String| {
            for f in std::iter::once(&feed).chain(&separate_audio) {
                f.stop.store(true, Ordering::SeqCst);
            }
            e
        };
        let deadline = Instant::now() + STALL;
        // the first packets of a kind and their codec
        let first = |feed: &Feed, video: bool| -> std::result::Result<_, String> {
            let mut b = feed.lock();
            while !ready(&b) && !b.end {
                if Instant::now() > deadline {
                    return Err("the stream does not answer".into());
                }
                b = feed
                    .cv
                    .wait_timeout(b, Duration::from_millis(100))
                    .map(|r| r.0)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
            if b.pkts.is_empty() {
                return Err(b.error.clone().unwrap_or_else(|| "no playable data".into()));
            }
            let pkts: Vec<Pkt> = b
                .pkts
                .iter()
                .filter(|p| p.video == video)
                .take(300)
                .cloned()
                .collect();
            let codec = if video { &b.vcodec } else { &b.acodec };
            Ok((pkts, codec.clone()))
        };
        let (vpkts, vcodec) = first(&feed, true).map_err(stop)?;
        let audio_feed = separate_audio.clone().unwrap_or_else(|| feed.clone());
        let (apkts, acodec) = first(&audio_feed, false).unwrap_or_else(|e| {
            eprintln!("stream audio: {e}");
            (Vec::new(), None)
        });
        let vcodec = vcodec.filter(|_| !vpkts.is_empty());
        let acodec = acodec.filter(|_| !apkts.is_empty());
        let mut frame_ns = NS / 25;
        let video = match &vcodec {
            Some(c) => {
                let mut dec = video_decoder(c);
                let mut pic = None;
                for p in vpkts.iter().skip_while(|p| !p.key) {
                    if let Some(f) = dec.decode(&p.data, p.t).unwrap_or_default().pop() {
                        pic = Some(f.frame);
                        break;
                    }
                }
                let pic = pic.or_else(|| dec.flush().pop().map(|f| f.frame));
                let mut ts: Vec<i64> = vpkts.iter().map(|p| p.t).collect();
                ts.sort_unstable();
                let mut d: Vec<i64> = ts
                    .windows(2)
                    .map(|w| w[1] - w[0])
                    .filter(|d| *d > 0)
                    .collect();
                d.sort_unstable();
                if let Some(&m) = d.get(d.len() / 2) {
                    frame_ns = m.clamp(NS / 120, NS / 5);
                }
                pic.map(|f| VideoStreamInfo {
                    width: f.width,
                    height: f.height,
                    frame_rate: FrameRate::from_f64(1e9 / frame_ns as f64),
                    par: f.par,
                    codec: c.name(),
                    pixel_format: String::new(),
                    color: Default::default(),
                    has_alpha: false,
                    bitrate: None,
                    hdr: None,
                })
            }
            None => None,
        };
        let vcodec = vcodec.filter(|_| video.is_some());
        let audio_streams: Vec<AudioStreamInfo> = acodec
            .as_ref()
            .and_then(|c| {
                let info = filmcraft_mpegts::frame_info(c, &apkts[0].data)?;
                let mut dec = audio_decoder(c, info.sample_rate);
                let mut out = Vec::new();
                for p in apkts.iter().take(4) {
                    out = decode_audio(c, &mut dec, &p.data);
                    if !out.is_empty() {
                        break;
                    }
                }
                let n = out.first().map_or(0, Vec::len) as u32;
                let rate = if n > 0 && info.samples > 0 {
                    info.sample_rate * n / info.samples
                } else {
                    info.sample_rate
                };
                Some(AudioStreamInfo {
                    sample_rate: rate.max(1),
                    channels: (out.len() as u32).max(info.channels).max(1),
                    codec: match c {
                        Codec::AacAdts => "AAC".into(),
                        _ => if info.variant == 3 {
                            "MP3"
                        } else {
                            "MPEG Audio"
                        }
                        .into(),
                    },
                    bits_per_sample: None,
                })
            })
            .into_iter()
            .collect();
        let acodec = acodec.filter(|_| !audio_streams.is_empty());
        if video.is_none() && audio_streams.is_empty() {
            return Err(stop("no playable track in the stream".into()));
        }
        let info = MediaInfo {
            name: title.clone().unwrap_or_default(),
            kind: if video.is_some() {
                MediaKind::Movie
            } else {
                MediaKind::AudioOnly
            },
            duration: Tick::from_rational(duration_ns, 1, NS),
            video,
            audio_streams,
            container: container.into(),
            start_timecode: None,
            file_size: None,
        };
        Ok(Self {
            info,
            feed,
            audio_feed,
            vcodec,
            acodec,
            frame_ns,
            video: Mutex::new(VideoState::default()),
            audio: Mutex::new(AudioState::default()),
            title,
        })
    }

    fn video_at(&self, t: i64) -> Result<Arc<VideoFrame>> {
        let codec = self.vcodec.as_ref().ok_or(MediaError::NoStream("video"))?;
        let half = self.frame_ns / 2;
        let mut st = self.video.lock().map_err(io_err)?;
        let st = &mut *st;
        self.feed.play[0].store(t, Ordering::SeqCst);
        loop {
            let pos = st
                .last
                .as_ref()
                .map(|l| l.0)
                .or(st.queue.front().map(|f| f.0))
                .unwrap_or(st.from);
            let backward = t + half < pos && (st.last.is_some() || t < st.from);
            if !st.ready || backward || t > pos + 3 * NS || st.epoch != self.feed.epoch() {
                let (cursor, epoch) = self.feed.locate(t, true)?;
                st.cursor = cursor;
                st.epoch = epoch;
                st.ready = true;
                st.from = t;
                st.queue.clear();
                st.last = None;
                st.eof = false;
                st.dec.get_or_insert_with(|| video_decoder(codec)).reset();
            }
            while st.queue.front().is_some_and(|f| f.0 <= t + half) {
                st.last = st.queue.pop_front();
            }
            if let Some(next) = st.queue.front() {
                return Ok(st.last.as_ref().unwrap_or(next).1.clone());
            }
            if st.eof {
                return st
                    .last
                    .as_ref()
                    .map(|l| l.1.clone())
                    .ok_or_else(|| MediaError::Decode("end of stream".into()));
            }
            let Some(dec) = st.dec.as_mut() else {
                return Err(MediaError::NoStream("video"));
            };
            let out = match self.feed.next(&mut st.cursor, st.epoch, true, STALL) {
                Next::Pkt(p) => dec.decode(&p.data, p.t).unwrap_or_default(),
                Next::End => {
                    st.eof = true;
                    dec.flush()
                }
                Next::Moved => {
                    st.ready = false;
                    continue;
                }
                Next::Stalled => {
                    return st
                        .last
                        .as_ref()
                        .map(|l| l.1.clone())
                        .ok_or_else(|| MediaError::Io("the stream stalled".into()))
                }
            };
            for f in out {
                let at = st.queue.partition_point(|q| q.0 <= f.pts);
                st.queue.insert(at, (f.pts, Arc::new(f.frame)));
            }
        }
    }

    fn audio_at(&self, start: i64, frames: usize, rate: u32) -> Result<AudioBuffer> {
        let codec = self.acodec.as_ref().ok_or(MediaError::NoStream("audio"))?;
        let ainfo = &self.info.audio_streams[0];
        let src_rate = ainfo.sample_rate.max(1) as i64;
        let rate = rate.max(1) as i64;
        let s0 = start * src_rate / rate;
        let s1 = (start + frames as i64) * src_rate / rate + 2;
        let mut st = self.audio.lock().map_err(io_err)?;
        let st = &mut *st;
        self.audio_feed.play[1].store(s0 * NS / src_rate, Ordering::SeqCst);
        let silence = AudioBuffer::silence(rate as u32, ainfo.channels.max(1) as usize, frames);
        let covered = st.ready
            && st.epoch == self.audio_feed.epoch()
            && (st.buf.is_empty() || (s0 >= st.start && s0 <= st.end() + 3 * src_rate));
        if !covered {
            let ns = (s0 * NS / src_rate - NS / 5).max(0);
            match self.audio_feed.locate(ns, false) {
                Ok((cursor, epoch)) => {
                    st.cursor = cursor;
                    st.epoch = epoch;
                }
                Err(MediaError::Io(_)) if !self.audio_feed.seekable => return Ok(silence),
                Err(e) => return Err(e),
            }
            st.ready = true;
            st.buf.clear();
            st.start = 0;
            st.eof = false;
            if let Some(d) = st.dec.as_mut() {
                d.reset();
            }
        }
        while st.end() < s1 && !st.eof {
            let p = match self.audio_feed.next(&mut st.cursor, st.epoch, false, STALL) {
                Next::Pkt(p) => p,
                Next::End => {
                    st.eof = true;
                    break;
                }
                // the stream restarted elsewhere: placed again on the next call
                Next::Moved => {
                    st.ready = false;
                    break;
                }
                // a live stream that stalls plays silence until it comes back
                Next::Stalled => break,
            };
            let dec = st
                .dec
                .get_or_insert_with(|| audio_decoder(codec, ainfo.sample_rate));
            let decoded = decode_audio(codec, dec, &p.data);
            let n = decoded.first().map_or(0, Vec::len);
            if n == 0 {
                continue;
            }
            let at = p.t * src_rate / NS;
            if st.buf.is_empty() || st.buf.len() != decoded.len() {
                st.buf = vec![Vec::new(); decoded.len()];
                st.start = at;
            } else {
                let gap = at - st.end();
                if gap > src_rate / 20 && gap < 10 * src_rate {
                    for c in st.buf.iter_mut() {
                        c.extend(std::iter::repeat_n(0.0, gap as usize));
                    }
                }
            }
            for (c, d) in st.buf.iter_mut().zip(decoded) {
                c.extend(d);
            }
        }
        if st.eof && st.buf.is_empty() {
            return Err(MediaError::Decode("end of stream".into()));
        }
        let old = s0 - st.start - 2 * src_rate;
        if old > 0 {
            for c in st.buf.iter_mut() {
                c.drain(..(old as usize).min(c.len()));
            }
            st.start += old;
        }
        let ch = st.buf.len().max(ainfo.channels as usize).max(1);
        let mut out = AudioBuffer::silence(rate as u32, ch, frames);
        let len = st.buf.first().map_or(0, Vec::len) as i64;
        let ratio = src_rate as f64 / rate as f64;
        for i in 0..frames {
            let pos = (start + i as i64) as f64 * ratio - st.start as f64;
            if pos < 0.0 {
                continue;
            }
            let i0 = pos.floor() as i64;
            if i0 >= len {
                break;
            }
            let f = (pos - i0 as f64) as f32;
            for (o, s) in out.channels.iter_mut().zip(&st.buf) {
                let a = s[i0 as usize];
                let b = s.get(i0 as usize + 1).copied().unwrap_or(a);
                o[i] = a + (b - a) * f;
            }
        }
        Ok(out)
    }
}

impl MediaSource for LiveSource {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn video_frame(&self, req: FrameRequest) -> Result<Arc<VideoFrame>> {
        let t = (req.time.seconds() * 1e9).round() as i64;
        self.video_at(t.max(0))
    }

    fn audio(&self, start: i64, frames: usize, sample_rate: u32) -> Result<AudioBuffer> {
        self.audio_at(start, frames, sample_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_playlist() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"mp4a.40.2,avc1.64001f\",RESOLUTION=848x480\nlow/index.m3u8\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=2000000\nhttps://cdn.example/high.m3u8\n";
        let pl = parse_hls("https://example.com/live/master.m3u8", text).unwrap();
        let variant = |bandwidth, url: &str| Variant {
            bandwidth,
            url: url.into(),
            audio: None,
            playable: true,
        };
        assert_eq!(
            pl,
            Playlist::Master(vec![
                variant(800_000, "https://example.com/live/low/index.m3u8"),
                variant(2_000_000, "https://cdn.example/high.m3u8"),
            ])
        );
    }

    #[test]
    fn separate_audio_and_codecs() {
        let text = include_str!("../../tests/fixtures/hls-fmp4/master.m3u8");
        let Playlist::Master(v) = parse_hls("https://h.net/x/master.m3u8", text).unwrap() else {
            panic!("not a master playlist");
        };
        assert!(!v[0].playable && v[1].playable);
        assert_eq!(v[1].audio.as_deref(), Some("https://h.net/x/a/index.m3u8"));
        // a rendition without address: the sound is in the variant
        let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",DEFAULT=YES\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nv.m3u8\n";
        let Playlist::Master(v) = parse_hls("https://h.net/m.m3u8", text).unwrap() else {
            panic!("not a master playlist");
        };
        assert_eq!(v[0].audio, None);
    }

    #[test]
    fn byte_ranges_and_init_sections() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"m.mp4\",BYTERANGE=\"700@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@700\nm.mp4\n#EXTINF:1,\n#EXT-X-BYTERANGE:50\nm.mp4\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nn.m4s\n#EXT-X-ENDLIST\n";
        let Playlist::Media(pl) = parse_hls("https://h.net/p.m3u8", text).unwrap() else {
            panic!("not a media playlist");
        };
        let ranges: Vec<_> = pl.segs.iter().map(|s| s.part.range).collect();
        assert_eq!(ranges, [Some((700, 100)), Some((800, 50)), None]);
        let map = pl.segs[0].map.as_ref().unwrap();
        assert_eq!(
            (map.url.as_str(), map.range),
            ("https://h.net/m.mp4", Some((0, 700)))
        );
        assert_eq!(pl.segs.iter().map(|s| s.run).collect::<Vec<_>>(), [0, 0, 1]);
        assert_eq!(byte_range("x@1", 0), None);
    }

    #[test]
    fn media_playlist() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:120\n#EXTINF:4.000,\n/a/s120.ts\n#EXTINF:3.5,title\ns121.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4,\ns122.ts\n";
        let Playlist::Media(pl) = parse_hls("https://h.net/x/p.m3u8", text).unwrap() else {
            panic!("not a media playlist");
        };
        assert!(!pl.ended);
        assert_eq!(pl.target, 4.0);
        let seqs: Vec<u64> = pl.segs.iter().map(|s| s.seq).collect();
        assert_eq!(seqs, [120, 121, 122]);
        assert_eq!(pl.segs[0].part.url, "https://h.net/a/s120.ts");
        assert_eq!(pl.segs[1].part.url, "https://h.net/x/s121.ts");
        assert!(pl.segs[2].disc && !pl.segs[1].disc);
        assert_eq!(pl.starts(), [0, 4 * NS, 7_500_000_000]);
        assert!(parse_hls(
            "https://h.net/p.m3u8",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\na.ts\n"
        )
        .is_err());
        assert!(parse_hls(
            "https://h.net/p.m3u8",
            "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n"
        )
        .is_ok());
    }

    #[test]
    fn simple_playlists() {
        let pls =
            "[playlist]\nNumberOfEntries=1\nFile1=http://radio.example:8000/stream\nTitle1=Radio\n";
        assert_eq!(
            first_entry("http://x/a.pls", pls).as_deref(),
            Some("http://radio.example:8000/stream")
        );
        let m3u = "#EXTM3U\n#EXTINF:-1,Radio\nhttps://radio.example/live.mp3\n";
        assert_eq!(
            first_entry("http://x/a.m3u", m3u).as_deref(),
            Some("https://radio.example/live.mp3")
        );
        assert!(is_playlist_url("https://a/b/live.m3u8?token=1"));
        assert!(!is_playlist_url("https://a/b/live.mp3"));
        assert!(looks_like_playlist(b"#EXTM3U\n"));
        assert!(looks_like_playlist(b"[Playlist]\n"));
        assert!(!is_hls(m3u.replace("#EXTINF:-1,Radio\n", "").as_str()));
    }

    #[test]
    fn clock_unwraps_and_rebases() {
        let mut c = Clock::default();
        let a = c.unwrap((1 << 33) - 90_000);
        c.map = Some((a, 0));
        c.last = Some(a);
        let b = c.unwrap(90_000);
        assert_eq!(c.ns(b), 2 * NS);
    }

    /// ADTS frames of silence-like data with valid headers.
    fn adts(n: usize) -> Vec<u8> {
        let len = 20usize;
        let mut out = Vec::new();
        for _ in 0..n {
            // AAC LC, 44.1 kHz, stereo, no CRC
            out.extend([
                0xFF,
                0xF1,
                0x50,
                0x80 | ((len >> 11) as u8 & 3),
                (len >> 3) as u8,
                ((len & 7) << 5) as u8 | 0x1F,
                0xFC,
            ]);
            out.extend(std::iter::repeat_n(0u8, len - 7));
        }
        out
    }

    #[test]
    fn cuts_frames_across_reads() {
        let data = adts(10);
        assert_eq!(radio_codec("", &data), Some(Codec::AacAdts));
        assert_eq!(radio_codec("audio/mpeg", &data), Some(Codec::MpegAudio));
        let mut c = FrameCutter {
            codec: Codec::AacAdts,
            acc: b"junk".to_vec(),
            t: 0,
        };
        let mut pkts = Vec::new();
        for part in data.chunks(13) {
            pkts.extend(c.feed(part, false));
        }
        pkts.extend(c.feed(&[], true));
        assert_eq!(pkts.len(), 10);
        assert!(pkts.iter().all(|p| p.data.len() == 20));
        assert_eq!(pkts[1].t, 1024 * NS / 44_100);
    }

    /// A web radio: an endless MP3 body without ranges, behind a PLS playlist.
    /// The server drops the connection after a few seconds of sound: the
    /// stream reconnects and the time keeps running.
    #[test]
    fn plays_a_web_radio() {
        use std::io::{BufRead, BufReader, Write};
        let mp3: &[u8] = include_bytes!("../../tests/fixtures/radio.mp3");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conns = connections.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                let conns = conns.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(conn.try_clone().unwrap());
                    let mut first = String::new();
                    r.read_line(&mut first).unwrap();
                    loop {
                        let mut l = String::new();
                        if r.read_line(&mut l).unwrap_or(0) == 0 || l.trim().is_empty() {
                            break;
                        }
                    }
                    if first.contains("/radio.pls") {
                        let body = format!("[playlist]\nFile1=http://127.0.0.1:{port}/live\n");
                        let _ = write!(conn, "HTTP/1.1 200 OK\r\nContent-Type: audio/x-scpls\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                        return;
                    }
                    conns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nicy-name: Radio test\r\n\r\n");
                    // an ID3 tag first, as some servers send
                    let _ = conn.write_all(b"ID3\x04\x00\x00\x00\x00\x00\x02ab");
                    for _ in 0..3 {
                        if conn.write_all(mp3).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let src = open(&format!("http://127.0.0.1:{port}/radio.pls")).unwrap();
        assert_eq!(src.title.as_deref(), Some("Radio test"));
        assert!(src.info().video.is_none());
        assert_eq!(src.info().audio_streams[0].codec, "MP3");
        // 10 s of sound out of 2 s files sent 3 times per connection
        let mut loud = 0;
        for k in 0..100 {
            let b = src.audio(k * 4800, 4800, 48_000).unwrap();
            let e: f32 = b.channels[0].iter().map(|x| x * x).sum::<f32>() / 4800.0;
            if e > 1e-3 {
                loud += 1;
            }
        }
        assert!(loud >= 92, "only {loud} of 100 chunks have sound");
        assert!(connections.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }
}

/// Real streams on the Internet (run with `--ignored`).
#[cfg(test)]
mod online {
    use super::*;

    fn energy(src: &LiveSource, from_s: f64, secs: f64) -> f64 {
        let mut e = 0.0;
        let mut n = 0usize;
        let chunk = 2400;
        let mut at = (from_s * 48_000.0) as i64;
        let end = at + (secs * 48_000.0) as i64;
        while at < end {
            let b = src.audio(at, chunk, 48_000).unwrap();
            for c in &b.channels {
                e += c.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                n += c.len();
            }
            at += chunk as i64;
        }
        e / n.max(1) as f64
    }

    #[test]
    #[ignore]
    fn radios() {
        for url in [
            "https://icecast.radiofrance.fr/fip-midfi.mp3",
            "https://icecast.radiofrance.fr/fip-hifi.aac",
            "https://stream.radiofrance.fr/fip/fip.m3u8",
        ] {
            let t = Instant::now();
            let src = open(url).unwrap();
            let opened = t.elapsed();
            let a = &src.info().audio_streams[0];
            let e = energy(&src, 0.0, 6.0);
            eprintln!(
                "{url}: opened in {opened:?}, {} {} Hz {} ch, title {:?}, energy {e:.5}, {:?}",
                a.codec,
                a.sample_rate,
                a.channels,
                src.title,
                t.elapsed()
            );
            assert!(e > 1e-5, "{url}: silent");
            assert_eq!(src.info().duration.seconds(), 0.0);
        }
    }

    #[test]
    #[ignore]
    fn hls_video_on_demand() {
        on_demand(
            "https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8",
            [0.0, 1.0, 2.0, 300.0, 301.0, 60.0],
        );
    }

    /// Fragmented MP4, byte ranges and sound in a separate playlist.
    #[test]
    #[ignore]
    fn hls_fragmented_mp4() {
        on_demand(
            "https://devstreaming-cdn.apple.com/videos/streaming/examples/img_bipbop_adv_example_fmp4/master.m3u8",
            [0.0, 1.0, 2.0, 300.0, 301.0, 60.0],
        );
    }

    fn on_demand(url: &str, at: [f64; 6]) {
        let t = Instant::now();
        let src = open(url).unwrap();
        let info = src.info().clone();
        let v = info.video.clone().unwrap();
        eprintln!(
            "opened in {:?}: {}x{} {} fps {}, {:.0} s, audio {:?}",
            t.elapsed(),
            v.width,
            v.height,
            v.frame_rate.as_f64(),
            v.codec,
            info.duration.seconds(),
            info.audio_streams
        );
        assert!(info.duration.seconds() > 500.0);
        for s in at {
            let t = Instant::now();
            let f = src
                .video_frame(FrameRequest::full(Tick::from_seconds_f64(s)))
                .unwrap();
            let rgba = f.to_rgba8();
            let mean = rgba.iter().map(|&x| x as f64).sum::<f64>() / rgba.len() as f64;
            eprintln!("frame at {s} s: {:?}, mean {mean:.1}", t.elapsed());
            assert_eq!((f.width, f.height), (v.width, v.height));
        }
        let e = energy(&src, 60.0, 3.0);
        eprintln!("audio energy at 60 s: {e:.5}");
        assert!(e > 1e-5);
    }
}
