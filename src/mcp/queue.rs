//! Writes an agent asks for while the app is in the background.
//!
//! The editor runs no frames there, so a write cannot land when it is asked
//! for. Instead the call is validated, queued, and answered "queued". The
//! moment the editor runs again the queue drains in order, and it starts with
//! a checkpoint, so the whole block the agent made while the person was away
//! is one rollback away.
//!
//! Three limits keep that promise honest:
//! 1. Only writes the undo stack covers can be queued. Saving, publishing,
//!    asset uploads, file sync and Team Create pushes change something a
//!    checkpoint cannot take back, so they are refused at queue time.
//! 2. The checkpoint's reachability is checked before every entry. The undo
//!    history is trimmed by size; when the mark is gone the drain stops and
//!    the remaining entries are refused, not applied.
//! 3. If the person edits the place while a drain runs, rolling back to the
//!    mark would take their edit too: the drain pauses and the block is
//!    marked mixed.
//!
//! Nothing is ever dropped silently: every entry ends waiting, applied,
//! rejected with the reason, cancelled, or not applied because the app closed.

use std::path::PathBuf;

use serde_json::{json, Value as J};

use super::server::ToolResult;
use super::settings::Group;
use super::tools::ToolDef;
use super::Step;
use crate::app::Editor;

type R<T> = Result<T, String>;

/// Tools a checkpoint cannot undo: they change the account, a file or a live
/// server, so they are never queued.
const NOT_UNDOABLE: &[&str] = &[
    "save_to_roblox",
    "publish_to_roblox",
    "cloud_create_place",
    "upload_asset",
    "save_place",
    "open_place",
    "open_roblox_place",
    "join_team_create",
    "team_create_commit_drafts",
    "team_create_discard_drafts",
    "team_create_wait",
    "file_sync_attach",
    "file_sync_apply",
    "file_sync_detach",
    "screenshot",
    "play",
    "stop",
    "playtest",
];

/// How many entries may wait at once, and how long one may wait.
const QUEUE_MAX: usize = 100;
const QUEUE_TTL: u64 = 2 * 60 * 60;

pub static TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "queue_write",
        group: Group::Edit,
        write: true,
        doc_write: false,
        description: "Queues one document write to run the moment rustudio is back in front (while the app is in the background its editor is stopped, so a write cannot land now). The drain starts with a checkpoint, so everything it applies is one rollback away. Each entry ends applied, rejected with the reason, or not applied. Only edits a checkpoint can undo can be queued: saving, publishing, asset uploads, file sync, play and Team Create pushes cannot.",
        props: r#"{"tool": {"type": "string", "description": "The write tool to run later: set_property, set_source, create_instance, delete_instance, ..."}, "args": {"type": "object", "description": "That tool's own arguments"}}"#,
        required: &["tool", "args"],
    },
    ToolDef {
        name: "write_queue",
        group: Group::Read,
        write: false,
        doc_write: false,
        description: "The queued writes and what became of each: waiting, applied, rejected (with the reason), cancelled, or not applied because the app closed. Also the checkpoint the current drain started at, whether it is still reachable, and whether the block is mixed with the person's own edits.",
        props: r#"{"since": {"type": "integer", "description": "Only entries with an id above this"}, "limit": {"type": "integer", "minimum": 1, "maximum": 200}}"#,
        required: &[],
    },
];

#[derive(Clone, Debug)]
pub struct Queued {
    pub id: u64,
    pub tool: String,
    pub args: J,
    pub at: u64,
    /// "waiting", "applied", "rejected", "cancelled", "not applied (the app closed)".
    pub state: String,
    pub result: Option<J>,
    pub error: Option<String>,
}

/// The drain that is running, and what it is anchored to.
pub struct Drain {
    pub checkpoint: u64,
    /// The undo stack length at the start: the block is undoable while the
    /// history still reaches it, whatever the checkpoint list did.
    pub undo_len: usize,
    /// The document revision right after the last entry: a different revision
    /// means someone else changed the place while the drain ran.
    pub expected: u64,
    pub mixed: bool,
    /// Why the drain stopped, when it did.
    pub stopped: Option<String>,
}

