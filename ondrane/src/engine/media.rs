//! Opening media: target parsing, open options, container probing, track
//! names and languages, embedded text subtitles, posters.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use filmcraft_media::{ByteReader, FrameRequest, MediaSource, SharedReader, SharedSource};

use super::effects::ReplayGain;
use super::lazy::{LazyMkv, LiveSubs};
use super::subs::SubTrack;

/// What a media target points to.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    File(PathBuf),
    Url(String),
}

impl Target {
    /// A local file (path or `file://` URL) or an HTTP(S) URL.
    pub fn parse(target: &str) -> Option<Self> {
        if super::net::is_http(target) {
            return Some(Self::Url(target.trim().to_string()));
        }
        local_path(target).map(Self::File)
    }

    /// File name shown to the user.
    pub fn name(&self) -> String {
        match self {
            Self::File(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            Self::Url(u) => url::Url::parse(u)
                .ok()
                .and_then(|u| {
                    let last = u.path_segments()?.next_back()?.to_string();
                    let decoded = percent_decode(&last);
                    (!decoded.is_empty()).then_some(decoded)
                })
                .unwrap_or_else(|| u.clone()),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(p) => write!(f, "{}", p.display()),
            Self::Url(u) => f.write_str(u),
        }
    }
}

/// `%XX` escapes of a URL path segment decoded.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The local file behind a target: a plain path or a `file://` URL.
pub fn local_path(target: &str) -> Option<PathBuf> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    if let Some((scheme, _)) = target.split_once("://") {
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let url = url::Url::parse(target).ok()?;
        return url.to_file_path().ok();
    }
    Some(PathBuf::from(target))
}

/// The media options the engine understands (VLC syntax, others ignored).
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    pub start_ms: Option<i64>,
    pub start_paused: bool,
    pub no_audio: bool,
    pub no_video: bool,
    pub no_spu: bool,
    pub audio_language: Vec<String>,
    pub sub_language: Vec<String>,
    pub sub_file: Option<PathBuf>,
    /// Play on the Chromecast at this address instead of here.
    pub cast: Option<(String, u16)>,
    /// Hardware decoding allowed (`:avcodec-hw=none` turns it off).
    pub hardware: Option<bool>,
}

impl OpenOptions {
    pub fn parse(options: &[String]) -> Self {
        let mut o = Self::default();
        for raw in options {
            let opt = raw.trim_start_matches(':').trim_start_matches("--");
            let (key, value) = opt.split_once('=').unwrap_or((opt, ""));
            let langs = || {
                value
                    .split(',')
                    .map(|l| l.trim().to_ascii_lowercase())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
            };
            match key {
                "start-time" => o.start_ms = value.parse::<f64>().ok().map(|s| (s * 1000.0) as i64),
                "start-paused" => o.start_paused = true,
                "no-audio" => o.no_audio = true,
                "no-video" => o.no_video = true,
                "no-spu" | "no-sub" => o.no_spu = true,
                "audio-language" => o.audio_language = langs(),
                "sub-language" => o.sub_language = langs(),
                "sub-file" if !value.is_empty() => o.sub_file = local_path(value),
                "sout" => o.cast = parse_chromecast(value),
                "avcodec-hw" => o.hardware = Some(value != "none"),
                _ => {}
            }
        }
        o
    }

    /// Back to option strings (to reopen a finished media).
    pub fn to_strings(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(t) = self.start_ms {
            v.push(format!(":start-time={:.3}", t as f64 / 1000.0));
        }
        for (flag, name) in [
            (self.start_paused, ":start-paused"),
            (self.no_audio, ":no-audio"),
            (self.no_video, ":no-video"),
            (self.no_spu, ":no-spu"),
        ] {
            if flag {
                v.push(name.into());
            }
        }
        if !self.audio_language.is_empty() {
            v.push(format!(":audio-language={}", self.audio_language.join(",")));
        }
        if !self.sub_language.is_empty() {
            v.push(format!(":sub-language={}", self.sub_language.join(",")));
        }
        if let Some(p) = &self.sub_file {
            v.push(format!(":sub-file={}", p.display()));
        }
        if let Some((ip, port)) = &self.cast {
            v.push(format!(":sout=#chromecast{{ip={ip},port={port}}}"));
        }
        v
    }
}

