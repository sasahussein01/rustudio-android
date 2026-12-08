//! A record of when the link was alive, so a gap shows.
//!
//! A thread writes the time every 20 seconds. When the process starts, the
//! last beat on disk says when the previous run died; when a beat arrives
//! much later than the last one in the same run, the process was frozen or
//! suspended in between. Both become entries in `tunnel_status`, so "the
//! link was down from 03:10 to 03:42" is a fact the agent can read, not a
//! guess.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value as J};

const BEAT: u64 = 20;
const GAP_AFTER: u64 = 90;
const KEEP: usize = 50;

static STARTED: AtomicBool = AtomicBool::new(false);
static LAST: AtomicU64 = AtomicU64::new(0);
static BEATS: AtomicU64 = AtomicU64::new(0);
static GAPS: Mutex<Vec<J>> = Mutex::new(Vec::new());

fn dir() -> std::path::PathBuf {
    rustudio_core::android_dirs::state_dir()
}

fn stamp(t: u64) -> String {
    chrono::DateTime::from_timestamp(t as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

fn save_gaps(g: &[J]) {
    let _ = std::fs::write(dir().join("mcp_gaps.json"), serde_json::to_string(g).unwrap_or_default());
}

fn note_gap(from: u64, to: u64, kind: &str) {
    let entry = json!({ "from": stamp(from), "to": stamp(to), "seconds": to.saturating_sub(from), "kind": kind });
    super::audit::record("gap", None, "", "heartbeat", None, Some(false), Some(&entry.to_string()), Some(kind));
    if let Ok(mut g) = GAPS.lock() {
        g.push(entry);
        let cut = g.len().saturating_sub(KEEP);
        g.drain(..cut);
        save_gaps(&g);
    }
}

/// Starts the beat once per process.
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let now = super::settings::unix_now();
    if let Ok(text) = std::fs::read_to_string(dir().join("mcp_gaps.json")) {
        if let Ok(v) = serde_json::from_str::<Vec<J>>(&text) {
            if let Ok(mut g) = GAPS.lock() {
                *g = v;
            }
        }
    }
    if let Some(prev) = std::fs::read_to_string(dir().join("mcp_heartbeat")).ok().and_then(|t| t.trim().parse::<u64>().ok()) {
        if now.saturating_sub(prev) > GAP_AFTER {
            note_gap(prev, now, "the app was not running (killed by Android, closed, or the phone was off)");
        }
    }
    LAST.store(now, Ordering::Relaxed);
    let _ = std::thread::Builder::new().name("mcp-heartbeat".into()).spawn(|| loop {
        let now = super::settings::unix_now();
        let last = LAST.swap(now, Ordering::Relaxed);
        if last > 0 && now.saturating_sub(last) > GAP_AFTER {
            note_gap(last, now, "the app was frozen or the phone was asleep (the process ran no code)");
        }
        BEATS.fetch_add(1, Ordering::Relaxed);
        let _ = std::fs::create_dir_all(dir());
        let _ = std::fs::write(dir().join("mcp_heartbeat"), now.to_string());
        std::thread::sleep(Duration::from_secs(BEAT));
    });
}

pub fn status() -> J {
    let now = super::settings::unix_now();
    let last = LAST.load(Ordering::Relaxed);
    let gaps = GAPS.lock().map(|g| g.clone()).unwrap_or_default();
    json!({
        "beating": STARTED.load(Ordering::Relaxed),
        "last_beat_seconds_ago": if last == 0 { J::Null } else { json!(now.saturating_sub(last)) },
        "beats_this_run": BEATS.load(Ordering::Relaxed),
        "gaps": gaps,
        "note": "A beat is written every 20 seconds. A gap is a stretch with no beat: either the app was not running at all, or Android froze it. Gaps are kept across restarts.",
    })
}

static AUTOSTARTED: AtomicBool = AtomicBool::new(false);

/// True the first time it is asked: the tunnel reopens once per launch.
pub fn autostart_once() -> bool {
    !AUTOSTARTED.swap(true, Ordering::SeqCst)
}

/// Tells the Android side whether to post a notification after a reboot.
pub fn boot_flag(on: bool) {
    let f = dir().join("mcp_notify_after_reboot");
    if on {
        let _ = std::fs::create_dir_all(dir());
        let _ = std::fs::write(&f, "1");
    } else {
        let _ = std::fs::remove_file(&f);
    }
}
