//! Matroska read as a stream. Opening a Matroska file with a full index reads
//! the header of every block, which is nearly the whole file: too slow for a
//! remote file or a big one on a network share. Here only the head of the
//! file and its Cues are read at open; packets are then read in file order and
//! seeks jump to the cued keyframes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use filmcraft_codecs::audio::{decode_pcm, PacketDecoder, OPUS_RATE};
use filmcraft_codecs::VideoDecoder;
use filmcraft_frame::{AudioBuffer, VideoFrame};
use filmcraft_isobmff::{
    Av1Config, AvcConfig, CodecConfig, FourCc, HevcConfig, PcmConfig, SampleEntry, VpcConfig,
};
use filmcraft_matroska::{Codec, Demuxer, MkvFile, OpenOptions, Packet, Track, TrackKind};
use filmcraft_media::{
    AudioStreamInfo, FrameRequest, MediaError, MediaInfo, MediaKind, MediaSource, Result,
    SharedReader, VideoStreamInfo,
};
use filmcraft_time::{FrameRate, Tick};

use super::media::ReaderSrc;
use super::subs::{ass_event_text, clean_text, Cue};

type Dmx = Demuxer<ReaderSrc>;

const NS: i64 = 1_000_000_000;
/// A request further ahead than this seeks instead of decoding forward.
const SEEK_AHEAD_NS: i64 = 3 * NS;

fn opts() -> OpenOptions {
    OpenOptions {
        index: false,
        verify_crc: false,
    }
}

fn io_err(e: impl std::fmt::Display) -> MediaError {
    MediaError::Io(e.to_string())
}

/// Text subtitles met while reading packets, per embedded text track (in
/// file order, like [`super::media::Media::subtitles`]).
pub struct LiveSubs {
    tracks: Vec<(usize, bool)>,
    cues: Mutex<Vec<Vec<Cue>>>,
    fresh: AtomicBool,
}

impl LiveSubs {
    fn new(file: &MkvFile) -> Self {
        let tracks: Vec<(usize, bool)> = file
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.kind == TrackKind::Subtitle
                    && matches!(t.codec, Codec::SubRip | Codec::WebVtt | Codec::Ass { .. })
            })
            .map(|(i, t)| (i, matches!(t.codec, Codec::Ass { .. })))
            .collect();
        let cues = Mutex::new(vec![Vec::new(); tracks.len()]);
        Self {
            tracks,
            cues,
            fresh: AtomicBool::new(false),
        }
    }

    fn push(&self, p: &Packet, origin_ns: i64) {
        let Some(k) = self.tracks.iter().position(|(t, _)| *t == p.track) else {
            return;
        };
        let raw = String::from_utf8_lossy(&p.data);
        let text = if self.tracks[k].1 {
            ass_event_text(&raw, 8)
        } else {
            clean_text(&raw)
        };
        if text.is_empty() {
            return;
        }
        let start = (p.pts_ns - origin_ns) / 1_000_000;
        let end = if p.duration_ns > 0 {
            start + p.duration_ns as i64 / 1_000_000
        } else {
            start + 4000
        };
        let Ok(mut all) = self.cues.lock() else {
            return;
        };
        let cues = &mut all[k];
        let at = cues.partition_point(|c| c.start < start);
        if cues[at..]
            .iter()
            .take_while(|c| c.start == start)
            .any(|c| c.text == text)
        {
            return;
        }
        cues.insert(at, Cue { start, end, text });
        self.fresh.store(true, Ordering::SeqCst);
    }

    /// The cues of every track, when some arrived since the last call.
    pub fn take(&self) -> Option<Vec<Vec<Cue>>> {
        if !self.fresh.swap(false, Ordering::SeqCst) {
            return None;
        }
        self.cues.lock().ok().map(|c| c.clone())
    }
}

#[derive(Default)]
struct VideoState {
    dmx: Option<Dmx>,
    dec: Option<Box<dyn VideoDecoder>>,
    /// Decoded pictures not shown yet, by media time.
    queue: VecDeque<(i64, Arc<VideoFrame>)>,
    /// Last picture returned.
    last: Option<(i64, Arc<VideoFrame>)>,
    /// Media time the demuxer was last positioned at.
    from_ns: i64,
    eof: bool,
}