/// `#chromecast{ip=…,port=…}` (VLC stream output syntax).
fn parse_chromecast(chain: &str) -> Option<(String, u16)> {
    let inner = chain
        .trim()
        .strip_prefix("#chromecast{")?
        .strip_suffix('}')?;
    let mut ip = None;
    let mut port = 8009;
    for kv in inner.split(',') {
        match kv.split_once('=') {
            Some(("ip", v)) => ip = Some(v.trim().to_string()),
            Some(("port", v)) => port = v.trim().parse().unwrap_or(8009),
            _ => {}
        }
    }
    ip.filter(|i| !i.is_empty()).map(|i| (i, port))
}

/// An opened media.
pub struct Media {
    pub source: SharedSource,
    pub length_ms: i64,
    pub has_video: bool,
    pub audio_names: Vec<String>,
    /// ISO 639 code of every audio stream (empty when unknown).
    pub audio_langs: Vec<String>,
    pub subtitles: Vec<SubTrack>,
    pub title: Option<String>,
    pub replay_gain: ReplayGain,
    /// Embedded text subtitles of a streamed Matroska, found while playing.
    pub live_subs: Option<Arc<LiveSubs>>,
}

/// Local Matroska files bigger than this are streamed too: a full index
/// reads nearly the whole file, which is slow on a network share.
const LAZY_MIN_BYTES: u64 = 512 * 1024 * 1024;

/// Open a media (index only, samples are read on demand).
pub fn open(target: &Target) -> Result<Media, String> {
    let reader: SharedReader = match target {
        Target::File(path) => Arc::new(
            filmcraft_media::reader::FileReader::open(path)
                .map_err(|e| format!("{}: {e}", path.display()))?,
        ),
        Target::Url(url) if super::live::is_playlist_url(url) => return open_live(url),
        Target::Url(url) => match super::net::HttpReader::open(url) {
            Ok(r) => {
                let mut head = [0u8; 16];
                let n = head.len().min(r.len() as usize);
                if r.read_at(0, &mut head[..n]).is_ok()
                    && super::live::looks_like_playlist(&head[..n])
                {
                    return open_live(url);
                }
                Arc::new(r)
            }
            // no ranges: an endless stream (web radio)
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => return open_live(url),
            Err(e) => return Err(format!("{url}: {e}")),
        },
    };
    let name = target.name();
    let matroska = is_matroska(&reader);
    let lazy = matroska && (matches!(target, Target::Url(_)) || reader.len() > LAZY_MIN_BYTES);
    let mut live_subs = None;
    let source: SharedSource = if lazy {
        let l = LazyMkv::open(&name, reader.clone())?;
        live_subs = Some(l.subs.clone());
        Arc::new(l)
    } else {
        filmcraft_media::reader::open_reader(
            &name,
            reader.clone(),
            &filmcraft_codecs::reader_openers(),
            &filmcraft_codecs::openers(),
        )
        .map_err(|e| e.to_string())?
    };
    let info = source.info().clone();
    if matches!(info.kind, filmcraft_media::MediaKind::Still) {
        return Err(format!("{name}: not a playable media"));
    }
    let length_ms = (info.duration.seconds() * 1000.0).round() as i64;
    let mut audio_names: Vec<String> = info
        .audio_streams
        .iter()
        .enumerate()
        .map(|(i, a)| describe_audio(i, &a.codec, a.channels, ""))
        .collect();
    let mut audio_langs = vec![String::new(); audio_names.len()];
    let mut subtitles = Vec::new();
    let mut title = None;
    if matroska {
        let opts = filmcraft_matroska::OpenOptions {
            index: !lazy,
            verify_crc: false,
        };
        if let Ok(file) = filmcraft_matroska::open_with(ReaderSrc(reader.clone()), &opts) {
            mkv_details(
                &file,
                &reader,
                &mut audio_names,
                &mut audio_langs,
                &mut subtitles,
            );
            title = file.info.title.clone().filter(|t| !t.trim().is_empty());
        }
    }
    // music files carry their tags at one end or the other
    let replay_gain = match target {
        Target::File(_) if info.video.is_none() => replay_gain_tags(&reader),
        _ => ReplayGain::default(),
    };
    Ok(Media {
        source,
        length_ms,
        has_video: info.video.is_some(),
        audio_names,
        audio_langs,
        subtitles,
        title,
        replay_gain,
        live_subs,
    })
}

