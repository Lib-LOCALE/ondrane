//! HLS playlists through the engine, from a local server: an on-demand
//! playlist and a live one whose window slides every second.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ondrane::{MediaEngine, PlaybackState};

fn fixture(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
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

/// `/vod/…`: the fixture files, with ranges. `/live/index.m3u8`: three one-second
/// segments, the window moving on every second, timestamps restarting every
/// three segments.
fn serve() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let t0 = Instant::now();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            std::thread::spawn(move || {
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    return;
                }
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((_, r)) = line.to_ascii_lowercase().split_once("range: bytes=") {
                        let (a, b) = r.trim().split_once('-').unwrap();
                        range = Some(a.parse().unwrap()..=b.parse::<usize>().unwrap());
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let body = if let Some(f) = path.strip_prefix("/vod/") {
                    fixture(f)
                } else if path == "/live/index.m3u8" {
                    let now = t0.elapsed().as_secs();
                    let mut s =
                        format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{now}\n");
                    for seq in now..now + 3 {
                        if seq % 3 == 0 && seq > 0 {
                            s.push_str("#EXT-X-DISCONTINUITY\n");
                        }
                        s.push_str(&format!("#EXTINF:1.0,\nseg{seq}.ts\n"));
                    }
                    s.into_bytes()
                } else if let Some(n) = path
                    .strip_prefix("/live/seg")
                    .and_then(|s| s.strip_suffix(".ts"))
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    fixture(&format!("hls/seg{}.ts", n % 3))
                } else {
                    let _ = conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    return;
                };
                let (status, body) = match range {
                    Some(r) => ("206 Partial Content", body[r].to_vec()),
                    None => ("200 OK", body),
                };
                let _ = write!(
                    conn,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = conn.write_all(&body);
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn player(url: &str) -> (ondrane::MediaPlayer, Arc<AtomicU64>) {
    let engine = MediaEngine::load().unwrap();
    let p = engine.create_player().unwrap();
    let frames = Arc::new(AtomicU64::new(0));
    let f2 = frames.clone();
    p.set_video_callback(move |w, h, px| {
        assert_eq!(px.len(), (w * h * 4) as usize);
        f2.fetch_add(1, Ordering::SeqCst);
    });
    p.open_with_options(url, &[]).unwrap();
    p.play();
    assert!(
        wait(|| p.state() == PlaybackState::Playing, 5000),
        "state {:?}",
        p.state()
    );
    assert!(
        wait(|| p.video_dimensions() == (320, 180), 3000),
        "{:?}",
        p.video_dimensions()
    );
    (p, frames)
}

#[test]
fn plays_and_seeks_an_hls_playlist() {
    plays_and_seeks("hls/index.m3u8");
}

/// Fragmented MP4 pictures, and the sound in another playlist made of byte
/// ranges of one file.
#[test]
fn plays_and_seeks_fragmented_mp4() {
    plays_and_seeks("hls-fmp4/master.m3u8");
}

fn plays_and_seeks(playlist: &str) {
    let (p, frames) = player(&format!("{}/vod/{playlist}", serve()));
    assert!(
        (2900..=3100).contains(&p.length_ms()),
        "length {}",
        p.length_ms()
    );
    // "Disable" and the stream's track
    assert_eq!(p.audio_tracks().len(), 2);
    std::thread::sleep(Duration::from_millis(600));
    assert!(frames.load(Ordering::SeqCst) >= 8);

    p.pause();
    assert!(wait(|| p.state() == PlaybackState::Paused, 500));
    let before = frames.load(Ordering::SeqCst);
    p.seek_ms(2200);
    assert!(
        wait(|| frames.load(Ordering::SeqCst) > before, 3000),
        "no frame after seek"
    );
    p.play();
    assert!(
        wait(|| p.state() == PlaybackState::Ended, 4000),
        "state {:?} time {}",
        p.state(),
        p.time_ms()
    );
}

#[test]
fn follows_a_live_hls_playlist() {
    let (p, frames) = player(&format!("{}/live/index.m3u8", serve()));
    assert_eq!(p.length_ms(), 0, "a live stream has no length");
    // past several playlist reloads and timestamp restarts
    let t0 = p.time_ms();
    std::thread::sleep(Duration::from_millis(3500));
    let t1 = p.time_ms();
    assert!(
        (3000..=4200).contains(&(t1 - t0)),
        "clock advanced {} ms",
        t1 - t0
    );
    let n = frames.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1000));
    assert!(
        frames.load(Ordering::SeqCst) >= n + 15,
        "pictures stopped at {n}"
    );
    assert_eq!(p.state(), PlaybackState::Playing);
}
