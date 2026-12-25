//! Real playback through the pure-Rust engine. Needs sample files:
//! set `ONDRANE_TEST_MEDIA` to a folder holding `multi.mkv` (H.264 + an
//! English AC-3 track + a French AAC track + a French SubRip track, 4 s,
//! title "Film test") and `ext.srt`. Skipped otherwise.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ondrane::{MediaEngine, PlaybackState};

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
    full_playback(&file);
}

/// The same file through HTTP range requests (streamed Matroska path).
#[test]
fn plays_over_http() {
    let Some(file) = media("multi.mkv") else {
        eprintln!("ONDRANE_TEST_MEDIA not set: skipped");
        return;
    };
    let url = serve(PathBuf::from(file));
    full_playback(&url);
}

/// A tiny HTTP/1.1 server answering range requests for one file.
fn serve(path: PathBuf) -> String {
    serve_counted(path, Arc::new(AtomicU64::new(0)))
}

fn serve_counted(path: PathBuf, sent: Arc<AtomicU64>) -> String {
    use std::io::{BufRead, BufReader, Write};
    let data = Arc::new(std::fs::read(&path).unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let data = data.clone();
            let sent = sent.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let l = line.trim().to_ascii_lowercase();
                    if l.is_empty() {
                        break;
                    }
                    if let Some(r) = l.strip_prefix("range: bytes=") {
                        let (a, b) = r.split_once('-').unwrap();
                        let a: usize = a.parse().unwrap();
                        let b: usize = b.parse().unwrap_or(data.len() - 1).min(data.len() - 1);
                        range = Some((a, b));
                    }
                }
                let (a, b) = range.unwrap_or((0, data.len() - 1));
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    b - a + 1
                );
                let _ = conn.write_all(head.as_bytes());
                if conn.write_all(&data[a..=b]).is_ok() {
                    sent.fetch_add((b - a + 1) as u64, Ordering::SeqCst);
                }
            });
        }
    });
    let name = path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .replace(' ', "%20");
    format!("http://127.0.0.1:{port}/dir/{name}")
}

fn full_playback(file: &str) {
    let engine = MediaEngine::load().unwrap();
    let p = engine.create_player().unwrap();
    let frames = Arc::new(AtomicU64::new(0));
    let f2 = frames.clone();
    p.set_video_callback(move |w, h, px| {
        assert_eq!(px.len(), (w * h * 4) as usize);
        f2.fetch_add(1, Ordering::SeqCst);
    });
    p.open_with_options(
        file,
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
    let p = MediaEngine::load_headless()
        .unwrap()
        .create_player()
        .unwrap();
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

/// A long Matroska (`long.mkv`, 20 min) over HTTP: opening and seeking read
/// a few megabytes, not the whole file.
#[test]
fn long_file_over_http_reads_little() {
    let Some(file) = media("long.mkv") else {
        eprintln!("ONDRANE_TEST_MEDIA has no long.mkv: skipped");
        return;
    };
    let sent = Arc::new(AtomicU64::new(0));
    let url = serve_counted(PathBuf::from(file), sent.clone());
    let p = MediaEngine::load_headless()
        .unwrap()
        .create_player()
        .unwrap();
    let frames = Arc::new(AtomicU64::new(0));
    let f2 = frames.clone();
    p.set_video_callback(move |_, _, _| {
        f2.fetch_add(1, Ordering::SeqCst);
    });
    let t = Instant::now();
    p.open(&url).unwrap();
    p.play();
    assert!(
        wait(|| frames.load(Ordering::SeqCst) > 0, 10_000),
        "no frame, state {:?}",
        p.state()
    );
    eprintln!(
        "first frame after {:?}, {} MB read",
        t.elapsed(),
        sent.load(Ordering::SeqCst) >> 20
    );
    assert!(p.length_ms() > 60_000, "length {}", p.length_ms());
    let start_bytes = sent.load(Ordering::SeqCst);
    assert!(
        start_bytes < 64 << 20,
        "{} MB read to start",
        start_bytes >> 20
    );

    let target = p.length_ms() / 2;
    let before = frames.load(Ordering::SeqCst);
    let t = Instant::now();
    p.seek_ms(target);
    assert!(
        wait(
            || frames.load(Ordering::SeqCst) > before + 5 && p.time_ms() > target,
            10_000
        ),
        "no frames after seek: time {}",
        p.time_ms()
    );
    eprintln!(
        "seek to {target} ms shown after {:?}, {} MB read in total",
        t.elapsed(),
        sent.load(Ordering::SeqCst) >> 20
    );
    let t0 = p.time_ms();
    std::thread::sleep(Duration::from_millis(1000));
    let t1 = p.time_ms();
    assert!(
        (800..=1300).contains(&(t1 - t0)),
        "clock advanced {} ms",
        t1 - t0
    );
    assert!(
        sent.load(Ordering::SeqCst) < 160 << 20,
        "{} MB read",
        sent.load(Ordering::SeqCst) >> 20
    );
    p.stop();
}
