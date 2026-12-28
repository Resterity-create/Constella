use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::model::{LyricTrack, LyricWord};

#[derive(Debug, Clone)]
pub struct StarNode {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    /// Normalized coordinates inside the viewport [0..1].
    pub nx: f32,
    pub ny: f32,
    pub twinkle_phase: f32,
    pub size_mul: f32,
    /// True if label should sit above the star (placed away from connected edges).
    pub label_above: bool,
}

#[derive(Debug, Clone)]
pub struct ConstellationCluster {
    #[allow(dead_code)]
    pub index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub nodes: Vec<StarNode>,
    /// Extra non-sequential constellation edges (indices into `nodes`).
    pub cross_edges: Vec<(usize, usize)>,
}

struct Rng64(u64);

impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u64 << 24) as f32)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.next_f32()
    }
}

fn hash_str(s: &str, idx: usize) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    idx.hash(&mut h);
    h.finish()
}

/// Groups a track's lyrics into poetic constellation clusters (~8-15 words).
pub fn build_constellations(track_key: &str, lyrics: &LyricTrack) -> Vec<ConstellationCluster> {
    let mut groups: Vec<Vec<LyricWord>> = Vec::new();
    let mut buf: Vec<LyricWord> = Vec::new();

    for (line_idx, line) in lyrics.lines.iter().enumerate() {
        if line.words.is_empty() {
            continue;
        }
        let line_gap_ms = if let Some(last) = buf.last() {
            line.start_ms.saturating_sub(last.end_ms)
        } else {
            0
        };

        if !buf.is_empty() && (line_gap_ms > 2000 || buf.len() >= 8 || buf.len() + line.words.len() > 11) {
            groups.push(std::mem::take(&mut buf));
        }

        for w in &line.words {
            buf.push(w.clone());
            if buf.len() >= 11 {
                groups.push(std::mem::take(&mut buf));
            }
        }

        if let Some(next_line) = lyrics.lines.get(line_idx + 1) {
            if let Some(last) = buf.last() {
                if next_line.start_ms.saturating_sub(last.end_ms) > 2200 && !buf.is_empty() {
                    groups.push(std::mem::take(&mut buf));
                }
            }
        }
    }
    if !buf.is_empty() {
        groups.push(buf);
    }

    groups
        .into_iter()
        .enumerate()
        .map(|(idx, words)| layout_cluster(track_key, idx, words))
        .collect()
}

