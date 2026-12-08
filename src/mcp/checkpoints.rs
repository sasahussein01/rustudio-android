//! Checkpoints: mark the undo history now, and roll back to it later. An
//! agent that makes ten edits and breaks the place can undo exactly its own
//! ten steps instead of guessing, and it is told honestly when the history
//! no longer reaches the mark (the undo stack is trimmed by size).

use serde_json::{json, Value as J};

use super::server::ToolResult;
use super::settings::Group;
use super::tools::ToolDef;
use super::Step;
use crate::app::Editor;

type R<T> = Result<T, String>;

pub static TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "checkpoint",
        group: Group::Edit,
        write: false,
        doc_write: false,
        description: "Marks the undo history at this moment and returns an id. Later, rollback undoes everything back to it, so an agent can try a change and undo exactly its own steps. Costs nothing and changes nothing.",
        props: r#"{"label": {"type": "string", "description": "What this mark is for, e.g. \"before the door rewrite\""}}"#,
        required: &[],
    },
    ToolDef {
        name: "list_checkpoints",
        group: Group::Read,
        write: false,
        doc_write: false,
        description: "The checkpoints made in this session, each with how many undo steps the place has taken since it was made, and the label of the next undo.",
        props: "{}",
        required: &[],
    },
    ToolDef {
        name: "rollback",
        group: Group::Edit,
        write: true,
        doc_write: true,
        description: "Undoes the place back to a checkpoint: every step made since it, in one call. Returns how many steps were undone and their labels. Fails honestly if the undo history no longer reaches that far back (it is trimmed by size). Use list_checkpoints first when there are several.",
        props: r#"{"id": {"type": "integer", "minimum": 1, "description": "Checkpoint id; the newest one when omitted"}, "label": {"type": "string", "description": "Or pick the newest checkpoint with this label"}, "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Most steps to undo, default 500"}}"#,
        required: &[],
    },
];

/// One mark in the undo history.
#[derive(Clone, Debug)]
pub(crate) struct Checkpoint {
    pub id: u64,
    pub label: String,
    /// `doc.undo_len()` when it was made.
    pub undo_len: usize,
    /// Unix seconds.
    pub at: u64,
}

impl Editor {
    pub(crate) fn mcp_checkpoints_call(&mut self, tool: &str, a: &J) -> R<Step> {
        match tool {
            "checkpoint" => {
                let id = self.mcp.next_checkpoint;
                self.mcp.next_checkpoint += 1;
                let label = a.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let cp = Checkpoint { id, label: label.clone(), undo_len: self.game.doc.undo_len(), at: super::settings::unix_now() };
                let undo_len = cp.undo_len;
                self.mcp.checkpoints.push(cp);
                if self.mcp.checkpoints.len() > 200 {
                    self.mcp.checkpoints.remove(0);
                }
                Ok(ToolResult::json(&json!({
                    "id": id, "label": label, "undo_steps": undo_len,
                    "note": "rollback with this id undoes everything the place does from here.",
                }))
                .into())
            }
            "list_checkpoints" => {
                let now = self.game.doc.undo_len();
                let list: Vec<J> = self
                    .mcp
                    .checkpoints
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id, "label": c.label, "at": c.at, "undo_steps_at_mark": c.undo_len,
                            "steps_since": now.saturating_sub(c.undo_len), "reachable": now >= c.undo_len,
                        })
                    })
                    .collect();
                Ok(ToolResult::json(&json!({
                    "checkpoints": list, "undo_steps": now,
                    "next_undo": self.game.doc.can_undo().unwrap_or("(nothing to undo)"),
                }))
                .into())
            }
            "rollback" => {
                let want_id = a.get("id").and_then(|v| v.as_u64());
                let want_label = a.get("label").and_then(|v| v.as_str());
                let limit = a.get("limit").and_then(|v| v.as_u64()).map_or(500, |l| l.clamp(1, 2000)) as usize;
                let cp = if let Some(id) = want_id {
                    self.mcp.checkpoints.iter().find(|c| c.id == id).cloned()
                } else if let Some(l) = want_label {
                    self.mcp.checkpoints.iter().rev().find(|c| c.label == l).cloned()
                } else {
                    self.mcp.checkpoints.last().cloned()
                };
                let Some(cp) = cp else {
                    return Err("No checkpoint yet: call checkpoint first, or pass an id from list_checkpoints.".into());
                };
                let now = self.game.doc.undo_len();
                if now < cp.undo_len {
                    return Err(format!(
                        "The undo history no longer reaches checkpoint {} (\"{}\"): it was made at {} undo steps and the history now holds {}. Undo history is trimmed by size, so a big edit since then dropped it. Nothing was undone; the place is unchanged.",
                        cp.id, cp.label, cp.undo_len, now
                    ));
                }
                let mut undone: Vec<String> = Vec::new();
                while self.game.doc.undo_len() > cp.undo_len && undone.len() < limit {
                    let before = self.game.doc.undo_len();
                    let label = self.game.doc.can_undo().unwrap_or("(unnamed change)").to_string();
                    self.run_action("undo");
                    if self.game.doc.undo_len() >= before {
                        break;
                    }
                    undone.push(label);
                }
                let reached = self.game.doc.undo_len() <= cp.undo_len;
                let mut r = ToolResult::json(&json!({
                    "checkpoint": cp.id, "label": cp.label, "undone": undone.len(),
                    "steps": undone, "reached": reached, "undo_steps": self.game.doc.undo_len(),
                    "note": if reached { "Back at the checkpoint." } else { "Stopped before the checkpoint (limit or a step that would not undo); call rollback again to keep going." },
                }));
                r.is_error = !reached;
                Ok(r.into())
            }
            _ => Err(format!("Unknown tool {tool}")),
        }
    }
}