fn replay_gain_tags(reader: &SharedReader) -> ReplayGain {
    let len = reader.len();
    let part = |at: u64, n: u64| {
        let mut b = vec![0u8; n as usize];
        match reader.read_at(at, &mut b) {
            Ok(()) => ReplayGain::scan(&b),
            Err(_) => ReplayGain::default(),
        }
    };
    // covers in the tags may come first
    let head = len.min(1 << 20);
    let tail = (len - head).min(128 << 10);
    part(0, head).or(part(len - tail, tail))
}

/// An HLS playlist, an M3U/PLS playlist or an endless stream.
fn open_live(url: &str) -> Result<Media, String> {
    let src = super::live::open(url).map_err(|e| format!("{url}: {e}"))?;
    let title = src.title.clone();
    let info = src.info().clone();
    let audio_names = info
        .audio_streams
        .iter()
        .enumerate()
        .map(|(i, a)| describe_audio(i, &a.codec, a.channels, ""))
        .collect::<Vec<_>>();
    Ok(Media {
        length_ms: (info.duration.seconds() * 1000.0).round() as i64,
        has_video: info.video.is_some(),
        audio_langs: vec![String::new(); audio_names.len()],
        audio_names,
        subtitles: Vec::new(),
        title,
        replay_gain: ReplayGain::default(),
        live_subs: None,
        source: Arc::new(src),
    })
}

fn describe_audio(i: usize, codec: &str, channels: u32, lang: &str) -> String {
    let layout = match channels {
        1 => "Mono".to_string(),
        2 => "Stereo".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        n => format!("{n} ch"),
    };
    let mut s = format!("Track {} - {codec} {layout}", i + 1);
    if !lang.is_empty() {
        s.push_str(&format!(" [{lang}]"));
    }
    s
}

fn is_matroska(reader: &SharedReader) -> bool {
    let mut head = [0u8; 4];
    reader.read_at(0, &mut head).is_ok() && head == [0x1A, 0x45, 0xDF, 0xA3]
}

/// Names, languages and text subtitles of a Matroska file.
fn mkv_details(
    file: &filmcraft_matroska::MkvFile,
    reader: &SharedReader,
    audio_names: &mut [String],
    audio_langs: &mut [String],
    subtitles: &mut Vec<SubTrack>,
) {
    use filmcraft_matroska::{Codec, TrackKind};
    let audio = file
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio && (!t.samples.is_empty() || !file.indexed));
    for (k, t) in audio.enumerate().take(audio_names.len()) {
        let lang = track_lang(t);
        let base = audio_names[k].clone();
        let codec = base
            .split_once(" - ")
            .map(|(_, c)| c.to_string())
            .unwrap_or_default();
        audio_names[k] = if t.name.trim().is_empty() {
            describe_audio(k, codec.trim(), 0, &lang).replace(" 0 ch", "")
        } else {
            format!("{} - {} [{lang}]", t.name.trim(), codec.trim())
        };
        if lang.is_empty() {
            audio_names[k] = audio_names[k].replace(" []", "");
        }
        audio_langs[k] = lang;
    }
    let src = ReaderSrc(reader.clone());
    for (ti, t) in file.tracks.iter().enumerate() {
        if t.kind != TrackKind::Subtitle {
            continue;
        }
        let ass = matches!(t.codec, Codec::Ass { .. });
        if !matches!(t.codec, Codec::SubRip | Codec::WebVtt | Codec::Ass { .. }) {
            continue;
        }
        let (num, den) = t.timebase;
        let to_ms = |ticks: i64| -> i64 {
            if den == 0 {
                return 0;
            }
            (ticks as i128 * num as i128 * 1000 / den as i128) as i64
        };
        let mut cues = Vec::new();
        for (si, s) in t.samples.iter().enumerate() {
            let Ok(bytes) = file.read_sample(&src, ti, si) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let text = if ass {
                super::subs::ass_event_text(&text, 8)
            } else {
                super::subs::clean_text(&text)
            };
            if text.is_empty() {
                continue;
            }
            let start = to_ms(s.pts);
            let end = if s.duration > 0 {
                start + to_ms(s.duration as i64)
            } else {
                start + 4000
            };
            cues.push(super::subs::Cue { start, end, text });
        }
        let lang = track_lang(t);
        let mut name = if t.name.trim().is_empty() {
            format!("Track {}", subtitles.len() + 1)
        } else {
            t.name.trim().to_string()
        };
        if !lang.is_empty() {
            name.push_str(&format!(" [{lang}]"));
        }
        if t.forced {
            name.push_str(" (forced)");
        }
        subtitles.push(SubTrack {
            name,
            lang,
            forced: t.forced,
            cues,
        });
    }
}