/// Where the queue is kept between runs.
pub fn file() -> Option<PathBuf> {
    Some(rustudio_core::android_dirs::state_dir().join("mcp_write_queue.json"))
}

/// Whether a tool may be queued at all, without touching the editor: used by
/// the background path, which has no document to look at.
pub fn check(name: &str) -> Result<&'static ToolDef, String> {
    let def = super::tools::find(name).ok_or_else(|| format!("Unknown tool {name}"))?;
    if !(def.write || def.doc_write) {
        return Err(format!("{name} does not change anything, so there is nothing to queue: call it now."));
    }
    if NOT_UNDOABLE.contains(&name) {
        return Err(format!(
            "{name} changes something a checkpoint cannot undo (the account, a file, or a live server), so it cannot be queued: a block that looks undoable but is not would be worse than waiting. Call it when rustudio is in front."
        ));
    }
    Ok(def)
}

impl Editor {
    pub(crate) fn mcp_queue_call(&mut self, tool: &str, a: &J) -> R<Step> {
        match tool {
            "queue_write" => {
                let inner = a.get("tool").and_then(|v| v.as_str()).ok_or("tool: the write tool to queue")?.to_string();
                let args = a.get("args").cloned().unwrap_or_else(|| json!({}));
                let def = check(&inner)?;
                super::audit::protect(&args)?;
                if self.mcp_is_live() {
                    return Err("The open place is a live Team Create session: a queued edit would reach every collaborator and could not be undone for them. Nothing was queued; call it when rustudio is in front.".into());
                }
                if !self.mcp.settings.groups.allows(def.group) {
                    return Err(format!("The \"{}\" tool group is off in this rustudio window (top bar > MCP > Allowed tools).", def.group.label()));
                }
                let waiting = self.mcp.queue.iter().filter(|q| q.state == "waiting").count();
                if waiting >= QUEUE_MAX {
                    return Err(format!("The queue already holds {waiting} writes. Wait until rustudio drains them before queueing more."));
                }
                let now = super::settings::unix_now();
                // Old entries expire rather than pile up.
                for q in self.mcp.queue.iter_mut() {
                    if q.state == "waiting" && now.saturating_sub(q.at) > QUEUE_TTL {
                        q.state = "rejected".into();
                        q.error = Some(format!("Not applied: it waited more than {} minutes and expired.", QUEUE_TTL / 60));
                    }
                }
                let id = self.mcp.next_queue_id;
                self.mcp.next_queue_id += 1;
                self.mcp.queue.push(Queued { id, tool: inner.clone(), args, at: now, state: "waiting".into(), result: None, error: None });
                self.mcp.drain = None;
                self.save_queue();
                let ahead = self.mcp.queue.iter().filter(|q| q.state == "waiting" && q.id < id).count();
                Ok(ToolResult::json(&json!({
                    "queued": id,
                    "tool": inner,
                    "position": ahead + 1,
                    "waiting": waiting + 1,
                    "note": "It runs the moment rustudio is back in front, in order, starting from a checkpoint. write_queue shows what happened to each entry.",
                }))
                .into())
            }
            "write_queue" => {
                let since = a.get("since").and_then(|v| v.as_u64());
                let limit = a.get("limit").and_then(|v| v.as_u64()).map_or(50, |l| l.clamp(1, 200)) as usize;
                let mut list: Vec<J> = self
                    .mcp
                    .queue
                    .iter()
                    .filter(|q| since.is_none_or(|s| q.id > s))
                    .map(|q| {
                        json!({
                            "id": q.id, "tool": q.tool, "args": q.args, "queued_seconds_ago": super::settings::unix_now().saturating_sub(q.at),
                            "state": q.state, "result": q.result, "error": q.error,
                        })
                    })
                    .collect();
                let cut = list.len().saturating_sub(limit);
                list.drain(..cut);
                let block = match &self.mcp.drain {
                    None => json!({ "state": "not running" }),
                    Some(d) => {
                        let reachable = self.game.doc.undo_len() >= d.undo_len;
                        json!({
                            "state": if d.mixed { "paused, mixed with the person's own edits" } else if let Some(why) = &d.stopped { why } else { "draining" },
                            "checkpoint": d.checkpoint,
                            "checkpoint_reachable": reachable,
                            "checkpoint_recorded": self.mcp.checkpoints.iter().any(|c| c.id == d.checkpoint),
                            "mixed": d.mixed,
                        })
                    }
                };
                Ok(ToolResult::json(&json!({
                    "entries": list,
                    "waiting": self.mcp.queue.iter().filter(|q| q.state == "waiting").count(),
                    "applied": self.mcp.queue.iter().filter(|q| q.state == "applied").count(),
                    "rejected": self.mcp.queue.iter().filter(|q| q.state == "rejected").count(),
                    "block": block,
                }))
                .into())
            }
            _ => Err(format!("Unknown queue tool {tool}")),
        }
    }

