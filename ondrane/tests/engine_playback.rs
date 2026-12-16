//! Real playback through the pure-Rust engine. Needs sample files:
//! set `ONDRANE_TEST_MEDIA` to a folder holding `multi.mkv` (H.264 + an
//! English AC-3 track + a French AAC track + a French SubRip track, 4 s,
//! title "Film test") and `ext.srt`. Skipped otherwise.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ondrane::{PlaybackState, VlcEngine};

fn media(name: &str) -> Option<String> {
    let dir = std::env::var_os("ONDRANE_TEST_MEDIA")?;
    let p = PathBuf::from(dir).join(name);
    p.is_file().then(|| p.to_string_lossy().into_owned())
}

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn plays_seeks_pauses_and_ends() {
    let Some(file) = media("multi.mkv") else {
        eprintln!("ONDRANE_TEST_MEDIA not set: skipped");
        return;
    };
    let engine = VlcEngine::load().unwrap();
    let p = engine.create_player().unwrap();
    let frames = Arc::new(AtomicU64::new(0));
    let f2 = frames.clone();
    p.set_video_callback(move |w, h, px| {
        assert_eq!(px.len(), (w * h * 4) as usize);
        f2.fetch_add(1, Ordering::SeqCst);
    });
    p.open_with_options(
        &file,
        &[
            ":audio-language=fr,fre,fra".into(),
            ":sub-language=fr".into(),
        ],
    )
    .unwrap();
    p.play();
    assert!(
        wait(|| p.state() == PlaybackState::Playing, 3000),
        "state {:?}",
        p.state()
    );
    assert!(
        (3900..=4100).contains(&p.length_ms()),
        "length {}",
        p.length_ms()
    );
    assert!(
        wait(|| p.video_dimensions() == (1280, 720), 2000),
        "{:?}",
        p.video_dimensions()
    );
    assert_eq!(p.media_meta(0).as_deref(), Some("Film test"));

    // tracks: language chosen from the options
    let audio = p.audio_tracks();
    assert_eq!(audio.len(), 3, "{audio:?}");
    assert_eq!(p.current_audio_track(), 1, "{audio:?}");
    assert!(audio[2].name.contains("Francais"), "{audio:?}");
    let subs = p.subtitle_tracks();
    assert_eq!(subs.len(), 2, "{subs:?}");
    assert_eq!(p.current_subtitle_track(), 0);

    // the clock runs at real speed and frames follow it
    let t0 = p.time_ms();
    std::thread::sleep(Duration::from_millis(700));
    let t1 = p.time_ms();
    assert!(
        (550..=900).contains(&(t1 - t0)),
        "clock advanced {} ms",
        t1 - t0
    );
    let shown = frames.load(Ordering::SeqCst);
    assert!(shown >= 12, "only {shown} frames in ~1 s");
    assert!(
        wait(|| p.subtitle_text() == "Bonjour le monde", 1500),
        "sub {:?}",
        p.subtitle_text()
    );

    // pause freezes time
    p.pause();
    assert!(wait(|| p.state() == PlaybackState::Paused, 500));
    let a = p.time_ms();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(p.time_ms(), a);

    // seek while paused shows the new frame
    let before = frames.load(Ordering::SeqCst);
    p.seek_ms(2600);
    assert!(
        wait(|| frames.load(Ordering::SeqCst) > before, 2000),
        "no frame after seek"
    );
    assert!((2590..=2700).contains(&p.time_ms()), "time {}", p.time_ms());
    assert!(
        wait(|| p.subtitle_text() == "Deuxieme", 1000),
        "sub {:?}",
        p.subtitle_text()
    );

    // play to the end
    p.play();
    assert!(
        wait(|| p.state() == PlaybackState::Ended, 4000),
        "state {:?} time {} len {}",
        p.state(),
        p.time_ms(),
        p.length_ms()
    );
    assert!(p.time_ms() >= 3900);

    // switching track and stopping
    assert!(p.set_audio_track(0));
    p.stop();
    assert_eq!(p.state(), PlaybackState::Stopped);
}

#[test]
fn external_subtitles_and_snapshot() {
    let (Some(file), Some(srt)) = (media("multi.mkv"), media("ext.srt")) else {
        eprintln!("ONDRANE_TEST_MEDIA not set: skipped");
        return;
    };
    let p = VlcEngine::load_headless().unwrap().create_player().unwrap();
    p.open_with_options(&file, &[":start-paused".into(), ":start-time=1.0".into()])
        .unwrap();
    assert!(
        wait(|| p.state() == PlaybackState::Paused, 3000),
        "state {:?}",
        p.state()
    );
    assert!(wait(|| p.video_dimensions().0 > 0, 2000));
    assert_eq!(p.time_ms(), 1000);
    assert!(p.add_subtitle_file(&srt).unwrap());
    assert_eq!(p.subtitle_tracks().len(), 3);
    assert!(wait(|| p.subtitle_text() == "Bonjour le monde", 1000));
    let dir = tempfile::tempdir().unwrap();
    let shot = dir.path().join("shot.png");
    p.take_snapshot(&shot, 320, 0).unwrap();
    let img = image::open(&shot).unwrap();
    assert_eq!((img.width(), img.height()), (320, 180));
}