fn track_lang(t: &filmcraft_matroska::Track) -> String {
    let l = t
        .language_bcp47
        .clone()
        .unwrap_or_else(|| t.language.clone())
        .to_ascii_lowercase();
    if l == "und" {
        String::new()
    } else {
        l
    }
}

/// Whether a track language matches one of the requested codes
/// ("fr" matches "fre", "fra", "fr-fr"…).
pub fn lang_matches(lang: &str, wanted: &[String]) -> bool {
    if lang.is_empty() {
        return false;
    }
    let base = lang.split(['-', '_']).next().unwrap_or(lang);
    wanted.iter().any(|w| {
        let w = w.as_str();
        w == lang || w == base || (w.len() >= 2 && base.len() >= 2 && same_language(w, base))
    })
}

fn same_language(a: &str, b: &str) -> bool {
    const GROUPS: &[&[&str]] = &[
        &["fr", "fre", "fra"],
        &["en", "eng"],
        &["de", "ger", "deu"],
        &["es", "spa"],
        &["it", "ita"],
        &["pt", "por"],
        &["ja", "jpn"],
        &["nl", "dut", "nld"],
    ];
    GROUPS.iter().any(|g| g.contains(&a) && g.contains(&b))
}

/// A media reader as the Matroska demuxer's byte source.
#[derive(Clone)]
pub struct ReaderSrc(pub SharedReader);

impl filmcraft_matroska::ByteSource for ReaderSrc {
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.0.read_at(offset, buf)
    }
}

/// Decodes single frames of a video without playing it (posters, seek-bar
/// previews).
pub struct FrameGrabber {
    source: SharedSource,
    pub length_ms: i64,
    pub width: u32,
    pub height: u32,
}

impl FrameGrabber {
    pub fn open(path: &Path) -> Option<Self> {
        let m = open(&Target::File(path.to_path_buf())).ok()?;
        let v = m.source.info().video.clone()?;
        Some(Self {
            source: m.source,
            length_ms: m.length_ms,
            width: v.width,
            height: v.height,
        })
    }

    /// The RGBA frame shown at `ms`.
    pub fn frame_at(&self, ms: i64) -> Option<image::RgbaImage> {
        let t = filmcraft_time::Tick::from_seconds_f64(ms.max(0) as f64 / 1000.0);
        let frame = self.source.video_frame(FrameRequest::full(t)).ok()?;
        image::RgbaImage::from_raw(frame.width, frame.height, frame.to_rgba8())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert_eq!(local_path("/a/b.mkv"), Some(PathBuf::from("/a/b.mkv")));
        #[cfg(unix)]
        assert_eq!(
            local_path("file:///a/b%20c.mkv"),
            Some(PathBuf::from("/a/b c.mkv"))
        );
        #[cfg(windows)]
        assert_eq!(
            local_path("file:///C:/a/b%20c.mkv"),
            Some(PathBuf::from(r"C:\a\b c.mkv"))
        );
        assert_eq!(local_path("https://x/y.mp4"), None);
        assert_eq!(local_path(""), None);
    }

    #[test]
    fn options() {
        let o = OpenOptions::parse(&[
            ":start-time=12.5".into(),
            ":start-paused".into(),
            ":sub-language=fr,fre,fra".into(),
            ":file-caching=300".into(),
        ]);
        assert_eq!(o.start_ms, Some(12500));
        assert!(o.start_paused);
        assert_eq!(o.sub_language, vec!["fr", "fre", "fra"]);
        let again = OpenOptions::parse(&o.to_strings());
        assert_eq!(again.start_ms, Some(12500));
        assert_eq!(again.sub_language, o.sub_language);
        let c = OpenOptions::parse(&[":sout=#chromecast{ip=192.168.1.20,port=8009}".into()]);
        assert_eq!(c.cast, Some(("192.168.1.20".to_string(), 8009)));
        assert_eq!(OpenOptions::parse(&c.to_strings()).cast, c.cast);
        assert_eq!(
            OpenOptions::parse(&[":sout=#transcode{vcodec=h264}".into()]).cast,
            None
        );
    }

    #[test]
    fn languages() {
        let fr = vec!["fr".to_string()];
        assert!(lang_matches("fre", &fr));
        assert!(lang_matches("fr-fr", &fr));
        assert!(!lang_matches("eng", &fr));
        assert!(!lang_matches("", &fr));
    }
}
