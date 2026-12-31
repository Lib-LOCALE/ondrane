//! Pure-Rust media engine.
//!
//! Demuxing and decoding come from the FilmCraft crates (MP4/MOV, Matroska/WebM,
//! MPEG-TS/PS, AVI, Ogg; H.264, HEVC, AV1, VP8/VP9, MPEG-2, AAC, AC-3/E-AC-3,
//! Opus, Vorbis, MP3, FLAC…), audio goes out through `cpal` (WASAPI on Windows,
//! ALSA/PipeWire on Linux) and video frames are handed to the UI as RGBA.
//! Nothing has to be installed next to the application.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

mod audio;
mod cast;
mod effects;
mod events;
mod fmp4;
mod lazy;
mod live;
mod media;
#[cfg(windows)]
mod mf;
mod net;
pub(crate) use net::ensure_tls_provider;
pub use net::{is_http, request};
mod picture;
mod playback;
mod subs;

pub use effects::{Compressor, Effects, ReplayGain, ReplayGainMode, Widen};
pub use events::{PlayerEvent, PlayerEvents};
pub use media::FrameGrabber;

use audio::AudioOut;
use picture::Picture;
use playback::{Clock, Session};

#[derive(Error, Debug)]
pub enum EngineError {
    #[error("Failed to create media target '{0}'")]
    MediaCreationError(String),
    #[error("Snapshot failed to write to '{0}'")]
    SnapshotError(String),
}

/// High-level playback status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Idle,
    Opening,
    Buffering,
    Playing,
    Paused,
    Stopped,
    Ended,
    Error,
}

