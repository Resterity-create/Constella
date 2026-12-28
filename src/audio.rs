#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader};
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::thread;
use std::sync::{Arc, Mutex};

use crate::model::AudioLevels;

/// Spawns `cava` in raw ASCII stdout mode on Linux (reads PipeWire monitor — zero mic access).
/// On Windows/macOS, returns an inactive monitor so the app falls back to smooth ambient breathing.
pub struct AudioMonitor {
    levels: Arc<Mutex<AudioLevels>>,
    #[cfg(target_os = "linux")]
    child: Option<Child>,
    #[cfg(target_os = "linux")]
    cfg_path: Option<std::path::PathBuf>,
}

impl AudioMonitor {
    #[cfg(not(target_os = "linux"))]
    pub fn start() -> Self {
        Self {
            levels: Arc::new(Mutex::new(AudioLevels::default())),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn start() -> Self {
        let levels = Arc::new(Mutex::new(AudioLevels::default()));
        let cfg_path = std::env::temp_dir().join(format!("constella-cava-{}.conf", std::process::id()));
        let cfg = "\
[general]
framerate = 30
bars = 12
autosens = 1

[input]
method = pipewire
source = auto

[output]
method = raw
raw_target = /dev/stdout
data_format = ascii
ascii_max_range = 1000
bar_delimiter = 59

[smoothing]
monstercat = 1
noise_reduction = 68
";
        if std::fs::write(&cfg_path, cfg).is_err() {
            return Self {
                levels,
                child: None,
                cfg_path: None,
            };
        }

        let spawned = Command::new("cava")
            .arg("-p")
            .arg(&cfg_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn();

        let mut child = match spawned {
            Ok(c) => c,
            Err(_) => {
                let _ = std::fs::remove_file(&cfg_path);
                return Self {
                    levels,
                    child: None,
                    cfg_path: None,
                };
            }
        };

        if let Some(stdout) = child.stdout.take() {
            let levels_bg = Arc::clone(&levels);
            thread::Builder::new()
                .name("constella-cava".into())
                .spawn(move || {
                    let reader = BufReader::new(stdout);
                    let mut smooth_bass = 0.0f32;
                    let mut smooth_mid = 0.0f32;
                    let mut smooth_treble = 0.0f32;
                    let mut prev_bass = 0.0f32;
                    let mut beat = 0.0f32;
                    let mut bins = [0.0f32; 16];

                    for line in reader.lines().map_while(Result::ok) {
                        let mut count = 0usize;
                        for part in line.split(';') {
                            if count >= 16 {
                                break;
                            }
                            if let Ok(v) = part.trim().parse::<f32>() {
                                bins[count] = (v / 1000.0).clamp(0.0, 1.0);
                                count += 1;
                            }
                        }
                        if count < 4 {
                            continue;
                        }

                        let bass_raw: f32 = bins[0..3].iter().sum::<f32>() / 3.0;
                        let mid_raw: f32 = bins[3..10].iter().sum::<f32>() / 7.0;
                        let treble_raw: f32 = bins[10..count].iter().sum::<f32>() / (count - 10).max(1) as f32;

                        smooth_bass = smooth_bass * 0.65 + bass_raw * 0.35;
                        smooth_mid = smooth_mid * 0.72 + mid_raw * 0.28;
                        smooth_treble = smooth_treble * 0.72 + treble_raw * 0.28;

                        let onset = (bass_raw - prev_bass).max(0.0);
                        prev_bass = prev_bass * 0.8 + bass_raw * 0.2;
                        beat = (beat * 0.86 + onset * 2.2).clamp(0.0, 1.0);

                        if let Ok(mut guard) = levels_bg.lock() {
                            guard.bass = smooth_bass;
                            guard.mid = smooth_mid;
                            guard.treble = smooth_treble;
                            guard.beat = beat;
                            guard.active = smooth_bass + smooth_mid + smooth_treble > 0.015;
                        }
                    }
                })
                .ok();
        }

        Self {
            levels,
            child: Some(child),
            cfg_path: Some(cfg_path),
        }
    }

    pub fn sample(&self) -> AudioLevels {
        self.levels.lock().map(|g| *g).unwrap_or_default()
    }
}

impl Drop for AudioMonitor {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            if let Some(p) = self.cfg_path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}
