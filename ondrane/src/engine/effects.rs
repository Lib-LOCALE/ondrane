//! Sound effects applied to the output samples: replay gain, loudness
//! normalization, dynamic range compression and stereo widening.

use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ReplayGainMode {
    #[default]
    Off,
    Track,
    Album,
}

/// Compressor settings (times in ms, levels in dB).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Compressor {
    /// 0 follows the average level, 1 the peaks.
    pub rms_peak: f32,
    pub attack: f32,
    pub release: f32,
    pub threshold: f32,
    pub ratio: f32,
    pub knee: f32,
    pub makeup: f32,
}

impl Compressor {
    /// Quiet voices up, explosions down.
    pub const NIGHT: Self = Self {
        rms_peak: 0.2,
        attack: 25.0,
        release: 100.0,
        threshold: -24.0,
        ratio: 8.0,
        knee: 2.5,
        makeup: 9.0,
    };

    /// Gain (dB) for a signal at `level` dB, without the makeup gain.
    fn gain_db(&self, level: f32) -> f32 {
        let slope = 1.0 / self.ratio.max(1.0) - 1.0;
        let knee = self.knee.max(0.1);
        let over = level - self.threshold;
        if over <= -knee {
            0.0
        } else if over < knee {
            slope * (over + knee).powi(2) / (4.0 * knee)
        } else {
            slope * over
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Widen {
    pub delay_ms: f32,
    pub feedback: f32,
    pub crossfeed: f32,
    pub dry: f32,
}

/// What the user turned on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Effects {
    pub replay_gain: ReplayGainMode,
    pub replay_gain_preamp: f32,
    /// Target level (2 is about -20 dB).
    pub normalize: Option<f32>,
    pub compressor: Option<Compressor>,
    pub widen: Option<Widen>,
}

/// Replay gain tags of a media (dB).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReplayGain {
    pub track: Option<f32>,
    pub album: Option<f32>,
}

impl ReplayGain {
    /// Find the tags in raw file bytes: ID3 (any text encoding), Vorbis
    /// comments, APE and MP4 tags all store the name followed by "-6.5 dB".
    pub fn scan(bytes: &[u8]) -> Self {
        Self {
            track: find_gain(bytes, b"replaygain_track_gain"),
            album: find_gain(bytes, b"replaygain_album_gain"),
        }
    }

    pub fn or(self, other: Self) -> Self {
        Self {
            track: self.track.or(other.track),
            album: self.album.or(other.album),
        }
    }

    /// Linear gain for these settings; 1 for a media without tags.
    fn factor(&self, e: &Effects) -> f32 {
        let db = match e.replay_gain {
            ReplayGainMode::Off => None,
            ReplayGainMode::Track => self.track.or(self.album),
            ReplayGainMode::Album => self.album.or(self.track),
        };
        db.map_or(1.0, |g| {
            from_db((g + e.replay_gain_preamp).clamp(-40.0, 20.0))
        })
    }
}

fn find_gain(bytes: &[u8], name: &[u8]) -> Option<f32> {
    // the name in 8-bit text, or in UTF-16 with a zero between the letters
    for step in [1, 2] {
        let span = name.len() * step - (step - 1);
        for (i, w) in bytes.windows(span).enumerate() {
            let same = w.first().is_some_and(|c| c.eq_ignore_ascii_case(&name[0]))
                && w.iter()
                    .step_by(step)
                    .zip(name)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b));
            if !same {
                continue;
            }
            let after = &bytes[i + span..];
            let text: String = after[..after.len().min(80)]
                .iter()
                .filter(|b| b.is_ascii_graphic() || **b == b' ')
                .map(|&b| b as char)
                .collect();
            if let Some(v) = first_db(&text) {
                return Some(v);
            }
        }
    }
    None
}

/// The number written before the first "dB" of `text`.
fn first_db(text: &str) -> Option<f32> {
    let end = text.to_ascii_lowercase().find("db")?;
    let t = text[..end].trim_end();
    let from = t
        .rfind(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '+' | '-')))
        .map_or(0, |i| i + 1);
    let v: f32 = t[from..].parse().ok()?;
    (v.abs() <= 60.0).then_some(v)
}

