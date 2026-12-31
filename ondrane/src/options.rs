//! The Figma settings rows that are not part of the typed settings tree, and
//! how they reach the engine: sound effects, applied at once, or per-media
//! options (`:sub-language=…`), applied when a media is opened.

use serde_json::Value;

use crate::engine::{Compressor, Effects, ReplayGainMode, Widen};
use crate::settings::OndraneSettings;

/// How a change to an option takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    /// Applied at once by the application (window, OSD, tray, effects…).
    App,
    /// A per-media option: the current media is reopened at the same time.
    Media,
    /// The player is created again.
    Engine,
}

#[derive(Debug, Clone, Copy)]
pub enum Def {
    B(bool),
    I(i64),
    F(f64),
    S(&'static str),
}

pub struct Opt {
    pub key: &'static str,
    pub def: Def,
    pub apply: Apply,
}

const fn o(key: &'static str, def: Def, apply: Apply) -> Opt {
    Opt { key, def, apply }
}

use Apply::*;
use Def::*;

pub const OPTS: &[Opt] = &[
    // General
    // Interface
    o("ui.skin", B(false), App),
    o("ui.skin-file", S(""), App),
    o("ui.resize", I(0), App),
    o("ui.remember-geometry", B(true), App),
    o("ui.geometry", S(""), App),
    o("ui.decorations", B(false), App),
    o("ui.fs-screen", I(0), App),
    o("ui.xwayland", B(false), App),
    o("ui.fs-controls", B(true), App),
    o("ui.tray", B(false), App),
    o("ui.tray-minimized", B(false), App),
    o("ui.popup", I(1), App),
    o("ui.popup-duration", F(5.0), App),
    o("ui.tree", B(false), App),
    // Privacy
    o("privacy.exclude", S(""), App),
    o("lastfm.enable", B(false), App),
    o("lastfm.user", S(""), App),
    o("lastfm.pass", S(""), App),
    o("lastfm.url", S("post.audioscrobbler.com"), App),
    // Controls
    o("mouse.wheel", I(0), App),
    o("mouse.hwheel", I(0), App),
    o("remote.web", B(false), App),
    o("remote.lan", B(false), App),
    o("remote.port", I(8080), App),
    o("remote.password", S(""), App),
    // Playback
    o("play.finish", I(0), App),
    // Video
    o("video.scale", B(true), App),
    o("video.zoom", I(0), App),
    o("video.position", I(0), App),
    o("crop.top", I(0), App),
    o("crop.bottom", I(0), App),
    o("crop.left", I(0), App),
    o("crop.right", I(0), App),
    o("snap.prefix", S("vlcsnap-"), App),
    o("snap.size", I(0), App),
    o("snap.sequential", B(true), App),
    o("snap.preview", B(true), App),
    // Audio
    o("audio.device", S(""), App),
    o("audio.speakers", I(0), App),
    o("audio.normvol", B(false), App),
    o("audio.norm-level", F(2.0), App),
    o("audio.night", B(false), App),
    o("audio.replaygain", I(0), App),
    o("audio.rg-preamp", F(0.0), App),
    o("audio.widen", B(false), App),
    o("audio.compressor", B(false), App),
    o("comp.rms", F(0.2), App),
    o("comp.attack", F(25.0), App),
    o("comp.release", F(100.0), App),
    o("comp.threshold", F(-11.0), App),
    o("comp.ratio", F(4.0), App),
    o("comp.knee", F(5.0), App),
    o("comp.makeup", F(7.0), App),
    o("widen.delay", F(20.0), App),
    o("widen.feedback", F(0.3), App),
    o("widen.crossfeed", F(0.3), App),
    o("widen.dry", F(0.8), App),
    o("audio.lang", I(0), Media),
    // Subtitles
    o("sub.lang", I(0), Media),
    o("sub.size-mode", I(0), App),
    o("sub.size", I(0), App),
    o("sub.size-px", F(32.0), App),
    o("sub.bold", B(false), App),
    o("sub.color", S("#FFFFFF"), App),
    o("sub.opacity", F(100.0), App),
    o("sub.outline", I(2), App),
    o("sub.outline-color", S("#000000"), App),
    o("osd.feedback", B(true), App),
    o("osd.feedback-dur", F(1.8), App),
    o("osd.filename", B(true), App),
    o("osd.filename-dur", F(3.0), App),
    // Playlists, folders & files
    o("lib.single", B(false), App),
    o("lib.fm-apply", B(true), App),
    o("lib.enqueue", B(false), App),
    o("lib.folder", I(0), App),
    o("lib.use-ml", B(true), App),
    // Casting
    o("cast.discover", B(true), App),
    o("cast.ip", S(""), App),
];

pub fn find(key: &str) -> Option<&'static Opt> {
    OPTS.iter().find(|o| o.key == key)
}

// ------------------------------------------------------------ value lists

/// (label, language codes)
pub const LANGUAGES: [(&str, &str); 9] = [
    ("System language", ""),
    ("English", "en,eng"),
    ("French", "fr,fre,fra"),
    ("German", "de,ger,deu"),
    ("Spanish", "es,spa"),
    ("Italian", "it,ita"),
    ("Portuguese", "pt,por"),
    ("Japanese", "ja,jpn"),
    ("Original", "und"),
];
/// Snapshot widths ("Same as video" = 0).
pub const SNAP_WIDTHS: [(&str, u32); 5] = [
    ("Same as video", 0),
    ("1920 px wide", 1920),
    ("1280 px wide", 1280),
    ("640 px wide", 640),
    ("320 px wide", 320),
];
// --------------------------------------------------------------- accessors

