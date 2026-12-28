use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, RgbaImage};
use reqwest::blocking::Client;
use std::time::Duration;

use crate::model::DecodedArtwork;

pub fn fetch_artwork(art_url: &str) -> Option<DecodedArtwork> {
    if art_url.trim().is_empty() {
        return None;
    }

    let bytes = if let Some(path) = art_url.strip_prefix("file://") {
        let decoded = percent_decode(path);
        std::fs::read(decoded).ok()?
    } else if art_url.starts_with("http://") || art_url.starts_with("https://") {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("Constella/0.1")
            .build()
            .ok()?;
        let resp = client.get(art_url).send().ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.bytes().ok()?.to_vec()
    } else {
        return None;
    };

    let img = image::load_from_memory(&bytes).ok()?;
    Some(process_image(art_url, &img))
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn process_image(art_url: &str, img: &DynamicImage) -> DecodedArtwork {
    let (w, h) = img.dimensions();
    let max_crisp = 512u32;
    let crisp = if w > max_crisp || h > max_crisp {
        img.resize_to_fill(max_crisp, max_crisp, FilterType::Lanczos3)
    } else {
        img.clone()
    };
    let crisp_rgba = crisp.to_rgba8();
    let (cw, ch) = crisp_rgba.dimensions();

    // Downsample + multi-pass box blur approximates a lush GPU Gaussian blur cheaply.
    let small = img.resize(192, 192, FilterType::Triangle).to_rgba8();
    let (bw, bh) = small.dimensions();
    let blurred = separable_blur(&small, 7, 3);

    let (mood_rgb, accent_rgb) = extract_mood_palette(&crisp_rgba);

    DecodedArtwork {
        art_url: art_url.to_string(),
        crisp_rgba: crisp_rgba.into_raw(),
        crisp_w: cw,
        crisp_h: ch,
        blur_rgba: blurred.into_raw(),
        blur_w: bw,
        blur_h: bh,
        mood_rgb,
        accent_rgb,
    }
}

/// Generates a rich moody crimson synthetic backdrop for Demo Mode (no album cover needed).
pub fn demo_artwork() -> DecodedArtwork {
    let w = 256u32;
    let h = 256u32;
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let d1 = ((fx - 0.55).powi(2) + (fy - 0.36).powi(2)).sqrt();
            let d2 = ((fx - 0.25).powi(2) + (fy - 0.72).powi(2)).sqrt();
            let glow1 = (1.0 - (d1 * 1.45).min(1.0)).powf(1.8);
            let glow2 = (1.0 - (d2 * 1.6).min(1.0)).powf(2.0);
            let r = (24.0 + glow1 * 195.0 + glow2 * 110.0).clamp(0.0, 255.0) as u8;
            let g = (4.0 + glow1 * 22.0 + glow2 * 10.0).clamp(0.0, 255.0) as u8;
            let b = (10.0 + glow1 * 34.0 + glow2 * 22.0).clamp(0.0, 255.0) as u8;
            img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
        }
    }
    let dyn_img = DynamicImage::ImageRgba8(img);
    let mut art = process_image("demo://midnight", &dyn_img);
    art.mood_rgb = [0.68, 0.04, 0.07];
    art.accent_rgb = [0.95, 0.18, 0.22];
    art
}

fn separable_blur(src: &RgbaImage, radius: usize, passes: usize) -> RgbaImage {
    let w = src.width() as usize;
    let h = src.height() as usize;
    if w == 0 || h == 0 {
        return src.clone();
    }
    let mut cur = src.as_raw().clone();
    let mut tmp = vec![0u8; cur.len()];

    for _ in 0..passes {
        // Horizontal pass
        for y in 0..h {
            for x in 0..w {
                let mut acc = [0u32; 4];
                let mut cnt = 0u32;
                let x0 = x.saturating_sub(radius);
                let x1 = (x + radius).min(w - 1);
                for xx in x0..=x1 {
                    let i = (y * w + xx) * 4;
                    acc[0] += cur[i] as u32;
                    acc[1] += cur[i + 1] as u32;
                    acc[2] += cur[i + 2] as u32;
                    acc[3] += cur[i + 3] as u32;
                    cnt += 1;
                }
                let o = (y * w + x) * 4;
                tmp[o] = (acc[0] / cnt) as u8;
                tmp[o + 1] = (acc[1] / cnt) as u8;
                tmp[o + 2] = (acc[2] / cnt) as u8;
                tmp[o + 3] = (acc[3] / cnt) as u8;
            }
        }
        // Vertical pass
        for y in 0..h {
            for x in 0..w {
                let mut acc = [0u32; 4];
                let mut cnt = 0u32;
                let y0 = y.saturating_sub(radius);
                let y1 = (y + radius).min(h - 1);
                for yy in y0..=y1 {
                    let i = (yy * w + x) * 4;
                    acc[0] += tmp[i] as u32;
                    acc[1] += tmp[i + 1] as u32;
                    acc[2] += tmp[i + 2] as u32;
                    acc[3] += tmp[i + 3] as u32;
                    cnt += 1;
                }
                let o = (y * w + x) * 4;
                cur[o] = (acc[0] / cnt) as u8;
                cur[o + 1] = (acc[1] / cnt) as u8;
                cur[o + 2] = (acc[2] / cnt) as u8;
                cur[o + 3] = (acc[3] / cnt) as u8;
            }
        }
    }
    RgbaImage::from_raw(w as u32, h as u32, cur).unwrap_or_else(|| src.clone())
}

fn extract_mood_palette(img: &RgbaImage) -> ([f32; 3], [f32; 3]) {
    let mut sum_w = 0.0f32;
    let mut mr = 0.0f32;
    let mut mg = 0.0f32;
    let mut mb = 0.0f32;
    let mut best_sat = -1.0f32;
    let mut accent = [0.75f32, 0.14, 0.18];

    let step = (img.width() / 48).max(1) as usize;
    for y in (0..img.height() as usize).step_by(step) {
        for x in (0..img.width() as usize).step_by(step) {
            let p = img.get_pixel(x as u32, y as u32).0;
            let r = p[0] as f32 / 255.0;
            let g = p[1] as f32 / 255.0;
            let b = p[2] as f32 / 255.0;
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let sat = if max_c > 0.001 {
                (max_c - min_c) / max_c
            } else {
                0.0
            };

            let weight = 0.15 + sat * 1.6 * (0.25 + lum * (1.0 - lum) * 3.0);
            mr += r * weight;
            mg += g * weight;
            mb += b * weight;
            sum_w += weight;

            let score = sat * (0.35 + max_c) * (1.0 - (lum - 0.5).abs() * 0.6);
            if score > best_sat && max_c > 0.22 {
                best_sat = score;
                accent = [r, g, b];
            }
        }
    }

    if sum_w > 0.001 {
        let avg = [mr / sum_w, mg / sum_w, mb / sum_w];
        // Avoid murky black/gray washes; lift dark saturation gently like Apple Music/Verci.
        let boost = (0.42 / avg[0].max(avg[1]).max(avg[2]).max(0.18)).clamp(0.75, 1.85);
        let mood = [
            (avg[0] * boost).clamp(0.06, 0.85),
            (avg[1] * boost).clamp(0.06, 0.85),
            (avg[2] * boost).clamp(0.06, 0.85),
        ];
        (mood, accent)
    } else {
        ([0.18, 0.18, 0.22], [0.85, 0.85, 0.90])
    }
}
