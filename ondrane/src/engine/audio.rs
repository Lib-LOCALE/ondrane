//! Audio output: a `cpal` stream fed from a sample ring, with volume, mute,
//! 10-band equalizer, sound effects and stereo modes. The device callback also drives the
//! playback clock, so video follows the sound card.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};

use super::effects::Processor;
use super::{AudioDevice, Shared};

/// Interleaved samples (device channel layout) waiting to be played.
pub struct Ring {
    pub buf: VecDeque<f32>,
    /// Media time (ms) of the first queued frame.
    pub head_ms: f64,
    /// Media milliseconds per output frame (playback rate included).
    pub ms_per_frame: f64,
    /// Generation of the queued audio; stale audio never moves the clock.
    pub generation: u64,
    /// The ring holds the media's sound and should drive the clock.
    pub active: bool,
    pub playing: bool,
}

/// Format the feeder must produce: (sample rate, channels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: usize,
}

enum Cmd {
    Device(Option<String>),
}

pub struct AudioOut {
    pub ring: Arc<Mutex<Ring>>,
    pub format: Arc<Mutex<Option<Format>>>,
    cmd: Mutex<Sender<Cmd>>,
}

impl AudioOut {
    pub fn new(shared: Arc<Shared>) -> Self {
        let ring = Arc::new(Mutex::new(Ring {
            buf: VecDeque::new(),
            head_ms: 0.0,
            ms_per_frame: 0.0,
            generation: 0,
            active: false,
            playing: false,
        }));
        let format = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel();
        let (ring2, format2) = (ring.clone(), format.clone());
        let weak = Arc::downgrade(&shared);
        drop(shared);
        let _ = std::thread::Builder::new()
            .name("ondrane-audio".into())
            .spawn(move || output_thread(rx, ring2, format2, weak));
        Self {
            ring,
            format,
            cmd: Mutex::new(tx),
        }
    }

    pub fn set_device(&self, id: &str) {
        let id = (!id.is_empty()).then(|| id.to_string());
        if let Ok(tx) = self.cmd.lock() {
            let _ = tx.send(Cmd::Device(id));
        }
    }

    pub fn flush(&self) {
        if let Ok(mut r) = self.ring.lock() {
            r.buf.clear();
            r.active = false;
            r.playing = false;
        }
    }
}

/// Owns the (not `Send`) stream; rebuilds it when the device changes.
fn output_thread(
    rx: Receiver<Cmd>,
    ring: Arc<Mutex<Ring>>,
    format: Arc<Mutex<Option<Format>>>,
    shared: std::sync::Weak<Shared>,
) {
    let mut device_id: Option<String> = None;
    loop {
        let stream = shared
            .upgrade()
            .and_then(|s| build_stream(device_id.as_deref(), ring.clone(), &format, s));
        if stream.is_none() {
            if let Ok(mut f) = format.lock() {
                *f = None;
            }
        }
        // the same device again changes nothing
        device_id = loop {
            match rx.recv() {
                Ok(Cmd::Device(id)) if id != device_id => break id,
                Ok(_) => {}
                Err(_) => return,
            }
        };
        drop(stream);
    }
}

fn find_device(host: &cpal::Host, id: Option<&str>) -> Option<cpal::Device> {
    if let Some(id) = id {
        if let Ok(parsed) = id.parse::<cpal::DeviceId>() {
            if let Some(d) = host.device_by_id(&parsed) {
                return Some(d);
            }
        }
    }
    host.default_output_device()
}

fn build_stream(
    id: Option<&str>,
    ring: Arc<Mutex<Ring>>,
    format: &Mutex<Option<Format>>,
    shared: Arc<Shared>,
) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let device = find_device(&host, id)?;
    let supported = device.default_output_config().ok()?;
    let mut config: cpal::StreamConfig = supported.into();
    let fmt = Format {
        rate: config.sample_rate,
        channels: config.channels.max(1) as usize,
    };
    // ask for ~20 ms periods: some servers default to seconds of buffering
    let want = (fmt.rate / 50).max(256);
    let fixed = match supported.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => Some(want.clamp(*min, *max)),
        cpal::SupportedBufferSize::Unknown => None,
    };
    let build =
        |config: &cpal::StreamConfig, ring: Arc<Mutex<Ring>>, shared: Arc<Shared>| match supported
            .sample_format()
        {
            cpal::SampleFormat::F32 => make::<f32>(&device, config, fmt, ring, shared),
            cpal::SampleFormat::I16 => make::<i16>(&device, config, fmt, ring, shared),
            cpal::SampleFormat::I32 => make::<i32>(&device, config, fmt, ring, shared),
            cpal::SampleFormat::U16 => make::<u16>(&device, config, fmt, ring, shared),
            cpal::SampleFormat::F64 => make::<f64>(&device, config, fmt, ring, shared),
            _ => None,
        };
    let mut stream = None;
    if let Some(n) = fixed {
        config.buffer_size = cpal::BufferSize::Fixed(n);
        stream = build(&config, ring.clone(), shared.clone());
    }
    if stream.is_none() {
        config.buffer_size = cpal::BufferSize::Default;
        stream = build(&config, ring, shared);
    }
    let stream = stream?;
    stream.play().ok()?;
    if let Ok(mut f) = format.lock() {
        *f = Some(fmt);
    }
    Some(stream)
}

