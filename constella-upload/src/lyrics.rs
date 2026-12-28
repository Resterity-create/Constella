use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use directories::ProjectDirs;
use regex::Regex;
use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::model::{LyricLine, LyricTrack, LyricWord, TimingPrecision, TrackInfo};

pub fn local_lyrics_dir() -> Option<PathBuf> {
    let dirs = ProjectDirs::from("xyz", "constella", "constella")?;
    Some(dirs.config_dir().join("lyrics"))
}

pub fn custom_lyrics_path(key: &str) -> Option<PathBuf> {
    let dirs = ProjectDirs::from("xyz", "constella", "constella")?;
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    Some(dirs.config_dir().join("custom_lyrics").join(format!("{hex}.json")))
}

pub fn custom_lyrics_mtime(track: &TrackInfo) -> Option<SystemTime> {
    let p = custom_lyrics_path(&track.cache_key())?;
    std::fs::metadata(p).ok()?.modified().ok()
}

pub fn has_custom_lyrics(track: &TrackInfo) -> bool {
    custom_lyrics_path(&track.cache_key()).is_some_and(|p| p.exists())
}

pub fn save_custom_lyrics(track: &TrackInfo, lyric: &LyricTrack) -> Result<PathBuf, String> {
    let p = custom_lyrics_path(&track.cache_key())
        .ok_or_else(|| "Could not resolve custom lyrics directory".to_string())?;
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    let json = serde_json::to_string_pretty(lyric).map_err(|e| format!("serialize failed: {e}"))?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("write failed: {e}"))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("rename failed: {e}"))?;
    Ok(p)
}

pub fn delete_custom_lyrics(track: &TrackInfo) -> Result<(), String> {
    let Some(p) = custom_lyrics_path(&track.cache_key()) else {
        return Ok(());
    };
    if p.exists() {
        std::fs::remove_file(p).map_err(|e| format!("remove failed: {e}"))?;
    }
    Ok(())
}

fn spotify_short_id(track: &TrackInfo) -> Option<String> {
    let id = if let Some((_, tail)) = track.track_id.rsplit_once(':') {
        tail
    } else if let Some((_, tail)) = track.track_id.rsplit_once('/') {
        tail
    } else {
        track.track_id.as_str()
    };
    let clean = id.trim();
    (!clean.is_empty()).then(|| clean.to_lowercase())
}

fn load_local_lyrics(track: &TrackInfo) -> Option<LyricTrack> {
    // 0a. Exact custom Tap-Sync file (~/.config/constella/custom_lyrics/<hex>.json).
    if let Some(p) = custom_lyrics_path(&track.cache_key()) {
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if let Ok(lyric) = serde_json::from_str::<LyricTrack>(&raw) {
                if !lyric.lines.is_empty() {
                    return Some(lyric);
                }
            }
        }
    }

    // 0b. Drop-in local .ttml / .lrc files (~/.config/constella/lyrics/).
    let dir = local_lyrics_dir()?;
    let entries = std::fs::read_dir(dir).ok()?;
    let t_norm = norm(&track.title);
    let a_norm = norm(&primary_artist_name(&track.artist));
    let at_norm = if a_norm.is_empty() {
        t_norm.clone()
    } else {
        format!("{a_norm} {t_norm}")
    };
    let sp_id = spotify_short_id(track);
    let dur_opt = (track.duration_ms > 0).then_some(track.duration_ms);

    let mut matched: Option<(u8, PathBuf, String)> = None;
    for ent in entries.flatten() {
        let path = ent.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        if ext != "ttml" && ext != "lrc" {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let stem_low = stem.to_lowercase();
        let stem_norm = norm(&stem);
        let prio = if sp_id.as_deref() == Some(stem_low.as_str()) {
            3u8
        } else if !at_norm.is_empty() && stem_norm == at_norm {
            2u8
        } else if !t_norm.is_empty() && stem_norm == t_norm {
            1u8
        } else {
            continue;
        };
        if matched.as_ref().map(|m| prio > m.0).unwrap_or(true) {
            matched = Some((prio, path, ext));
        }
    }

    let (_, path, ext) = matched?;
    let raw = std::fs::read_to_string(path).ok()?;
    if ext == "ttml" {
        let mut lyric = parse_ttml(&raw)?;
        lyric.source = format!("Local ({})", if lyric.precision == TimingPrecision::Word { "Word TTML" } else { "Line TTML" });
        Some(lyric)
    } else {
        let mut lines = parse_lrc(&raw, dur_opt);
        if lines.is_empty() {
            return None;
        }
        rebalance_line_holds(&mut lines);
        Some(LyricTrack {
            source: "Local (.lrc)".into(),
            precision: TimingPrecision::LineInterpolated,
            instrumental: false,
            lines,
        })
    }
}

