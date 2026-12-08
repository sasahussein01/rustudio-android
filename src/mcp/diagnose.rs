//! `diagnose`: runs the whole surface and says what works, what is refused
//! and why, so the person can check the link themselves.
//!
//! It changes nothing. Read tools that need no arguments are really run;
//! writes are never run, only checked against the switches (allowed, asks the
//! person, or refused with the reason). The account is checked with a real
//! read. Called with the app in front it covers every tool; called while the
//! app is in the background it covers what answers there and says which tools
//! need the editor.

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value as J};

use super::server::{Job, ToolResult};
use super::settings::Group;
use super::tools::ToolDef;
use super::Step;
use crate::app::Editor;

/// Tools that answer from the tunnel thread while the app is in the background.
pub const BG_TOOLS: &[&str] = &[
    "tunnel_status", "read_errors", "read_output", "get_tree", "get_source", "get_properties", "grep_scripts", "asset_info",
    "cloud_list_experiences", "cloud_list_places", "cloud_versions", "upload_asset", "save_to_roblox", "publish_to_roblox",
    "queue_write", "activity_log", "diagnose",
];

/// Read tools that are not safe or not useful to run blind.
const SKIP_RUN: &[&str] = &["screenshot", "wait_for_output", "playtest", "team_create_wait", "diagnose", "clear_output"];

pub static TOOLS: &[ToolDef] = &[ToolDef {
    name: "diagnose",
    group: Group::Read,
    write: false,
    doc_write: false,
    description: "Checks the whole link and reports what works, what is refused and why: the tunnel, the heartbeat, the account, the snapshot, the write queue, the log, and every tool (read tools that need no arguments are really run; write tools are only checked against the switches, never run). Changes nothing. Call it with the app in front for the full picture; in the background it covers what answers there.",
    props: r#"{"run_reads": {"type": "boolean", "description": "Really run the argument-free read tools (default true; foreground only)"}}"#,
    required: &[],
}];

fn class_of(def: &ToolDef) -> &'static str {
    if def.write { "write" } else { "read" }
}

/// The parts of the report that do not need the editor.
pub fn common(bg: &super::server::BgStatus, account: Result<(), String>) -> J {
    let snap = bg.snap.as_ref().map(|s| json!({
        "age_seconds": s.at.elapsed().as_secs(), "revision": s.revision, "live_revision": bg.live_revision,
        "current": s.revision == bg.live_revision, "built_ms": s.build_ms,
    }));
    json!({
        "tunnel": { "running": bg.tunnel_running, "error": &bg.tunnel_error, "relay_registered": bg.relay_registered, "relay_error": &bg.relay_error,
                    "last_self_check_ok": bg.last_check_ok, "link": &bg.link },
        "heartbeat": super::heartbeat::status(),
        "account": match &account { Ok(()) => json!({ "ok": true }), Err(e) => json!({ "ok": false, "problem": e }) },
        "snapshot": snap,
        "writes_ask_the_person": bg.ask_writes,
        "activity_log_events": super::audit::count(),
        "app_in_foreground": bg.foreground,
    })
}

/// The account check: a real read, not just "a session exists".
pub fn account_check(api: Result<rustudio_account::CloudApi, String>) -> Result<(), String> {
    let api = api?;
    api.my_experiences().map(|_| ()).map_err(|e| format!("The account answered with an error: {}", e.0))
}

/// The background answer: no editor, so no tool is run.
pub fn background(bg: &super::server::BgStatus, account: Result<(), String>) -> ToolResult {
    let mut v = common(bg, account);
    let works: Vec<&str> = BG_TOOLS.to_vec();
    let needs: Vec<&str> = super::tools::all_tools().map(|t| t.name).filter(|n| !BG_TOOLS.contains(n)).collect();
    v["scope"] = json!("background: the editor runs no frames, so no tool was run here. Call diagnose again with rustudio in front for every tool.");
    v["works_in_background"] = json!(works);
    v["needs_rustudio_in_front"] = json!(needs);
    ToolResult::json(&v)
}

impl Editor {
    pub(crate) fn mcp_diagnose(&mut self, a: &J) -> ToolResult {
        let run_reads = a.get("run_reads").and_then(|v| v.as_bool()).unwrap_or(true);
        let bg = self.mcp.shared.lock().map(|s| s.bg.clone()).unwrap_or_default();
        let account = if self.game.account.shared_client().is_some() { Ok(()) } else { Err("Nobody is signed in to Roblox in rustudio".to_string()) };
        let mut v = common(&bg, account);
        let tools: Vec<&'static ToolDef> = super::tools::all_tools().collect();
        let (mut works, mut refused, mut asks, mut failed, mut not_run) = (0, 0, 0, 0, 0);
        let mut rows = Vec::new();
        for def in tools {
            let (tx, _rx) = channel();
            let job = Job { tool: def.name.to_string(), args: json!({}), cancel: Arc::new(AtomicBool::new(false)), client: "diagnose".into(), key: "master".into(), reply: tx };
            let gate = self.mcp_gate(&job);
            let mut row = json!({ "tool": def.name, "kind": class_of(def), "group": def.group.key(), "works_in_background": BG_TOOLS.contains(&def.name) });
            match gate {
                Err(why) => {
                    refused += 1;
                    row["status"] = json!("refused");
                    row["why"] = json!(why);
                }
                Ok(ask) => {
                    if ask {
                        asks += 1;
                    }
                    let runnable = run_reads && !def.write && !def.doc_write && def.required.is_empty() && !SKIP_RUN.contains(&def.name);
                    if runnable {
                        let t = Instant::now();
                        match self.mcp_call(def.name, &json!({})) {
                            Step::Done(r) if !r.is_error => {
                                works += 1;
                                row["status"] = json!("ok");
                                row["ms"] = json!(t.elapsed().as_millis() as u64);
                            }
                            Step::Done(r) => {
                                failed += 1;
                                row["status"] = json!("error");
                                row["error"] = json!(r.summary().chars().take(300).collect::<String>());
                            }
                            Step::Wait(..) => {
                                not_run += 1;
                                row["status"] = json!("started, not awaited");
                            }
                        }
                    } else {
                        not_run += 1;
                        row["status"] = json!(if def.write { if ask { "allowed, asks the person first" } else { "allowed" } } else { "allowed, not run (needs arguments)" });
                    }
                }
            }
            rows.push(row);
        }
        v["summary"] = json!({ "tools": rows.len(), "ran_ok": works, "ran_and_failed": failed, "refused_by_switches": refused, "checked_not_run": not_run, "writes_that_ask_the_person": asks });
        v["tools"] = json!(rows);
        v["note"] = json!("Checked against the master link's switches; a link made with narrower permissions is refused more. Write tools were never run. Reads that returned an error are listed as ran_and_failed with the error.");
        ToolResult::json(&v)
    }
}
