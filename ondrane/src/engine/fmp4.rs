//! Fragmented MP4 segments (HLS `#EXT-X-MAP`), turned into the packets the
//! stream decoders already read: Annex B pictures and ADTS audio frames.

use filmcraft_isobmff::{CodecConfig, Track};
use filmcraft_mpegts::Codec;

use super::live::{Raw, Tracks};

const START: [u8; 4] = [0, 0, 0, 1];

/// Whether a segment holds MP4 boxes rather than a transport stream.
pub fn is_mp4(bytes: &[u8]) -> bool {
    bytes.get(4..8).is_some_and(|k| {
        [
            b"styp", b"sidx", b"moof", b"ftyp", b"emsg", b"prft", b"free",
        ]
        .iter()
        .any(|b| k == *b)
    })
}

/// The packets of `segment`, described by its initialization section `init`.
pub fn split(init: &[u8], segment: &[u8]) -> Result<Tracks, String> {
    let bytes = [init, segment].concat();
    let file = filmcraft_isobmff::open(bytes.as_slice()).map_err(|e| e.to_string())?;
    let mut out = Tracks::default();
    for t in &file.tracks {
        if t.samples.is_empty() {
            continue;
        }
        match t.codec() {
            Some(CodecConfig::Avc(_)) if out.video.is_none() => {
                out.video = Some(Codec::H264);
                pictures(&bytes, t, &mut out.raw);
            }
            Some(CodecConfig::Hevc(_)) if out.video.is_none() => {
                out.video = Some(Codec::Hevc);
                pictures(&bytes, t, &mut out.raw);
            }
            Some(CodecConfig::Aac(_)) if out.audio.is_none() => {
                out.audio = Some(Codec::AacAdts);
                sounds(&bytes, t, &mut out.raw);
            }
            _ => {}
        }
    }
    if out.video.is_none() && out.audio.is_none() {
        return Err("no H.264, HEVC or AAC track in the segment".into());
    }
    Ok(out)
}

/// The bytes of sample `i` and its presentation time on the 90 kHz clock.
fn sample<'a>(bytes: &'a [u8], t: &Track, i: usize) -> Option<(&'a [u8], i64)> {
    let s = &t.samples[i];
    let from = usize::try_from(s.offset).ok()?;
    let data = bytes.get(from..from.checked_add(s.size as usize)?)?;
    let pts = t.presentation_pts(i)? as i128 * 90_000 / t.timescale.max(1) as i128;
    Some((data, i64::try_from(pts).ok()?))
}

fn pictures(bytes: &[u8], t: &Track, out: &mut Vec<Raw>) {
    for (i, s) in t.samples.iter().enumerate() {
        let entry = t
            .entries
            .get(s.description_index.saturating_sub(1) as usize)
            .or(t.entries.first());
        let (length_size, hevc, sets): (_, _, Vec<&Vec<u8>>) = match entry.map(|e| &e.codec) {
            Some(CodecConfig::Avc(c)) => {
                (c.length_size, false, c.sps.iter().chain(&c.pps).collect())
            }
            Some(CodecConfig::Hevc(c)) => (
                c.length_size,
                true,
                c.arrays.iter().flat_map(|a| &a.nalus).collect(),
            ),
            _ => continue,
        };
        let Some((data, pts)) = sample(bytes, t, i) else {
            continue;
        };
        let nals = nal_units(data, length_size as usize);
        let random_access = nals.iter().any(|n| {
            if hevc {
                (16..=23).contains(&((n[0] >> 1) & 63))
            } else {
                n[0] & 31 == 5
            }
        });
        // some packagers flag every picture as a sync sample: beyond the first
        // one of a segment, only the picture itself is trusted
        let key = random_access || (i == 0 && s.is_sync);
        let mut unit = Vec::with_capacity(data.len() + 256);
        let sets = sets.into_iter().map(Vec::as_slice).filter(|_| key);
        for n in sets.chain(nals) {
            unit.extend(START);
            unit.extend(n);
        }
        out.push(Raw {
            video: true,
            pts: Some(pts),
            key,
            data: unit,
            samples: None,
        });
    }
}