pub fn fetch_lyrics_cached(track: &TrackInfo) -> Option<LyricTrack> {
    // 0. Always prefer local Tap-Sync / drop-in .ttml/.lrc overrides over every online API.
    if let Some(local) = load_local_lyrics(track) {
        return Some(local);
    }

    let cache_file = cache_path(&track.cache_key());
    if let Some(ref p) = cache_file {
        if let Ok(raw) = std::fs::read_to_string(p) {
            if let Ok(cached) = serde_json::from_str::<LyricTrack>(&raw) {
                return Some(cached);
            }
        }
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(6))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) Constella/0.2")
        .build()
        .ok()?;

    let clean_title = strip_noise(&track.title);
    let primary_artist = primary_artist_name(&track.artist);
    let dur_opt = (track.duration_ms > 0).then_some(track.duration_ms);

    // 1. Primary: BetterLyrics TTML (true Apple-Music-style millisecond word sync + hi-Latn transliteration).
    let mut best = fetch_betterlyrics(&client, &clean_title, &primary_artist, dur_opt)
        .or_else(|| {
            if clean_title != track.title || primary_artist != track.artist {
                fetch_betterlyrics(&client, &track.title, &track.artist, dur_opt)
            } else {
                None
            }
        });

    // 2. Secondary TTML: Binilyrics (lrc.red) when BetterLyrics didn't give true Word TTML (e.g. HTTP 401).
    if best
        .as_ref()
        .map(|t| t.precision != TimingPrecision::Word)
        .unwrap_or(true)
    {
        if let Some(bini) = fetch_binilyrics(&client, &clean_title, &primary_artist, dur_opt) {
            match (&best, bini.precision) {
                (None, _) => best = Some(bini),
                (_, TimingPrecision::Word) => best = Some(bini),
                (Some(existing), TimingPrecision::LineInterpolated)
                    if existing.precision == TimingPrecision::Plain =>
                {
                    best = Some(bini);
                }
                (Some(existing), TimingPrecision::LineInterpolated)
                    if !is_mostly_latin(existing) && is_mostly_latin(&bini) =>
                {
                    best = Some(bini);
                }
                _ => {}
            }
        }
    }

    // 3. Fallback / Word-Sync upgrade: LRCLIB (now supports `hasWordSync` + `lyricsfile` YAML + `[offset:]` LRC).
    if best
        .as_ref()
        .map(|t| t.precision != TimingPrecision::Word)
        .unwrap_or(true)
    {
        if let Ok(Some(lrc_track)) = fetch_lrclib(
            &client,
            &track.title,
            &clean_title,
            &track.artist,
            &primary_artist,
            &track.album,
            dur_opt,
        ) {
            match (&best, lrc_track.precision) {
                (None, _) => best = Some(lrc_track),
                (_, TimingPrecision::Word) => best = Some(lrc_track),
                (Some(existing), TimingPrecision::LineInterpolated)
                    if existing.precision == TimingPrecision::Plain =>
                {
                    best = Some(lrc_track);
                }
                (Some(existing), TimingPrecision::LineInterpolated)
                    if !is_mostly_latin(existing) && is_mostly_latin(&lrc_track) =>
                {
                    best = Some(lrc_track);
                }
                _ => {}
            }
        }
    }

    if let (Some(ref lyric), Some(ref p)) = (&best, &cache_file) {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string(lyric) {
            let _ = std::fs::write(p, json);
        }
    }

    best
}

fn cache_path(key: &str) -> Option<PathBuf> {
    let dirs = ProjectDirs::from("xyz", "constella", "constella")?;
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    // v5 cache adds LRCLIB `lyricsfile` word-sync, Binilyrics TTML fallback, `[offset:]` LRC parsing, and strict duration matching.
    Some(dirs.cache_dir().join("lyrics_v5").join(format!("{hex}.json")))
}

fn is_mostly_latin(track: &LyricTrack) -> bool {
    let mut latin = 0usize;
    let mut other = 0usize;
    for l in track.lines.iter().take(6) {
        for w in &l.words {
            for c in w.text.chars() {
                if c.is_ascii_alphabetic() {
                    latin += 1;
                } else if c.is_alphabetic() {
                    other += 1;
                }
            }
        }
    }
    latin >= other
}

fn text_is_mostly_latin(s: &str) -> bool {
    let mut latin = 0usize;
    let mut other = 0usize;
    for c in s.chars().take(160) {
        if c.is_ascii_alphabetic() {
            latin += 1;
        } else if c.is_alphabetic() {
            other += 1;
        }
    }
    latin >= other
}

fn strip_noise(title: &str) -> String {
    let re_parens = Regex::new(
        r"(?i)\s*[\(\[](remaster(ed)?|mono|stereo|live|deluxe|radio edit|explicit|clean|bonus track|version|edit|feat\.?[^\)\]]*|ft\.?[^\)\]]*|\d{4}[^\)\]]*|from\s+[^\)\]]*)[\)\]]"
    ).ok();
    let re_dash = Regex::new(r"(?i)\s+-\s+(remaster(ed)?|\d{4}\s+remaster|radio edit|single version|album version|live.*|mono|stereo|acoustic.*|from\s+.*|edit)$").ok();
    let mut s = title.trim().to_string();
    if let Some(re) = re_parens {
        s = re.replace_all(&s, "").to_string();
    }
    if let Some(re) = re_dash {
        s = re.replace_all(&s, "").to_string();
    }
    s.trim().to_string()
}

