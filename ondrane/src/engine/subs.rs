//! Text subtitles: SubRip, WebVTT and ASS/SSA (external files and Matroska
//! tracks). Styling is dropped; the UI draws the plain lines over the video.

use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: i64,
    pub end: i64,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct SubTrack {
    pub name: String,
    pub lang: String,
    pub forced: bool,
    /// Sorted by start time.
    pub cues: Vec<Cue>,
}

impl SubTrack {
    /// The lines shown at `t_ms` (several cues may overlap).
    pub fn text_at(&self, t_ms: i64) -> String {
        let end = self.cues.partition_point(|c| c.start <= t_ms);
        let mut lines: Vec<&str> = Vec::new();
        // cues are short: looking back a bounded window is enough
        for c in self.cues[..end].iter().rev().take(16) {
            if c.end > t_ms {
                lines.push(&c.text);
            }
        }
        lines.reverse();
        lines.join("\n")
    }
}

/// Load an external subtitle file.
pub fn load_file(path: &Path) -> Option<SubTrack> {
    let bytes = std::fs::read(path).ok()?;
    let text = decode(&bytes);
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let mut cues = match ext.as_str() {
        "ass" | "ssa" => parse_ass(&text),
        _ => parse_srt_vtt(&text),
    };
    if cues.is_empty() {
        return None;
    }
    cues.sort_by_key(|c| c.start);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Subtitles".into());
    Some(SubTrack {
        name,
        cues,
        ..Default::default()
    })
}

/// UTF-8 (with or without BOM), UTF-16 with BOM, otherwise Windows-1252.
fn decode(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if bytes.len() >= 2 && (bytes[..2] == [0xFF, 0xFE] || bytes[..2] == [0xFE, 0xFF]) {
        let le = bytes[0] == 0xFF;
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| cp1252(b)).collect(),
    }
}

fn cp1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

/// "00:01:02,500" / "01:02.500" / "0:01:02.50" → milliseconds.
fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim().replace(',', ".");
    let mut parts: Vec<&str> = s.split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let secs: f64 = parts.pop()?.trim().parse().ok()?;
    let mins: i64 = parts.pop().map_or(Some(0), |m| m.trim().parse().ok())?;
    let hours: i64 = parts.pop().map_or(Some(0), |h| h.trim().parse().ok())?;
    Some(hours * 3_600_000 + mins * 60_000 + (secs * 1000.0).round() as i64)
}

fn parse_srt_vtt(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let Some((a, b)) = line.split_once("-->") else {
            continue;
        };
        // WebVTT settings follow the end time
        let b = b.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_time(a), parse_time(b)) else {
            continue;
        };
        let mut body = Vec::new();
        while let Some(l) = lines.peek() {
            if l.trim().is_empty() {
                break;
            }
            body.push(lines.next().unwrap_or_default());
        }
        let text = clean_text(&body.join("\n"));
        if !text.is_empty() {
            cues.push(Cue { start, end, text });
        }
    }
    cues
}

fn parse_ass(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(f) = line.strip_prefix("Format:") {
            fields = f
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect();
            continue;
        }
        let Some(rest) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let n = fields.len().max(10);
        let cols: Vec<&str> = rest.splitn(n, ',').collect();
        let idx = |name: &str, def: usize| fields.iter().position(|f| f == name).unwrap_or(def);
        let (Some(start), Some(end)) = (
            cols.get(idx("start", 1)).and_then(|s| parse_time(s)),
            cols.get(idx("end", 2)).and_then(|s| parse_time(s)),
        ) else {
            continue;
        };
        let text = cols
            .get(idx("text", n - 1))
            .map(|t| strip_ass(t))
            .unwrap_or_default();
        if !text.is_empty() {
            cues.push(Cue { start, end, text });
        }
    }
    cues
}

/// Text of a Matroska ASS block ("ReadOrder,Layer,Style,Name,MarginL,
/// MarginR,MarginV,Effect,Text"): everything after the `skip`-th comma.
pub fn ass_event_text(block: &str, skip: usize) -> String {
    let text = block.splitn(skip + 1, ',').nth(skip).unwrap_or("");
    strip_ass(text)
}

fn strip_ass(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut depth = 0;
    for c in t.chars() {
        match c {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    clean_text(
        &out.replace("\\N", "\n")
            .replace("\\n", "\n")
            .replace("\\h", " "),
    )
}

/// Drop HTML-like tags (`<i>`, `<font …>`) and surrounding blanks.
pub fn clean_text(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut in_tag = false;
    for c in t.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt() {
        let cues = parse_srt_vtt(
            "1\n00:00:01,000 --> 00:00:02,500\n<i>Bonjour</i>\nà tous\n\n2\n00:00:03,000 --> 00:00:04,000\nSalut\n",
        );
        assert_eq!(cues.len(), 2);
        assert_eq!(
            cues[0],
            Cue {
                start: 1000,
                end: 2500,
                text: "Bonjour\nà tous".into()
            }
        );
        let t = SubTrack {
            cues,
            ..Default::default()
        };
        assert_eq!(t.text_at(1200), "Bonjour\nà tous");
        assert_eq!(t.text_at(2700), "");
        assert_eq!(t.text_at(3500), "Salut");
    }

    #[test]
    fn vtt() {
        let cues = parse_srt_vtt("WEBVTT\n\n00:01.000 --> 00:02.000 align:center\nHello\n");
        assert_eq!(
            cues,
            vec![Cue {
                start: 1000,
                end: 2000,
                text: "Hello".into()
            }]
        );
    }

    #[test]
    fn ass() {
        let cues = parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\i1}Hi,{\\i0} there\\Nline 2\n",
        );
        assert_eq!(
            cues,
            vec![Cue {
                start: 1000,
                end: 2000,
                text: "Hi, there\nline 2".into()
            }]
        );
        assert_eq!(ass_event_text("1,0,Default,,0,0,0,,Yo, man", 8), "Yo, man");
    }

    #[test]
    fn legacy_encoding() {
        assert_eq!(decode(&[0x63, 0x61, 0x66, 0xE9]), "café");
        assert_eq!(decode(&[0xEF, 0xBB, 0xBF, b'a']), "a");
    }
}