impl OndraneSettings {
    fn extra_or_default(&self, key: &str) -> Value {
        if let Some(v) = self.extra.get(key) {
            return v.clone();
        }
        match find(key).map(|o| o.def) {
            Some(B(b)) => Value::from(b),
            Some(I(i)) => Value::from(i),
            Some(F(f)) => Value::from(f),
            Some(S(s)) => Value::from(s),
            None => Value::Null,
        }
    }

    pub fn ob(&self, key: &str) -> bool {
        self.extra_or_default(key).as_bool().unwrap_or(false)
    }

    pub fn oi(&self, key: &str) -> i64 {
        let v = self.extra_or_default(key);
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .unwrap_or(0)
    }

    pub fn of(&self, key: &str) -> f64 {
        self.extra_or_default(key).as_f64().unwrap_or(0.0)
    }

    pub fn os(&self, key: &str) -> String {
        self.extra_or_default(key)
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    pub fn set_extra(&mut self, key: &str, v: impl Into<Value>) {
        self.extra.insert(key.to_string(), v.into());
    }
}

fn pick<T: Copy>(list: &[(&str, T)], i: i64) -> T {
    if list.is_empty() {
        panic!("pick called on empty list");
    }
    list[(i.max(0) as usize).min(list.len() - 1)].1
}

/// "#RRGGBB" → 0xRRGGBB. Defaults to white if invalid.
pub fn color_int(hex: &str) -> u32 {
    let clean = hex.trim().trim_start_matches('#');
    if clean.is_empty() {
        0x00FF_FFFF
    } else {
        u32::from_str_radix(clean, 16).unwrap_or(0x00FF_FFFF) & 0xFF_FFFF
    }
}

/// The sound effects turned on in the settings.
pub fn effects(s: &OndraneSettings) -> Effects {
    let f = |key: &str| s.of(key) as f32;
    Effects {
        replay_gain: match s.oi("audio.replaygain") {
            1 => ReplayGainMode::Track,
            2 => ReplayGainMode::Album,
            _ => ReplayGainMode::Off,
        },
        replay_gain_preamp: f("audio.rg-preamp"),
        normalize: s.ob("audio.normvol").then(|| f("audio.norm-level")),
        compressor: if s.ob("audio.night") {
            Some(Compressor::NIGHT)
        } else {
            s.ob("audio.compressor").then(|| Compressor {
                rms_peak: f("comp.rms"),
                attack: f("comp.attack"),
                release: f("comp.release"),
                threshold: f("comp.threshold"),
                ratio: f("comp.ratio"),
                knee: f("comp.knee"),
                makeup: f("comp.makeup"),
            })
        },
        widen: s.ob("audio.widen").then(|| Widen {
            delay_ms: f("widen.delay"),
            feedback: f("widen.feedback"),
            crossfeed: f("widen.crossfeed"),
            dry: f("widen.dry"),
        }),
    }
}

/// Per-media options (without the resume position).
pub fn media_options(s: &OndraneSettings) -> Vec<String> {
    let hardware = if s.media.video.hardware_decoding {
        "any"
    } else {
        "none"
    };
    let mut o = vec![format!(":avcodec-hw={hardware}")];
    for (key, opt) in [
        ("audio.lang", "audio-language"),
        ("sub.lang", "sub-language"),
    ] {
        let l = pick(&LANGUAGES, s.oi(key));
        if !l.is_empty() {
            o.push(format!(":{opt}={l}"));
        }
    }
    if !s.media.video.enable_video {
        o.push(":no-video".into());
    }
    if !s.media.audio.enable_audio {
        o.push(":no-audio".into());
    }
    if !s.media.subtitles.enabled {
        o.push(":no-spu".into());
    }
    if !s.media.playback.start_on_open {
        o.push(":start-paused".into());
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_decoding() {
        let mut s = OndraneSettings::default();
        assert!(media_options(&s).contains(&":avcodec-hw=any".into()));
        s.media.video.hardware_decoding = false;
        assert!(media_options(&s).contains(&":avcodec-hw=none".into()));
    }

    #[test]
    fn effects_follow_the_settings() {
        let mut s = OndraneSettings::default();
        assert_eq!(effects(&s), Effects::default());
        s.set_extra("audio.normvol", true);
        s.set_extra("audio.replaygain", 2);
        s.set_extra("audio.widen", true);
        s.set_extra("audio.compressor", true);
        s.set_extra("comp.ratio", 6.0);
        let e = effects(&s);
        assert_eq!(e.normalize, Some(2.0));
        assert_eq!(e.replay_gain, ReplayGainMode::Album);
        assert_eq!(e.widen.map(|w| w.delay_ms), Some(20.0));
        assert_eq!(e.compressor.map(|c| c.ratio), Some(6.0));
        // night mode has its own compressor settings
        s.set_extra("audio.night", true);
        assert_eq!(effects(&s).compressor, Some(Compressor::NIGHT));
    }

    #[test]
    fn defaults_and_overrides() {
        let mut s = OndraneSettings::default();
        assert!(s.ob("snap.preview"));
        assert_eq!(s.oi("remote.port"), 8080);
        s.set_extra("sub.lang", 2);
        let o = media_options(&s);
        assert!(o.iter().any(|x| x == ":sub-language=fr,fre,fra"));
        assert!(OPTS.iter().all(|o| find(o.key).is_some()));

        // Color fallback test
        assert_eq!(color_int("#FF0000"), 0xFF0000);
        assert_eq!(color_int("invalid"), 0xFFFFFF);
        assert_eq!(color_int(""), 0xFFFFFF);
    }
}