/// Split length-prefixed NAL units (empty ones are dropped).
fn nal_units(mut data: &[u8], length_size: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while data.len() > length_size {
        let (len, rest) = data.split_at(length_size);
        let len = len.iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        let Some(nal) = rest.get(..len) else { break };
        if !nal.is_empty() {
            out.push(nal);
        }
        data = &rest[len..];
    }
    out
}

fn sounds(bytes: &[u8], t: &Track, out: &mut Vec<Raw>) {
    let Some(CodecConfig::Aac(c)) = t.codec() else {
        return;
    };
    let Some((freq, channels)) = adts_params(&c.asc) else {
        return;
    };
    for i in 0..t.samples.len() {
        let Some((data, pts)) = sample(bytes, t, i) else {
            continue;
        };
        let len = data.len() + 7;
        if data.is_empty() || len >= 1 << 13 {
            continue;
        }
        let mut frame = Vec::with_capacity(len);
        // AAC-LC without CRC
        frame.extend([
            0xFF,
            0xF1,
            (1 << 6) | (freq << 2) | (channels >> 2),
            ((channels & 3) << 6) | (len >> 11) as u8,
            (len >> 3) as u8,
            ((len & 7) << 5) as u8 | 0x1F,
            0xFC,
        ]);
        frame.extend(data);
        out.push(Raw {
            video: false,
            pts: Some(pts),
            key: true,
            data: frame,
            samples: None,
        });
    }
}

/// Core frequency index and channel configuration of an AudioSpecificConfig.
fn adts_params(asc: &[u8]) -> Option<(u8, u8)> {
    let v = u16::from_be_bytes([*asc.first()?, *asc.get(1)?]);
    let (freq, channels) = ((v >> 7) as u8 & 15, (v >> 3) as u8 & 15);
    // explicit rates and program configs do not fit an ADTS header
    (freq < 13 && (1..=7).contains(&channels)).then_some((freq, channels))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INIT: &[u8] = include_bytes!("../../tests/fixtures/hls-fmp4/v/init.mp4");
    const SEG1: &[u8] = include_bytes!("../../tests/fixtures/hls-fmp4/v/seg1.m4s");
    const AUDIO: &[u8] = include_bytes!("../../tests/fixtures/hls-fmp4/a/audio.mp4");

    #[test]
    fn pictures_become_annex_b() {
        assert!(is_mp4(SEG1) && !is_mp4(&[0x47; 188]));
        let t = split(INIT, SEG1).unwrap();
        assert_eq!((t.video, t.audio), (Some(Codec::H264), None));
        assert_eq!(t.raw.len(), 25);
        assert!(t.raw[0].key && t.raw[1..].iter().all(|r| !r.key));
        // the key picture carries its parameter sets
        assert_eq!(t.raw[0].data[..4], START);
        assert_eq!(t.raw[0].data[4] & 31, 7);
        let mut pts: Vec<i64> = t.raw.iter().filter_map(|r| r.pts).collect();
        pts.sort_unstable();
        assert!(pts.windows(2).all(|w| w[1] - w[0] == 3600), "{pts:?}");
        // the second segment starts at 1 s, and the file delays its pictures by
        // 80 ms for the B-frames (ffprobe reads the same times)
        assert_eq!(pts[0], 90_000 + 7_200);
    }

    #[test]
    fn sounds_become_adts() {
        let t = split(&AUDIO[..765], &AUDIO[765..9030]).unwrap();
        assert_eq!((t.video, t.audio), (None, Some(Codec::AacAdts)));
        for r in &t.raw {
            assert_eq!(
                filmcraft_mpegts::frame_bytes(&Codec::AacAdts, &r.data),
                Some(r.data.len())
            );
        }
        let info = filmcraft_mpegts::frame_info(&Codec::AacAdts, &t.raw[0].data).unwrap();
        assert_eq!(info.sample_rate, 44_100);
    }

    #[test]
    fn damaged_segments_are_errors() {
        assert!(split(INIT, &[]).is_err());
        assert!(split(&[], SEG1).is_err());
        assert!(nal_units(&[0, 0, 0, 9, 1], 4).is_empty());
        assert!(adts_params(&[0x12]).is_none());
        for cut in [9, 100, 700, 5000] {
            let _ = split(INIT, &SEG1[..cut]);
        }
    }
}
