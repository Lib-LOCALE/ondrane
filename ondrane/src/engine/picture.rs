//! Picture settings applied to decoded RGBA frames: crop, forced aspect ratio
//! and colour adjustments (brightness, contrast, saturation, gamma, hue).

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Adjust {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub hue: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Crop {
    Ratio(f64),
    /// Width, height, left, top in source pixels.
    Pixels(u32, u32, u32, u32),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picture {
    pub crop: Option<Crop>,
    /// Display aspect ratio (width / height).
    pub aspect: Option<f64>,
    pub adjust: Option<Adjust>,
}

/// "16:9", "2.35:1", "1.85" → ratio.
pub fn parse_ratio(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("default") {
        return None;
    }
    let r = match s.split_once(':').or_else(|| s.split_once('/')) {
        Some((a, b)) => a.trim().parse::<f64>().ok()? / b.trim().parse::<f64>().ok()?,
        None => s.parse::<f64>().ok()?,
    };
    (r.is_finite() && r > 0.05 && r < 20.0).then_some(r)
}

/// A crop ratio ("16:9") or VLC pixel geometry ("WxH+X+Y" / "W+X+Y+Z" borders
/// as left+top+right+bottom are given by the UI as "l+t+r+b").
pub fn parse_crop(s: &str) -> Option<Crop> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((wh, rest)) = s.split_once('+').filter(|(wh, _)| wh.contains('x')) {
        let (w, h) = wh.split_once('x')?;
        let (x, y) = rest.split_once('+')?;
        return Some(Crop::Pixels(
            w.trim().parse().ok()?,
            h.trim().parse().ok()?,
            x.trim().parse().ok()?,
            y.trim().parse().ok()?,
        ));
    }
    let parts: Vec<&str> = s.split('+').collect();
    if parts.len() == 4 {
        // borders: left + top + right + bottom (resolved against the frame size later)
        let v: Option<Vec<u32>> = parts.iter().map(|p| p.trim().parse().ok()).collect();
        let v = v?;
        return Some(Crop::Pixels(u32::MAX - v[2], u32::MAX - v[3], v[0], v[1]));
    }
    parse_ratio(s).map(Crop::Ratio)
}

impl Picture {
    pub fn is_identity(&self) -> bool {
        self.crop.is_none() && self.aspect.is_none() && self.adjust.is_none()
    }

    /// Apply the settings to a tightly packed RGBA frame.
    pub fn apply(&self, w: u32, h: u32, mut px: Vec<u8>) -> (u32, u32, Vec<u8>) {
        let (mut w, mut h) = (w, h);
        if let Some(c) = self.crop {
            if let Some((cw, ch, cx, cy)) = crop_rect(c, w, h) {
                px = crop(&px, w, cx, cy, cw, ch);
                w = cw;
                h = ch;
            }
        }
        if let Some(a) = self.adjust {
            adjust(&mut px, a);
        }
        if let Some(r) = self.aspect {
            let nw = ((h as f64 * r).round() as u32).clamp(2, 16384);
            if nw != w {
                px = stretch_width(&px, w, h, nw);
                w = nw;
            }
        }
        (w, h, px)
    }
}

fn crop_rect(c: Crop, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let r = match c {
        Crop::Ratio(r) => {
            let src = w as f64 / h as f64;
            if r > src {
                let ch = ((w as f64 / r).round() as u32).clamp(2, h);
                (w, ch, 0, (h - ch) / 2)
            } else {
                let cw = ((h as f64 * r).round() as u32).clamp(2, w);
                (cw, h, (w - cw) / 2, 0)
            }
        }
        Crop::Pixels(cw, ch, x, y) if cw > u32::MAX / 2 => {
            // borders form: right = MAX - cw, bottom = MAX - ch
            let (right, bottom) = (u32::MAX - cw, u32::MAX - ch);
            let cw = w.checked_sub(x)?.checked_sub(right)?;
            let ch = h.checked_sub(y)?.checked_sub(bottom)?;
            (cw, ch, x, y)
        }
        Crop::Pixels(cw, ch, x, y) => (
            cw.min(w.saturating_sub(x)),
            ch.min(h.saturating_sub(y)),
            x,
            y,
        ),
    };
    (r.0 >= 2 && r.1 >= 2 && (r.0, r.1) != (w, h)).then_some(r)
}

fn crop(px: &[u8], w: u32, x: u32, y: u32, cw: u32, ch: u32) -> Vec<u8> {
    let (w, x, y, cw) = (w as usize, x as usize, y as usize, cw as usize);
    let mut out = Vec::with_capacity(cw * ch as usize * 4);
    for row in y..y + ch as usize {
        let start = (row * w + x) * 4;
        out.extend_from_slice(&px[start..start + cw * 4]);
    }
    out
}

fn stretch_width(px: &[u8], w: u32, h: u32, nw: u32) -> Vec<u8> {
    let (w, h, nw) = (w as usize, h as usize, nw as usize);
    let map: Vec<usize> = (0..nw).map(|x| (x * w / nw).min(w - 1) * 4).collect();
    let mut out = vec![0u8; nw * h * 4];
    for (src, dst) in px.chunks_exact(w * 4).zip(out.chunks_exact_mut(nw * 4)) {
        for (d, &s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&map) {
            d.copy_from_slice(&src[s..s + 4]);
        }
    }
    out
}

/// VLC "adjust" semantics: contrast around mid-grey, brightness offset,
/// gamma curve, then hue rotation and saturation in YUV space.
fn adjust(px: &mut [u8], a: Adjust) {
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let x = i as f32 / 255.0;
        let x = (x - 0.5) * a.contrast + 0.5 + (a.brightness - 1.0);
        let x = x.clamp(0.0, 1.0).powf(1.0 / a.gamma);
        *v = (x * 255.0).round() as u8;
    }
    let color = (a.saturation - 1.0).abs() > 1e-3 || a.hue.abs() > 0.05;
    let (s, c) = (a.hue.to_radians().sin(), a.hue.to_radians().cos());
    let sat = a.saturation;
    for p in px.as_chunks_mut::<4>().0 {
        let (mut r, mut g, mut b) = (
            lut[p[0] as usize] as f32,
            lut[p[1] as usize] as f32,
            lut[p[2] as usize] as f32,
        );
        if color {
            let y = 0.299 * r + 0.587 * g + 0.114 * b;
            let u = (b - y) * 0.565;
            let v = (r - y) * 0.713;
            let (u2, v2) = ((u * c - v * s) * sat, (u * s + v * c) * sat);
            r = y + 1.403 * v2;
            g = y - 0.344 * u2 - 0.714 * v2;
            b = y + 1.770 * u2;
        }
        p[0] = r.clamp(0.0, 255.0) as u8;
        p[1] = g.clamp(0.0, 255.0) as u8;
        p[2] = b.clamp(0.0, 255.0) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratios() {
        assert_eq!(parse_ratio("16:9"), Some(16.0 / 9.0));
        assert_eq!(parse_ratio("2.35"), Some(2.35));
        assert_eq!(parse_ratio(""), None);
        assert_eq!(parse_ratio("default"), None);
    }

    #[test]
    fn crop_ratio_and_borders() {
        let p = Picture {
            crop: parse_crop("1:1"),
            ..Default::default()
        };
        let (w, h, px) = p.apply(4, 2, vec![1; 4 * 2 * 4]);
        assert_eq!((w, h, px.len()), (2, 2, 16));
        let p = Picture {
            crop: parse_crop("1+0+1+0"),
            ..Default::default()
        };
        let (w, h, _) = p.apply(4, 2, vec![1; 32]);
        assert_eq!((w, h), (2, 2));
        let p = Picture {
            crop: parse_crop("2x2+1+0"),
            ..Default::default()
        };
        let px: Vec<u8> = (0..32).collect();
        let (w, h, out) = p.apply(4, 2, px);
        assert_eq!((w, h), (2, 2));
        assert_eq!(&out[..4], &[4, 5, 6, 7]);
    }

    #[test]
    fn aspect_stretch() {
        let p = Picture {
            aspect: Some(2.0),
            ..Default::default()
        };
        let (w, h, px) = p.apply(2, 2, vec![9; 16]);
        assert_eq!((w, h, px.len()), (4, 2, 32));
    }

    #[test]
    fn neutral_adjust_keeps_pixels() {
        let a = Adjust {
            brightness: 1.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            hue: 0.0,
        };
        let mut px = vec![10, 128, 250, 255];
        adjust(&mut px, a);
        assert_eq!(px, vec![10, 128, 250, 255]);
    }
}