fn primary_artist_name(artist: &str) -> String {
    for sep in [", ", " & ", " feat. ", " ft. ", " x ", " / ", "; "] {
        if let Some((first, _)) = artist.split_once(sep) {
            let trimmed = first.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    artist.trim().to_string()
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Deserialize)]
struct BetterLyricsResp {
    ttml: Option<String>,
}

fn fetch_betterlyrics(
    client: &Client,
    title: &str,
    artist: &str,
    duration_ms: Option<u64>,
) -> Option<LyricTrack> {
    let mut req = client
        .get("https://lyrics-api.boidu.dev/getLyrics")
        .query(&[("s", title), ("a", artist)]);
    if let Some(d) = duration_ms {
        req = req.query(&[("d", ((d as f64 / 1000.0).round() as u64).to_string())]);
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: BetterLyricsResp = resp.json().ok()?;
    let ttml = body.ttml?;
    parse_ttml(&ttml)
}

#[derive(Debug, Deserialize)]
struct BinilyricsResp {
    #[serde(default)]
    results: Vec<BinilyricsItem>,
}

#[derive(Debug, Deserialize)]
struct BinilyricsItem {
    #[serde(default)]
    track_name: String,
    #[serde(default)]
    artist_name: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    lyrics_url: Option<String>,
    #[serde(rename = "lyricsUrl", default)]
    lyrics_url_camel: Option<String>,
    #[serde(default)]
    timing_type: String,
}

fn fetch_binilyrics(
    client: &Client,
    title: &str,
    artist: &str,
    duration_ms: Option<u64>,
) -> Option<LyricTrack> {
    let target_title = norm(&strip_noise(title));
    if target_title.is_empty() {
        return None;
    }
    let target_artist = norm(artist);
    let mut req = client
        .get("https://lyrics-api.binimum.org/getLyrics")
        .query(&[("title", title), ("artist", artist)]);
    if let Some(d) = duration_ms {
        req = req.query(&[("duration", ((d as f64 / 1000.0).round() as u64).to_string())]);
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: BinilyricsResp = resp.json().ok()?;
    let mut best_score = i64::MIN;
    let mut best_url: Option<String> = None;
    for item in body.results {
        let timing = item.timing_type.to_lowercase();
        if timing != "word" && timing != "line" {
            continue;
        }
        let rt = norm(&strip_noise(&item.track_name));
        if rt.is_empty() {
            continue;
        }
        let mut score = if rt == target_title {
            50
        } else if rt.contains(&target_title) || target_title.contains(&rt) {
            18
        } else {
            continue;
        };
        if let (Some(want), Some(got_s)) = (duration_ms, item.duration) {
            let diff = ((got_s * 1000.0) as i64 - want as i64).abs();
            if diff > 12_000 {
                continue;
            }
            if diff <= 1500 {
                score += 32;
            } else if diff <= 4000 {
                score += 18;
            }
        }
        let ra = norm(&primary_artist_name(&item.artist_name));
        if !target_artist.is_empty()
            && (ra == target_artist || ra.contains(&target_artist) || target_artist.contains(&ra))
        {
            score += 35;
        }
        if timing == "word" {
            score += 60;
        }
        let url = item.lyrics_url_camel.or(item.lyrics_url)?;
        if score > best_score {
            best_score = score;
            best_url = Some(url);
        }
    }
    let url = best_url?;
    let ttml = client.get(url).send().ok()?.text().ok()?;
    parse_ttml(&ttml)
}

fn parse_ttml_time_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    let secs = match parts.as_slice() {
        [sec] => sec.parse::<f64>().ok()?,
        [min, sec] => min.parse::<f64>().ok()? * 60.0 + sec.parse::<f64>().ok()?,
        [hr, min, sec] => {
            hr.parse::<f64>().ok()? * 3600.0
                + min.parse::<f64>().ok()? * 60.0
                + sec.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if secs < 0.0 {
        None
    } else {
        Some((secs * 1000.0).round() as u64)
    }
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

fn parse_ttml(ttml: &str) -> Option<LyricTrack> {
    let re_translit =
        Regex::new(r#"(?s)<text\s+for="([^"]+)"[^>]*>(.*?)</text>"#).ok()?;
    let re_p = Regex::new(r#"(?s)<p\s+([^>]*)>(.*?)</p>"#).ok()?;
    let re_begin = Regex::new(r#"begin="([^"]+)""#).ok()?;
    let re_end = Regex::new(r#"end="([^"]+)""#).ok()?;
    let re_key = Regex::new(r#"(?:itunes|lrc):key="([^"]+)""#).ok()?;
    let re_span =
        Regex::new(r#"(?s)<span\s+([^>]*begin="[^"]+"[^>]*)>(.*?)</span>"#).ok()?;
    let re_tags = Regex::new(r"<[^>]+>").ok()?;

    // Extract Latin transliterations (e.g. hi-Latn) if embedded in the TTML metadata.
    let mut translit: HashMap<String, String> = HashMap::new();
    for cap in re_translit.captures_iter(ttml) {
        let key = cap[1].to_string();
        let val = unescape_xml(&re_tags.replace_all(&cap[2], "")).trim().to_string();
        if !val.is_empty() && text_is_mostly_latin(&val) {
            translit.entry(key).or_insert(val);
        }
    }

    let mut lines: Vec<LyricLine> = Vec::new();
    let mut has_true_word_timing = false;

    for cap in re_p.captures_iter(ttml) {
        let attrs = &cap[1];
        let inner = &cap[2];
        let Some(begin_ms) = re_begin.captures(attrs).and_then(|c| parse_ttml_time_ms(&c[1])) else {
            continue;
        };
        let end_ms = re_end
            .captures(attrs)
            .and_then(|c| parse_ttml_time_ms(&c[1]))
            .unwrap_or(begin_ms + 3200);
        let key = re_key.captures(attrs).map(|c| c[1].to_string());

        // True word-by-word spans inside <p>, merging adjacent non-space-separated syllables (e.g. "5"+"0"+"5" -> "505", "forty-"+"five" -> "forty-five").
        let mut span_words: Vec<LyricWord> = Vec::new();
        let mut prev_span_end: usize = 0;
        for scap in re_span.captures_iter(inner) {
            let m_full = scap.get(0).unwrap();
            let gap_before = &inner[prev_span_end..m_full.start()];
            let has_sep_space = gap_before.chars().any(char::is_whitespace);
            prev_span_end = m_full.end();

            let sattrs = &scap[1];
            let raw_txt = unescape_xml(&re_tags.replace_all(&scap[2], ""));
            let starts_with_space = raw_txt.starts_with(char::is_whitespace);
            let txt = raw_txt.trim();
            if txt.is_empty() {
                continue;
            }
            let Some(ws) = re_begin.captures(sattrs).and_then(|c| parse_ttml_time_ms(&c[1])) else {
                continue;
            };
            let we = re_end
                .captures(sattrs)
                .and_then(|c| parse_ttml_time_ms(&c[1]))
                .unwrap_or(ws + 260);
            let toks: Vec<&str> = txt.split_whitespace().collect();
            for (ti, tok) in toks.iter().enumerate() {
                let merge_prev = ti == 0
                    && !span_words.is_empty()
                    && !has_sep_space
                    && !starts_with_space;
                if merge_prev {
                    if let Some(prev) = span_words.last_mut() {
                        prev.text.push_str(tok);
                        prev.end_ms = prev.end_ms.max(we.max(ws + 60));
                        continue;
                    }
                }
                span_words.push(LyricWord {
                    text: (*tok).to_string(),
                    start_ms: ws,
                    end_ms: we.max(ws + 70),
                });
            }
        }

        if !span_words.is_empty() {
            has_true_word_timing = true;
            lines.push(LyricLine {
                start_ms: begin_ms,
                end_ms: end_ms.max(span_words.last().map(|w| w.end_ms).unwrap_or(begin_ms + 400)),
                words: span_words,
            });
            continue;
        }

        // Line-level TTML: prefer Romanized transliteration and honor the REAL <p end="..."> timestamp!
        let plain_line = unescape_xml(&re_tags.replace_all(inner, ""))
            .trim()
            .to_string();
        let chosen_text = key
            .as_ref()
            .and_then(|k| translit.get(k).cloned())
            .unwrap_or(plain_line);
        if chosen_text.is_empty() {
            continue;
        }
        let words = interpolate_words(&chosen_text, begin_ms, end_ms, true);
        if !words.is_empty() {
            lines.push(LyricLine {
                start_ms: begin_ms,
                end_ms,
                words,
            });
        }
    }

    if lines.is_empty() {
        return None;
    }
    lines.sort_by_key(|l| l.start_ms);
    if !has_true_word_timing {
        rebalance_line_holds(&mut lines);
    }

    Some(LyricTrack {
        source: if has_true_word_timing {
            "BetterLyrics (Word TTML)".into()
        } else {
            "BetterLyrics (Line TTML)".into()
        },
        precision: if has_true_word_timing {
            TimingPrecision::Word
        } else {
            TimingPrecision::LineInterpolated
        },
        instrumental: false,
        lines,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcLibRecord {
    track_name: String,
    artist_name: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    has_word_sync: bool,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    lyricsfile: Option<String>,
}

fn fetch_lrclib(
    client: &Client,
    raw_title: &str,
    clean_title: &str,
    raw_artist: &str,
    primary_artist: &str,
    album: &str,
    duration_ms: Option<u64>,
) -> Result<Option<LyricTrack>, reqwest::Error> {
    let target_title = norm(clean_title);
    let target_artist = norm(primary_artist);

    // Search first so we can prefer Romanized/Latin + highest-precision timestamps + exact duration!
    let q = if primary_artist.is_empty() {
        clean_title.to_string()
    } else {
        format!("{clean_title} {primary_artist}")
    };
    if let Ok(resp) = client
        .get("https://lrclib.net/api/search")
        .query(&[("q", q)])
        .send()
    {
        if resp.status().is_success() {
            let items: Vec<LrcLibRecord> = resp.json().unwrap_or_default();
            if let Some(best) = pick_best_lrclib(items, &target_title, &target_artist, duration_ms) {
                if let Some(track) = record_to_track(best, duration_ms) {
                    return Ok(Some(track));
                }
            }
        }
    }

    // Fallback exact /api/get if search returned nothing usable.
    if !raw_artist.is_empty() {
        let mut req = client
            .get("https://lrclib.net/api/get")
            .query(&[("track_name", raw_title), ("artist_name", raw_artist)]);
        if !album.is_empty() {
            req = req.query(&[("album_name", album)]);
        }
        if let Some(d) = duration_ms {
            req = req.query(&[("duration", ((d as f64 / 1000.0).round() as u64).to_string())]);
        }
        if let Ok(resp) = req.send() {
            if resp.status().is_success() {
                if let Ok(rec) = resp.json::<LrcLibRecord>() {
                    return Ok(record_to_track(rec, duration_ms));
                }
            }
        }
    }

    Ok(None)
}

fn pick_best_lrclib(
    items: Vec<LrcLibRecord>,
    target_title: &str,
    target_artist: &str,
    duration_ms: Option<u64>,
) -> Option<LrcLibRecord> {
    if target_title.is_empty() {
        return None;
    }
    let mut best_score = i64::MIN;
    let mut best_rec: Option<LrcLibRecord> = None;

    for rec in items {
        let rt = norm(&strip_noise(&rec.track_name));
        if rt.is_empty() {
            continue;
        }
        let ra = norm(&primary_artist_name(&rec.artist_name));
        let mut score = 0i64;
        if rt == target_title {
            score += 50;
        } else if rt.contains(target_title) || target_title.contains(&rt) {
            score += 22;
        } else {
            continue;
        }
        if let (Some(want), Some(got_s)) = (duration_ms, rec.duration) {
            let diff = ((got_s * 1000.0) as i64 - want as i64).abs();
            // Reject completely different versions/cuts (e.g. 190s studio vs 75s unplugged) — their timestamps will never match.
            if diff > 20_000 {
                continue;
            }
            if diff <= 1500 {
                score += 32;
            } else if diff <= 3500 {
                score += 20;
            } else if diff <= 8000 {
                score += 6;
            } else if diff > 15_000 {
                score -= 120;
            }
        }
        if !target_artist.is_empty() {
            if ra == target_artist || ra.contains(target_artist) || target_artist.contains(&ra) {
                score += 40;
            } else {
                score -= 25;
            }
        }
        let has_ws = rec.has_word_sync
            && rec.lyricsfile.as_deref().is_some_and(|s| !s.trim().is_empty());
        if has_ws {
            score += 55;
        }
        if let Some(synced) = rec.synced_lyrics.as_deref() {
            if !synced.trim().is_empty() {
                score += 40;
                // Prefer Romanized/Latin scripts so Inter renders crisply with full shaping.
                if text_is_mostly_latin(synced) {
                    score += 18;
                }
                // Slight bonus for 3-decimal millisecond timestamps.
                if synced.contains('.') && synced.lines().take(3).any(|l| l.len() > 10 && l.as_bytes().get(9) == Some(&b']') || l.contains(".0") && l.find(']').is_some_and(|i| i >= 10)) {
                    score += 4;
                }
            }
        } else if rec.plain_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            score += 8;
        } else if !rec.instrumental && !has_ws {
            continue;
        }
        if score > best_score {
            best_score = score;
            best_rec = Some(rec);
        }
    }
    best_rec
}

fn unquote_yaml_scalar(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let mut out = String::with_capacity(s.len() - 2);
        let mut chars = s[1..s.len() - 1].chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => out.push(other),
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn parse_lrclib_lyricsfile(yaml: &str, synced_lrc: Option<&str>) -> Vec<LyricLine> {
    struct RawWord {
        text: String,
        ends_space: bool,
        start_ms: Option<u64>,
        end_ms: Option<u64>,
    }
    struct RawLine {
        start_ms: Option<u64>,
        end_ms: Option<u64>,
        words: Vec<RawWord>,
    }

    let mut in_lines = false;
    let mut in_words = false;
    let mut raw_lines: Vec<RawLine> = Vec::new();

    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "lines:" {
            in_lines = true;
            in_words = false;
            continue;
        }
        if !in_lines {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 && trimmed.starts_with("- text:") {
            in_words = false;
            raw_lines.push(RawLine {
                start_ms: None,
                end_ms: None,
                words: Vec::new(),
            });
            continue;
        }
        let Some(cur_line) = raw_lines.last_mut() else {
            continue;
        };
        if indent == 2 {
            if trimmed == "words:" {
                in_words = true;
            } else if let Some(val) = trimmed.strip_prefix("start_ms:") {
                cur_line.start_ms = val.trim().parse::<u64>().ok();
                in_words = false;
            } else if let Some(val) = trimmed.strip_prefix("end_ms:") {
                cur_line.end_ms = val.trim().parse::<u64>().ok();
                in_words = false;
            } else if let Some(val) = trimmed.strip_prefix("- text:") {
                // Handle alternate 2-space word list indentation just in case.
                in_words = true;
                let raw_text = unquote_yaml_scalar(val);
                let ends_space = raw_text.ends_with(char::is_whitespace);
                let clean = raw_text.trim().to_string();
                if !clean.is_empty() {
                    cur_line.words.push(RawWord {
                        text: clean,
                        ends_space,
                        start_ms: None,
                        end_ms: None,
                    });
                }
            }
        } else if in_words && indent >= 2 {
            if let Some(val) = trimmed.strip_prefix("- text:") {
                let raw_text = unquote_yaml_scalar(val);
                let ends_space = raw_text.ends_with(char::is_whitespace);
                let clean = raw_text.trim().to_string();
                cur_line.words.push(RawWord {
                    text: clean,
                    ends_space,
                    start_ms: None,
                    end_ms: None,
                });
            } else if let Some(cur_w) = cur_line.words.last_mut() {
                if let Some(val) = trimmed.strip_prefix("start_ms:") {
                    cur_w.start_ms = val.trim().parse::<u64>().ok();
                } else if let Some(val) = trimmed.strip_prefix("end_ms:") {
                    cur_w.end_ms = val.trim().parse::<u64>().ok();
                }
            }
        }
    }

    let mut out_lines: Vec<LyricLine> = Vec::new();
    for rl in raw_lines {
        let mut merged: Vec<(String, u64, Option<u64>, bool)> = Vec::new();
        for rw in rl.words {
            if rw.text.is_empty() {
                continue;
            }
            let Some(ws) = rw.start_ms else {
                continue;
            };
            if let Some(prev) = merged.last_mut() {
                if !prev.3 {
                    prev.0.push_str(&rw.text);
                    if rw.end_ms.is_some() {
                        prev.2 = rw.end_ms;
                    }
                    prev.3 = rw.ends_space;
                    continue;
                }
            }
            merged.push((rw.text, ws, rw.end_ms, rw.ends_space));
        }
        if merged.is_empty() {
            continue;
        }
        let line_start = rl.start_ms.unwrap_or(merged[0].1);
        let line_end = rl
            .end_ms
            .unwrap_or_else(|| merged.last().map(|w| w.1 + 420).unwrap_or(line_start + 1500));
        let mut words = Vec::with_capacity(merged.len());
        for i in 0..merged.len() {
            let ws = merged[i].1;
            let fallback_end = merged
                .get(i + 1)
                .map(|n| n.1)
                .unwrap_or(line_end.max(ws + 260));
            let we = merged[i].2.unwrap_or(fallback_end).max(ws + 70);
            words.push(LyricWord {
                text: merged[i].0.clone(),
                start_ms: ws,
                end_ms: we,
            });
        }
        out_lines.push(LyricLine {
            start_ms: line_start,
            end_ms: line_end.max(words.last().map(|w| w.end_ms).unwrap_or(line_start + 400)),
            words,
        });
    }

    // If lyricsfile is non-Latin (e.g. Devanagari) while syncedLyrics is Romanized Latin,
    // pair Romanized spelling onto the exact millisecond word timestamps whenever token counts match.
    if let Some(raw_lrc) = synced_lrc {
        if !out_lines.is_empty() && text_is_mostly_latin(raw_lrc) {
            let entries = parse_lrc_entries(raw_lrc);
            for ln in &mut out_lines {
                let first_is_latin = text_is_mostly_latin(
                    &ln.words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" "),
                );
                if first_is_latin {
                    continue;
                }
                let best_match = entries
                    .iter()
                    .filter(|(ts, txt)| {
                        (*ts as i64 - ln.start_ms as i64).abs() <= 900
                            && txt.split_whitespace().count() == ln.words.len()
                    })
                    .min_by_key(|(ts, _)| (*ts as i64 - ln.start_ms as i64).abs());
                if let Some((_, roman)) = best_match {
                    for (w, tok) in ln.words.iter_mut().zip(roman.split_whitespace()) {
                        w.text = tok.to_string();
                    }
                }
            }
        }
    }

    out_lines.sort_by_key(|l| l.start_ms);
    out_lines
}

fn record_to_track(rec: LrcLibRecord, duration_ms: Option<u64>) -> Option<LyricTrack> {
    if rec.instrumental {
        return Some(LyricTrack {
            source: "LRCLIB".into(),
            precision: TimingPrecision::Plain,
            instrumental: true,
            lines: Vec::new(),
        });
    }
    if rec.has_word_sync {
        if let Some(lf) = rec.lyricsfile.as_deref() {
            let lines = parse_lrclib_lyricsfile(lf, rec.synced_lyrics.as_deref());
            if !lines.is_empty() {
                return Some(LyricTrack {
                    source: "LRCLIB (Word Sync)".into(),
                    precision: TimingPrecision::Word,
                    instrumental: false,
                    lines,
                });
            }
        }
    }
    if let Some(synced) = rec.synced_lyrics.as_deref() {
        let mut lines = parse_lrc(synced, duration_ms);
        if !lines.is_empty() {
            rebalance_line_holds(&mut lines);
            return Some(LyricTrack {
                source: "LRCLIB".into(),
                precision: TimingPrecision::LineInterpolated,
                instrumental: false,
                lines,
            });
        }
    }
    if let Some(plain) = rec.plain_lyrics.as_deref() {
        let mut lines = parse_plain(plain, duration_ms.unwrap_or(180_000));
        if !lines.is_empty() {
            rebalance_line_holds(&mut lines);
            return Some(LyricTrack {
                source: "LRCLIB (plain)".into(),
                precision: TimingPrecision::Plain,
                instrumental: false,
                lines,
            });
        }
    }
    None
}

fn parse_lrc_entries(raw: &str) -> Vec<(u64, String)> {
    let re_ts = Regex::new(r"\[(\d+):(\d+)(?:[.:](\d+))?\]").unwrap();
    let re_off = Regex::new(r"(?i)\[offset:\s*([+-]?\d+)\s*\]").unwrap();
    // Standard LRC spec: positive `[offset:+N]` shifts lyrics earlier by N ms; negative delays them.
    let offset_ms: i64 = re_off
        .captures(raw)
        .and_then(|c| c[1].parse::<i64>().ok())
        .unwrap_or(0);
    let mut entries: Vec<(u64, String)> = Vec::new();

    for l in raw.lines() {
        let mut timestamps = Vec::new();
        let mut last_end = 0usize;
        for cap in re_ts.captures_iter(l) {
            let m: u64 = cap[1].parse().unwrap_or(0);
            let s: u64 = cap[2].parse().unwrap_or(0);
            let frac = cap.get(3).map(|m| m.as_str()).unwrap_or("0");
            let ms = match frac.len() {
                0 => 0,
                1 => frac.parse::<u64>().unwrap_or(0) * 100,
                2 => frac.parse::<u64>().unwrap_or(0) * 10,
                _ => frac[..3].parse::<u64>().unwrap_or(0),
            };
            let raw_ms = (m * 60_000 + s * 1000 + ms) as i64;
            timestamps.push((raw_ms - offset_ms).max(0) as u64);
            last_end = cap.get(0).unwrap().end();
        }
        let text = l[last_end..].trim().to_string();
        if text.is_empty() || timestamps.is_empty() {
            continue;
        }
        for ts in timestamps {
            entries.push((ts, text.clone()));
        }
    }

    entries.sort_by_key(|e| e.0);
    entries
}

fn parse_lrc(raw: &str, duration_ms: Option<u64>) -> Vec<LyricLine> {
    let entries = parse_lrc_entries(raw);
    let mut lines = Vec::with_capacity(entries.len());

    for i in 0..entries.len() {
        let start_ms = entries[i].0;
        let next_start = entries
            .get(i + 1)
            .map(|e| e.0)
            .or(duration_ms)
            .unwrap_or(start_ms + 3200);
        let raw_span = next_start.saturating_sub(start_ms).saturating_sub(80);
        let word_count = entries[i].1.split_whitespace().count().max(1) as u64;
        let has_hum = entries[i].1.split_whitespace().any(is_hum_word);
        let hum_bonus = if has_hum { 800 } else { 0 };
        // Cap per-line singing duration realistically so short lines never drag across silent gaps,
        // while allowing lines with a sustained hum ("hmm") extra breathing room.
        let natural_cap = (word_count * 440 + 420 + hum_bonus).clamp(900, 4400 + hum_bonus);
        let span = raw_span.clamp(600, natural_cap);
        let end_ms = start_ms + span;
        let words = interpolate_words(&entries[i].1, start_ms, end_ms, false);
        if !words.is_empty() {
            lines.push(LyricLine {
                start_ms,
                end_ms,
                words,
            });
        }
    }
    lines
}

fn parse_plain(raw: &str, duration_ms: u64) -> Vec<LyricLine> {
    let raw_lines: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if raw_lines.is_empty() {
        return Vec::new();
    }
    let usable = duration_ms.saturating_sub(8000).max(20_000);
    let step = usable / raw_lines.len() as u64;
    raw_lines
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let start_ms = 3000 + i as u64 * step;
            let end_ms = start_ms + step.clamp(1100, 4200);
            LyricLine {
                start_ms,
                end_ms,
                words: interpolate_words(text, start_ms, end_ms, false),
            }
        })
        .collect()
}

fn clean_alpha(word: &str) -> String {
    word.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect()
}

fn is_hum_word(word: &str) -> bool {
    let c = clean_alpha(word);
    c.len() >= 2 && c.chars().all(|ch| matches!(ch, 'h' | 'm' | 'n')) && (c.contains('m') || c.contains('n'))
}

fn is_holdable_vocalization(word: &str) -> bool {
    if is_hum_word(word) {
        return true;
    }
    let c = clean_alpha(word);
    if c.is_empty() || c.len() > 16 {
        return false;
    }
    let bytes = c.as_bytes();
    if bytes.windows(3).any(|w| w[0] == w[1] && w[1] == w[2]) {
        return true;
    }
    matches!(
        c.as_str(),
        "ooh" | "oooh" | "aah" | "aaah" | "ohh" | "ahh" | "uhh" | "eeh" | "whoa" | "woah" | "yeah" | "yeaa"
    )
}

fn syllable_weight(word: &str) -> f64 {
    let clean = clean_alpha(word);
    if is_hum_word(word) {
        // Sung hums ("hmm", "mmm") last far longer than a 3-letter vowel-less fallback.
        return 2.6 + clean.len().saturating_sub(3) as f64 * 0.45;
    }
    let lower = word.to_lowercase();
    let mut groups = 0.0f64;
    let mut in_vowel = false;
    let mut prev_vowel = '\0';
    for c in lower.chars() {
        let is_v = matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
        if is_v {
            if !in_vowel {
                groups += 1.0;
                in_vowel = true;
            } else if c == prev_vowel && matches!(c, 'a' | 'e' | 'o') {
                // Double vowels in Romanized Hindi (aa, ee, oo) are held noticeably longer.
                groups += 0.55;
            }
            prev_vowel = c;
        } else {
            in_vowel = false;
            prev_vowel = '\0';
        }
    }
    if groups < 1.0 {
        groups = (word.chars().count() as f64 / 3.0).max(0.8);
    }
    if is_holdable_vocalization(word) {
        groups += 1.1;
    }
    let pause = if word.ends_with(',') || word.ends_with(';') {
        0.75
    } else if word.ends_with('.') || word.ends_with('?') || word.ends_with('!') {
        1.1
    } else {
        0.0
    };
    groups + 0.35 + pause
}

/// Assigns excess duration in interpolated lines to sustained hums/vocalizations ("Hmm", "Ooh", "Aah")
/// based on the track's own median singing pace, so regular words never sprint ahead during held intros.
pub(crate) fn rebalance_line_holds(lines: &mut [LyricLine]) {
    let mut rates: Vec<f64> = Vec::new();
    for ln in lines.iter() {
        if ln.words.len() < 3 || ln.words.iter().any(|w| is_hum_word(&w.text)) {
            continue;
        }
        let span = ln.words.last().unwrap().end_ms.saturating_sub(ln.words[0].start_ms) as f64;
        if (1000.0..=6500.0).contains(&span) {
            let total_w: f64 = ln.words.iter().map(|w| syllable_weight(&w.text)).sum::<f64>().max(1.0);
            rates.push(span / total_w);
        }
    }
    if rates.len() < 3 {
        return;
    }
    rates.sort_by(|a, b| a.total_cmp(b));
    let median_ms_per_w = if rates.len() % 2 == 1 {
        rates[rates.len() / 2]
    } else {
        0.5 * (rates[rates.len() / 2 - 1] + rates[rates.len() / 2])
    };

    for ln in lines.iter_mut() {
        if ln.words.len() < 2 {
            continue;
        }
        let hold_flags: Vec<bool> = ln.words.iter().map(|w| is_holdable_vocalization(&w.text)).collect();
        let hold_count = hold_flags.iter().filter(|&&b| b).count();
        let non_count = ln.words.len() - hold_count;
        if hold_count == 0 || non_count == 0 {
            continue;
        }
        let weights: Vec<f64> = ln.words.iter().map(|w| syllable_weight(&w.text)).collect();
        let hold_w: f64 = weights.iter().zip(&hold_flags).filter(|(_, &h)| h).map(|(w, _)| *w).sum();
        let non_w: f64 = weights.iter().zip(&hold_flags).filter(|(_, &h)| !h).map(|(w, _)| *w).sum();
        if hold_w <= 0.0 || non_w <= 0.0 {
            continue;
        }

        let start = ln.words[0].start_ms;
        let span = ln.words.last().unwrap().end_ms.saturating_sub(start) as f64;
        let expected_rest = non_w * median_ms_per_w;
        let hold_share = span - expected_rest;
        if hold_share < hold_count as f64 * 700.0 {
            continue;
        }
        let max_hold = span - non_count as f64 * 160.0;
        if max_hold <= 0.0 {
            continue;
        }
        let hs = hold_share.min(max_hold);
        let rs = span - hs;
        let mut cur = start as f64;
        for ((w, is_h), weight) in ln.words.iter_mut().zip(hold_flags).zip(weights) {
            let dur = if is_h {
                hs * (weight / hold_w)
            } else {
                rs * (weight / non_w)
            };
            w.start_ms = cur.round() as u64;
            w.end_ms = (cur + dur).round() as u64;
            cur += dur;
        }
    }
}

pub(crate) fn interpolate_words(text: &str, start_ms: u64, end_ms: u64, exact_end: bool) -> Vec<LyricWord> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let weights: Vec<f64> = tokens.iter().map(|t| syllable_weight(t)).collect();
    let total: f64 = weights.iter().sum::<f64>().max(1.0);
    let raw_span = end_ms.saturating_sub(start_ms) as f64;
    let active_span = if exact_end {
        // BetterLyrics <p end="..."> is the real vocal end — preserve it faithfully (cap only runaway held lines > 10s).
        (raw_span.min(10_000.0) * 0.96).max(400.0)
    } else {
        let hum_bonus = if tokens.iter().any(|t| is_hum_word(t)) {
            800.0
        } else {
            0.0
        };
        let natural_max = (tokens.len() as f64 * 520.0 + 480.0 + hum_bonus).min(5200.0 + hum_bonus);
        (raw_span.min(natural_max) * 0.94).max(380.0)
    };

    let mut cur = start_ms as f64;
    let mut words = Vec::with_capacity(tokens.len());
    for (tok, w) in tokens.into_iter().zip(weights) {
        let dur = (active_span * (w / total)).max(110.0);
        words.push(LyricWord {
            text: tok.to_string(),
            start_ms: cur.round() as u64,
            end_ms: (cur + dur).round() as u64,
        });
        cur += dur;
    }
    words
}

/// Built-in original poetic demo track so Constella looks alive even before Spotify starts.
pub fn demo_lyrics() -> LyricTrack {
    let demo_lines = [
        (4_000u64, 8_000u64, "Silver static drifting through the quiet room"),
        (8_400, 12_400, "We draw bright lines between every midnight word"),
        (12_800, 16_800, "Hold the frequency until the shadows fade"),
        (17_200, 21_200, "Every heartbeat lights another distant star"),
        (21_600, 25_600, "No turning back when the skyline turns crimson"),
        (26_000, 30_200, "Tracing constellations on the edge of the glass"),
        (30_600, 34_800, "We could stay suspended in this golden silence"),
        (35_200, 39_400, "Let the echo carry what we never said"),
    ];
    let lines = demo_lines
        .into_iter()
        .map(|(s, e, text)| LyricLine {
            start_ms: s,
            end_ms: e,
            words: interpolate_words(text, s, e, true),
        })
        .collect();
    LyricTrack {
        source: "Demo".into(),
        precision: TimingPrecision::Word,
        instrumental: false,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebalances_sustained_hum_using_track_tempo() {
        let mut lines = vec![
            LyricLine {
                start_ms: 4427,
                end_ms: 9650,
                words: interpolate_words("Hmm ke ab kuch hosh nahi hai", 4427, 9650, true),
            },
            LyricLine {
                start_ms: 10139,
                end_ms: 12869,
                words: interpolate_words("Tu mujhko pila degi kya", 10139, 12869, true),
            },
            LyricLine {
                start_ms: 13365,
                end_ms: 16045,
                words: interpolate_words("Mein pi kar jo bhi kahunga", 13365, 16045, true),
            },
            LyricLine {
                start_ms: 16557,
                end_ms: 19261,
                words: interpolate_words("Tu subah bhula degi kya", 16557, 19261, true),
            },
        ];
        assert!(is_hum_word("Hmm"));
        assert!(!is_hum_word("in"));
        assert!(!is_hum_word("main"));
        assert!(!is_hum_word("na"));

        let l1_before = lines[1].words.clone();
        rebalance_line_holds(&mut lines);
        let hmm_dur = lines[0].words[0].end_ms - lines[0].words[0].start_ms;
        let ke_start = lines[0].words[1].start_ms;
        assert!((2100..=3000).contains(&hmm_dur), "expected held Hmm, got {hmm_dur}ms");
        assert_eq!(ke_start, lines[0].words[0].end_ms);
        assert_eq!(lines[0].words.last().unwrap().end_ms, 9441);
        assert_eq!(lines[1].words[0].start_ms, l1_before[0].start_ms);
        assert_eq!(lines[1].words[0].end_ms, l1_before[0].end_ms);
    }

    #[test]
    fn lrclib_trailing_hum_gets_breathing_room() {
        let lrc = "\
[00:07.93] Dekheya main chaand dekheya hmm
[00:12.26] Nooran waale sitaare dekheya hmm
[00:16.21] Mujhe ishq yeh karne se
[00:19.00] Ab koi bhi na rok sakeya
[00:22.20] O haareya main dil haareya
";
        let mut lines = parse_lrc(lrc, Some(30_000));
        rebalance_line_holds(&mut lines);
        let hmm_dur = lines[0].words.last().unwrap().end_ms - lines[0].words.last().unwrap().start_ms;
        assert!(hmm_dur >= 900, "expected trailing hmm hold >= 900ms, got {hmm_dur}ms");
    }

    #[test]
    fn parses_lrclib_lyricsfile_merges_syllables_and_pairs_romanized() {
        let yaml = "\
version: '1.0'
lines:
- text: देखूँ तुझको, नींदें-वींदें
  start_ms: 16040
  end_ms: 19200
  words:
  - text: 'देखूँ '
    start_ms: 16040
  - text: 'तुझको, '
    start_ms: 16370
  - text: नींदें-
    start_ms: 17170
  - text: 'वींदें '
    start_ms: 17680
";
        let roman = "[00:16.00] Dekhun tujhko, neende-veende\n";
        let lines = parse_lrclib_lyricsfile(yaml, Some(roman));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].words.len(), 3);
        assert_eq!(lines[0].words[0].text, "Dekhun");
        assert_eq!(lines[0].words[0].start_ms, 16040);
        assert_eq!(lines[0].words[1].text, "tujhko,");
        assert_eq!(lines[0].words[1].start_ms, 16370);
        assert_eq!(lines[0].words[2].text, "neende-veende");
        assert_eq!(lines[0].words[2].start_ms, 17170);
        assert_eq!(lines[0].words[2].end_ms, 19200);
    }

    #[test]
    fn honors_lrc_offset_tag() {
        let pos = parse_lrc_entries("[offset:+500]\n[00:10.00] Hello world\n");
        assert_eq!(pos[0].0, 9500);
        let neg = parse_lrc_entries("[offset:-300]\n[00:10.00] Hello world\n");
        assert_eq!(neg[0].0, 10300);
    }

    #[test]
    fn rejects_wrong_duration_lrclib_cut() {
        let items = vec![
            LrcLibRecord {
                track_name: "Sahiba".into(),
                artist_name: "Aditya Rikhari".into(),
                duration: Some(190.0),
                instrumental: false,
                has_word_sync: true,
                synced_lyrics: Some("[00:10.00] Saahiba\n".into()),
                plain_lyrics: None,
                lyricsfile: Some("lines:\n- text: Saahiba\n  start_ms: 10000\n  words:\n  - text: 'Saahiba '\n    start_ms: 10000\n".into()),
            },
        ];
        assert!(pick_best_lrclib(items, "sahiba", "aditya rikhari", Some(75_000)).is_none());
    }
}
