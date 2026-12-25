//! A playback session: one opened media, its clock, a video decoding thread,
//! a video presenting thread and an audio feeding thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use filmcraft_media::{FrameRequest, MediaError};
use filmcraft_time::Tick;

use super::audio::{remix, AudioOut, Format};
use super::cast;
use super::media::{self, lang_matches, Media, OpenOptions, Target};
use super::subs::SubTrack;
use super::{PlaybackState, Shared};

/// Media time. Runs on the wall clock and is re-anchored by the sound card
/// while audio plays.
#[derive(Debug)]
pub struct Clock {
    anchor_ms: f64,
    anchor: Option<Instant>,
    rate: f64,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            anchor_ms: 0.0,
            anchor: None,
            rate: 1.0,
        }
    }
}

impl Clock {
    pub fn now_ms(&self) -> f64 {
        match self.anchor {
            Some(t) => self.anchor_ms + t.elapsed().as_secs_f64() * 1000.0 * self.rate,
            None => self.anchor_ms,
        }
    }
    pub fn start(&mut self) {
        if self.anchor.is_none() {
            self.anchor = Some(Instant::now());
        }
    }
    pub fn pause(&mut self) {
        self.anchor_ms = self.now_ms();
        self.anchor = None;
    }
    pub fn seek(&mut self, ms: f64) {
        self.anchor_ms = ms;
        if self.anchor.is_some() {
            self.anchor = Some(Instant::now());
        }
    }
    pub fn set_rate(&mut self, rate: f64) {
        self.anchor_ms = self.now_ms();
        if self.anchor.is_some() {
            self.anchor = Some(Instant::now());
        }
        self.rate = rate;
    }
    /// Follow the audible audio position: small drifts are smoothed, jumps snap.
    pub fn sync(&mut self, audible_ms: f64) {
        if self.anchor.is_none() {
            return;
        }
        let now = self.now_ms();
        let diff = audible_ms - now;
        let target = if diff.abs() < 40.0 {
            now + diff * 0.1
        } else {
            audible_ms
        };
        self.anchor_ms = target;
        self.anchor = Some(Instant::now());
    }
}