impl PlaybackState {
    fn code(self) -> i32 {
        self as i32
    }
    fn from_code(v: i32) -> Self {
        match v {
            1 => Self::Opening,
            2 => Self::Buffering,
            3 => Self::Playing,
            4 => Self::Paused,
            5 => Self::Stopped,
            6 => Self::Ended,
            7 => Self::Error,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub description: String,
}

/// The playback engine. Cheap to create: every player owns its own threads.
pub struct MediaEngine {
    audio: bool,
}

impl MediaEngine {
    /// The engine with audio output.
    pub fn load() -> Result<Self, EngineError> {
        #[cfg(windows)]
        mf::register();
        Ok(Self { audio: true })
    }

    /// Without audio output (thumbnails, posters).
    pub fn load_headless() -> Result<Self, EngineError> {
        #[cfg(windows)]
        mf::register();
        Ok(Self { audio: false })
    }

    pub fn version(&self) -> String {
        format!("Ondrane engine {} (pure Rust)", env!("CARGO_PKG_VERSION"))
    }

    /// Create a player whose decoded frames go to the frame callback.
    pub fn create_player(&self) -> Result<MediaPlayer, EngineError> {
        self.create_player_with(true)
    }

    pub fn create_player_with(&self, render_frames: bool) -> Result<MediaPlayer, EngineError> {
        Ok(MediaPlayer::new(render_frames, self.audio))
    }
}

/// Receives (width, height, RGBA pixels) for every displayed video frame.
pub type FrameCallback = Arc<dyn Fn(u32, u32, &[u8]) + Send + Sync + 'static>;

/// The last displayed frame (RGBA, tightly packed) and its consumer.
pub struct VideoBufferState {
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub buffer: Vec<u8>,
    pub callback: Option<FrameCallback>,
}

/// State shared between the player handle, the decoding threads and the
/// audio callback.
pub(crate) struct Shared {
    state: AtomicI32,
    pub(crate) clock: Mutex<Clock>,
    length_ms: AtomicI64,
    volume: AtomicI32,
    muted: AtomicBool,
    rate_bits: AtomicU32,
    audio_track: AtomicI32,
    sub_track: AtomicI32,
    audio_delay_ms: AtomicI64,
    sub_delay_ms: AtomicI64,
    channel_mode: AtomicI32,
    /// Equalizer: None = flat/off, else (preamp dB, 10 band gains in dB).
    eq: Mutex<Option<(f32, [f32; 10])>>,
    /// Other sound effects, and the replay gain tags of the current media.
    effects: Mutex<(Effects, ReplayGain)>,
    /// Bumped when the equalizer or the effects change.
    sound_serial: AtomicU64,
    picture: Mutex<Picture>,
    subtitle_text: Mutex<String>,
    events: PlayerEvents,
    /// Bumped by every open, seek and stop: workers restart from the clock.
    generation: AtomicU64,
    /// Bumped by every open/stop: workers of an older session exit.
    session: AtomicU64,
    step: AtomicBool,
    video: Arc<Mutex<VideoBufferState>>,
    render_frames: bool,
}

impl Shared {
    pub(crate) fn state(&self) -> PlaybackState {
        PlaybackState::from_code(self.state.load(Ordering::SeqCst))
    }
    pub(crate) fn set_state(&self, s: PlaybackState) {
        self.state.store(s.code(), Ordering::SeqCst);
    }
    pub(crate) fn rate(&self) -> f32 {
        f32::from_bits(self.rate_bits.load(Ordering::SeqCst))
    }
    pub(crate) fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    pub(crate) fn update_effects(&self, f: impl FnOnce(&mut (Effects, ReplayGain))) {
        if let Ok(mut e) = self.effects.lock() {
            f(&mut e);
        }
        self.sound_serial.fetch_add(1, Ordering::SeqCst);
    }
    pub(crate) fn now_ms(&self) -> f64 {
        self.clock.lock().map(|c| c.now_ms()).unwrap_or(0.0)
    }
}

/// A media player: playback, volume, tracks, equalizer and video frames.
pub struct MediaPlayer {
    shared: Arc<Shared>,
    pub video_buffer_state: Arc<Mutex<VideoBufferState>>,
    pub(crate) frame_epoch: Arc<AtomicU64>,
    audio_out: Option<Arc<AudioOut>>,
    session: Mutex<Option<Session>>,
}

impl MediaPlayer {
    fn new(render_frames: bool, audio: bool) -> Self {
        let video = Arc::new(Mutex::new(VideoBufferState {
            width: 0,
            height: 0,
            frame_seq: 0,
            buffer: Vec::new(),
            callback: None,
        }));
        let frame_epoch = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(Shared {
            state: AtomicI32::new(PlaybackState::Idle.code()),
            clock: Mutex::new(Clock::default()),
            length_ms: AtomicI64::new(-1),
            volume: AtomicI32::new(80),
            muted: AtomicBool::new(false),
            rate_bits: AtomicU32::new(1.0f32.to_bits()),
            audio_track: AtomicI32::new(0),
            sub_track: AtomicI32::new(-1),
            audio_delay_ms: AtomicI64::new(0),
            sub_delay_ms: AtomicI64::new(0),
            channel_mode: AtomicI32::new(0),
            eq: Mutex::new(None),
            effects: Mutex::new(Default::default()),
            sound_serial: AtomicU64::new(0),
            picture: Mutex::new(Picture::default()),
            subtitle_text: Mutex::new(String::new()),
            events: PlayerEvents::default(),
            generation: AtomicU64::new(0),
            session: AtomicU64::new(0),
            step: AtomicBool::new(false),
            video: video.clone(),
            render_frames,
        });
        let audio_out = audio.then(|| Arc::new(AudioOut::new(shared.clone())));
        Self {
            shared,
            video_buffer_state: video,
            frame_epoch,
            audio_out,
            session: Mutex::new(None),
        }
    }

    /// Register a callback for every displayed RGBA frame.
    pub fn set_video_callback<F>(&self, cb: F)
    where
        F: Fn(u32, u32, &[u8]) + Send + Sync + 'static,
    {
        if let Ok(mut state) = self.video_buffer_state.lock() {
            state.callback = Some(Arc::new(cb));
        }
    }

    pub fn video_dimensions(&self) -> (u32, u32) {
        self.video_buffer_state
            .lock()
            .map(|s| (s.width, s.height))
            .unwrap_or((0, 0))
    }

    pub fn renders_frames(&self) -> bool {
        self.shared.render_frames
    }

    /// Open a local file (path or `file://` URL) or an HTTP(S) URL.
    pub fn open(&self, target: &str) -> Result<(), EngineError> {
        self.open_with_options(target, &[])
    }

    /// Open a media with options (`:start-time=12.5`, `:start-paused`,
    /// `:no-audio`, `:no-video`, `:audio-language=fr,fre`, `:sub-language=…`,
    /// `:sub-file=…`). Unknown options are ignored.
    pub fn open_with_options(&self, target: &str, options: &[String]) -> Result<(), EngineError> {
        let path = media::Target::parse(target)
            .ok_or_else(|| EngineError::MediaCreationError(target.to_string()))?;
        self.stop();
        let opts = media::OpenOptions::parse(options);
        if let Some(on) = opts.hardware {
            filmcraft_codecs::hw::set_hardware_decoding(on);
        }
        let id = self.shared.session.fetch_add(1, Ordering::SeqCst) + 1;
        self.shared.set_state(PlaybackState::Opening);
        self.shared.length_ms.store(-1, Ordering::SeqCst);
        if let Ok(mut c) = self.shared.clock.lock() {
            *c = Clock::default();
            c.seek(opts.start_ms.unwrap_or(0) as f64);
        }
        let session = Session::start(id, path, opts, self.shared.clone(), self.audio_out.clone());
        if let Ok(mut s) = self.session.lock() {
            *s = Some(session);
        }
        Ok(())
    }

    fn with_session<R>(&self, f: impl FnOnce(&Session) -> R) -> Option<R> {
        self.session.lock().ok()?.as_ref().map(f)
    }

    /// Start or resume playback.
    pub fn play(&self) {
        let st = self.shared.state();
        if matches!(st, PlaybackState::Ended | PlaybackState::Stopped) {
            if let Some((target, opts)) = self.with_session(|s| (s.target.clone(), s.opts.clone()))
            {
                let mut opts = opts;
                opts.start_ms = None;
                opts.start_paused = false;
                let _ = self.open_with_options(&target.to_string(), &opts.to_strings());
            }
        }
        self.with_session(|s| s.set_paused(false));
    }

    pub fn pause(&self) {
        self.with_session(|s| s.set_paused(true));
    }

    pub fn toggle_play_pause(&self) {
        if self.shared.state() == PlaybackState::Playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn stop(&self) {
        let old = self.session.lock().ok().and_then(|mut s| s.take());
        self.shared.session.fetch_add(1, Ordering::SeqCst);
        self.shared.bump_generation();
        if let Some(s) = old {
            s.shutdown();
        }
        if let Some(a) = &self.audio_out {
            a.flush();
        }
        if let Ok(mut t) = self.shared.subtitle_text.lock() {
            t.clear();
        }
        if self.shared.state() != PlaybackState::Idle {
            self.shared.set_state(PlaybackState::Stopped);
        }
        self.frame_epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn is_playing(&self) -> bool {
        self.shared.state() == PlaybackState::Playing
    }

    pub fn state(&self) -> PlaybackState {
        self.shared.state()
    }

    pub fn time_ms(&self) -> i64 {
        if self.session.lock().map(|s| s.is_none()).unwrap_or(true) {
            return -1;
        }
        let len = self.length_ms();
        let t = self.shared.now_ms().max(0.0) as i64;
        if len > 0 {
            t.min(len)
        } else {
            t
        }
    }

    pub fn seek_ms(&self, time_ms: i64) {
        let len = self.length_ms();
        let t = if len > 0 {
            time_ms.clamp(0, len)
        } else {
            time_ms.max(0)
        };
        self.with_session(|s| s.seek(t as f64));
    }

    /// Jump relative to the current position (e.g. +10000 or -15000).
    pub fn seek_relative_ms(&self, delta_ms: i64) {
        let cur = self.time_ms().max(0);
        let len = self.length_ms();
        let target = (cur + delta_ms).max(0);
        let target = if len > 0 {
            target.min(len - 250)
        } else {
            target
        };
        self.seek_ms(target);
    }

    pub fn length_ms(&self) -> i64 {
        self.shared.length_ms.load(Ordering::SeqCst)
    }

    pub fn position(&self) -> f32 {
        let len = self.length_ms();
        if len <= 0 {
            return 0.0;
        }
        (self.time_ms().max(0) as f64 / len as f64).clamp(0.0, 1.0) as f32
    }

    pub fn seek_position(&self, pos: f32) {
        let len = self.length_ms();
        if len > 0 {
            self.seek_ms((pos.clamp(0.0, 1.0) as f64 * len as f64) as i64);
        }
    }

    pub fn rate(&self) -> f32 {
        self.shared.rate()
    }

    pub fn set_rate(&self, rate: f32) {
        let rate = rate.clamp(0.2, 8.0);
        if let Ok(mut c) = self.shared.clock.lock() {
            c.set_rate(rate as f64);
        }
        self.shared
            .rate_bits
            .store(rate.to_bits(), Ordering::SeqCst);
        // the audio already queued was resampled for the old rate
        self.shared.bump_generation();
    }

    /// Show the next frame while paused.
    pub fn next_frame(&self) {
        if self.shared.state() == PlaybackState::Playing {
            self.pause();
        }
        self.shared.step.store(true, Ordering::SeqCst);
    }

    // ------------------------------------------------------------------------
    // Audio
    // ------------------------------------------------------------------------

    pub fn volume(&self) -> i32 {
        self.shared.volume.load(Ordering::SeqCst)
    }

    pub fn set_volume(&self, volume: i32) {
        self.shared
            .volume
            .store(volume.clamp(0, 200), Ordering::SeqCst);
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::SeqCst)
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::SeqCst);
    }

    pub fn toggle_mute(&self) {
        self.set_muted(!self.is_muted());
    }

    /// Audio tracks; the first entry ("Disable", id -1) turns the sound off.
    pub fn audio_tracks(&self) -> Vec<TrackInfo> {
        let names = self
            .with_session(|s| s.audio_track_names())
            .unwrap_or_default();
        if names.is_empty() {
            return Vec::new();
        }
        let mut list = vec![TrackInfo {
            id: -1,
            name: "Disable".into(),
        }];
        list.extend(
            names
                .into_iter()
                .enumerate()
                .map(|(i, name)| TrackInfo { id: i as i32, name }),
        );
        list
    }

    pub fn current_audio_track(&self) -> i32 {
        self.shared.audio_track.load(Ordering::SeqCst)
    }

    pub fn set_audio_track(&self, track_id: i32) -> bool {
        let count = self
            .with_session(|s| s.audio_track_names().len())
            .unwrap_or(0) as i32;
        if track_id < -1 || track_id >= count {
            return false;
        }
        self.shared.audio_track.store(track_id, Ordering::SeqCst);
        self.shared.bump_generation();
        true
    }

    pub fn audio_delay_ms(&self) -> i64 {
        self.shared.audio_delay_ms.load(Ordering::SeqCst)
    }

    pub fn set_audio_delay_ms(&self, delay_ms: i64) {
        self.shared.audio_delay_ms.store(delay_ms, Ordering::SeqCst);
        self.shared.bump_generation();
    }

    pub fn audio_devices(&self) -> Vec<AudioDevice> {
        audio::devices()
    }

    pub fn set_audio_device(&self, id: &str) {
        if let Some(a) = &self.audio_out {
            a.set_device(id);
        }
    }

    /// Stereo mode: 1 stereo, 2 reverse, 3 left, 4 right, 5 Dolby Surround (VLC codes).
    pub fn set_audio_channel(&self, channel: i32) {
        self.shared.channel_mode.store(channel, Ordering::SeqCst);
    }

    /// Apply an equalizer preset (VLC preset order) and return its bands
    /// normalized to 0.0..1.0 (0.5 = 0 dB).
    pub fn set_equalizer_preset(&self, preset_idx: u32) -> [f32; 10] {
        let (pre, db) = audio::preset(preset_idx);
        self.set_eq(Some((pre, db)));
        db.map(|d| ((d + 20.0) / 40.0).clamp(0.0, 1.0))
    }

    /// Apply 10 band values (0.0..1.0 → -20..+20 dB) and a preamp.
    pub fn set_equalizer_bands(&self, bands: &[f32; 10], preamp_db: f32) {
        let db = bands.map(|v| v.clamp(0.0, 1.0) * 40.0 - 20.0);
        self.set_eq(Some((preamp_db.clamp(-20.0, 20.0), db)));
    }

    fn set_eq(&self, eq: Option<(f32, [f32; 10])>) {
        if let Ok(mut e) = self.shared.eq.lock() {
            *e = eq;
        }
        self.shared.sound_serial.fetch_add(1, Ordering::SeqCst);
    }

    /// Replay gain, normalization, compressor and stereo widening. Applies at
    /// once, also to the media opened later.
    pub fn set_effects(&self, effects: Effects) {
        self.shared.update_effects(|e| e.0 = effects);
    }

    // ------------------------------------------------------------------------
    // Subtitles
    // ------------------------------------------------------------------------

    /// Subtitle tracks; the first entry ("Disable", id -1) hides them.
    pub fn subtitle_tracks(&self) -> Vec<TrackInfo> {
        let names = self
            .with_session(|s| s.subtitle_track_names())
            .unwrap_or_default();
        if names.is_empty() {
            return Vec::new();
        }
        let mut list = vec![TrackInfo {
            id: -1,
            name: "Disable".into(),
        }];
        list.extend(
            names
                .into_iter()
                .enumerate()
                .map(|(i, name)| TrackInfo { id: i as i32, name }),
        );
        list
    }

    pub fn current_subtitle_track(&self) -> i32 {
        self.shared.sub_track.load(Ordering::SeqCst)
    }

    pub fn set_subtitle_track(&self, spu_id: i32) -> bool {
        let count = self
            .with_session(|s| s.subtitle_track_names().len())
            .unwrap_or(0) as i32;
        if spu_id < -1 || spu_id >= count {
            return false;
        }
        self.shared.sub_track.store(spu_id, Ordering::SeqCst);
        true
    }

    /// Load an external subtitle file (.srt, .vtt, .ass/.ssa) and select it.
    pub fn add_subtitle_file(&self, path: &str) -> Result<bool, EngineError> {
        let Some(p) = media::local_path(path) else {
            return Ok(false);
        };
        let Some(track) = subs::load_file(&p) else {
            return Ok(false);
        };
        Ok(self
            .with_session(|s| {
                let id = s.add_subtitle_track(track);
                self.shared.sub_track.store(id, Ordering::SeqCst);
            })
            .is_some())
    }

    pub fn subtitle_delay_ms(&self) -> i64 {
        self.shared.sub_delay_ms.load(Ordering::SeqCst)
    }

    pub fn set_subtitle_delay_ms(&self, delay_ms: i64) {
        self.shared.sub_delay_ms.store(delay_ms, Ordering::SeqCst);
    }

    /// The subtitle line to show now (empty when none).
    pub fn subtitle_text(&self) -> String {
        self.shared
            .subtitle_text
            .lock()
            .map(|t| t.clone())
            .unwrap_or_default()
    }

    // ------------------------------------------------------------------------
    // Picture
    // ------------------------------------------------------------------------

    /// Force the display aspect ratio ("16:9", "4:3"…; "" for the original).
    pub fn set_aspect_ratio(&self, aspect: &str) -> Result<(), EngineError> {
        if let Ok(mut p) = self.shared.picture.lock() {
            p.aspect = picture::parse_ratio(aspect);
        }
        self.repaint();
        Ok(())
    }

    /// Crop to a ratio ("16:9") or a "W x H + X + Y" pixel geometry; "" removes it.
    pub fn set_crop(&self, geometry: &str) {
        if let Ok(mut p) = self.shared.picture.lock() {
            p.crop = picture::parse_crop(geometry);
        }
        self.repaint();
    }

    /// Picture adjustments with VLC ranges: brightness/contrast 0..2,
    /// saturation 0..3, gamma 0.01..10 and hue in degrees.
    pub fn set_picture(
        &self,
        enable: bool,
        brightness: f32,
        contrast: f32,
        saturation: f32,
        gamma: f32,
        hue: f32,
    ) {
        if let Ok(mut p) = self.shared.picture.lock() {
            p.adjust = enable.then(|| picture::Adjust {
                brightness: brightness.clamp(0.0, 2.0),
                contrast: contrast.clamp(0.0, 2.0),
                saturation: saturation.clamp(0.0, 3.0),
                gamma: gamma.clamp(0.01, 10.0),
                hue: hue.clamp(-180.0, 180.0),
            });
        }
        self.repaint();
    }

    /// Normalized adjustments (0..1 each, 0.5 = neutral).
    pub fn set_adjust(
        &self,
        enable: bool,
        brightness: f32,
        contrast: f32,
        saturation: f32,
        gamma: f32,
    ) {
        self.set_picture(
            enable,
            brightness * 2.0,
            contrast * 2.0,
            saturation * 3.0,
            gamma * 2.0,
            0.0,
        );
    }

    /// Redraw the current frame with new picture settings while paused.
    fn repaint(&self) {
        if self.shared.state() != PlaybackState::Playing {
            self.shared.bump_generation();
        }
    }

    /// Save the displayed frame as PNG or JPEG, optionally resized.
    pub fn take_snapshot(
        &self,
        filepath: &Path,
        width: u32,
        height: u32,
    ) -> Result<(), EngineError> {
        let err = || EngineError::SnapshotError(filepath.display().to_string());
        let (w, h, buf) = {
            let s = self.video_buffer_state.lock().map_err(|_| err())?;
            if s.width == 0 || s.height == 0 || s.buffer.len() != (s.width * s.height * 4) as usize
            {
                return Err(err());
            }
            (s.width, s.height, s.buffer.clone())
        };
        let mut img = image::RgbaImage::from_raw(w, h, buf).ok_or_else(err)?;
        if width > 0 && width != w {
            let h2 = if height > 0 {
                height
            } else {
                (h as u64 * width as u64 / w as u64).max(1) as u32
            };
            img = image::imageops::resize(&img, width, h2, image::imageops::FilterType::Triangle);
        }
        let jpeg = filepath
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
        let saved = if jpeg {
            image::DynamicImage::ImageRgba8(img)
                .to_rgb8()
                .save(filepath)
        } else {
            img.save(filepath)
        };
        saved.map_err(|_| err())
    }

    /// Metadata of the current media: 0 title, 1 artist, 4 album, 15 artwork.
    pub fn media_meta(&self, field: i32) -> Option<String> {
        self.with_session(|s| s.meta(field)).flatten()
    }

    pub fn take_event(&self) -> Option<PlayerEvent> {
        self.shared.events.take()
    }
}

impl Drop for MediaPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_defaults() {
        let engine = MediaEngine::load_headless().unwrap();
        assert!(!engine.version().is_empty());
        let player = engine.create_player().unwrap();
        assert_eq!(player.state(), PlaybackState::Idle);
        player.set_volume(85);
        assert_eq!(player.volume(), 85);
        player.set_muted(true);
        assert!(player.is_muted());
        player.set_muted(false);
        assert!(!player.is_muted());
        assert_eq!(player.time_ms(), -1);
        assert!(player.audio_tracks().is_empty());
    }

    #[test]
    fn rejects_unknown_targets() {
        let player = MediaEngine::load_headless()
            .unwrap()
            .create_player()
            .unwrap();
        assert!(player.open("dvd:///dev/sr0").is_err());
    }
}
