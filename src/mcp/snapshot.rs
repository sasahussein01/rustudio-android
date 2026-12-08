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

    /// grep_scripts, answered from the snapshot: the same text the
    /// foreground tool returns.
    pub fn grep_scripts(&self, a: &J) -> Result<String, String> {
        let pattern = a.get("pattern").and_then(|v| v.as_str()).ok_or("pattern: a string")?;
        let limit = a.get("limit").and_then(|v| v.as_f64()).map_or(200, |l| l.clamp(1.0, 2000.0) as usize);
        let doc = &self.doc;
        let mut hits = Vec::new();
        let mut total = 0;
        for inst in doc.dom.descendants() {
            if !rustudio_core::doc::is_a(inst.class.as_str(), "LuaSourceContainer") {
                continue;
            }
            let Some(rbx_dom_weak::types::Variant::String(src)) = inst.properties.get(&rbx_dom_weak::ustr("Source")) else { continue };
            if !src.contains(pattern) {
                continue;
            }
            let p = super::tree::path(doc, inst.referent());
            for (n, l) in src.lines().enumerate() {
                if l.contains(pattern) {
                    total += 1;
                    if hits.len() < limit {
                        let mut t = l.trim().to_string();
                        if t.len() > 200 {
                            t.truncate(t.floor_char_boundary(200));
                            t.push('…');
                        }
                        hits.push(format!("{p}:{}: {t}", n + 1));
                    }
                }
            }
        }
        let more = if total > hits.len() { format!("\n… {} more matches (raise limit)", total - hits.len()) } else { String::new() };
        Ok(if hits.is_empty() { format!("No script contains {pattern:?}") } else { hits.join("\n") + &more })
    }

    /// asset_info, answered from the snapshot.
    pub fn asset_info(&self, a: &J) -> Result<J, String> {
        let path = a.get("path").and_then(|v| v.as_str()).ok_or("path: an instance")?;
        let r = super::tree::resolve(&self.doc, path)?;
        let class = self.doc.class_of(r).ok_or("gone")?.to_string();
        let prop = match a.get("property").and_then(|v| v.as_str()) {
            Some(p) => p.to_string(),
            None => super::assets::asset_property(&class).map(str::to_string).unwrap_or_else(|| "Texture".into()),
        };
        let v = self.doc.prop(r, &prop);
        let text = match &v {
            Some(rbx_dom_weak::types::Variant::String(s)) => s.clone(),
            Some(other) => format!("{other:?}"),
            None => String::new(),
        };
        let id = text.rsplit('/').next().filter(|s| s.chars().all(|c| c.is_ascii_digit())).map(|s| s.to_string());
        Ok(json!({ "path": super::tree::path(&self.doc, r), "class": class, "property": prop, "value": text, "asset_id": id }))
    }

    /// get_properties, answered from the snapshot. Live playback values (a
    /// Sound's position, an AudioPlayer's state) come from the editor's audio
    /// engine, so they are left out and the answer says so instead of
    /// returning a stale number as if it were live.
    pub fn get_properties(&self, a: &J) -> Result<J, String> {
        let path = a.get("path").and_then(|v| v.as_str()).ok_or("path: an instance")?;
        let r = super::tree::resolve(&self.doc, path)?;
        let doc = &self.doc;
        let inst = doc.dom.get_by_ref(r).ok_or("gone")?;
        let class = inst.class.to_string();
        let mut props = serde_json::Map::new();
        let mut attributes = J::Null;
        let mut tags = J::Null;
        let wanted: Option<Vec<String>> = a.get("properties").and_then(|p| p.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect());
        match &wanted {
            Some(names) => {
                for n in names {
                    let v = doc.prop(r, n.as_str()).map(|v| super::tree::value_json(&class, n.as_str(), &v)).unwrap_or(J::Null);
                    props.insert(n.clone(), v);
                }
            }
            None => {
                let mut names: Vec<_> = inst.properties.keys().copied().collect();
                names.sort_by(|x, y| x.as_str().cmp(y.as_str()));
                for n in names {
                    let v = &inst.properties[&n];
                    match (n.as_str(), v) {
                        ("Source", rbx_dom_weak::types::Variant::String(src)) => {
                            props.insert("Source".into(), json!(format!("<{} lines, {} bytes: get_source>", src.lines().count(), src.len())));
                        }
                        ("Attributes" | "Tags", _) => {}
                        _ => {
                            props.insert(n.to_string(), super::tree::value_json(&class, n.as_str(), v));
                        }
                    }
                }
            }
        }
        if let Some(rbx_dom_weak::types::Variant::Attributes(at)) = inst.properties.get(&rbx_dom_weak::ustr("Attributes")) {
            let mut m = serde_json::Map::new();
            for (k, v) in at.iter() {
                m.insert(k.clone(), super::tree::attribute_json(v));
            }
            attributes = J::Object(m);
        }
        if let Some(rbx_dom_weak::types::Variant::Tags(t)) = inst.properties.get(&rbx_dom_weak::ustr("Tags")) {
            tags = json!(t.iter().collect::<Vec<_>>());
        }
        Ok(json!({
            "path": super::tree::path(doc, r),
            "id": super::tree::id(r),
            "class": class,
            "name": inst.name,
            "children": inst.children().len(),
            "properties": props,
            "attributes": attributes,
            "tags": tags,
            "live_values": false,
            "note": "Read from a snapshot: values a running sound or audio player reports (IsPlaying, TimePosition, IsLoaded) are not in it. Those need rustudio in front.",
        }))
    }
}