/// A decoded frame waiting for its presentation time.
struct Frame {
    generation: u64,
    pts_ms: f64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

enum VideoMsg {
    Frame(Frame),
    /// No more frames after this generation's last one.
    End(u64),
}

/// The tracks known once the media is open (shared with the player handle).
#[derive(Default)]
struct Tracks {
    audio: Vec<String>,
    subs: Vec<SubTrack>,
    title: Option<String>,
}

pub struct Session {
    pub target: Target,
    pub opts: OpenOptions,
    shared: Arc<Shared>,
    tracks: Arc<RwLock<Tracks>>,
    paused: Arc<AtomicBool>,
    audio: Option<Arc<AudioOut>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Session {
    pub fn start(
        id: u64,
        target: Target,
        opts: OpenOptions,
        shared: Arc<Shared>,
        audio: Option<Arc<AudioOut>>,
    ) -> Self {
        let session = Self {
            target: target.clone(),
            opts: opts.clone(),
            shared: shared.clone(),
            tracks: Arc::new(RwLock::new(Tracks::default())),
            paused: Arc::new(AtomicBool::new(opts.start_paused)),
            audio: audio.clone(),
            threads: Mutex::new(Vec::new()),
        };
        let ctx = Ctx {
            id,
            shared,
            tracks: session.tracks.clone(),
            paused: session.paused.clone(),
            audio,
        };
        let handle = std::thread::Builder::new()
            .name("ondrane-open".into())
            .spawn(move || ctx.run(target, opts));
        if let (Ok(h), Ok(mut t)) = (handle, session.threads.lock()) {
            t.push(h);
        }
        session
    }

    pub fn shutdown(self) {
        // workers notice the session change within a few milliseconds
        let threads = self
            .threads
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default();
        for t in threads {
            let _ = t.join();
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        let st = self.shared.state();
        if matches!(st, PlaybackState::Playing | PlaybackState::Paused) {
            if let Ok(mut c) = self.shared.clock.lock() {
                if paused {
                    c.pause();
                } else {
                    c.start();
                }
            }
            self.shared.set_state(if paused {
                PlaybackState::Paused
            } else {
                PlaybackState::Playing
            });
            if let Some(a) = &self.audio {
                if let Ok(mut r) = a.ring.lock() {
                    r.playing = !paused;
                }
            }
        }
    }

    pub fn seek(&self, ms: f64) {
        if let Ok(mut c) = self.shared.clock.lock() {
            c.seek(ms);
        }
        self.shared.bump_generation();
        if self.shared.state() == PlaybackState::Ended {
            self.shared.set_state(PlaybackState::Paused);
            self.paused.store(true, Ordering::SeqCst);
        }
    }

    pub fn audio_track_names(&self) -> Vec<String> {
        self.tracks
            .read()
            .map(|t| t.audio.clone())
            .unwrap_or_default()
    }

    pub fn subtitle_track_names(&self) -> Vec<String> {
        self.tracks
            .read()
            .map(|t| t.subs.iter().map(|s| s.name.clone()).collect())
            .unwrap_or_default()
    }

    pub fn add_subtitle_track(&self, track: SubTrack) -> i32 {
        match self.tracks.write() {
            Ok(mut t) => {
                t.subs.push(track);
                t.subs.len() as i32 - 1
            }
            Err(_) => -1,
        }
    }

    pub fn meta(&self, field: i32) -> Option<String> {
        match field {
            0 => self.tracks.read().ok()?.title.clone(),
            _ => None,
        }
    }
}

/// What every worker thread of a session shares.
#[derive(Clone)]
struct Ctx {
    id: u64,
    shared: Arc<Shared>,
    tracks: Arc<RwLock<Tracks>>,
    paused: Arc<AtomicBool>,
    audio: Option<Arc<AudioOut>>,
}

impl Ctx {
    fn alive(&self) -> bool {
        self.shared.session.load(Ordering::SeqCst) == self.id
    }

    fn run(self, target: Target, opts: OpenOptions) {
        let media = match media::open(&target) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("cannot open {target}: {e}");
                if self.alive() {
                    self.shared.set_state(PlaybackState::Error);
                    self.shared.events.error();
                }
                return;
            }
        };
        if !self.alive() {
            return;
        }
        self.select_tracks(&media, &opts);
        self.shared.update_effects(|e| e.1 = media.replay_gain);
        self.shared
            .length_ms
            .store(media.length_ms, Ordering::SeqCst);
        let media = Arc::new(media);
        if let Some(dev) = opts.cast.clone() {
            self.run_cast(&target, &media, dev);
            return;
        }

        let has_audio = !opts.no_audio && !media.audio_names.is_empty() && self.audio.is_some();
        let has_video = !opts.no_video && media.has_video;
        let video_done = Arc::new(AtomicBool::new(!has_video));
        let audio_done = Arc::new(AtomicBool::new(!has_audio));

        let mut handles = Vec::new();
        if has_video {
            let (tx, rx) = sync_channel::<VideoMsg>(3);
            let (c, m) = (self.clone(), media.clone());
            handles.push(spawn("ondrane-decode", move || c.decode_video(m, tx)));
            let (c, done) = (self.clone(), video_done.clone());
            handles.push(spawn("ondrane-video", move || c.present_video(rx, done)));
        }
        if has_audio {
            let (c, m, done) = (self.clone(), media.clone(), audio_done.clone());
            handles.push(spawn("ondrane-feed", move || c.feed_audio(m, done)));
        }

        // start: playing unless asked to open paused
        if let Ok(mut c) = self.shared.clock.lock() {
            if !self.paused.load(Ordering::SeqCst) {
                c.start();
            }
        }
        self.shared
            .set_state(if self.paused.load(Ordering::SeqCst) {
                PlaybackState::Paused
            } else {
                PlaybackState::Playing
            });
        if let Some(a) = &self.audio {
            if let Ok(mut r) = a.ring.lock() {
                r.playing = !self.paused.load(Ordering::SeqCst);
            }
        }

        // supervise: subtitles and end of media
        while self.alive() {
            self.update_subtitle(&media);
            let len = media.length_ms as f64;
            let past_end = len > 0.0 && self.shared.now_ms() >= len;
            let finished = video_done.load(Ordering::SeqCst)
                && (audio_done.load(Ordering::SeqCst) || past_end);
            if finished && self.shared.state() == PlaybackState::Playing {
                if let Ok(mut c) = self.shared.clock.lock() {
                    c.pause();
                    if len > 0.0 {
                        c.seek(len);
                    }
                }
                if let Some(a) = &self.audio {
                    if let Ok(mut r) = a.ring.lock() {
                        r.playing = false;
                    }
                }
                self.shared.set_state(PlaybackState::Ended);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for h in handles {
            let _ = h.join();
        }
    }

    fn select_tracks(&self, media: &Media, opts: &OpenOptions) {
        let audio_track = if opts.audio_language.is_empty() {
            0
        } else {
            media
                .audio_langs
                .iter()
                .position(|l| lang_matches(l, &opts.audio_language))
                .unwrap_or(0)
        };
        self.shared
            .audio_track
            .store(audio_track as i32, Ordering::SeqCst);

        let mut subs = media.subtitles.clone();
        if let Some(p) = &opts.sub_file {
            if let Some(t) = super::subs::load_file(p) {
                subs.push(t);
            }
        }
        let sub_track = if opts.no_spu || subs.is_empty() {
            -1
        } else if opts.sub_file.is_some() {
            subs.len() as i32 - 1
        } else if !opts.sub_language.is_empty() {
            subs.iter()
                .position(|s| lang_matches(&s.lang, &opts.sub_language))
                .map_or(-1, |i| i as i32)
        } else {
            // forced subtitles of the audio language, like VLC
            let lang = media
                .audio_langs
                .get(audio_track)
                .cloned()
                .unwrap_or_default();
            subs.iter()
                .position(|s| s.forced && (s.lang == lang || lang.is_empty()))
                .map_or(-1, |i| i as i32)
        };
        self.shared.sub_track.store(sub_track, Ordering::SeqCst);
        if let Ok(mut t) = self.tracks.write() {
            t.audio = media.audio_names.clone();
            t.subs = subs;
            t.title = media.title.clone();
        }
    }

    fn update_subtitle(&self, media: &Media) {
        if let Some(fresh) = media.live_subs.as_ref().and_then(|l| l.take()) {
            if let Ok(mut t) = self.tracks.write() {
                for (track, cues) in t.subs.iter_mut().zip(fresh) {
                    track.cues = cues;
                }
            }
        }
        let track = self.shared.sub_track.load(Ordering::SeqCst);
        let text = if track < 0 {
            String::new()
        } else {
            let t = self.shared.now_ms() as i64 - self.shared.sub_delay_ms.load(Ordering::SeqCst);
            self.tracks
                .read()
                .ok()
                .and_then(|tr| tr.subs.get(track as usize).map(|s| s.text_at(t)))
                .unwrap_or_default()
        };
        if let Ok(mut cur) = self.shared.subtitle_text.lock() {
            if *cur != text {
                *cur = text;
            }
        }
    }

    // ------------------------------------------------------------------------
    // Chromecast
    // ------------------------------------------------------------------------

    /// Play on a Chromecast: it reads the media itself (from our small HTTP
    /// server for a local file), we follow its position and relay commands.
    fn run_cast(&self, target: &Target, media: &Media, dev: (String, u16)) {
        let fail = |why: String| {
            eprintln!("cast to {}: {why}", dev.0);
            if self.alive() {
                self.shared.set_state(PlaybackState::Error);
                self.shared.events.error();
            }
        };
        let ip = match dev.0.parse::<std::net::IpAddr>() {
            Ok(ip) => ip,
            Err(_) => match std::net::ToSocketAddrs::to_socket_addrs(&(dev.0.as_str(), dev.1))
                .ok()
                .and_then(|mut a| a.next())
            {
                Some(a) => a.ip(),
                None => return fail("unknown address".into()),
            },
        };
        let mut server = None;
        let url = match target {
            Target::Url(u) => u.clone(),
            Target::File(p) => {
                let started = cast::local_ip_towards(ip)
                    .and_then(|local| cast::FileServer::start(p.clone(), local));
                match started {
                    Ok(s) => server.insert(s).url.clone(),
                    Err(e) => return fail(format!("cannot serve the file: {e}")),
                }
            }
        };
        let mut link = match cast::Link::connect(ip, dev.1) {
            Ok(l) => l,
            Err(e) => return fail(e.to_string()),
        };
        let paused = self.paused.load(Ordering::SeqCst);
        let start = self.shared.now_ms().max(0.0) / 1000.0;
        let title = media.title.clone().unwrap_or_else(|| target.name());
        let info = media.source.info();
        let ctype = match info.container.as_str() {
            "HLS" => "application/x-mpegurl",
            "Stream" if info.audio_streams.first().is_some_and(|a| a.codec == "AAC") => "audio/aac",
            "Stream" => "audio/mpeg",
            _ => cast::content_type(&target.name()),
        };
        if let Err(e) = link.load(&url, ctype, &title, start, !paused) {
            return fail(e.to_string());
        }
        let volume = || {
            (
                self.shared.volume.load(Ordering::SeqCst),
                self.shared.muted.load(Ordering::SeqCst),
            )
        };
        let mut last_volume = volume();
        let _ = link.set_volume(last_volume.0 as f64 / 100.0, last_volume.1);
        if let Ok(mut c) = self.shared.clock.lock() {
            if !paused {
                c.start();
            }
        }
        self.shared.set_state(if paused {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        });

        let mut last_paused = paused;
        let mut generation = self.shared.generation();
        // receiver reports older than our last command are stale
        let mut commanded = Instant::now();
        while self.alive() {
            let p = self.paused.load(Ordering::SeqCst);
            let mut sent = Ok(());
            if p != last_paused {
                last_paused = p;
                commanded = Instant::now();
                sent = if p { link.pause() } else { link.play() };
            }
            let g = self.shared.generation();
            if g != generation && sent.is_ok() {
                generation = g;
                commanded = Instant::now();
                sent = link.seek(self.shared.now_ms() / 1000.0);
            }
            let v = volume();
            if v != last_volume && sent.is_ok() {
                last_volume = v;
                sent = link.set_volume(v.0 as f64 / 100.0, v.1);
            }
            if let Err(e) = sent {
                return fail(e.to_string());
            }
            let events = match link.poll() {
                Ok(e) => e,
                Err(e) => return fail(e.to_string()),
            };
            let settled = commanded.elapsed() > Duration::from_secs(2);
            for e in events {
                match e {
                    cast::Event::Failed(why) => return fail(why),
                    cast::Event::Media {
                        state,
                        time,
                        idle_reason,
                    } => match (state.as_str(), idle_reason.as_deref()) {
                        ("IDLE", Some("FINISHED")) => {
                            if let Ok(mut c) = self.shared.clock.lock() {
                                c.pause();
                                if media.length_ms > 0 {
                                    c.seek(media.length_ms as f64);
                                }
                            }
                            self.shared.set_state(PlaybackState::Ended);
                        }
                        ("IDLE", Some("ERROR")) => {
                            return fail("the Chromecast cannot play this media".into())
                        }
                        ("PLAYING" | "PAUSED", _) if settled => {
                            let playing = state == "PLAYING";
                            if let Ok(mut c) = self.shared.clock.lock() {
                                if (c.now_ms() - time * 1000.0).abs() > 1500.0 {
                                    c.seek(time * 1000.0);
                                }
                                if playing {
                                    c.start();
                                } else {
                                    c.pause();
                                }
                            }
                            // paused or resumed from the TV remote
                            if playing == last_paused {
                                last_paused = !playing;
                                self.paused.store(!playing, Ordering::SeqCst);
                                self.shared.set_state(if playing {
                                    PlaybackState::Playing
                                } else {
                                    PlaybackState::Paused
                                });
                            }
                        }
                        _ => {}
                    },
                }
            }
        }
        let _ = link.stop();
        drop(server);
    }

    // ------------------------------------------------------------------------
    // Video
    // ------------------------------------------------------------------------

    fn decode_video(self, media: Arc<Media>, tx: SyncSender<VideoMsg>) {
        let Some(info) = media.source.info().video.clone() else {
            let _ = tx.send(VideoMsg::End(self.shared.generation()));
            return;
        };
        let fr = info.frame_rate.sane();
        let frame_ms = 1000.0 / fr.as_f64().max(1.0);
        let len = media.length_ms as f64;
        let mut generation = u64::MAX;
        let mut index = 0i64;
        let mut ended = false;
        while self.alive() {
            let g = self.shared.generation();
            if g != generation {
                generation = g;
                ended = false;
                index = fr.frame_at(Tick::from_seconds_f64(
                    self.shared.now_ms().max(0.0) / 1000.0,
                ));
            }
            if ended {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            // too late: skip ahead instead of showing a backlog
            let now = self.shared.now_ms();
            let pts_ms = fr.tick_of(index).seconds() * 1000.0;
            if self.shared.state() == PlaybackState::Playing && pts_ms + 2.0 * frame_ms < now {
                index = fr.frame_at(Tick::from_seconds_f64((now + frame_ms) / 1000.0));
                continue;
            }
            if len > 0.0 && pts_ms >= len {
                ended = true;
                let _ = tx.send(VideoMsg::End(generation));
                continue;
            }
            let tick = fr.tick_of(index);
            match media.source.video_frame(FrameRequest::full(tick)) {
                Ok(f) => {
                    let rgba = f.to_rgba8();
                    let picture = self
                        .shared
                        .picture
                        .lock()
                        .map(|p| p.clone())
                        .unwrap_or_default();
                    let (w, h, rgba) = if picture.is_identity() {
                        (f.width, f.height, rgba)
                    } else {
                        picture.apply(f.width, f.height, rgba)
                    };
                    let msg = VideoMsg::Frame(Frame {
                        generation,
                        pts_ms,
                        width: w,
                        height: h,
                        rgba,
                    });
                    if !self.send(&tx, msg) {
                        return;
                    }
                    index += 1;
                }
                Err(MediaError::Cancelled) => {}
                Err(e) => {
                    if index == 0 || matches!(e, MediaError::NoStream(_)) {
                        eprintln!("video decoding failed: {e}");
                    }
                    // damaged frame: skip it, give up at the end
                    index += 1;
                    if len > 0.0 && pts_ms >= len - frame_ms {
                        ended = true;
                        let _ = tx.send(VideoMsg::End(generation));
                    }
                }
            }
        }
    }

    /// Blocking send that gives up when the session ends or seeks.
    fn send(&self, tx: &SyncSender<VideoMsg>, mut msg: VideoMsg) -> bool {
        loop {
            match tx.try_send(msg) {
                Ok(()) => return true,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
                Err(std::sync::mpsc::TrySendError::Full(m)) => {
                    if !self.alive() {
                        return false;
                    }
                    if let VideoMsg::Frame(f) = &m {
                        if f.generation != self.shared.generation() {
                            return true;
                        }
                    }
                    msg = m;
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    fn present_video(self, rx: Receiver<VideoMsg>, done: Arc<AtomicBool>) {
        let mut first = true;
        let mut shown_generation = u64::MAX;
        while self.alive() {
            let msg = match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let frame = match msg {
                VideoMsg::End(g) => {
                    if g == self.shared.generation() {
                        done.store(true, Ordering::SeqCst);
                    }
                    continue;
                }
                VideoMsg::Frame(f) => f,
            };
            if frame.generation != self.shared.generation() {
                continue;
            }
            done.store(false, Ordering::SeqCst);
            // the first frame after a seek or while paused shows at once
            let immediate = shown_generation != frame.generation;
            if !immediate && !self.wait_until(&frame) {
                continue;
            }
            if self.shared.step.swap(false, Ordering::SeqCst) {
                if let Ok(mut c) = self.shared.clock.lock() {
                    c.seek(frame.pts_ms);
                }
            }
            shown_generation = frame.generation;
            self.publish(frame);
            if first {
                first = false;
                self.shared.events.video_started();
            }
        }
    }

    /// Wait for the frame's time; false if it became stale meanwhile.
    fn wait_until(&self, frame: &Frame) -> bool {
        loop {
            if !self.alive() || frame.generation != self.shared.generation() {
                return false;
            }
            let playing = self.shared.state() == PlaybackState::Playing;
            if !playing && self.shared.step.load(Ordering::SeqCst) {
                return true;
            }
            let now = self.shared.now_ms();
            let rate = self.shared.rate().max(0.1) as f64;
            let ahead = frame.pts_ms - now;
            if playing && ahead <= 1.0 {
                return true;
            }
            let wait = if playing {
                (ahead / rate).clamp(1.0, 10.0)
            } else {
                10.0
            };
            std::thread::sleep(Duration::from_secs_f64(wait / 1000.0));
        }
    }

    fn publish(&self, f: Frame) {
        let Ok(mut s) = self.shared.video.lock() else {
            return;
        };
        s.width = f.width;
        s.height = f.height;
        s.buffer = f.rgba;
        s.frame_seq = s.frame_seq.wrapping_add(1);
        if self.shared.render_frames {
            if let Some(cb) = s.callback.clone() {
                let (w, h) = (s.width, s.height);
                cb(w, h, &s.buffer);
            }
        }
    }

    // ------------------------------------------------------------------------
    // Audio
    // ------------------------------------------------------------------------

    fn feed_audio(self, media: Arc<Media>, done: Arc<AtomicBool>) {
        let Some(out) = self.audio.clone() else {
            return;
        };
        let len = media.length_ms as f64;
        let mut generation = u64::MAX;
        let mut fmt: Option<Format> = None;
        let mut pos_ms = 0.0f64;
        let mut chunk = Vec::new();
        while self.alive() {
            let Some(f) = out.format.lock().ok().and_then(|f| *f) else {
                // no output device: video runs on the wall clock
                done.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            let g = self.shared.generation();
            if g != generation || fmt != Some(f) {
                generation = g;
                fmt = Some(f);
                pos_ms = self.shared.now_ms().max(0.0)
                    - self.shared.audio_delay_ms.load(Ordering::SeqCst) as f64;
                pos_ms = pos_ms.max(0.0);
                done.store(false, Ordering::SeqCst);
                if let Ok(mut r) = out.ring.lock() {
                    r.buf.clear();
                    r.head_ms = pos_ms;
                    r.ms_per_frame = self.shared.rate() as f64 * 1000.0 / f.rate as f64;
                    r.generation = g;
                    r.active = false;
                    r.playing = self.shared.state() == PlaybackState::Playing;
                }
            }
            let track = self.shared.audio_track.load(Ordering::SeqCst);
            let queued_ms = out
                .ring
                .lock()
                .map(|r| r.buf.len() as f64 / f.channels as f64 * 1000.0 / f.rate as f64)
                .unwrap_or(0.0);
            if track < 0 || queued_ms > 400.0 || done.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            let rate = self.shared.rate().max(0.1) as f64;
            let out_frames = (f.rate as usize / 20).max(256); // 50 ms
            let in_frames = ((out_frames as f64) * rate).round().max(1.0) as usize;
            let start = (pos_ms / 1000.0 * f.rate as f64).round() as i64;
            let buf = match media
                .source
                .audio_stream(track as usize, start, in_frames, f.rate)
            {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("audio decoding failed: {e}");
                    done.store(true, Ordering::SeqCst);
                    continue;
                }
            };
            let mut channels = buf.channels;
            if (rate - 1.0).abs() > 1e-3 {
                channels = channels.iter().map(|c| resample(c, out_frames)).collect();
            }
            let frames = channels.first().map_or(0, |c| c.len());
            chunk.clear();
            remix(&channels, f.channels, frames, &mut chunk);
            if let Ok(mut r) = out.ring.lock() {
                if r.generation != generation || self.shared.generation() != generation {
                    continue;
                }
                r.buf.extend(chunk.iter().copied());
                r.active = true;
                r.playing = self.shared.state() == PlaybackState::Playing;
            }
            pos_ms += in_frames as f64 * 1000.0 / f.rate as f64;
            if len > 0.0 && pos_ms >= len {
                done.store(true, Ordering::SeqCst);
            }
        }
    }
}

/// Linear resampling of one channel to `n` samples (playback speed changes).
fn resample(input: &[f32], n: usize) -> Vec<f32> {
    if input.is_empty() || n == 0 {
        return vec![0.0; n];
    }
    let step = input.len() as f64 / n as f64;
    (0..n)
        .map(|i| {
            let x = i as f64 * step;
            let i0 = x.floor() as usize;
            let i1 = (i0 + 1).min(input.len() - 1);
            let t = (x - i0 as f64) as f32;
            input[i0.min(input.len() - 1)] * (1.0 - t) + input[i1] * t
        })
        .collect()
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .unwrap_or_else(|_| std::thread::spawn(|| {}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_pause_seek_rate() {
        let mut c = Clock::default();
        assert_eq!(c.now_ms(), 0.0);
        c.seek(1000.0);
        assert_eq!(c.now_ms(), 1000.0);
        c.start();
        std::thread::sleep(Duration::from_millis(30));
        assert!(c.now_ms() >= 1020.0);
        c.pause();
        let t = c.now_ms();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(c.now_ms(), t);
        c.set_rate(2.0);
        c.start();
        std::thread::sleep(Duration::from_millis(20));
        assert!(c.now_ms() - t >= 35.0);
    }

    #[test]
    fn resample_lengths() {
        assert_eq!(resample(&[0.0, 1.0], 4).len(), 4);
        assert_eq!(resample(&[], 3), vec![0.0; 3]);
    }
}
