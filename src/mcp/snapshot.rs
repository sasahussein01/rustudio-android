//! A warm copy of what an agent reads, kept on the editor thread.
//!
//! The editor runs no frames while the app is in the background, so a tool
//! that reads the document cannot run there. This keeps a snapshot of the
//! document current on the editor thread (refreshed when the document's
//! change counters move, throttled so editing never stutters), and the
//! tunnel answers the read tools from it while the app is away. Every answer
//! carries how old the snapshot is and whether a change landed after it, in
//! the result itself, so an agent can never build on stale data unknowingly.

use std::time::Instant;

use rustudio_core::doc::Document;
use serde_json::{json, Value as J};

pub struct Snap {
    /// When this copy was taken.
    pub at: Instant,
    /// The document's revision when it was taken.
    pub revision: u64,
    pub tree_revision: u64,
    /// How long taking it took (measured on the editor thread).
    pub build_ms: u64,
    pub doc: Document,
}

impl Snap {
    pub fn build(doc: &Document) -> Snap {
        let t = Instant::now();
        let copy = doc.snapshot();
        let build_ms = t.elapsed().as_millis() as u64;
        Snap { at: Instant::now(), revision: doc.revision, tree_revision: doc.tree_revision, build_ms, doc: copy }
    }

    /// The staleness an agent must see, in the result itself.
    pub fn stamp(&self, live_revision: u64) -> J {
        json!({
            "snapshot_age_seconds": self.at.elapsed().as_secs(),
            "snapshot_revision": self.revision,
            "snapshot_built_ms": self.build_ms,
            "complete": live_revision == self.revision,
        })
    }

    /// get_tree, answered from the snapshot: same arguments, same shape as
    /// the foreground tool.
    pub fn get_tree(&self, a: &J) -> Result<J, String> {
        let num = |k: &str| a.get(k).and_then(|v| v.as_f64());
        let path = a.get("path").and_then(|v| v.as_str()).unwrap_or("game");
        let root = super::tree::resolve(&self.doc, path)?;
        let q = super::tree::TreeQuery {
            depth: num("depth").map_or(0, |d| d.clamp(1.0, 64.0) as usize),
            class: a.get("class").and_then(|v| v.as_str()),
            name: a.get("name").and_then(|v| v.as_str()).map(String::from),
            offset: num("offset").map_or(0, |o| o.max(0.0) as usize),
            limit: num("limit").map_or(200, |l| l.clamp(1.0, 2000.0) as usize),
        };
        Ok(super::tree::list(&self.doc, root, &q))
    }

    /// get_source, answered from the snapshot: the same text the foreground
    /// tool returns, so a client sees one shape either way.
    pub fn get_source(&self, a: &J) -> Result<String, String> {
        let num = |k: &str| a.get(k).and_then(|v| v.as_f64());
        let path = a.get("path").and_then(|v| v.as_str()).ok_or("path: an instance")?;
        let r = super::tree::resolve(&self.doc, path)?;
        let Some(rbx_dom_weak::types::Variant::String(src)) = self.doc.prop(r, "Source") else {
            return Err(format!(
                "{} has no Source (a {})",
                super::tree::path(&self.doc, r),
                self.doc.class_of(r).map(|c| c.to_string()).unwrap_or_default()
            ));
        };
        let lines: Vec<&str> = src.lines().collect();
        let first = num("start_line").map_or(1, |n| n.max(1.0) as usize);
        let last = num("end_line").map_or(lines.len(), |n| (n as usize).min(lines.len()));
        let mut out = format!("-- {} ({} lines)\n", super::tree::path(&self.doc, r), lines.len());
        for (i, l) in lines.iter().enumerate().take(last).skip(first.saturating_sub(1)) {
            out += &format!("{:5}\t{l}\n", i + 1);
        }
        Ok(out)
    }
}
