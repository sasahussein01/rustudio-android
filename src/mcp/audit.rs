//! The complete record of what an agent did.
//!
//! One JSON line per event in `state/mcp_activity.jsonl`, appended before and
//! after every call, never sampled and never trimmed by the panel's "Clear".
//! Publish and upload have no undo, so this file is the only record of them.
//! Calls answered while the app is in the background are written here too.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value as J};

use super::settings::Group;
use super::tools::ToolDef;

static LOCK: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);
/// When this process started recording: call ids restart each run, so a call
/// is identified by (run, call).
static RUN: AtomicU64 = AtomicU64::new(0);

pub static TOOLS: &[ToolDef] = &[ToolDef {
    name: "activity_log",
    group: Group::Read,
    write: false,
    doc_write: false,
    description: "The complete record of every call made through this link, oldest first: time, tool, target, arguments, result and whether it succeeded. Nothing is sampled. Includes calls answered while the app was in the background. Use it to check what a save, publish or upload actually did.",
    props: r#"{"since_seq": {"type": "integer", "description": "Only events after this seq"}, "tool": {"type": "string", "description": "Only this tool"}, "limit": {"type": "integer", "minimum": 1, "maximum": 500}}"#,
    required: &[],
}];

pub fn file() -> PathBuf {
    rustudio_core::android_dirs::state_dir().join("mcp_activity.jsonl")
}

fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut t = s[..s.floor_char_boundary(n)].to_string();
    t.push_str("…[cut]");
    t
}

/// The thing a call acts on, when the arguments name one.
pub fn target(args: &J) -> Option<String> {
    for k in ["path", "name", "target_path", "instance", "id", "place_id", "universe_id", "asset_id", "apply_to", "file", "url"] {
        if let Some(v) = args.get(k) {
            return Some(match v.as_str() {
                Some(s) => clip(s, 200),
                None => clip(&v.to_string(), 200),
            });
        }
    }
    None
}

/// Appends one event; the returned seq orders it.
pub fn record(event: &str, id: Option<u64>, client: &str, tool: &str, args: Option<&J>, ok: Option<bool>, result: Option<&str>, note: Option<&str>) -> u64 {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let line = json!({
        "seq": seq,
        "at": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        "unix": super::settings::unix_now(),
        "run": RUN.load(Ordering::Relaxed),
        "event": event,
        "call": id,
        "client": client,
        "tool": tool,
        "target": args.and_then(target),
        "args": args.map(|a| clip(&a.to_string(), 8000)),
        "ok": ok,
        "result": result.map(|r| clip(r, 4000)),
        "note": note,
    });
    let _g = LOCK.lock();
    let path = file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
    seq
}

/// Sets the sequence past what the file already holds, so seqs stay unique
/// across restarts.
pub fn init() {
    RUN.store(super::settings::unix_now(), Ordering::Relaxed);
    let _g = LOCK.lock();
    let Ok(text) = std::fs::read_to_string(file()) else { return };
    let last = text.lines().rev().find_map(|l| serde_json::from_str::<J>(l).ok()).and_then(|v| v["seq"].as_u64()).unwrap_or(0);
    SEQ.store(last, Ordering::Relaxed);
}

pub fn count() -> usize {
    std::fs::read_to_string(file()).map(|t| t.lines().count()).unwrap_or(0)
}

/// The log as a tool result: the newest `limit` events matching the filters,
/// oldest first.
pub fn read(a: &J) -> super::server::ToolResult {
    let since = a.get("since_seq").and_then(|v| v.as_u64()).unwrap_or(0);
    let tool = a.get("tool").and_then(|v| v.as_str());
    let limit = a.get("limit").and_then(|v| v.as_u64()).map_or(100, |l| l.clamp(1, 500)) as usize;
    let _g = LOCK.lock();
    let text = std::fs::read_to_string(file()).unwrap_or_default();
    let mut all: Vec<J> = text.lines().filter_map(|l| serde_json::from_str::<J>(l).ok()).collect();
    let total = all.len();
    // A start line says nothing about success. Pair each with its end line,
    // by (run, call), and say in the line itself what became of it.
    let mut open: std::collections::HashMap<(u64, u64), usize> = std::collections::HashMap::new();
    for i in 0..all.len() {
        let key = (all[i]["run"].as_u64().unwrap_or(0), all[i]["call"].as_u64().unwrap_or(u64::MAX));
        match all[i]["event"].as_str() {
            Some("start") => {
                open.insert(key, i);
                all[i]["outcome"] = json!("NO RESULT RECORDED: still running, or rustudio stopped before it finished. Do not assume it worked.");
            }
            Some("end") => {
                let ok = all[i]["ok"].as_bool().unwrap_or(false);
                if let Some(&s) = open.get(&key) {
                    all[s]["outcome"] = json!(if ok { "finished: succeeded" } else { "finished: failed" });
                }
            }
            _ => {}
        }
    }
    let mut hits: Vec<J> = all
        .into_iter()
        .filter(|e| e["seq"].as_u64().unwrap_or(0) > since && tool.is_none_or(|t| e["tool"].as_str() == Some(t)))
        .collect();
    let cut = hits.len().saturating_sub(limit);
    hits.drain(..cut);
    super::server::ToolResult::json(&json!({
        "total_events_on_disk": total,
        "returned": hits.len(),
        "events": hits,
        "note": "Every call is written twice: a \"start\" event when it arrives and an \"end\" event with its result. A start with no end means rustudio stopped or the call never finished.",
    }))
}

/// Names of the files this module and its neighbours keep as the record.
const RECORD_FILES: &[&str] = &["mcp_activity", "mcp_gaps", "mcp_heartbeat", "mcp_write_queue", "mcp_notify_after_reboot"];

/// The agent may read the record, never change it: refuses arguments that
/// name any of the record's files or the folder they are in.
pub fn protect(args: &J) -> Result<(), String> {
    fn walk(v: &J, dir: &str) -> bool {
        match v {
            J::String(s) => RECORD_FILES.iter().any(|f| s.contains(f)) || (!dir.is_empty() && s.contains(dir)),
            J::Array(a) => a.iter().any(|x| walk(x, dir)),
            J::Object(o) => o.values().any(|x| walk(x, dir)),
            _ => false,
        }
    }
    let dir = rustudio_core::android_dirs::state_dir().display().to_string();
    if walk(args, &dir) {
        return Err("That path is where rustudio keeps the record of what the agent did (the activity log, the write queue, the heartbeat). The agent can read the record with activity_log, but cannot write or replace it. Nothing was done.".into());
    }
    Ok(())
}
