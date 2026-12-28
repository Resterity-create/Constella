use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::Value;

/// Subscribes to Niri's IPC `EventStream` (`$NIRI_SOCKET`) and tracks in sub-millisecond
/// time whether the currently focused workspace has zero open app windows (empty home screen).
pub struct NiriWatcher {
    home_empty: Arc<AtomicBool>,
}

impl NiriWatcher {
    pub fn start() -> Self {
        let home_empty = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&home_empty);

        thread::Builder::new()
            .name("constella-niri".into())
            .spawn(move || loop {
                if let Ok(sock_path) = std::env::var("NIRI_SOCKET") {
                    if !sock_path.is_empty() {
                        let _ = run_stream(&sock_path, &flag);
                    }
                }
                thread::sleep(Duration::from_millis(800));
            })
            .ok();

        Self { home_empty }
    }

    pub fn is_home_empty(&self) -> bool {
        self.home_empty.load(Ordering::Relaxed)
    }
}

fn run_stream(sock_path: &str, flag: &AtomicBool) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(sock_path)?;
    stream.write_all(b"\"EventStream\"\n")?;
    stream.flush()?;

    let reader = BufReader::new(stream);
    let mut workspaces: HashMap<u64, (bool, Option<u64>)> = HashMap::new();
    let mut windows: HashMap<u64, u64> = HashMap::new(); // window_id -> workspace_id

    for line in reader.lines() {
        let line = line?;
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(obj) = val.as_object() {
            if let Some(arr) = obj
                .get("WorkspacesChanged")
                .and_then(|v| v.get("workspaces"))
                .and_then(|v| v.as_array())
            {
                workspaces.clear();
                for ws in arr {
                    if let Some(id) = ws.get("id").and_then(|v| v.as_u64()) {
                        let focused = ws.get("is_focused").and_then(|v| v.as_bool()).unwrap_or(false);
                        let active_win = ws.get("active_window_id").and_then(|v| v.as_u64());
                        workspaces.insert(id, (focused, active_win));
                    }
                }
                update_flag(&workspaces, &windows, flag);
            } else if let Some(ev) = obj.get("WorkspaceActivated") {
                if let Some(id) = ev.get("id").and_then(|v| v.as_u64()) {
                    let focused = ev.get("focused").and_then(|v| v.as_bool()).unwrap_or(false);
                    if focused {
                        for (wid, entry) in workspaces.iter_mut() {
                            entry.0 = *wid == id;
                        }
                    }
                    update_flag(&workspaces, &windows, flag);
                }
            } else if let Some(arr) = obj
                .get("WindowsChanged")
                .and_then(|v| v.get("windows"))
                .and_then(|v| v.as_array())
            {
                windows.clear();
                for w in arr {
                    if let (Some(id), Some(ws_id)) = (
                        w.get("id").and_then(|v| v.as_u64()),
                        w.get("workspace_id").and_then(|v| v.as_u64()),
                    ) {
                        windows.insert(id, ws_id);
                    }
                }
                update_flag(&workspaces, &windows, flag);
            } else if let Some(w) = obj.get("WindowOpenedOrChanged").and_then(|v| v.get("window")) {
                if let (Some(id), Some(ws_id)) = (
                    w.get("id").and_then(|v| v.as_u64()),
                    w.get("workspace_id").and_then(|v| v.as_u64()),
                ) {
                    windows.insert(id, ws_id);
                    update_flag(&workspaces, &windows, flag);
                }
            } else if let Some(id) = obj
                .get("WindowClosed")
                .and_then(|v| v.get("id"))
                .and_then(|v| v.as_u64())
            {
                windows.remove(&id);
                update_flag(&workspaces, &windows, flag);
            }
        }
    }
    Ok(())
}

fn update_flag(
    workspaces: &HashMap<u64, (bool, Option<u64>)>,
    windows: &HashMap<u64, u64>,
    flag: &AtomicBool,
) {
    let focused_ws = workspaces
        .iter()
        .find(|(_, (focused, _))| *focused)
        .map(|(id, (_, active_win))| (*id, *active_win));

    let empty = match focused_ws {
        Some((ws_id, active_win)) => {
            if active_win.is_some() {
                false
            } else {
                !windows.values().any(|&wid| wid == ws_id)
            }
        }
        None => false,
    };
    flag.store(empty, Ordering::Relaxed);
}