    /// Drains one entry per frame while the app is in front, starting with a
    /// checkpoint so the whole block is one rollback away.
    pub(crate) fn mcp_queue_tick(&mut self) {
        self.adopt_inbox();
        self.adopt_saved();
        // Entries that waited too long expire here too, not only when a new
        // one is queued: a write asked for hours ago is not applied on a place
        // that has probably moved on.
        let now = super::settings::unix_now();
        let mut expired = false;
        for q in self.mcp.queue.iter_mut() {
            if q.state == "waiting" && now.saturating_sub(q.at) > QUEUE_TTL {
                q.state = "rejected".into();
                q.error = Some(format!("Not applied: it waited more than {} minutes and expired.", QUEUE_TTL / 60));
                expired = true;
            }
        }
        if expired {
            self.save_queue();
        }
        let waiting = self.mcp.queue.iter().any(|q| q.state == "waiting");
        if !waiting {
            // The block stays on show: the panel says what became of it.
            if let Some(d) = self.mcp.drain.as_mut() {
                if d.stopped.is_none() && !d.mixed {
                    d.stopped = Some("the block drained".into());
                }
            }
            return;
        }
        if self.mcp.drain.is_none() {
            let id = self.mcp.next_checkpoint;
            self.mcp.next_checkpoint += 1;
            let cp = super::checkpoints::Checkpoint {
                id,
                label: "agent queue drain".into(),
                undo_len: self.game.doc.undo_len(),
                at: super::settings::unix_now(),
            };
            self.mcp.checkpoints.push(cp);
            let mark = self.game.doc.undo_len();
            self.mcp.drain = Some(Drain { checkpoint: id, undo_len: mark, expected: self.game.doc.revision, mixed: false, stopped: None });
            self.save_queue();
        }
        let Some(drain) = self.mcp.drain.as_ref() else { return };
        if drain.mixed || drain.stopped.is_some() {
            return;
        }
        // Someone else changed the place since the last entry landed.
        if self.game.doc.revision != drain.expected {
            if let Some(d) = self.mcp.drain.as_mut() {
                d.mixed = true;
            }
            self.save_queue();
            return;
        }
        let checkpoint = self.mcp.drain.as_ref().map(|d| d.checkpoint).unwrap_or(0);
        let block_undo = self.mcp.drain.as_ref().map(|d| d.undo_len).unwrap_or(0);
        // The undo history is trimmed by size: when the mark is gone the block
        // is no longer undoable, so nothing more is applied.
        if self.game.doc.undo_len() < block_undo {
            let reason = format!("Stopped: the undo history no longer reaches checkpoint {checkpoint}, so the rest could not be undone");
            for q in self.mcp.queue.iter_mut().filter(|q| q.state == "waiting") {
                q.state = "rejected".into();
                q.error = Some("Not applied: the undo history no longer reaches the checkpoint the block started from.".into());
            }
            if let Some(d) = self.mcp.drain.as_mut() {
                d.stopped = Some(reason);
            }
            self.save_queue();
            return;
        }
        let Some(idx) = self.mcp.queue.iter().position(|q| q.state == "waiting") else { return };
        let (tool, args) = (self.mcp.queue[idx].tool.clone(), self.mcp.queue[idx].args.clone());
        // Written down before it runs: if rustudio closes in the middle, the
        // entry reads "interrupted", not "not applied".
        self.mcp.queue[idx].state = "applying".into();
        self.save_queue();
        let step = self.mcp_call(&tool, &args);
        match step {
            Step::Done(r) => {
                let entry = &mut self.mcp.queue[idx];
                entry.state = if r.is_error { "rejected".into() } else { "applied".into() };
                entry.error = if r.is_error { Some(r.summary()) } else { None };
                entry.result = serde_json::from_str::<J>(&r.summary()).ok();
                if let Some(d) = self.mcp.drain.as_mut() {
                    d.expected = self.game.doc.revision;
                }
                self.save_queue();
            }
            Step::Wait(..) => {
                let entry = &mut self.mcp.queue[idx];
                entry.state = "rejected".into();
                entry.error = Some(format!("Not applied: {tool} has to wait for a result, which a queued entry cannot do. Run it in the foreground."));
                self.save_queue();
            }
        }
    }