#[derive(Default)]
struct AudioState {
    dmx: Option<Dmx>,
    dec: Option<PacketDecoder>,
    /// Decoded samples, starting at source sample `start`.
    buf: Vec<Vec<f32>>,
    start: i64,
    /// Source sample the demuxer was last placed for.
    hint: i64,
    eof: bool,
}

impl AudioState {
    fn end(&self) -> i64 {
        self.start + self.buf.first().map_or(0, Vec::len) as i64
    }
}

/// A Matroska source read without a full index.
pub struct LazyMkv {
    info: MediaInfo,
    reader: SharedReader,
    tracks: Vec<Track>,
    origin_ns: i64,
    frame_ns: i64,
    vtrack: Option<usize>,
    ventry: Option<SampleEntry>,
    atracks: Vec<usize>,
    /// Track whose Cues drive seeking.
    seek_track: usize,
    video: Mutex<VideoState>,
    audios: Vec<Mutex<AudioState>>,
    pub subs: Arc<LiveSubs>,
}

impl LazyMkv {
    pub fn open(name: &str, reader: SharedReader) -> std::result::Result<Self, String> {
        let src = ReaderSrc(reader.clone());
        let file =
            filmcraft_matroska::open_with(src.clone(), &opts()).map_err(|e| e.to_string())?;
        let ventry_of = |t: &Track| {
            let v = t.video.as_ref()?;
            sample_entry(&t.codec, v, v.pixel_width as u16, v.pixel_height as u16)
        };
        let vtrack = file
            .tracks
            .iter()
            .position(|t| t.kind == TrackKind::Video && ventry_of(t).is_some());
        let ventry = vtrack.and_then(|i| ventry_of(&file.tracks[i]));
        let atracks: Vec<usize> = file
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == TrackKind::Audio)
            .map(|(i, _)| i)
            .take(filmcraft_media::MAX_AUDIO_STREAMS)
            .collect();
        if vtrack.is_none() && atracks.is_empty() {
            return Err(format!("{name}: no playable tracks"));
        }

        // first packets: where the media starts and how often pictures come
        let mut d = Dmx::with_options(src.clone(), opts()).map_err(|e| e.to_string())?;
        let mut vpts = Vec::new();
        let mut first_a: Option<i64> = None;
        for _ in 0..600 {
            let Ok(Some(p)) = d.next_packet() else { break };
            if Some(p.track) == vtrack {
                vpts.push(p.pts_ns);
            } else if atracks.contains(&p.track) && first_a.is_none() {
                first_a = Some(p.pts_ns);
            }
            if vpts.len() >= 120 && (first_a.is_some() || atracks.is_empty()) {
                break;
            }
        }
        let origin_ns = vpts
            .iter()
            .copied()
            .min()
            .into_iter()
            .chain(first_a)
            .min()
            .unwrap_or(0)
            .max(0);
        let frame_ns = match vtrack.and_then(|i| file.tracks[i].default_duration_ns) {
            Some(ns) if ns > 0 => ns as i64,
            _ => {
                vpts.sort_unstable();
                let mut d: Vec<i64> = vpts
                    .windows(2)
                    .map(|w| w[1] - w[0])
                    .filter(|d| *d > 0)
                    .collect();
                d.sort_unstable();
                d.get(d.len() / 2).copied().unwrap_or(NS / 25)
            }
        };
        let duration_ns = file
            .duration_ns()
            .map(|d| d as i64 - origin_ns)
            .unwrap_or(0)
            .max(0);

        let cued = |i: usize| {
            let n = file.tracks[i].number;
            file.cues
                .iter()
                .any(|c| c.positions.iter().any(|p| p.track == n))
        };
        let seek_track = vtrack
            .filter(|&i| cued(i))
            .or_else(|| atracks.iter().copied().find(|&i| cued(i)))
            .or(vtrack)
            .unwrap_or(atracks[0]);