fn make<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    fmt: Format,
    ring: Arc<Mutex<Ring>>,
    shared: Arc<Shared>,
) -> Option<cpal::Stream> {
    let mut mixer = Mixer::new(fmt);
    let mut scratch: Vec<f32> = Vec::new();
    // the stream keeps the player state alive only weakly
    let weak = Arc::downgrade(&shared);
    drop(shared);
    device
        .build_output_stream(
            *config,
            move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
                scratch.clear();
                scratch.resize(out.len(), 0.0);
                if let Some(shared) = weak.upgrade() {
                    let ts = info.timestamp();
                    let latency_ms = ts.playback.duration_since(ts.callback).as_secs_f64() * 1000.0;
                    mixer.fill(&mut scratch, &ring, &shared, latency_ms);
                }
                for (o, s) in out.iter_mut().zip(&scratch) {
                    *o = T::from_sample(*s);
                }
            },
            |e| eprintln!("audio output: {e}"),
            None,
        )
        .ok()
}

/// Per-callback processing state.
struct Mixer {
    fmt: Format,
    eq: Equalizer,
    effects: Processor,
    serial: u64,
}

impl Mixer {
    fn new(fmt: Format) -> Self {
        Self {
            fmt,
            eq: Equalizer::new(fmt.rate, fmt.channels),
            effects: Processor::new(fmt.rate, fmt.channels),
            serial: u64::MAX,
        }
    }

    fn fill(&mut self, out: &mut [f32], ring: &Mutex<Ring>, shared: &Shared, latency_ms: f64) {
        let ch = self.fmt.channels;
        let frames = out.len() / ch;
        let generation = shared.generation();
        let (head_ms, ms_per_frame, got) = {
            let Ok(mut r) = ring.lock() else { return };
            if !r.playing || r.generation != generation {
                return;
            }
            let head = r.head_ms;
            let n = (frames * ch).min(r.buf.len());
            for (o, s) in out.iter_mut().zip(r.buf.drain(..n)) {
                *o = s;
            }
            r.head_ms += (n / ch) as f64 * r.ms_per_frame;
            (r.active.then_some(head), r.ms_per_frame, n / ch)
        };
        if let Some(head) = head_ms {
            if got > 0 {
                // the first sample of this buffer is heard after the output latency
                let delay = shared.audio_delay_ms.load(Ordering::SeqCst) as f64;
                let audible =
                    head - latency_ms * ms_per_frame * self.fmt.rate as f64 / 1000.0 + delay;
                if let Ok(mut c) = shared.clock.lock() {
                    c.sync(audible);
                }
            }
        }
        let serial = shared.sound_serial.load(Ordering::SeqCst);
        if serial != self.serial {
            self.serial = serial;
            let eq = shared.eq.lock().ok().and_then(|e| *e);
            self.eq.configure(eq);
            let (set, tags) = shared.effects.lock().map(|e| *e).unwrap_or_default();
            self.effects.configure(set, tags);
        }
        self.eq.process(out);
        self.effects.process(out);
        stereo_mode(out, ch, shared.channel_mode.load(Ordering::SeqCst));
        let gain = if shared.muted.load(Ordering::SeqCst) {
            0.0
        } else {
            let v = shared.volume.load(Ordering::SeqCst).clamp(0, 200) as f32 / 100.0;
            v * v * v.signum()
        };
        for s in out.iter_mut() {
            *s = soft_clip(*s * gain);
        }
    }
}

fn soft_clip(x: f32) -> f32 {
    if x.abs() <= 0.95 {
        x
    } else {
        x.signum() * (0.95 + 0.05 * ((x.abs() - 0.95) / 0.05).tanh())
    }
}

/// VLC stereo modes: 1 stereo, 2 reverse, 3 left, 4 right, 5 Dolby Surround.
fn stereo_mode(out: &mut [f32], ch: usize, mode: i32) {
    if ch < 2 || !(2..=5).contains(&mode) {
        return;
    }
    for f in out.chunks_exact_mut(ch) {
        let (l, r) = (f[0], f[1]);
        let (nl, nr) = match mode {
            2 => (r, l),
            3 => (l, l),
            4 => (r, r),
            _ => (l - r * 0.5, r - l * 0.5),
        };
        f[0] = nl;
        f[1] = nr;
    }
}