fn from_db(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn to_db(x: f32) -> f32 {
    20.0 * x.max(1e-6).log10()
}

/// Share of the way to go per sample to settle in `ms`.
fn step(ms: f32, rate: f32) -> f32 {
    1.0 - (-1000.0 / (ms.max(0.01) * rate)).exp()
}

/// The running state of the effects on one output.
pub struct Processor {
    rate: f32,
    channels: usize,
    set: Effects,
    replay: f32,
    /// Slow mean square of the sound, and the gain it leads to.
    loudness: f32,
    level_gain: f32,
    /// Compressor detectors: mean square and envelope.
    mean: f32,
    envelope: f32,
    line: VecDeque<(f32, f32)>,
}

impl Processor {
    pub fn new(rate: u32, channels: usize) -> Self {
        Self {
            rate: rate as f32,
            channels: channels.max(1),
            set: Effects::default(),
            replay: 1.0,
            loudness: 0.0,
            level_gain: 1.0,
            mean: 0.0,
            envelope: 0.0,
            line: VecDeque::new(),
        }
    }

    pub fn configure(&mut self, set: Effects, tags: ReplayGain) {
        self.replay = tags.factor(&set);
        if set.normalize.is_none() {
            self.loudness = 0.0;
            self.level_gain = 1.0;
        }
        if set.compressor.is_none() {
            self.mean = 0.0;
            self.envelope = 0.0;
        }
        let delay = set.widen.map_or(0, |w| {
            (w.delay_ms.clamp(1.0, 100.0) / 1000.0 * self.rate) as usize
        });
        self.line.resize(delay, (0.0, 0.0));
        self.set = set;
    }

    /// Process interleaved samples in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        if self.replay != 1.0 {
            buf.iter_mut().for_each(|s| *s *= self.replay);
        }
        if let Some(level) = self.set.normalize {
            self.normalize(buf, level);
        }
        if let Some(c) = self.set.compressor {
            self.compress(buf, c);
        }
        if let Some(w) = self.set.widen.filter(|_| self.channels >= 2) {
            self.widen(buf, w);
        }
    }

    /// The first two channels hold the sound (the others may be silent).
    fn power(&self, frame: &[f32]) -> f32 {
        let n = frame.len().min(2);
        frame[..n].iter().map(|s| s * s).sum::<f32>() / n as f32
    }

    fn normalize(&mut self, buf: &mut [f32], level: f32) {
        let target = 0.05 * level.clamp(0.1, 10.0);
        let listen = step(1500.0, self.rate);
        let (down, up) = (step(300.0, self.rate), step(2000.0, self.rate));
        for frame in buf.chunks_exact_mut(self.channels) {
            let p = self.power(frame);
            // silences between scenes do not raise the volume (-50 dB)
            if p > 1e-5 {
                if self.loudness == 0.0 {
                    self.loudness = p;
                }
                self.loudness += (p - self.loudness) * listen;
                let want = (target / self.loudness.sqrt().max(1e-6)).clamp(0.1, 4.0);
                let k = if want < self.level_gain { down } else { up };
                self.level_gain += (want - self.level_gain) * k;
            }
            frame.iter_mut().for_each(|s| *s *= self.level_gain);
        }
    }

    fn compress(&mut self, buf: &mut [f32], c: Compressor) {
        let average = step(10.0, self.rate);
        let (attack, release) = (step(c.attack, self.rate), step(c.release, self.rate));
        let blend = c.rms_peak.clamp(0.0, 1.0);
        for frame in buf.chunks_exact_mut(self.channels) {
            let p = self.power(frame);
            self.mean += (p - self.mean) * average;
            let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
            let now = self.mean.max(0.0).sqrt() * (1.0 - blend) + peak * blend;
            let k = if now > self.envelope { attack } else { release };
            self.envelope += (now - self.envelope) * k;
            let gain = from_db(c.gain_db(to_db(self.envelope)) + c.makeup);
            frame.iter_mut().for_each(|s| *s *= gain);
        }
    }

    fn widen(&mut self, buf: &mut [f32], w: Widen) {
        for frame in buf.chunks_exact_mut(self.channels) {
            let (l, r) = (frame[0], frame[1]);
            self.line.push_back((l, r));
            let (dl, dr) = self.line.pop_front().unwrap_or_default();
            frame[0] = w.dry * l - w.crossfeed * r - w.feedback * dr;
            frame[1] = w.dry * r - w.crossfeed * l - w.feedback * dl;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// `secs` of a stereo 440 Hz tone, processed in 10 ms blocks; returns the
    /// level (dB) of the last quarter.
    fn level_after(p: &mut Processor, amplitude: f32, secs: f32) -> f32 {
        let n = (secs * RATE as f32) as usize;
        let mut buf: Vec<f32> = (0..n)
            .flat_map(|i| {
                let s = (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * amplitude;
                [s, s]
            })
            .collect();
        buf.chunks_mut(960).for_each(|b| p.process(b));
        let tail = &buf[buf.len() * 3 / 4..];
        to_db((tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt())
    }

    fn with(set: Effects) -> Processor {
        let mut p = Processor::new(RATE, 2);
        p.configure(set, ReplayGain::default());
        p
    }

    #[test]
    fn nothing_on_changes_nothing() {
        let mut buf = vec![0.3, -0.7, 0.1, 0.9];
        with(Effects::default()).process(&mut buf);
        assert_eq!(buf, [0.3, -0.7, 0.1, 0.9]);
    }

    #[test]
    fn normalization_brings_levels_together() {
        let set = Effects {
            normalize: Some(2.0),
            ..Default::default()
        };
        let quiet = level_after(&mut with(set), 0.05, 12.0);
        let loud = level_after(&mut with(set), 0.9, 12.0);
        assert!((quiet + 20.0).abs() < 1.0, "quiet {quiet}");
        assert!((loud + 20.0).abs() < 1.0, "loud {loud}");
        // near silence stays near silence
        assert!(level_after(&mut with(set), 0.001, 2.0) < -60.0);
    }

    #[test]
    fn compressor_reduces_the_range() {
        let set = Effects {
            compressor: Some(Compressor::NIGHT),
            ..Default::default()
        };
        let quiet = level_after(&mut with(set), 0.02, 1.0);
        let loud = level_after(&mut with(set), 0.9, 1.0);
        let before = to_db(0.9 / 0.02);
        assert!(loud - quiet < before - 12.0, "{quiet} {loud} from {before}");
        assert!(quiet > to_db(0.02) + 3.0, "voices are raised: {quiet}");
        // below the knee nothing but the makeup gain applies
        assert_eq!(Compressor::NIGHT.gain_db(-60.0), 0.0);
        assert!((Compressor::NIGHT.gain_db(0.0) + 21.0).abs() < 1e-3);
    }

    #[test]
    fn widening_raises_the_difference() {
        let mut p = with(Effects {
            widen: Some(Widen {
                delay_ms: 20.0,
                feedback: 0.3,
                crossfeed: 0.3,
                dry: 0.8,
            }),
            ..Default::default()
        });
        let mut buf = vec![1.0, 0.5];
        p.process(&mut buf);
        let (side, mid) = (buf[0] - buf[1], buf[0] + buf[1]);
        assert!(side / mid > 0.5 / 1.5, "side {side} mid {mid}");
        // the delayed sound comes back crossed 20 ms later
        let mut later = vec![0.0; 2 * 960];
        p.process(&mut later);
        let echo = [later[2 * 959], later[2 * 959 + 1]];
        assert!(
            (echo[0] + 0.15).abs() < 1e-6 && (echo[1] + 0.3).abs() < 1e-6,
            "{echo:?}"
        );
    }

    #[test]
    fn replay_gain_tags() {
        let vorbis =
            b"....\x20\0\0\0REPLAYGAIN_TRACK_GAIN=-6.02 dB\x1e\0\0\0replaygain_album_gain=+3.5 dB";
        let g = ReplayGain::scan(vorbis);
        assert_eq!((g.track, g.album), (Some(-6.02), Some(3.5)));
        let id3 = b"TXXX\0\0\0\x20\0\0\x03replaygain_track_gain\0-7.25 dB\0";
        assert_eq!(ReplayGain::scan(id3).track, Some(-7.25));
        let utf16: Vec<u8> = "REPLAYGAIN_TRACK_GAIN\0-1.5 dB"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(ReplayGain::scan(&utf16).track, Some(-1.5));
        assert_eq!(
            ReplayGain::scan(b"replaygain_track_gain"),
            ReplayGain::default()
        );
        assert_eq!(ReplayGain::scan(&[]), ReplayGain::default());

        let mut set = Effects {
            replay_gain: ReplayGainMode::Track,
            ..Default::default()
        };
        assert!((g.factor(&set) - 0.5).abs() < 1e-3);
        set.replay_gain = ReplayGainMode::Off;
        assert_eq!(g.factor(&set), 1.0);
        set.replay_gain = ReplayGainMode::Album;
        assert_eq!(ReplayGain::default().factor(&set), 1.0);
    }
}