        let video = vtrack.map(|i| {
            let t = &file.tracks[i];
            let v = t.video.clone().unwrap_or_default();
            VideoStreamInfo {
                width: v.pixel_width,
                height: v.pixel_height,
                frame_rate: FrameRate::from_f64(1e9 / frame_ns as f64),
                par: v.pixel_aspect(),
                codec: codec_label(&t.codec),
                pixel_format: String::new(),
                color: Default::default(),
                has_alpha: false,
                bitrate: None,
                hdr: None,
            }
        });
        let audio_streams = atracks
            .iter()
            .map(|&i| {
                let t = &file.tracks[i];
                let a = t.audio.clone().unwrap_or_default();
                let mut rate = a
                    .output_sampling_frequency
                    .unwrap_or(a.sampling_frequency)
                    .round()
                    .max(1.0) as u32;
                let mut channels = (a.channels as u32).max(1);
                if let Codec::Opus { head } = &t.codec {
                    rate = OPUS_RATE;
                    if let Ok(h) = filmcraft_opus::OpusHead::parse(head) {
                        channels = h.channels as u32;
                    }
                }
                AudioStreamInfo {
                    sample_rate: rate,
                    channels,
                    codec: codec_label(&t.codec),
                    bits_per_sample: a.bit_depth.map(|b| b as u32),
                }
            })
            .collect();
        let info = MediaInfo {
            name: name.to_string(),
            kind: if video.is_some() {
                MediaKind::Movie
            } else {
                MediaKind::AudioOnly
            },
            duration: Tick::from_rational(duration_ns, 1, NS),
            video,
            audio_streams,
            container: if file.is_webm() {
                "WebM".into()
            } else {
                "Matroska".into()
            },
            start_timecode: None,
            file_size: Some(reader.len()),
        };
        let audios = atracks
            .iter()
            .map(|_| Mutex::new(AudioState::default()))
            .collect();
        Ok(Self {
            info,
            reader,
            subs: Arc::new(LiveSubs::new(&file)),
            tracks: file.tracks,
            origin_ns,
            frame_ns,
            vtrack,
            ventry,
            atracks,
            seek_track,
            video: Mutex::new(VideoState::default()),
            audios,
        })
    }

    /// A demuxer placed at the keyframe at or before media time `ns`.
    fn demuxer_at(&self, ns: i64) -> Result<Dmx> {
        let mut d = Dmx::with_options(ReaderSrc(self.reader.clone()), opts()).map_err(io_err)?;
        if ns > NS / 2 {
            d.seek(self.seek_track, ns + self.origin_ns)
                .map_err(io_err)?;
        }
        Ok(d)
    }

    fn video_at(&self, t: i64) -> Result<Arc<VideoFrame>> {
        let vtrack = self.vtrack.ok_or(MediaError::NoStream("video"))?;
        let half = self.frame_ns / 2;
        let mut st = self.video.lock().map_err(io_err)?;
        let st = &mut *st;
        let pos = st
            .last
            .as_ref()
            .map(|l| l.0)
            .or(st.queue.front().map(|f| f.0))
            .unwrap_or(st.from_ns);
        let backward = t + half < pos && (st.last.is_some() || t < st.from_ns);
        if st.dmx.is_none() || backward || t > pos + SEEK_AHEAD_NS {
            st.dmx = Some(self.demuxer_at(t)?);
            st.from_ns = t;
            st.queue.clear();
            st.last = None;
            st.eof = false;
            if let Some(d) = st.dec.as_mut() {
                d.reset();
            }
        }
        if st.dec.is_none() {
            let e = self
                .ventry
                .as_ref()
                .ok_or_else(|| MediaError::Unsupported("video codec".into()))?;
            st.dec = Some(
                filmcraft_codecs::make_video_decoder(e)
                    .map_err(|e| MediaError::Unsupported(e.to_string()))?,
            );
        }
        loop {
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
            let (Some(dmx), Some(dec)) = (st.dmx.as_mut(), st.dec.as_mut()) else {
                return Err(MediaError::NoStream("video"));
            };
            let p = loop {
                match dmx.next_packet().map_err(io_err)? {
                    Some(p) if p.track == vtrack => break Some(p),
                    Some(p) => self.subs.push(&p, self.origin_ns),
                    None => break None,
                }
            };
            let out = match p {
                Some(p) => dec
                    .decode(&p.data, p.pts_ns - self.origin_ns)
                    .unwrap_or_default(),
                None => {
                    st.eof = true;
                    dec.flush()
                }
            };
            for f in out {
                let at = st.queue.partition_point(|q| q.0 <= f.pts);
                st.queue.insert(at, (f.pts, Arc::new(f.frame)));
            }
        }
    }

    fn audio_decoder(&self, t: &Track, rate: u32) -> Result<Option<PacketDecoder>> {
        use symphonia::core::codecs::{CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_VORBIS};
        let unsupported = |e: filmcraft_codecs::CodecError| MediaError::Unsupported(e.to_string());
        Ok(Some(match &t.codec {
            Codec::Pcm { .. } => return Ok(None),
            Codec::Aac { asc } => PacketDecoder::aac(asc, rate).map_err(unsupported)?,
            Codec::Opus { head } => PacketDecoder::opus(
                filmcraft_opus::OpusHead::parse(head)
                    .map_err(|e| MediaError::Unsupported(format!("Opus: {e}")))?,
            )
            .map_err(unsupported)?,
            Codec::Mp3 => PacketDecoder::new(CODEC_TYPE_MP3, rate, None).map_err(unsupported)?,
            Codec::Mp2 => PacketDecoder::mpeg_audio(2, rate).map_err(unsupported)?,
            Codec::Mp1 => PacketDecoder::mpeg_audio(1, rate).map_err(unsupported)?,
            Codec::Ac3 | Codec::Eac3 => PacketDecoder::ac3().map_err(unsupported)?,
            Codec::Flac { private } => PacketDecoder::new(
                CODEC_TYPE_FLAC,
                rate,
                private.get(8..42).map(<[u8]>::to_vec),
            )
            .map_err(unsupported)?,
            Codec::Vorbis { headers } if headers.len() == 3 => {
                let mut extra = headers[0].clone();
                extra.extend_from_slice(&headers[2]);
                PacketDecoder::new(CODEC_TYPE_VORBIS, rate, Some(extra)).map_err(unsupported)?
            }
            other => {
                return Err(MediaError::Unsupported(format!(
                    "{} audio",
                    codec_label(other)
                )))
            }
        }))
    }

    fn audio_at(&self, k: usize, start: i64, frames: usize, rate: u32) -> Result<AudioBuffer> {
        let ti = *self.atracks.get(k).ok_or(MediaError::NoStream("audio"))?;
        let track = &self.tracks[ti];
        let ainfo = &self.info.audio_streams[k];
        let src_rate = ainfo.sample_rate.max(1) as i64;
        let rate = rate.max(1) as i64;
        let s0 = start * src_rate / rate;
        let s1 = (start + frames as i64) * src_rate / rate + 2;
        let mut st = self.audios[k].lock().map_err(io_err)?;
        let st = &mut *st;
        let covered = if st.buf.is_empty() {
            st.dmx.is_some() && s0 >= st.hint && s0 - st.hint < 3 * src_rate
        } else {
            s0 >= st.start && s0 <= st.end() + 3 * src_rate
        };
        if !covered {
            st.hint = s0;
            let ns = (s0 * NS / src_rate - NS / 5).max(0);
            st.dmx = Some(self.demuxer_at(ns)?);
            st.buf.clear();
            st.start = 0;
            st.eof = false;
            if let Some(d) = st.dec.as_mut() {
                d.reset();
            }
        }
        if st.dec.is_none() && !matches!(track.codec, Codec::Pcm { .. }) {
            st.dec = self.audio_decoder(track, ainfo.sample_rate)?;
        }
        while st.end() < s1 && !st.eof {
            let Some(dmx) = st.dmx.as_mut() else { break };
            let p = loop {
                match dmx.next_packet().map_err(io_err)? {
                    Some(p) if p.track == ti => break Some(p),
                    Some(p) => {
                        if self.vtrack.is_none() {
                            self.subs.push(&p, self.origin_ns);
                        }
                    }
                    None => break None,
                }
            };
            let Some(p) = p else {
                st.eof = true;
                break;
            };
            let decoded = match &track.codec {
                Codec::Pcm {
                    float,
                    big_endian,
                    bits,
                } => decode_pcm(
                    &p.data,
                    &PcmConfig {
                        bits: *bits,
                        float: *float,
                        big_endian: *big_endian,
                        signed: *bits > 8,
                        channels: ainfo.channels,
                        sample_rate: ainfo.sample_rate as f64,
                    },
                ),
                _ => match st.dec.as_mut() {
                    Some(d) => d.decode(&p.data, 0).unwrap_or_default(),
                    None => Vec::new(),
                },
            };
            let n = decoded.first().map_or(0, Vec::len);
            if n == 0 {
                continue;
            }
            let at = (p.pts_ns - self.origin_ns) * src_rate / NS;
            if st.buf.is_empty() || st.buf.len() != decoded.len() {
                st.buf = vec![Vec::new(); decoded.len()];
                st.start = at;
            } else {
                // a hole in the stream: keep the timing with silence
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
        // forget what was played long ago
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

impl MediaSource for LazyMkv {
    fn info(&self) -> &MediaInfo {
        &self.info
    }

    fn video_frame(&self, req: FrameRequest) -> Result<Arc<VideoFrame>> {
        let t = (req.time.seconds() * 1e9).round() as i64;
        self.video_at(t.max(0))
    }

    fn audio(&self, start: i64, frames: usize, sample_rate: u32) -> Result<AudioBuffer> {
        self.audio_at(0, start, frames, sample_rate)
    }

    fn audio_stream(
        &self,
        stream: usize,
        start: i64,
        frames: usize,
        sample_rate: u32,
    ) -> Result<AudioBuffer> {
        self.audio_at(stream, start, frames, sample_rate)
    }
}

fn vp9_config(private: &[u8], v: &filmcraft_matroska::VideoInfo) -> VpcConfig {
    let mut c = VpcConfig {
        bit_depth: 8,
        colour_primaries: 2,
        transfer_characteristics: 2,
        matrix_coefficients: 2,
        ..Default::default()
    };
    let mut p = 0;
    while p + 2 <= private.len() {
        let (id, len) = (private[p], private[p + 1] as usize);
        let Some(val) = private.get(p + 2..p + 2 + len) else {
            break;
        };
        let x = val.first().copied().unwrap_or(0);
        match id {
            1 => c.profile = x,
            2 => c.level = x,
            3 => c.bit_depth = x,
            4 => c.chroma_subsampling = x,
            _ => {}
        }
        p += 2 + len;
    }
    if let Some(col) = v.colour.as_ref() {
        if let Some(t) = col.transfer_characteristics {
            c.transfer_characteristics = t as u8;
        }
        if let Some(pr) = col.primaries {
            c.colour_primaries = pr as u8;
        }
        if let Some(m) = col.matrix_coefficients {
            c.matrix_coefficients = m as u8;
        }
        c.full_range = col.full_range();
    }
    c
}

fn sample_entry(
    c: &Codec,
    v: &filmcraft_matroska::VideoInfo,
    w: u16,
    h: u16,
) -> Option<SampleEntry> {
    Some(match c {
        Codec::Avc { avcc } => SampleEntry::avc(AvcConfig::parse(avcc).ok()?, w, h),
        Codec::Hevc { hvcc } => SampleEntry::hevc(HevcConfig::parse(hvcc).ok()?, w, h),
        Codec::Vp8 => SampleEntry::video(
            FourCc(*b"vp08"),
            CodecConfig::Unknown {
                fourcc: FourCc(*b"vp08"),
                raw: Vec::new(),
            },
            w,
            h,
        ),
        Codec::Vp9 { private } => SampleEntry::video(
            FourCc(*b"vp09"),
            CodecConfig::Vp9(vp9_config(private, v)),
            w,
            h,
        ),
        Codec::Av1 { av1c } => SampleEntry::video(
            FourCc(*b"av01"),
            CodecConfig::Av1(Av1Config::parse(av1c).unwrap_or_default()),
            w,
            h,
        ),
        Codec::Mjpeg => SampleEntry::jpeg(w, h),
        _ => return None,
    })
}

fn codec_label(c: &Codec) -> String {
    match c {
        Codec::Avc { .. } => "H.264",
        Codec::Hevc { .. } => "HEVC",
        Codec::Vp8 => "VP8",
        Codec::Vp9 { .. } => "VP9",
        Codec::Av1 { .. } => "AV1",
        Codec::Mjpeg => "Motion JPEG",
        Codec::Aac { .. } => "AAC",
        Codec::Opus { .. } => "Opus",
        Codec::Vorbis { .. } => "Vorbis",
        Codec::Flac { .. } => "FLAC",
        Codec::Pcm { .. } => "PCM",
        Codec::Ac3 => "AC-3",
        Codec::Eac3 => "E-AC-3",
        Codec::Mp3 => "MP3",
        Codec::Mp2 => "MP2",
        Codec::Mp1 => "MP1",
        _ => "other",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono(ch: &[Vec<f32>]) -> Vec<f32> {
        (0..ch[0].len())
            .map(|i| ch.iter().map(|c| c[i]).sum())
            .collect()
    }

    /// The streamed source gives the same pictures and sound as the indexed one.
    #[test]
    fn matches_indexed_source() {
        let Some(dir) = std::env::var_os("ONDRANE_TEST_MEDIA") else {
            return;
        };
        for name in [
            "multi.mkv",
            "h264_ac3.mkv",
            "hevc10_eac3.mkv",
            "vp9_vorbis.webm",
            "av1_opus.webm",
        ] {
            let path = std::path::Path::new(&dir).join(name);
            if !path.is_file() {
                continue;
            }
            let reader: SharedReader =
                Arc::new(filmcraft_media::reader::FileReader::open(&path).unwrap());
            let lazy = LazyMkv::open(name, reader.clone()).unwrap();
            let full = filmcraft_codecs::MkvSource::open_reader(name, reader).unwrap();
            let (li, fi) = (lazy.info(), full.info());
            assert_eq!(li.audio_streams.len(), fi.audio_streams.len(), "{name}");
            assert!(
                (li.duration.seconds() - fi.duration.seconds()).abs() < 0.1,
                "{name}: {} vs {}",
                li.duration.seconds(),
                fi.duration.seconds()
            );
            let len = fi.duration.seconds();
            // pictures, in order then jumping back, at picture times as playback
            // asks. Stored timestamps are rounded: this source takes the nearest
            // picture, the indexed one the last one not after, so it may be one later.
            let fr = fi.video.as_ref().unwrap().frame_rate;
            let step = 1.0 / fr.as_f64();
            let diff = |a: &[u8], b: &[u8]| {
                a.iter()
                    .zip(b)
                    .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64)
                    .sum::<u64>() as f64
                    / a.len() as f64
            };
            for t in [0.0, 0.5, 1.0, len * 0.8, len * 0.3] {
                let tick = fr.tick_of(fr.frame_at(Tick::from_seconds_f64(t)));
                let a = lazy
                    .video_frame(FrameRequest::full(tick))
                    .unwrap()
                    .to_rgba8();
                let b = full
                    .video_frame(FrameRequest::full(tick))
                    .unwrap()
                    .to_rgba8();
                let next = Tick::from_seconds_f64(tick.seconds() + step * 0.75);
                let c = full
                    .video_frame(FrameRequest::full(next))
                    .unwrap()
                    .to_rgba8();
                let diff = diff(&a, &b).min(diff(&a, &c));
                assert!(diff < 2.0, "{name} at {t:.2}s: mean difference {diff}");
            }
            // sound, read in 50 ms chunks at 48 kHz, matches within 2 ms (the
            // sources round codec delays differently). Vorbis is left out: the
            // indexed source puts each packet at its rounded timestamp, this one
            // keeps packets contiguous.
            const LAG: usize = 96;
            for (k, a) in fi.audio_streams.iter().enumerate() {
                if a.codec.contains("Vorbis") {
                    continue;
                }
                for start_s in [0.5, len * 0.6] {
                    let start = (start_s * 48_000.0) as i64;
                    let mut a: Vec<f32> = Vec::new();
                    for c in 0..10 {
                        let chunk = lazy
                            .audio_stream(k, start + c * 2400, 2400, 48_000)
                            .unwrap();
                        a.extend(mono(&chunk.channels));
                    }
                    let b = mono(
                        &full
                            .audio_stream(k, start - LAG as i64, a.len() + 2 * LAG, 48_000)
                            .unwrap()
                            .channels,
                    );
                    let ea: f64 = a.iter().map(|x| (*x as f64).powi(2)).sum();
                    let best = (0..=2 * LAG)
                        .map(|lag| {
                            a.iter()
                                .zip(&b[lag..])
                                .map(|(x, y)| (*x as f64 - *y as f64).powi(2))
                                .sum::<f64>()
                        })
                        .fold(f64::MAX, f64::min);
                    assert!(ea > 1e-3, "{name} stream {k}: silent");
                    assert!(
                        best < ea * 0.02,
                        "{name} stream {k} at {start_s:.1}s: error {:.3} of energy",
                        best / ea
                    );
                }
            }
        }
    }
}