fn layout_cluster(track_key: &str, index: usize, words: Vec<LyricWord>) -> ConstellationCluster {
    let mut rng = Rng64::new(hash_str(track_key, index.wrapping_mul(7919) ^ 0x5A3C_9E17));
    let n = words.len();
    let start_ms = words.first().map(|w| w.start_ms).unwrap_or(0);
    let end_ms = words.last().map(|w| w.end_ms).unwrap_or(start_ms + 3000);

    // Wide full-screen bounds keeping clear of top bar, dock, and corner desktop widgets.
    let x_min = 0.055;
    let x_max = 0.945;
    let y_min = 0.14;
    let y_max = 0.78;

    // Free-flowing organic star layout (no predetermined path templates):
    // reads naturally left-to-right while wandering freely across the sky per cluster.
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(n);
    if n == 1 {
        let p = (rng.range(0.32, 0.68), rng.range(0.28, 0.64));
        pts.push(dodge_desktop_widgets(p));
    } else if n > 1 {
        let x_start = rng.range(0.06, 0.13);
        let x_end = rng.range(0.87, 0.94);
        let weights: Vec<f32> = (0..(n - 1)).map(|_| rng.range(0.68, 1.38)).collect();
        let w_sum: f32 = weights.iter().sum::<f32>().max(0.001);

        let mut x = x_start;
        let mut y = rng.range(0.22, 0.70);
        let mut dir = if y > 0.46 { -1.0f32 } else { 1.0f32 };
        let slope_bias = rng.range(-0.04, 0.04);

        for i in 0..n {
            if i > 0 {
                x += (x_end - x_start) * (weights[i - 1] / w_sum);
                // Organic vertical drift with lively alternating bends and varied height jumps.
                if rng.next_f32() < 0.72 {
                    dir = -dir;
                }
                let step = rng.range(0.11, 0.28);
                let mut next_y = y + dir * step + slope_bias;
                if next_y < y_min + 0.03 {
                    next_y = y + step.abs().max(0.12);
                    dir = 1.0;
                } else if next_y > y_max - 0.03 {
                    next_y = y - step.abs().max(0.12);
                    dir = -1.0;
                }
                y = next_y.clamp(y_min, y_max);
            }
            pts.push(dodge_desktop_widgets((x.clamp(x_min, x_max), y)));
        }
    }

    // Gentle iterative repulsion guarantees readable separation without crowding lines or labels.
    let min_dx = 0.125;
    let min_dy = 0.11;
    for _ in 0..24 {
        for i in 0..n {
            for j in (i + 1)..n {
                let dx = pts[j].0 - pts[i].0;
                let dy = pts[j].1 - pts[i].1;
                let nx_d = dx / min_dx;
                let ny_d = dy / min_dy;
                let dist_sq = nx_d * nx_d + ny_d * ny_d;
                if dist_sq < 1.0 {
                    let dist = dist_sq.sqrt().max(0.001);
                    let push = (1.0 - dist) * 0.38;
                    let ux = if dist_sq < 0.0001 { 0.7 } else { nx_d / dist };
                    let uy = if dist_sq < 0.0001 { 0.7 } else { ny_d / dist };
                    pts[i] = dodge_desktop_widgets((
                        (pts[i].0 - ux * push * min_dx).clamp(x_min, x_max),
                        (pts[i].1 - uy * push * min_dy).clamp(y_min, y_max),
                    ));
                    pts[j] = dodge_desktop_widgets((
                        (pts[j].0 + ux * push * min_dx).clamp(x_min, x_max),
                        (pts[j].1 + uy * push * min_dy).clamp(y_min, y_max),
                    ));
                }
            }
        }
    }

    // Select crisp non-adjacent triangulation edges matching real star maps.
    let mut candidates: Vec<(f32, usize, usize)> = Vec::new();
    for i in 0..n {
        for j in (i + 2)..n {
            let dx = (pts[j].0 - pts[i].0) * 1.5;
            let dy = pts[j].1 - pts[i].1;
            let d = (dx * dx + dy * dy).sqrt();
            if d > 0.14 && d < 0.42 {
                candidates.push((d, i, j));
            }
        }
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));

    let max_cross = (n / 2).clamp(1, 6);
    let mut cross_edges: Vec<(usize, usize)> = Vec::new();
    let mut degree = vec![0usize; n];
    for (_, i, j) in candidates {
        if cross_edges.len() >= max_cross {
            break;
        }
        if degree[i] >= 2 || degree[j] >= 2 {
            continue;
        }
        cross_edges.push((i, j));
        degree[i] += 1;
        degree[j] += 1;
    }

    let nodes = words
        .into_iter()
        .enumerate()
        .map(|(i, w)| {
            let (nx, ny) = pts[i];
            let mut avg_nb_y = 0.0f32;
            let mut cnt = 0usize;
            if i > 0 {
                avg_nb_y += pts[i - 1].1;
                cnt += 1;
            }
            if i + 1 < n {
                avg_nb_y += pts[i + 1].1;
                cnt += 1;
            }
            let label_above = if cnt > 0 {
                ny < avg_nb_y / cnt as f32
            } else {
                false
            };
            StarNode {
                text: w.text,
                start_ms: w.start_ms,
                end_ms: w.end_ms,
                nx,
                ny,
                twinkle_phase: rng.range(0.0, std::f32::consts::TAU),
                size_mul: rng.range(0.84, 1.18),
                label_above,
            }
        })
        .collect();

    ConstellationCluster {
        index,
        start_ms,
        end_ms,
        nodes,
        cross_edges,
    }
}

/// Softly keeps constellation vertices out of the bottom-left systemMonitor and bottom-right bongoCat corners.
fn dodge_desktop_widgets((mut x, mut y): (f32, f32)) -> (f32, f32) {
    // Bottom-left systemMonitor card
    if x < 0.19 && y > 0.60 {
        if 0.19 - x < y - 0.60 {
            x = 0.195;
        } else {
            y = 0.59;
        }
    }
    // Bottom-right bongoCat widget
    if x > 0.88 && y > 0.72 {
        y = 0.71;
    }
    (x, y)
}