/// Mix `src` channels (WAV order: L R C LFE Ls Rs [Lb Rb]) to `dst` channels.
pub fn remix(input: &[Vec<f32>], dst: usize, frames: usize, out: &mut Vec<f32>) {
    let src = input.len();
    out.reserve(frames * dst);
    let at = |c: usize, i: usize| input.get(c).and_then(|v| v.get(i)).copied().unwrap_or(0.0);
    for i in 0..frames {
        if src == dst {
            for c in 0..dst {
                out.push(at(c, i));
            }
            continue;
        }
        let (l, r) = match src {
            0 => (0.0, 0.0),
            1 => (at(0, i), at(0, i)),
            2 => (at(0, i), at(1, i)),
            _ => {
                const K: f32 = std::f32::consts::FRAC_1_SQRT_2;
                let c = at(2, i);
                let (sl, sr) = if src >= 6 {
                    (at(4, i), at(5, i))
                } else {
                    (at(3, i), at(4, i).max(at(3, i)))
                };
                let (bl, br) = if src >= 8 {
                    (at(6, i), at(7, i))
                } else {
                    (0.0, 0.0)
                };
                let norm = 1.0 / (1.0 + K + K);
                (
                    (at(0, i) + K * c + K * (sl + bl)) * norm,
                    (at(1, i) + K * c + K * (sr + br)) * norm,
                )
            }
        };
        match dst {
            1 => out.push((l + r) * 0.5),
            _ => {
                out.push(l);
                out.push(r);
                for _ in 2..dst {
                    out.push(0.0);
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------
// Equalizer
// ----------------------------------------------------------------------------

const BANDS_HZ: [f32; 10] = [
    60.0, 170.0, 310.0, 600.0, 1000.0, 3000.0, 6000.0, 12000.0, 14000.0, 16000.0,
];

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Biquad {
    /// RBJ peaking filter.
    fn peaking(rate: f32, freq: f32, q: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w = 2.0 * std::f32::consts::PI * freq.min(rate * 0.45) / rate;
        let alpha = w.sin() / (2.0 * q);
        let cos = w.cos();
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: -2.0 * cos / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }
}

struct Equalizer {
    rate: u32,
    channels: usize,
    preamp: f32,
    filters: Vec<Biquad>,
    /// Per channel and filter: (x1, x2, y1, y2).
    state: Vec<[f32; 4]>,
}

impl Equalizer {
    fn new(rate: u32, channels: usize) -> Self {
        Self {
            rate,
            channels,
            preamp: 1.0,
            filters: Vec::new(),
            state: Vec::new(),
        }
    }

    fn configure(&mut self, eq: Option<(f32, [f32; 10])>) {
        self.filters.clear();
        self.preamp = 1.0;
        let Some((pre, bands)) = eq else {
            self.state.clear();
            return;
        };
        self.preamp = 10f32.powf(pre / 20.0);
        for (f, g) in BANDS_HZ.iter().zip(bands) {
            if g.abs() > 0.05 && *f < self.rate as f32 * 0.5 {
                self.filters
                    .push(Biquad::peaking(self.rate as f32, *f, 1.2, g));
            }
        }
        self.state = vec![[0.0; 4]; self.filters.len() * self.channels];
    }

    fn process(&mut self, buf: &mut [f32]) {
        if self.filters.is_empty() && (self.preamp - 1.0).abs() < 1e-4 {
            return;
        }
        let nf = self.filters.len();
        for frame in buf.chunks_exact_mut(self.channels) {
            for (c, s) in frame.iter_mut().enumerate() {
                let mut x = *s * self.preamp;
                for (k, f) in self.filters.iter().enumerate() {
                    let st = &mut self.state[c * nf + k];
                    let y = f.b0 * x + f.b1 * st[0] + f.b2 * st[1] - f.a1 * st[2] - f.a2 * st[3];
                    st[1] = st[0];
                    st[0] = x;
                    st[3] = st[2];
                    st[2] = y;
                    x = y;
                }
                *s = x;
            }
        }
    }
}

/// VLC's equalizer presets: (preamp dB, 10 band gains in dB).
pub fn preset(idx: u32) -> (f32, [f32; 10]) {
    const P: [(f32, [f32; 10]); 18] = [
        (12.0, [0.0; 10]),                                              // flat
        (12.0, [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -7.2, -7.2, -7.2, -9.6]), // classical
        (6.0, [0.0, 0.0, 8.0, 5.6, 5.6, 5.6, 3.2, 0.0, 0.0, 0.0]),      // club
        (5.0, [9.6, 7.2, 2.4, 0.0, 0.0, -5.6, -7.2, -7.2, 0.0, 0.0]),   // dance
        (
            5.0,
            [-8.0, 9.6, 9.6, 5.6, 1.6, -4.0, -8.0, -10.4, -11.2, -11.2],
        ), // full bass
        (4.0, [7.2, 5.6, 0.0, -7.2, -4.8, 1.6, 8.0, 11.2, 12.0, 12.0]), // full bass & treble
        (
            3.0,
            [-9.6, -9.6, -9.6, -4.0, 2.4, 11.2, 16.0, 16.0, 16.0, 16.8],
        ), // full treble
        (4.0, [4.8, 11.2, 5.6, -3.2, -2.4, 1.6, 4.8, 9.6, 12.8, 14.4]), // headphones
        (5.0, [10.4, 10.4, 5.6, 5.6, 0.0, -4.8, -4.8, -4.8, 0.0, 0.0]), // large hall
        (7.0, [-4.8, 0.0, 4.0, 5.6, 5.6, 5.6, 4.0, 2.4, 2.4, 2.4]),     // live
        (6.0, [7.2, 7.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 7.2, 7.2]),      // party
        (6.0, [-1.6, 4.8, 7.2, 8.0, 5.6, 0.0, -2.4, -2.4, -1.6, -1.6]), // pop
        (8.0, [0.0, 0.0, 0.0, -5.6, 0.0, 6.4, 6.4, 0.0, 0.0, 0.0]),     // reggae
        (
            5.0,
            [8.0, 4.8, -5.6, -8.0, -3.2, 4.0, 8.8, 11.2, 11.2, 11.2],
        ), // rock
        (6.0, [-2.4, -4.8, -4.0, 0.0, 4.0, 5.6, 8.8, 9.6, 11.2, 9.6]),  // ska
        (5.0, [4.8, 1.6, 0.0, -2.4, 0.0, 4.0, 8.0, 9.6, 11.2, 12.0]),   // soft
        (7.0, [4.0, 4.0, 2.4, 0.0, -4.0, -5.6, -3.2, 0.0, 2.4, 8.8]),   // soft rock
        (5.0, [8.0, 5.6, 0.0, -5.6, -4.8, 0.0, 8.0, 9.6, 9.6, 8.8]),    // techno
    ];
    // VLC presets carry a positive preamp tuned for its own pipeline; keep
    // ours at unity so switching presets does not jump in loudness.
    let (_, bands) = P[(idx as usize).min(P.len() - 1)];
    (0.0, bands)
}

/// Output devices of the default host.
pub fn devices() -> Vec<AudioDevice> {
    let host = cpal::default_host();
    let Ok(devs) = host.output_devices() else {
        return Vec::new();
    };
    devs.filter_map(|d| {
        let id = d.id().ok()?.to_string();
        let description = d
            .description()
            .map(|x| x.name().to_string())
            .unwrap_or_else(|_| id.clone());
        Some(AudioDevice { id, description })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remix_layouts() {
        let mut out = Vec::new();
        remix(&[vec![1.0, 0.5]], 2, 2, &mut out);
        assert_eq!(out, vec![1.0, 1.0, 0.5, 0.5]);
        out.clear();
        let six: Vec<Vec<f32>> = (0..6)
            .map(|c| vec![if c == 2 { 1.0 } else { 0.0 }])
            .collect();
        remix(&six, 2, 1, &mut out);
        assert!((out[0] - out[1]).abs() < 1e-6 && out[0] > 0.2);
    }

    #[test]
    fn flat_eq_is_transparent() {
        let mut eq = Equalizer::new(48000, 2);
        eq.configure(Some((0.0, [0.0; 10])));
        let mut buf = vec![0.25, -0.25, 0.5, -0.5];
        eq.process(&mut buf);
        assert_eq!(buf, vec![0.25, -0.25, 0.5, -0.5]);
    }

    #[test]
    fn boosted_band_raises_level() {
        let rate = 48000.0;
        let mut eq = Equalizer::new(48000, 1);
        let mut bands = [0.0; 10];
        bands[4] = 12.0;
        eq.configure(Some((0.0, bands)));
        let mut buf: Vec<f32> = (0..4800)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / rate).sin() * 0.1)
            .collect();
        eq.process(&mut buf);
        let peak = buf[2400..].iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak > 0.3, "peak {peak}");
    }

    #[test]
    fn stereo_modes() {
        let mut f = vec![1.0, 0.0];
        stereo_mode(&mut f, 2, 2);
        assert_eq!(f, vec![0.0, 1.0]);
        let mut f = vec![1.0, 0.0];
        stereo_mode(&mut f, 2, 3);
        assert_eq!(f, vec![1.0, 1.0]);
    }
}