    /// Learns what a background save did: the new version, so the next save
    /// does not report a conflict with the person's own earlier upload.
    fn adopt_saved(&mut self) {
        let notes = {
            let Ok(mut s) = self.mcp.shared.lock() else { return };
            if s.saved.is_empty() {
                return;
            }
            std::mem::take(&mut s.saved)
        };
        for n in notes {
            self.cloud.last_saved = Some((n.version, n.vt));
            if self.game.doc.id != n.document {
                continue;
            }
            if let Some(o) = self.game.doc.cloud.as_mut().filter(|o| (o.universe_id, o.place_id) == (n.universe, n.place)) {
                o.version = n.version;
            }
            if self.game.doc.revision == n.revision {
                self.game.doc.mark_saved_at(n.revision);
            }
        }
    }

    /// Takes the writes the background path queued while no frame was running.
    fn adopt_inbox(&mut self) {
        let items = {
            let Ok(mut s) = self.mcp.shared.lock() else { return };
            if s.inbox.is_empty() {
                return;
            }
            std::mem::take(&mut s.inbox)
        };
        for mut q in items {
            let id = self.mcp.next_queue_id;
            self.mcp.next_queue_id += 1;
            q.id = id;
            self.mcp.queue.push(q);
        }
        self.mcp.drain = None;
        self.save_queue();
    }

    /// Writes the queue next to the app's state, so an app that closes with
    /// entries waiting says so instead of losing them.
    pub(crate) fn save_queue(&self) {
        let Some(path) = file() else { return };
        let list: Vec<J> = self
            .mcp
            .queue
            .iter()
            .map(|q| json!({ "id": q.id, "tool": q.tool, "args": q.args, "at": q.at, "state": q.state, "result": q.result, "error": q.error }))
            .collect();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, json!({ "next": self.mcp.next_queue_id, "entries": list }).to_string());
    }

    /// Reads the queue back: anything that was waiting when the app closed is
    /// marked as not applied, never replayed blind.
    pub(crate) fn load_queue(&mut self) {
        let Some(path) = file() else { return };
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let Ok(v) = serde_json::from_str::<J>(&text) else { return };
        self.mcp.next_queue_id = v.get("next").and_then(|n| n.as_u64()).unwrap_or(1);
        for e in v.get("entries").and_then(|e| e.as_array()).cloned().unwrap_or_default() {
            let state = e.get("state").and_then(|s| s.as_str()).unwrap_or("waiting").to_string();
            let (state, error) = if state == "applying" {
                ("rejected".to_string(), Some("Unknown: rustudio closed while this was being applied. It may or may not have landed; check the place before trusting either.".to_string()))
            } else if state == "waiting" {
                ("rejected".to_string(), Some("Not applied: rustudio closed with this still queued.".to_string()))
            } else {
                (state, e.get("error").and_then(|x| x.as_str()).map(str::to_string))
            };
            self.mcp.queue.push(Queued {
                id: e.get("id").and_then(|x| x.as_u64()).unwrap_or(0),
                tool: e.get("tool").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                args: e.get("args").cloned().unwrap_or(J::Null),
                at: e.get("at").and_then(|x| x.as_u64()).unwrap_or(0),
                state,
                result: e.get("result").cloned(),
                error,
            });
        }
        if self.mcp.queue.len() > 400 {
            let cut = self.mcp.queue.len() - 400;
            self.mcp.queue.drain(..cut);
        }
        self.save_queue();
    }
}
