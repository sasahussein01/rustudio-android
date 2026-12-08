//! Save and publish while the app is in the background.
//!
//! The warm snapshot is a full copy of the document. When its revision is the
//! one the editor last had, uploading it IS uploading the real place, so the
//! tunnel thread serializes the snapshot and sends it. If the revision does
//! not match (the person edited after the last copy), nothing is sent and the
//! reason says so: a stale place is never published. The editor learns the
//! new version the moment it runs again.

use serde_json::{json, Value as J};

use rustudio_account::{CloudOrigin, SaveOutcome, VersionType};

use super::server::{BgStatus, ToolResult};

/// What the editor must absorb after a background save.
pub struct SavedNote {
    pub document: u64,
    pub revision: u64,
    pub universe: u64,
    pub place: u64,
    pub version: u64,
    pub vt: VersionType,
}

fn id(a: &J, k: &str) -> Option<u64> {
    a.get(k).and_then(|v| v.as_u64()).filter(|v| *v > 0)
}

pub fn run(bg: &BgStatus, api: Result<rustudio_account::CloudApi, String>, tool: &str, a: &J) -> (ToolResult, Option<SavedNote>) {
    match run_inner(bg, api, tool, a) {
        Ok((v, n)) => (ToolResult::json(&v), Some(n)),
        Err(e) => (ToolResult::error(e), None),
    }
}

fn run_inner(bg: &BgStatus, api: Result<rustudio_account::CloudApi, String>, tool: &str, a: &J) -> Result<(J, SavedNote), String> {
    let vt = if tool == "publish_to_roblox" { VersionType::Published } else { VersionType::Saved };
    let word = if vt == VersionType::Published { "Publish" } else { "Save" };
    if bg.ask_writes {
        return Err(format!("This rustudio window asks the person before writes, and nobody can answer that while the app is in the background. Nothing was sent. Turn on \"Auto-approve everything the agent does\" in the MCP panel, or wait until rustudio is in front."));
    }
    if bg.live_tc {
        return Err(format!("{word} refused: the open place is a live Team Create session, and Roblox would receive the server's copy, which only the editor can fetch. Nothing was sent. Do it when rustudio is in front."));
    }
    let snap = bg.snap.clone().ok_or_else(|| format!("{word} refused: rustudio has not taken a copy of the place yet. Nothing was sent."))?;
    if snap.revision != bg.live_revision {
        return Err(format!(
            "{word} refused: the place changed after the last copy rustudio took (copy is revision {}, the editor was at {}). Publishing the copy would publish something older than what is on screen, so nothing was sent. Bring rustudio to the front for a moment so it takes a fresh copy, then call again.",
            snap.revision, bg.live_revision
        ));
    }
    let api = api?;
    let doc = &snap.doc;
    let overwrite = a.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);
    let local = a.get("allow_local_copy").and_then(|v| v.as_bool()).unwrap_or(false);
    let (mut u, mut p) = (id(a, "universe_id"), id(a, "place_id"));
    if let Some(name) = a.get("create_place_name").and_then(|v| v.as_str()).filter(|n| !n.trim().is_empty()) {
        let uu = u.ok_or("create_place_name needs universe_id (the experience to create the place in)")?;
        let o = api.create_place_with_outcome(uu, name, "").map_err(|e| format!("Creating the place failed: {}", e.0))?;
        p = Some(o.place_id);
    }
    let linked: Option<CloudOrigin> = doc.cloud.clone();
    let mut origin: Option<CloudOrigin> = None;
    match (&linked, u, p) {
        (Some(o), uu, pp) if pp.is_none_or(|x| x == o.place_id) && uu.is_none_or(|x| x == o.universe_id) => {
            if o.local_copy && !local {
                return Err("The open place is a local copy of a Team Create place; saving would write to the original. Pass allow_local_copy:true to do that.".into());
            }
            u = Some(o.universe_id);
            p = Some(o.place_id);
            origin = Some(o.clone());
        }
        (_, Some(_), Some(_)) => {}
        _ => return Err("This place is not linked to Roblox yet. Pass universe_id and place_id (cloud_list_places lists them), or universe_id and create_place_name to create a new place first.".into()),
    }
    let (universe, place) = (u.unwrap_or(0), p.unwrap_or(0));
    let mut api = api;
    api.session = api.session.with_timeout(std::time::Duration::from_secs(20));
    let (mut dom, roots) = doc.save_snapshot();
    let group_id = origin
        .as_ref()
        .filter(|o| o.creator_type == rustudio_account::CreatorKind::Group && o.creator_id > 0)
        .map(|o| o.creator_id);
    let doc_dir = doc.path.as_ref().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    let (uploaded, warnings) = crate::cloud_ui::materialize_local_assets_for_publish_with_dir(&api, group_id, &mut dom, doc_dir.as_deref());
    if uploaded > 0 {
        rustudio_core::doc::sanitize_dom_for_serialization(&mut dom, &roots);
    }
    let mut bytes = Vec::new();
    rbx_binary::Serializer::new()
        .compression_type(rbx_binary::CompressionType::Zstd)
        .serialize(&mut bytes, &dom, &roots)
        .map_err(|e| format!("Could not encode the place: {e}"))?;
    let version = match origin {
        Some(o) => match api.save_place(&o, &bytes, false, vt, overwrite).map_err(|e| e.0)? {
            SaveOutcome::Saved { version } => version,
            SaveOutcome::Conflict { opened, server } => {
                return Err(format!("{word} refused: Roblox has a newer version (this copy was opened at {opened}, the server has {server}). Nothing was sent. Pass overwrite:true to replace it."));
            }
        },
        None => {
            let o = api.resolve(place).map_err(|e| e.0)?;
            if o.universe_id != universe {
                return Err("The selected place belongs to a different universe".into());
            }
            api.upload_place(universe, place, &bytes, false, vt).map_err(|e| e.0)?
        }
    };
    let avatar = if vt == VersionType::Published {
        crate::cloud_ui::doc_avatar_type(doc).map(|av| api.set_universe_avatar_type(universe, av).map(|()| av).map_err(|e| e.0))
    } else {
        None
    };
    let body = json!({
        "ok": true,
        "action": if vt == VersionType::Published { "published" } else { "saved" },
        "version": version, "place_id": place, "universe_id": universe,
        "background": true,
        "published_revision": snap.revision,
        "local_assets_uploaded": uploaded,
        "warnings": warnings,
        "avatar_sync": avatar.map(|r| match r { Ok(_) => "ok".to_string(), Err(e) => format!("failed: {e}") }),
        "note": "Sent from the editor's copy of the place at the revision shown, taken while the app was last in front. activity_log has the record.",
    });
    Ok((body, SavedNote { document: doc.id, revision: snap.revision, universe, place, version, vt }))
}
